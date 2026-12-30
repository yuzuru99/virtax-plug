//! The program's side of its session with the vmm: vhost-user, and the loop
//! that calls the device.

use std::fs::File;
use std::io::{Read, Write};
use std::os::fd::{AsRawFd, FromRawFd, IntoRawFd};
use std::os::unix::net::UnixStream;
use std::sync::{Arc, Mutex, PoisonError};
use std::thread::JoinHandle;
use std::time::Duration;

use vhost::VhostUserMemoryRegionBase;
use vhost::vhost_user::message::{
    VhostTransferStateDirection, VhostTransferStatePhase, VhostUserConfigFlags, VhostUserInflight,
    VhostUserMemoryRegion, VhostUserProtocolFeatures, VhostUserShMemConfig, VhostUserSharedMsg,
    VhostUserSingleMemoryRegion, VhostUserVirtioFeatures, VhostUserVringAddrFlags,
    VhostUserVringState,
};
use vhost::vhost_user::{
    Backend, BackendReqHandler, Error, GpuBackend, Result, VhostUserBackendReqHandlerMut,
    VhostUserFrontendReqHandler,
};
use virtio_queue::QueueT;
use vm_memory::{FileOffset, GuestAddress, GuestMemoryMmap, GuestRegionMmap, MmapRegion};
use vmm_sys_util::eventfd::{EFD_CLOEXEC, EFD_NONBLOCK, EventFd};

use crate::Device;
use crate::machine::Machine;
use crate::state::State;

const VERSION_1: u64 = 1 << 32;
const RING_EVENT_IDX: u64 = 1 << 29;
const RING_INDIRECT_DESC: u64 = 1 << 28;
const PROTOCOL_FEATURES: u64 = VhostUserVirtioFeatures::PROTOCOL_FEATURES.bits();
/// How many requests of one queue are taken before the others are looked at,
/// and the vmm.
const TURN: usize = 64;

/// Wakes the device from another thread of its program: [`Device::woken`] is
/// called, once the machine runs.
#[derive(Clone)]
pub struct Waker(Arc<EventFd>);

impl Waker {
    pub(crate) fn new() -> std::io::Result<Self> {
        Ok(Self(Arc::new(EventFd::new(EFD_CLOEXEC | EFD_NONBLOCK)?)))
    }

    pub fn wake(&self) {
        let _ = self.0.write(1);
    }
}

/// Where a region of the machine's memory is in the vmm, which names a
/// queue's place by its own addresses.
struct Mapping {
    theirs: u64,
    size: u64,
    guest: u64,
}

/// A state on its way, off the session's thread: the vmm reads or writes it
/// only once it is answered.
enum Moving {
    Saving(JoinHandle<std::io::Result<()>>),
    Loading(JoinHandle<std::io::Result<Vec<u8>>>),
}

struct Served<D> {
    device: D,
    machine: Machine,
    mappings: Vec<Mapping>,
    features: u64,
    /// The queues the machine ran when it was held, or when its state was
    /// taken, and that do not run yet: until each does, the machine is held.
    waits: Vec<u16>,
    /// The tickets of a state taken back, opened once the machine runs.
    again: Option<Vec<u32>>,
    moving: Option<Moving>,
    vmm: Option<Backend>,
    /// Whether the driver set the device going since it last reset it.
    started: bool,
}

pub struct Session<D: Device> {
    served: Arc<Mutex<Served<D>>>,
    requests: BackendReqHandler<Mutex<Served<D>>>,
    waker: Waker,
}

fn failed(error: impl std::fmt::Display) -> Error {
    Error::ReqHandlerError(std::io::Error::other(error.to_string()))
}

impl<D: Device> Served<D> {
    fn guest(&self, theirs: u64) -> Result<u64> {
        self.mappings
            .iter()
            .find(|mapping| (mapping.theirs..mapping.theirs + mapping.size).contains(&theirs))
            .map(|mapping| mapping.guest + (theirs - mapping.theirs))
            .ok_or(Error::InvalidParam)
    }

    fn ring(&mut self, index: usize) -> Result<&mut crate::machine::Ring> {
        self.machine.rings.get_mut(index).ok_or(Error::InvalidParam)
    }

