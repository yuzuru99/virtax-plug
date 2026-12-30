//! A device of the machine that a program on its worker is: the program says
//! what it is and serves its queues over vhost-user, and the vmm shows it to
//! the machine as a virtio device like any of its own.
//!
//! The program keeps what the device is in the middle of. A state of the
//! machine is taken with the program's own word in it (vhost-user's
//! DEVICE_STATE): the vmm stops the queues, asks the program for its state,
//! and keeps it with the machine's, unread. A request the program took and
//! did not answer is not waited for: the program says it among the rest, and
//! whoever has the state back finishes it. So a machine is captured, forked,
//! hibernated and moved with its devices in the middle of what they do.

use std::fs::File;
use std::io::{Read, Write};
use std::net::Shutdown;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::fs::DirBuilderExt;
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::process::{Child, Command};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use anyhow::Context;
use vhost::VhostBackend;
use vhost::vhost_user::message::{
    VhostTransferStateDirection, VhostTransferStatePhase, VhostUserConfigFlags, VhostUserHeaderFlag,
};
use vhost::vhost_user::{
    Error as Broken, Frontend, FrontendReqHandler, HandlerResult, VhostUserFrontend,
    VhostUserFrontendReqHandler, VhostUserProtocolFeatures, VhostUserVirtioFeatures,
};
use virtio_queue::QueueT;
use vm_memory::{Bytes, GuestAddress, GuestMemoryMmap};

use super::{
    Activated, Activation, Backend, Changes, Ending, NeedsReset, Position, Positions,
    RING_EVENT_IDX, RING_INDIRECT_DESC, VERSION_1, vhost_user,
};
use crate::fitting::Server;
use crate::proto::saved;
use crate::vm::memory;

const PROTOCOL_FEATURES: u64 = VhostUserVirtioFeatures::PROTOCOL_FEATURES.bits();
/// The bits of a device's features that are its own: 0 to 23 and 50 on. Of
/// those in between, which are the transport's, the vmm passes on the ones
/// its own rings are.
const OWN_FEATURES: u64 = 0x00ff_ffff | (!0 << 50);
const QUEUE_SIZE: u16 = 256;
/// The most descriptors a queue may be said to have.
const MOST_QUEUE_SIZE: u16 = 1024;
const MOST_QUEUES: u16 = 64;
/// The most of a device's configuration the vmm reads.
const MOST_CONFIG: usize = 256;
/// The most a program may say of itself: a machine's state is one message,
/// with room for a few such devices in it ([`crate::MOST_SAVED`]).
pub const MOST_STATE: usize = 32 << 20;
/// How long a program is given to be there, and to answer each thing asked.
const PATIENCE: Duration = Duration::from_secs(5);
/// How long a program is given to end once its machine is gone.
const LAST: Duration = Duration::from_secs(2);

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// A device's configuration as its program last said it, read by the machine
/// without asking the program.
#[derive(Default)]
struct Shown(Mutex<Vec<u8>>);

impl Shown {
    fn read(&self, offset: u64, data: &mut [u8]) {
        let bytes = lock(&self.0);
        for (index, byte) in data.iter_mut().enumerate() {
            *byte = usize::try_from(offset)
                .ok()
                .and_then(|offset| bytes.get(offset + index))
                .copied()
                .unwrap_or(0);
        }
    }
}

/// How many bytes of configuration a virtio device has, as the specification
/// says for each: a program is asked for as many, since one asked for more
/// than it has answers nothing.
fn config_size(device: u16) -> usize {
    match device {
        1 => 24,
        2 => 60,
        3 => 12,
        4 | 5 => 0,
        8 => 36,
        16 => 16,
        18 => 136,
        19 => 8,
        20 => 56,
        25 => 16,
        26 => 40,
        27 => 48,
        41 => 8,
        _ => 0,
    }
}

/// The PCI class a device is shown as, so that a tool that lists them says
/// what it is; the machine's driver goes by the virtio number alone.
fn class(device: u16) -> u32 {
    match device {
        1 => 0x02_00_00,
        2 | 8 | 27 => 0x01_80_00,
        3 => 0x07_80_00,
        16 => 0x03_80_00,
        18 => 0x09_80_00,
        25 => 0x04_01_00,
        _ => 0xff_00_00,
    }
}

/// What a program tells of itself while it runs: that its configuration
/// changed.
#[derive(Default)]
struct Told(AtomicBool);

impl VhostUserFrontendReqHandler for Told {
    fn handle_config_change(&self) -> HandlerResult<u64> {
        self.0.store(true, Ordering::Release);
        Ok(0)
    }
}