    /// Sets the machine going once every queue that ran runs again.
    fn settle(&mut self) -> anyhow::Result<()> {
        if self.machine.runs()
            || !self.waits.is_empty()
            || !self
                .machine
                .rings
                .iter()
                .any(|ring| ring.enabled && ring.queue.ready() && ring.kick.is_some())
        {
            return Ok(());
        }
        if let Some(tickets) = self.again.take() {
            self.machine.open_again(&tickets)?;
        }
        let held = self.machine.go();
        if let Some(held) = held {
            self.device.resumed(&mut self.machine, held);
        }
        if !self.started {
            self.started = true;
            let features = self.features & !PROTOCOL_FEATURES;
            self.device.started(&mut self.machine, features);
        }
        Ok(())
    }

    /// Takes what the queues have, at most a turn of each; whether one may
    /// have more.
    fn turn(&mut self) -> bool {
        let mut more = false;
        let mut full = Vec::new();
        for index in 0..self.machine.rings.len() {
            let ring = &self.machine.rings[index];
            if !self.machine.runs() || !ring.enabled || !ring.queue.ready() {
                continue;
            }
            let mut taken = 0;
            while taken < TURN {
                let Some(ticket) = self.machine.take(index) else {
                    break;
                };
                self.device.request(&mut self.machine, ticket);
                taken += 1;
            }
            more |= taken == TURN;
            if self.machine.full(index) {
                full.push(index);
            }
        }
        // One that was full may have more once a request of it was answered
        // while another queue was looked at.
        more || full.iter().any(|index| !self.machine.full(*index))
    }

    fn after(&mut self) {
        self.machine.tell();
        if std::mem::take(&mut self.machine.config_changed)
            && let Some(vmm) = &self.vmm
        {
            let _ = vmm.handle_config_change();
        }
    }

    fn state(&self) -> State {
        State {
            running: self.waits.clone(),
            open: match &self.again {
                Some(tickets) => tickets.clone(),
                None => self.machine.open().map(|ticket| ticket.0).collect(),
            },
            now: nanos(self.machine.spent()),
            wake: self.machine.wake.map(nanos),
            device: self.device.save(),
        }
    }
}

fn nanos(duration: Duration) -> u64 {
    u64::try_from(duration.as_nanos()).unwrap_or(u64::MAX - 1)
}

impl<D: Device> VhostUserBackendReqHandlerMut for Served<D> {
    fn set_owner(&mut self) -> Result<()> {
        Ok(())
    }

    fn reset_owner(&mut self) -> Result<()> {
        Ok(())
    }

    fn reset_device(&mut self) -> Result<()> {
        self.machine.reset();
        self.waits.clear();
        self.again = None;
        self.started = false;
        self.device.reset();
        Ok(())
    }

    fn get_features(&mut self) -> Result<u64> {
        Ok(self.device.features()
            | VERSION_1
            | RING_EVENT_IDX
            | RING_INDIRECT_DESC
            | PROTOCOL_FEATURES)
    }

    fn set_features(&mut self, features: u64) -> Result<()> {
        self.features = features;
        let event_idx = features & RING_EVENT_IDX != 0;
        for ring in &mut self.machine.rings {
            ring.queue.set_event_idx(event_idx);
        }
        Ok(())
    }

    fn get_protocol_features(&mut self) -> Result<VhostUserProtocolFeatures> {
        Ok(VhostUserProtocolFeatures::MQ
            | VhostUserProtocolFeatures::CONFIG
            | VhostUserProtocolFeatures::REPLY_ACK
            | VhostUserProtocolFeatures::BACKEND_REQ
            | VhostUserProtocolFeatures::RESET_DEVICE
            | VhostUserProtocolFeatures::DEVICE_STATE)
    }

    fn set_protocol_features(&mut self, _features: u64) -> Result<()> {
        Ok(())
    }

    fn get_queue_num(&mut self) -> Result<u64> {
        Ok(self.machine.rings.len() as u64)
    }