/// Bounds what is asked of a program: past the wait its session is closed
/// under the ask, which then fails, so that a program that hangs never holds
/// the machine.
struct Bound {
    answered: Option<std::sync::mpsc::Sender<()>>,
    waiting: Option<JoinHandle<()>>,
}

impl Bound {
    fn new(session: &UnixStream, name: &str) -> anyhow::Result<Self> {
        let closer = session.try_clone()?;
        let (answered, waiting) = std::sync::mpsc::channel::<()>();
        let name = name.to_owned();
        let waiting = std::thread::Builder::new()
            .name("virtax-bound".into())
            .spawn(move || {
                if let Err(std::sync::mpsc::RecvTimeoutError::Timeout) =
                    waiting.recv_timeout(PATIENCE)
                {
                    tracing::error!(device = %name, waited_ms = PATIENCE.as_millis(), "a device's program does not answer: its session is closed");
                    let _ = closer.shutdown(Shutdown::Both);
                }
            })?;
        Ok(Self {
            answered: Some(answered),
            waiting: Some(waiting),
        })
    }
}

impl Drop for Bound {
    fn drop(&mut self) {
        drop(self.answered.take());
        if let Some(waiting) = self.waiting.take() {
            let _ = waiting.join();
        }
    }
}

/// The program of a device, and the session it is on.
struct Link {
    name: String,
    frontend: Frontend,
    features: u64,
    protocol: VhostUserProtocolFeatures,
    queues: u16,
    shown: Arc<Shown>,
    /// The configuration's size, 0 where the program gives none.
    config: usize,
    told: Arc<Told>,
    requests: Option<FrontendReqHandler<Told>>,
    listening: Option<UnixStream>,
    session: UnixStream,
    closing: Arc<AtomicBool>,
    watching: bool,
    /// Whom its threads tell: the machine it is in now, since a program that
    /// stays while its machine restarts is watched by the same ones.
    changes: Arc<Mutex<Option<Changes>>>,
    program: Program,
}

/// The program itself, ended with its session.
struct Program {
    name: String,
    child: Option<Child>,
    /// The directory it listens in, its own, taken away with it and with
    /// whatever it left there.
    place: Option<PathBuf>,
}

impl Program {
    /// Waits for its end off the machine's way, once its session is closed,
    /// which ends a program that serves one; one that stays is ended.
    fn leave(&mut self) -> Option<JoinHandle<()>> {
        if let Some(place) = self.place.take() {
            let _ = std::fs::remove_dir_all(place);
        }
        let mut child = self.child.take()?;
        let name = std::mem::take(&mut self.name);
        std::thread::Builder::new()
            .name("virtax-last".into())
            .spawn(move || {
                let until = Instant::now() + LAST;
                while Instant::now() < until {
                    match child.try_wait() {
                        Ok(None) => std::thread::sleep(Duration::from_millis(1)),
                        _ => return,
                    }
                }
                tracing::warn!(device = %name, "a device's program stays after its machine: it is ended");
                let _ = child.kill();
                let _ = child.wait();
            })
            .ok()
    }
}

impl Drop for Program {
    fn drop(&mut self) {
        self.leave();
    }
}

static PLACES: AtomicU64 = AtomicU64::new(0);

/// A new directory nobody else may enter: what listens in it is the program
/// this vmm runs.
fn place() -> anyhow::Result<PathBuf> {
    let mut last = None;
    for _ in 0..64 {
        let place = std::env::temp_dir().join(format!(
            "virtax-device-{}-{}",
            std::process::id(),
            PLACES.fetch_add(1, Ordering::Relaxed)
        ));
        match std::fs::DirBuilder::new().mode(0o700).create(&place) {
            Ok(()) => return Ok(place),
            // Of a vmm that had this number before, or somebody else's.
            Err(error) => last = Some(error),
        }
    }
    let error = last.unwrap_or_else(std::io::Error::last_os_error);
    Err(error).context("cannot make a directory for a device program's socket")
}

/// Whether a device may have this name: its program is told it, and may make
/// a path of it.
fn named(name: &str) -> bool {
    (1..=63).contains(&name.len())
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_')
}