    fn set_mem_table(
        &mut self,
        regions: &[VhostUserMemoryRegion],
        files: Vec<File>,
        _postcopy: Option<bool>,
    ) -> Result<Option<Vec<VhostUserMemoryRegionBase>>> {
        let mut mappings = Vec::with_capacity(regions.len());
        let mut maps = Vec::with_capacity(regions.len());
        for (region, file) in regions.iter().zip(files) {
            let size = usize::try_from(region.memory_size).map_err(failed)?;
            let map = MmapRegion::from_file(FileOffset::new(file, region.mmap_offset), size)
                .map_err(failed)?;
            maps.push(
                GuestRegionMmap::new(map, GuestAddress(region.guest_phys_addr))
                    .ok_or(Error::InvalidParam)?,
            );
            mappings.push(Mapping {
                theirs: region.user_addr,
                size: region.memory_size,
                guest: region.guest_phys_addr,
            });
        }
        self.machine.memory = Some(GuestMemoryMmap::from_regions(maps).map_err(failed)?);
        self.mappings = mappings;
        Ok(None)
    }

    fn set_vring_num(&mut self, index: u32, size: u32) -> Result<()> {
        let size = u16::try_from(size).map_err(|_| Error::InvalidParam)?;
        let queue = &mut self.ring(index as usize)?.queue;
        queue.set_size(size);
        match queue.size() == size {
            true => Ok(()),
            false => Err(Error::InvalidParam),
        }
    }

    fn set_vring_addr(
        &mut self,
        index: u32,
        _flags: VhostUserVringAddrFlags,
        descriptor: u64,
        used: u64,
        available: u64,
        _log: u64,
    ) -> Result<()> {
        let (descriptor, used, available) = (
            self.guest(descriptor)?,
            self.guest(used)?,
            self.guest(available)?,
        );
        let memory = self.machine.memory.clone().ok_or(Error::InvalidParam)?;
        let queue = &mut self.ring(index as usize)?.queue;
        let halves = |at: u64| (Some(at as u32), Some((at >> 32) as u32));
        let (low, high) = halves(descriptor);
        queue.set_desc_table_address(low, high);
        let (low, high) = halves(available);
        queue.set_avail_ring_address(low, high);
        let (low, high) = halves(used);
        queue.set_used_ring_address(low, high);
        // What was answered is in the machine's memory, and goes on from there.
        let answered = queue
            .used_idx(&memory, std::sync::atomic::Ordering::Acquire)
            .map_err(failed)?;
        queue.set_next_used(answered.0);
        Ok(())
    }

    fn set_vring_base(&mut self, index: u32, base: u32) -> Result<()> {
        let base = u16::try_from(base).map_err(|_| Error::InvalidParam)?;
        self.ring(index as usize)?.queue.set_next_avail(base);
        Ok(())
    }

    /// Stops the queue. The machine is held from the first queue stopped: the
    /// device does nothing more until each that ran runs again.
    fn get_vring_base(&mut self, index: u32) -> Result<VhostUserVringState> {
        if self.machine.runs() {
            self.machine.hold();
            self.waits = (0u16..)
                .zip(&self.machine.rings)
                .filter(|(_, ring)| ring.enabled && ring.queue.ready())
                .map(|(index, _)| index)
                .collect();
        }
        let ring = self.ring(index as usize)?;
        ring.queue.set_ready(false);
        ring.kick = None;
        ring.call = None;
        Ok(VhostUserVringState::new(
            index,
            u32::from(ring.queue.next_avail()),
        ))
    }

    fn set_vring_kick(&mut self, index: u8, fd: Option<File>) -> Result<()> {
        let ring = self.ring(usize::from(index))?;
        ring.kick = fd.map(event);
        ring.queue.set_ready(true);
        Ok(())
    }

    fn set_vring_call(&mut self, index: u8, fd: Option<File>) -> Result<()> {
        self.ring(usize::from(index))?.call = fd.map(event);
        Ok(())
    }

    fn set_vring_err(&mut self, _index: u8, _fd: Option<File>) -> Result<()> {
        Ok(())
    }

    fn set_vring_enable(&mut self, index: u32, enable: bool) -> Result<()> {
        self.ring(index as usize)?.enabled = enable;
        if enable {
            self.waits.retain(|waits| u32::from(*waits) != index);
        }
        self.settle().map_err(failed)
    }