/// Runs `server`'s program for the machine `machine`, and gives its session.
fn run(server: &Server, machine: &str) -> anyhow::Result<(UnixStream, Program)> {
    anyhow::ensure!(
        named(server.served.as_str()),
        "{:?} is no name for a device a program serves: letters, digits, hyphens and underscores, 63 at most",
        server.served.as_str()
    );
    let (path, arguments) = server
        .command
        .split_first()
        .with_context(|| format!("the device program {} has no command", server.by))?;
    let has = |what: &str| arguments.iter().any(|argument| argument.contains(what));
    let (by_fd, by_socket) = (has("{fd}"), has("{socket}"));
    anyhow::ensure!(
        by_fd != by_socket,
        "the command of the device program {} says where its session is by one of {{fd}} and {{socket}}",
        server.by
    );
    // The session is the program's standard input: put there, it needs no code
    // of ours between a fork and its exec, so the vmm is never forked, and none
    // of its memory is taken from its machine's sight for it.
    const SESSION: i32 = 0;
    let mut program = Program {
        name: server.served.to_string(),
        child: None,
        place: match by_socket {
            true => Some(place()?),
            false => None,
        },
    };
    let socket = (program.place.as_ref()).map(|place| place.join("session.sock"));
    let mut command = Command::new(path);
    command.args(arguments.iter().map(|argument| {
        let argument = argument
            .replace("{fd}", &SESSION.to_string())
            .replace("{machine}", machine)
            .replace("{device}", server.served.as_str());
        match &socket {
            Some(socket) => argument.replace("{socket}", &socket.display().to_string()),
            None => argument,
        }
    }));
    let ours = if by_fd {
        let (ours, theirs) = UnixStream::pair()?;
        command.stdin(OwnedFd::from(theirs));
        Some(ours)
    } else {
        command.stdin(std::process::Stdio::null());
        None
    };
    program.child = Some(
        command
            .spawn()
            .with_context(|| format!("cannot run the device program {} ({path})", server.by))?,
    );
    drop(command);
    let stream = match (ours, socket) {
        (Some(ours), _) => ours,
        (None, Some(socket)) => {
            let started = Instant::now();
            loop {
                match UnixStream::connect(&socket) {
                    Ok(stream) => break stream,
                    Err(error) => {
                        if let Some(child) = program.child.as_mut()
                            && let Ok(Some(status)) = child.try_wait()
                        {
                            anyhow::bail!(
                                "the device program {} ended before it listened: {status}",
                                server.by
                            );
                        }
                        anyhow::ensure!(
                            started.elapsed() < PATIENCE,
                            "the device program {} does not listen at its socket: {error}",
                            server.by
                        );
                        std::thread::sleep(Duration::from_millis(1));
                    }
                }
            }
        }
        (None, None) => anyhow::bail!("the device program {} has no session", server.by),
    };
    Ok((stream, program))
}

impl Link {
    fn open(server: &Server, machine: &str) -> anyhow::Result<Self> {
        let (stream, program) = run(server, machine)?;
        Self::on(server, stream, program)
    }

    fn on(server: &Server, stream: UnixStream, program: Program) -> anyhow::Result<Self> {
        let name = server.served.to_string();
        let session = stream.try_clone()?;
        let _bound = Bound::new(&session, &name)?;
        let mut frontend = Frontend::from_stream(stream, u64::from(MOST_QUEUES));
        frontend.set_owner()?;
        let offered = frontend.get_features()?;
        anyhow::ensure!(
            offered & VERSION_1 != 0,
            "the device program {} serves no virtio 1 device",
            server.by
        );
        let mut protocol = VhostUserProtocolFeatures::empty();
        if offered & PROTOCOL_FEATURES != 0 {
            protocol = frontend.get_protocol_features()?
                & (VhostUserProtocolFeatures::MQ
                    | VhostUserProtocolFeatures::CONFIG
                    | VhostUserProtocolFeatures::REPLY_ACK
                    | VhostUserProtocolFeatures::BACKEND_REQ
                    | VhostUserProtocolFeatures::RESET_DEVICE
                    | VhostUserProtocolFeatures::DEVICE_STATE);
            frontend.set_protocol_features(protocol)?;
            if protocol.contains(VhostUserProtocolFeatures::REPLY_ACK) {
                // What it does not take is known here, and not at its end.
                frontend.set_hdr_flags(VhostUserHeaderFlag::NEED_REPLY);
            }
        }
        let queues = match server.queues {
            Some(queues) => queues,
            None if protocol.contains(VhostUserProtocolFeatures::MQ) => {
                u16::try_from(frontend.get_queue_num()?)?
            }
            None => 1,
        };
        anyhow::ensure!(
            (1..=MOST_QUEUES).contains(&queues),
            "the device program {} has {queues} queues, and a device has 1 to {MOST_QUEUES}",
            server.by
        );
        let config = match protocol.contains(VhostUserProtocolFeatures::CONFIG) {
            true => config_size(server.device),
            false => 0,
        };
        let shown = Arc::new(Shown::default());
        if config > 0 {
            *lock(&shown.0) = read(&mut frontend, config).with_context(|| {
                format!(
                    "the device program {} does not give its configuration",
                    server.by
                )
            })?;
        }
        let told = Arc::new(Told::default());
        let requests = if protocol.contains(VhostUserProtocolFeatures::BACKEND_REQ) {
            // No word of the program's is answered: it never waits on the vmm,
            // which may be waiting on it.
            let requests = FrontendReqHandler::new(told.clone())?;
            frontend.set_backend_request_fd(&requests.get_tx_raw_fd())?;
            Some(requests)
        } else {
            None
        };
        let features = offered
            & (OWN_FEATURES | VERSION_1 | RING_EVENT_IDX | RING_INDIRECT_DESC)
            & !PROTOCOL_FEATURES;
        tracing::debug!(device = %name, by = %server.by, virtio = server.device, queues, features = format_args!("{features:#x}"), ?protocol, "a program serves a device");
        Ok(Self {
            name,
            frontend,
            features,
            protocol,
            queues,
            shown,
            config,
            told,
            requests,
            listening: None,
            session,
            closing: Arc::new(AtomicBool::new(false)),
            watching: false,
            changes: Arc::default(),
            program,
        })
    }