    fn get_config(
        &mut self,
        offset: u32,
        size: u32,
        _flags: VhostUserConfigFlags,
    ) -> Result<Vec<u8>> {
        let config = self.device.config();
        Ok((offset as usize..offset as usize + size as usize)
            .map(|at| config.get(at).copied().unwrap_or(0))
            .collect())
    }

    fn set_config(
        &mut self,
        offset: u32,
        bytes: &[u8],
        _flags: VhostUserConfigFlags,
    ) -> Result<()> {
        self.device.write_config(offset as usize, bytes);
        Ok(())
    }

    fn set_backend_req_fd(&mut self, vmm: Backend) {
        self.vmm = Some(vmm);
    }

    fn set_gpu_socket(&mut self, _gpu: GpuBackend) -> Result<()> {
        Err(Error::InvalidOperation("no display socket is taken"))
    }

    fn get_shared_object(&mut self, _uuid: VhostUserSharedMsg) -> Result<File> {
        Err(Error::InvalidOperation("no object is shared"))
    }

    fn get_inflight_fd(
        &mut self,
        _inflight: &VhostUserInflight,
    ) -> Result<(VhostUserInflight, File)> {
        Err(Error::InvalidOperation(
            "requests in flight are in the state",
        ))
    }

    fn set_inflight_fd(&mut self, _inflight: &VhostUserInflight, _file: File) -> Result<()> {
        Err(Error::InvalidOperation(
            "requests in flight are in the state",
        ))
    }

    fn get_max_mem_slots(&mut self) -> Result<u64> {
        Ok(0)
    }

    fn add_mem_region(
        &mut self,
        _region: &VhostUserSingleMemoryRegion,
        _fd: File,
        _postcopy: Option<bool>,
    ) -> Result<Option<VhostUserMemoryRegionBase>> {
        Err(Error::InvalidOperation("the memory is given whole"))
    }

    fn remove_mem_region(&mut self, _region: &VhostUserSingleMemoryRegion) -> Result<()> {
        Err(Error::InvalidOperation("the memory is given whole"))
    }

    fn set_device_state_fd(
        &mut self,
        direction: VhostTransferStateDirection,
        _phase: VhostTransferStatePhase,
        mut file: File,
    ) -> Result<Option<File>> {
        if self.machine.runs() {
            return Err(Error::InvalidOperation("the device's queues still run"));
        }
        self.moving = Some(match direction {
            VhostTransferStateDirection::SAVE => {
                let state = self.state().write();
                Moving::Saving(std::thread::spawn(move || file.write_all(&state)))
            }
            VhostTransferStateDirection::LOAD => Moving::Loading(std::thread::spawn(move || {
                let mut state = Vec::new();
                file.read_to_end(&mut state).map(|_| state)
            })),
        });
        Ok(None)
    }

    fn check_device_state(&mut self) -> Result<()> {
        let gone = || failed("the state's thread ended");
        match self.moving.take() {
            None => Err(Error::InvalidOperation("no state was asked for")),
            Some(Moving::Saving(saving)) => saving.join().map_err(|_| gone())?.map_err(failed),
            Some(Moving::Loading(loading)) => {
                let bytes = loading.join().map_err(|_| gone())?.map_err(failed)?;
                let state = State::read(&bytes).map_err(failed)?;
                self.device.load(&state.device).map_err(|error| {
                    eprintln!("the device does not take its state back: {error:#}");
                    failed(error)
                })?;
                self.machine.set_spent(Duration::from_nanos(state.now));
                self.machine.wake = state.wake.map(Duration::from_nanos);
                self.started = !state.running.is_empty();
                self.waits = state.running;
                self.again = Some(state.open);
                Ok(())
            }
        }
    }

    fn get_shmem_config(&mut self) -> Result<VhostUserShMemConfig> {
        Err(Error::InvalidOperation("no memory is shared"))
    }

    fn set_log_base(
        &mut self,
        _log: &vhost::vhost_user::message::VhostUserLog,
        _file: File,
    ) -> Result<()> {
        Err(Error::InvalidOperation("nothing written is logged"))
    }
}