    fn bound(&self) -> anyhow::Result<Bound> {
        Bound::new(&self.session, &self.name)
    }

    /// Whether the program is still there.
    fn gone(&self) -> bool {
        let mut polled = libc::pollfd {
            fd: self.session.as_raw_fd(),
            events: libc::POLLRDHUP,
            revents: 0,
        };
        // SAFETY: polled is one valid pollfd whose descriptor stays open while the link lives.
        let ready = unsafe { libc::poll(&raw mut polled, 1, 0) };
        ready > 0 && polled.revents & (libc::POLLRDHUP | libc::POLLHUP | libc::POLLERR) != 0
    }

    fn watch(&mut self, changes: &Changes) -> anyhow::Result<()> {
        *lock(&self.changes) = Some(changes.clone());
        if !self.watching {
            self.watching = true;
            let (session, closing, name, broken) = (
                self.session.try_clone()?,
                self.closing.clone(),
                self.name.clone(),
                self.changes.clone(),
            );
            std::thread::Builder::new()
                .name("virtax-device".into())
                .spawn(move || hung_up(&session, &closing, &name, &broken))?;
        }
        let Some(mut requests) = self.requests.take() else {
            return Ok(());
        };
        // SAFETY: the descriptor is the requests' own socket, open while `requests` lives here.
        let stop = unsafe { std::os::fd::BorrowedFd::borrow_raw(requests.as_raw_fd()) }
            .try_clone_to_owned()?;
        self.listening = Some(UnixStream::from(stop));
        let (mut frontend, shown, told, config, changes, name) = (
            self.frontend.clone(),
            self.shown.clone(),
            self.told.clone(),
            self.config,
            self.changes.clone(),
            self.name.clone(),
        );
        std::thread::Builder::new()
            .name("virtax-told".into())
            .spawn(move || {
                loop {
                    match requests.handle_request() {
                        Ok(_) => {}
                        Err(Broken::InvalidMessage | Broken::ReqHandlerError(_)) => {
                            tracing::debug!(device = %name, "a device's program asked what the vmm does not do");
                        }
                        Err(_) => return,
                    }
                    if told.0.swap(false, Ordering::AcqRel) && config > 0 {
                        match read(&mut frontend, config) {
                            Ok(bytes) => {
                                *lock(&shown.0) = bytes;
                                let told = lock(&changes).clone();
                                if let Some(changes) = told {
                                    changes.raise();
                                }
                            }
                            Err(error) => {
                                tracing::warn!(device = %name, error = format!("{error:#}"), "a device's new configuration is not read");
                            }
                        }
                    }
                }
            })?;
        Ok(())
    }

    /// Asks the program what it is in the middle of, its queues stopped.
    fn save(&mut self) -> anyhow::Result<Vec<u8>> {
        let _bound = self.bound()?;
        let (from, to) = pipe()?;
        let theirs = self.frontend.set_device_state_fd(
            VhostTransferStateDirection::SAVE,
            VhostTransferStatePhase::STOPPED,
            to,
        )?;
        let state = read_whole(&theirs.unwrap_or_else(|| File::from(from)))?;
        self.frontend.check_device_state()?;
        Ok(state)
    }

    /// Gives the program what another run of it was in the middle of, before
    /// any queue of it starts.
    fn load(&mut self, state: &[u8]) -> anyhow::Result<()> {
        let _bound = self.bound()?;
        let (from, to) = pipe()?;
        let theirs = self.frontend.set_device_state_fd(
            VhostTransferStateDirection::LOAD,
            VhostTransferStatePhase::STOPPED,
            from,
        )?;
        let to = theirs.unwrap_or_else(|| File::from(to));
        write_whole(&to, state)?;
        drop(to);
        self.frontend.check_device_state()?;
        if self.config > 0 {
            *lock(&self.shown.0) = read(&mut self.frontend, self.config)?;
        }
        Ok(())
    }

    fn keeps_state(&self) -> bool {
        self.protocol
            .contains(VhostUserProtocolFeatures::DEVICE_STATE)
    }
}

impl Link {
    fn close(&self) {
        self.closing.store(true, Ordering::Release);
        let _ = self.session.shutdown(Shutdown::Both);
        if let Some(listening) = &self.listening {
            let _ = listening.shutdown(Shutdown::Both);
        }
    }

    /// Ends the session and its program for good; what waits for the
    /// program's end.
    fn last(mut self) -> Option<JoinHandle<()>> {
        self.close();
        self.program.leave()
    }
}

impl Drop for Link {
    fn drop(&mut self) {
        // `program` ends after its session, as the fields drop after this.
        self.close();
    }
}

fn hung_up(
    session: &UnixStream,
    closing: &AtomicBool,
    name: &str,
    changes: &Mutex<Option<Changes>>,
) {
    let mut polled = libc::pollfd {
        fd: session.as_raw_fd(),
        events: libc::POLLRDHUP,
        revents: 0,
    };
    loop {
        // SAFETY: polled is one valid pollfd whose descriptor stays open while `session` lives.
        let ready = unsafe { libc::poll(&raw mut polled, 1, -1) };
        if ready < 0 && std::io::Error::last_os_error().kind() == std::io::ErrorKind::Interrupted {
            continue;
        }
        break;
    }
    if !closing.load(Ordering::Acquire) {
        tracing::error!(device = %name, "a device's program ended while its machine has it");
        let told = lock(changes).clone();
        if let Some(changes) = told {
            changes.broken();
        }
    }
}

fn read(frontend: &mut Frontend, size: usize) -> anyhow::Result<Vec<u8>> {
    let size = size.min(MOST_CONFIG);
    let (_, bytes) = frontend.get_config(
        0,
        u32::try_from(size)?,
        VhostUserConfigFlags::empty(),
        &vec![0; size],
    )?;
    Ok(bytes)
}

fn pipe() -> anyhow::Result<(OwnedFd, OwnedFd)> {
    let mut ends = [0; 2];
    // SAFETY: ends holds the two descriptors pipe2 writes.
    let made = unsafe { libc::pipe2(ends.as_mut_ptr(), libc::O_CLOEXEC) };
    if made < 0 {
        return Err(std::io::Error::last_os_error()).context("cannot make a pipe");
    }
    // A state of some mebibytes goes through in fewer turns, and its machine
    // is held for less: one the kernel does not make larger goes as it is.
    // SAFETY: fcntl takes the pipe's own descriptor and a plain number.
    unsafe { libc::fcntl(ends[1], libc::F_SETPIPE_SZ, 1 << 20) };
    // SAFETY: both descriptors were just made and are owned by nothing else.
    Ok(unsafe { (OwnedFd::from_raw_fd(ends[0]), OwnedFd::from_raw_fd(ends[1])) })
}

/// Waits until `file` can be read or written, at most to `until`.
fn ready(file: &File, events: i16, until: Instant) -> anyhow::Result<()> {
    loop {
        let left = until.saturating_duration_since(Instant::now());
        let mut polled = libc::pollfd {
            fd: file.as_raw_fd(),
            events,
            revents: 0,
        };
        let wait = i32::try_from(left.as_millis()).unwrap_or(i32::MAX);
        // SAFETY: polled is one valid pollfd whose descriptor stays open while `file` lives.
        match unsafe { libc::poll(&raw mut polled, 1, wait) } {
            0 => anyhow::bail!("the device's program did not take or give its state in time"),
            count if count > 0 => return Ok(()),
            _ => {
                let error = std::io::Error::last_os_error();
                if error.kind() != std::io::ErrorKind::Interrupted {
                    return Err(error.into());
                }
            }
        }
    }
}

fn read_whole(mut from: &File) -> anyhow::Result<Vec<u8>> {
    let until = Instant::now() + PATIENCE;
    let mut state = Vec::new();
    let mut part = vec![0; 1 << 20];
    loop {
        ready(from, libc::POLLIN, until)?;
        match from.read(&mut part)? {
            0 => return Ok(state),
            read => {
                anyhow::ensure!(
                    state.len() + read <= MOST_STATE,
                    "the device's program has more to say of itself than the {MOST_STATE} bytes a machine's state takes of one device"
                );
                state.extend_from_slice(&part[..read]);
            }
        }
    }
}