fn event(file: File) -> EventFd {
    // SAFETY: the vmm sent this descriptor as an event's, and only the event has it from here.
    unsafe { EventFd::from_raw_fd(file.into_raw_fd()) }
}

impl<D: Device> Session<D> {
    pub fn new(stream: UnixStream, waker: Waker, device: D) -> anyhow::Result<Self> {
        let machine = Machine::new(device.queues(), device.queue_size())?;
        let served = Arc::new(Mutex::new(Served {
            device,
            machine,
            mappings: Vec::new(),
            features: 0,
            waits: Vec::new(),
            again: None,
            moving: None,
            vmm: None,
            started: false,
        }));
        Ok(Self {
            requests: BackendReqHandler::from_stream(stream, served.clone()),
            served,
            waker,
        })
    }

    /// Serves until the vmm hangs up.
    pub fn run(mut self) -> anyhow::Result<()> {
        loop {
            let more = {
                let mut served = self.served.lock().unwrap_or_else(PoisonError::into_inner);
                let more = served.turn();
                served.after();
                more
            };
            let ready = self.wait(more)?;
            if ready.vmm {
                match self.requests.handle_request() {
                    Ok(()) => {}
                    Err(Error::Disconnected | Error::PartialMessage | Error::SocketBroken(_)) => {
                        return Ok(());
                    }
                    Err(error) => return Err(anyhow::anyhow!("the vmm's session broke: {error}")),
                }
                continue;
            }
            if ready.woken {
                let mut served = self.served.lock().unwrap_or_else(PoisonError::into_inner);
                let served = &mut *served;
                served.device.woken(&mut served.machine);
            }
        }
    }

    /// Waits for the vmm, a queue's kick, the device's time or its waker. A
    /// held machine is only asked for by the vmm.
    fn wait(&self, more: bool) -> anyhow::Result<Ready> {
        let mut served = self.served.lock().unwrap_or_else(PoisonError::into_inner);
        let runs = served.machine.runs();
        let watch = |fd: i32| libc::pollfd {
            fd,
            events: libc::POLLIN,
            revents: 0,
        };
        let mut polled = vec![watch(self.requests.as_raw_fd())];
        let mut left = None;
        if runs {
            polled.push(watch(self.waker.0.as_raw_fd()));
            polled.extend(
                served
                    .machine
                    .rings
                    .iter()
                    .filter_map(|ring| ring.kick.as_ref())
                    .map(|kick| watch(kick.as_raw_fd())),
            );
            left = served
                .machine
                .wake
                .map(|wake| wake.saturating_sub(served.machine.now()));
        }
        if more {
            left = Some(Duration::ZERO);
        }
        let left = left.map(|left| libc::timespec {
            tv_sec: libc::time_t::try_from(left.as_secs()).unwrap_or(libc::time_t::MAX),
            tv_nsec: libc::c_long::from(left.subsec_nanos()),
        });
        // SAFETY: polled is a valid array of its length whose descriptors stay open meanwhile, and
        // the time is a valid timespec or none.
        let count = unsafe {
            libc::ppoll(
                polled.as_mut_ptr(),
                polled.len() as libc::nfds_t,
                left.as_ref().map_or(std::ptr::null(), std::ptr::from_ref),
                std::ptr::null(),
            )
        };
        if count < 0 {
            let error = std::io::Error::last_os_error();
            if error.kind() == std::io::ErrorKind::Interrupted {
                return Ok(Ready::default());
            }
            return Err(error.into());
        }
        let vmm = polled[0].revents != 0;
        let mut woken = false;
        if runs && !vmm {
            if polled[1].revents != 0 {
                let _ = self.waker.0.read();
                woken = true;
            }
            for ring in &served.machine.rings {
                if let Some(kick) = &ring.kick
                    && polled[2..]
                        .iter()
                        .any(|polled| polled.fd == kick.as_raw_fd() && polled.revents != 0)
                {
                    let _ = kick.read();
                }
            }
            if served
                .machine
                .wake
                .is_some_and(|wake| wake <= served.machine.now())
            {
                served.machine.wake = None;
                woken = true;
            }
        }
        Ok(Ready { vmm, woken })
    }
}

#[derive(Default)]
struct Ready {
    vmm: bool,
    woken: bool,
}