fn write_whole(mut to: &File, state: &[u8]) -> anyhow::Result<()> {
    // SAFETY: the descriptor is open while `to` lives; only its flags change, so that a write
    // never waits past the poll before it.
    unsafe {
        let flags = libc::fcntl(to.as_raw_fd(), libc::F_GETFL);
        libc::fcntl(to.as_raw_fd(), libc::F_SETFL, flags | libc::O_NONBLOCK);
    }
    let until = Instant::now() + PATIENCE;
    let mut left = state;
    while !left.is_empty() {
        ready(to, libc::POLLOUT, until)?;
        match to.write(left) {
            Ok(written) => left = &left[written..],
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {}
            Err(error) => return Err(error.into()),
        }
    }
    Ok(())
}

struct Started {
    index: usize,
    used: GuestAddress,
    memory: GuestMemoryMmap,
}

pub struct Served {
    server: Server,
    /// Whether the machine goes for good: a program whose machine only
    /// restarts stays.
    leaving: Arc<vhost_user::Leaving>,
    machine: String,
    link: Option<Link>,
    started: Vec<Started>,
    /// Whether the program's device is another than one just made: its queues
    /// ran, or it took a state back. Until it is reset.
    ran: bool,
    /// What the program said of itself at the last stop, or why it said
    /// nothing: kept until its queues start again.
    kept: Option<Result<Vec<u8>, String>>,
    changes: Option<Changes>,
    /// What the machine was last shown, for a device whose program is gone.
    shown: Arc<Shown>,
    features: u64,
    queues: u16,
}

impl Served {
    /// The device `server`'s program is in the machine `machine`: the
    /// program runs from now until the device goes. One that stayed while its
    /// machine restarted is taken as it is.
    pub fn new(
        server: Server,
        machine: &str,
        leaving: Arc<vhost_user::Leaving>,
    ) -> anyhow::Result<Self> {
        let stayed = server
            .stays
            .take()
            .and_then(|stayed| stayed.downcast::<Link>().ok())
            .filter(|link| !link.gone());
        let link = match stayed {
            Some(link) => *link,
            None => Link::open(&server, machine)?,
        };
        Ok(Self {
            machine: machine.to_owned(),
            shown: link.shown.clone(),
            features: link.features,
            queues: link.queues,
            link: Some(link),
            server,
            leaving,
            started: Vec::new(),
            ran: false,
            kept: None,
            changes: None,
        })
    }

    /// Runs the program afresh: the device is then as one just made.
    fn again(&mut self) -> anyhow::Result<()> {
        self.started.clear();
        self.ran = false;
        self.kept = None;
        self.link = None;
        let mut link = Link::open(&self.server, &self.machine)?;
        anyhow::ensure!(
            link.queues == self.queues && link.features == self.features,
            "the device program {} is another device than it was: {} queues and features {:#x}, not {} and {:#x}",
            self.server.by,
            link.queues,
            link.features,
            self.queues,
            self.features
        );
        if let Some(changes) = &self.changes {
            link.watch(changes)?;
        }
        self.shown = link.shown.clone();
        self.link = Some(link);
        Ok(())
    }

    fn there(&mut self) -> Option<&mut Link> {
        self.link.as_mut().filter(|link| !link.gone())
    }

    /// What the program, its queues stopped, says it is in the middle of:
    /// `None` where it has no way to say.
    fn ask(&mut self) -> Option<Result<Vec<u8>, String>> {
        let link = self.link.as_mut().filter(|link| link.keeps_state())?;
        let began = Instant::now();
        let said = link.save();
        match &said {
            Ok(state) => {
                tracing::debug!(device = %self.server.served, bytes = state.len(), took_us = began.elapsed().as_micros(), "a device's program said its state");
            }
            Err(error) => {
                tracing::error!(device = %self.server.served, error = format!("{error:#}"), "a device's program does not give its state");
            }
        }
        Some(said.map_err(|error| format!("{error:#}")))
    }

    /// Stops every started queue, and says where each stands: what the
    /// program took and did not answer is between the two, and in its state.
    fn stop(&mut self) -> anyhow::Result<Positions> {
        let mut positions = vec![None; usize::from(self.queues)];
        let started = std::mem::take(&mut self.started);
        let Some(link) = self.link.as_mut() else {
            return Ok(positions);
        };
        if started.is_empty() {
            return Ok(positions);
        }
        let _bound = link.bound()?;
        for queue in started {
            let next = u16::try_from(link.frontend.get_vring_base(queue.index)?)?;
            let used: u16 = queue
                .memory
                .read_obj(GuestAddress(queue.used.0 + 2))
                .context("cannot read a queue's used index")?;
            if let Some(position) = positions.get_mut(queue.index) {
                *position = Some(Position {
                    next_avail: next,
                    next_used: used,
                });
            }
        }
        Ok(positions)
    }

    fn begin(&mut self, activation: &Activation) -> anyhow::Result<()> {
        let Some(link) = self.link.as_mut() else {
            anyhow::bail!("the device's program is not there");
        };
        let _bound = link.bound()?;
        self.ran = true;
        let mut features = activation.features;
        if link.protocol.bits() != 0 {
            features |= PROTOCOL_FEATURES;
        }
        link.frontend.set_features(features)?;
        link.frontend
            .set_mem_table(&memory::shared(&activation.memory))?;
        for (index, active) in activation.queues.iter().enumerate() {
            let Some(active) = active else {
                continue;
            };
            let queue = &active.queue;
            link.frontend.set_vring_num(index, queue.size())?;
            link.frontend
                .set_vring_addr(index, &vhost_user::ring(&activation.memory, queue)?)?;
            link.frontend.set_vring_base(index, queue.next_avail())?;
            if let Some(event) = active.interrupt.event() {
                link.frontend.set_vring_call(index, event)?;
            }
            link.frontend.set_vring_kick(index, &active.kick)?;
            if link.protocol.bits() != 0 {
                link.frontend.set_vring_enable(index, true)?;
            }
            self.started.push(Started {
                index,
                used: GuestAddress(queue.used_ring()),
                memory: activation.memory.clone(),
            });
            active.kick.write(1)?;
        }
        Ok(())
    }
}

impl Backend for Served {
    fn id(&self) -> u16 {
        self.server.device
    }

    fn class(&self) -> u32 {
        class(self.server.device)
    }

    fn features(&self) -> u64 {
        self.features
    }

    fn queues(&self) -> u16 {
        self.queues
    }

    fn queue_size(&self) -> u16 {
        self.server
            .queue_size
            .unwrap_or(QUEUE_SIZE)
            .clamp(1, MOST_QUEUE_SIZE)
    }

    fn read_config(&self, offset: u64, data: &mut [u8]) {
        self.shown.read(offset, data);
    }

    fn write_config(&mut self, offset: u64, data: &[u8]) {
        let Some(link) = self.there() else {
            return;
        };
        let (Ok(offset), true) = (u32::try_from(offset), link.config > 0) else {
            return;
        };
        let written = (|| -> anyhow::Result<()> {
            let _bound = link.bound()?;
            link.frontend
                .set_config(offset, VhostUserConfigFlags::WRITABLE, data)?;
            *lock(&link.shown.0) = read(&mut link.frontend, link.config)?;
            Ok(())
        })();
        if let Err(error) = written {
            tracing::warn!(device = %self.server.served, error = format!("{error:#}"), "a device's program does not take what its driver wrote into its configuration");
        }
    }

    fn activate(&mut self, activation: Activation) -> anyhow::Result<()> {
        self.kept = None;
        if self.there().is_none() {
            // A program that ended took what it was in the middle of with it:
            // run afresh, it is the same device for a driver that starts it,
            // and another for one that goes on with it.
            let again = self.again();
            let goes_on = activation.activated != Activated::ByDriver;
            if goes_on && !self.server.stateless {
                // One that cannot be run now is had back at the reset.
                if let Err(error) = again {
                    tracing::error!(device = %self.server.served, error = format!("{error:#}"), "a device's program cannot be run afresh");
                }
                return Err(NeedsReset(format!(
                    "the program of {} ended, and what it was in the middle of is lost with it",
                    self.server.served
                ))
                .into());
            }
            again?;
        }
        let Err(error) = self.begin(&activation) else {
            return Ok(());
        };
        // Not every queue runs: none does, until its driver starts it anew.
        if self.stop().is_err() {
            self.link = None;
        }
        match activation.activated {
            Activated::ByDriver | Activated::FromState => Err(error),
            Activated::AfterPause => Err(NeedsReset(format!(
                "the program of {} does not go on where it was: {error:#}",
                self.server.served
            ))
            .into()),
        }
    }

    /// Never fails: a program that does not stop, or does not say what it is
    /// in the middle of, has the machine's state refused where it is taken
    /// ([`Self::save_more`]), and the machine goes on.
    fn quiesce(&mut self) -> anyhow::Result<Positions> {
        self.kept = None;
        match self.stop() {
            Ok(positions) => {
                self.kept = self.ask();
                Ok(positions)
            }
            Err(error) => {
                let error = format!("{error:#}");
                tracing::error!(device = %self.server.served, error, "a device's program does not stop its queues: it is taken as gone");
                self.link = None;
                self.kept = Some(Err(error));
                Ok(vec![None; usize::from(self.queues)])
            }
        }
    }

    fn reset(&mut self) -> Ending {
        self.kept = None;
        let ran = std::mem::take(&mut self.ran);
        if let Err(error) = self.stop() {
            tracing::warn!(device = %self.server.served, error = format!("{error:#}"), "a device's program does not stop its queues at a reset");
            self.link = None;
        }
        // A device whose driver never ran it is as it was made.
        if ran && let Some(link) = self.there() {
            let reset = match link
                .protocol
                .contains(VhostUserProtocolFeatures::RESET_DEVICE)
            {
                true => link
                    .bound()
                    .and_then(|_bound| Ok(link.frontend.reset_device()?)),
                false => Err(anyhow::anyhow!("it takes no word of a reset")),
            };
            if let Err(error) = reset {
                tracing::debug!(device = %self.server.served, error = format!("{error:#}"), "a device's program is run afresh for its driver's reset");
                self.link = None;
            }
        }
        // Its driver reads the device's configuration before it starts it:
        // a program that is gone is had back now.
        if ran
            && self.there().is_none()
            && let Err(error) = self.again()
        {
            tracing::error!(device = %self.server.served, error = format!("{error:#}"), "a device's program cannot be run afresh");
        }
        Ending::default()
    }

    fn end(&mut self) -> Ending {
        // A machine that goes for good asks nothing of the program, which ends
        // as its session does. One that restarts itself resets its device, as
        // the bus does, and the program waits for it.
        if !self.leaving.is_gone() && self.link.is_some() {
            let _ = self.reset();
            if let Some(link) = self.link.take().filter(|link| !link.gone()) {
                *lock(&link.changes) = None;
                self.server.stays.keep(Box::new(link));
            }
        }
        self.started.clear();
        let mut ending = Ending::default();
        // Waited for: a vmm that went before it would leave a program that
        // hangs behind.
        if let Some(waiting) = self.link.take().and_then(Link::last) {
            ending.join(waiting);
        }
        ending
    }

    fn watch(&mut self, changes: Changes) {
        if let Some(link) = self.link.as_mut()
            && let Err(error) = link.watch(&changes)
        {
            tracing::warn!(device = %self.server.served, error = format!("{error:#}"), "a device's program is not listened to");
        }
        self.changes = Some(changes);
    }

    fn save_more(&mut self, device: &mut saved::Device) -> anyhow::Result<()> {
        let running = device.transport.as_ref().is_some_and(super::runs);
        // A device no driver runs was not stopped with the others, and has
        // what it keeps over a reset. It is asked each time: what its driver
        // writes into its configuration may change it.
        let kept = match self.kept.clone() {
            None if self.there().is_some() => self.ask(),
            kept => kept,
        };
        let state = kept.transpose().map_err(|error| {
            anyhow::anyhow!(
                "the program of {} does not give its state: {error}",
                self.server.served
            )
        })?;
        anyhow::ensure!(
            state.is_some() || self.server.stateless || !running,
            "the device program {} has no way to say what it is in the middle of (vhost-user's DEVICE_STATE), and is not said to be stateless: its machine's state cannot be taken",
            self.server.by
        );
        device.served = Some(saved::Served {
            by: self.server.by.to_string(),
            device: u32::from(self.server.device),
            state,
        });
        Ok(())
    }

    fn restore_more(&mut self, device: &saved::Device) -> anyhow::Result<()> {
        let served = device
            .served
            .as_ref()
            .context("the state says nothing of the device's program")?;
        anyhow::ensure!(
            served.by == self.server.by.as_str() && served.device == u32::from(self.server.device),
            "the state is of a device the program {} serves (virtio device {}), and here the program {} does (virtio device {})",
            served.by,
            served.device,
            self.server.by,
            self.server.device
        );
        let Some(state) = served.state.as_deref() else {
            return Ok(());
        };
        if self.there().is_none() {
            self.again()?;
        }
        let link = self
            .link
            .as_mut()
            .context("the device's program is not there")?;
        anyhow::ensure!(
            link.keeps_state(),
            "the device program {} takes no state back, and the machine's has one of it",
            self.server.by
        );
        self.ran = true;
        link.load(state).with_context(|| {
            format!(
                "the device program {} does not take back the state of {} bytes it once gave",
                self.server.by,
                state.len()
            )
        })
    }
}

#[cfg(test)]
#[path = "served_tests.rs"]
mod tests;
