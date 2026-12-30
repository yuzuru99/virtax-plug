//! What a device sees of its machine: the requests its driver made, the
//! memory they name, and the time.

use std::num::Wrapping;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use virtio_queue::{Queue, QueueT};
use vm_memory::{Bytes, GuestAddress, GuestMemoryMmap};
use vmm_sys_util::eventfd::EventFd;

const NEXT: u16 = 1;
const WRITE: u16 = 2;
const INDIRECT: u16 = 4;
/// The most parts a request may have, and the most bytes in them all: past
/// what a driver asks for, and few enough that a machine that means harm
/// has a device hold no more of its worker than this for each.
const MOST_PARTS: usize = 1024;
const MOST_BYTES: u64 = 64 << 20;

/// A request the driver made and the device has not answered: a number, the
/// same for the same request in every machine started from a point it was open
/// in.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Ticket(pub u32);

impl Ticket {
    fn new(queue: u16, head: u16) -> Self {
        Self(u32::from(queue) << 16 | u32::from(head))
    }

    /// The queue the request is on.
    #[must_use]
    pub fn queue(self) -> u16 {
        (self.0 >> 16) as u16
    }

    fn head(self) -> u16 {
        self.0 as u16
    }
}

/// A part of the machine's memory a request names.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Part {
    at: u64,
    size: u32,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Open {
    ticket: Ticket,
    readable: Vec<Part>,
    writable: Vec<Part>,
}

pub(crate) struct Ring {
    pub queue: Queue,
    pub kick: Option<EventFd>,
    pub call: Option<EventFd>,
    /// Set by the driver, and its session's `SET_VRING_ENABLE`.
    pub enabled: bool,
    /// Whether the device answered on it and its driver is not yet told.
    answered: bool,
}

/// The machine, as its device has it in each call.
pub struct Machine {
    pub(crate) memory: Option<GuestMemoryMmap>,
    pub(crate) rings: Vec<Ring>,
    open: Vec<Open>,
    /// The device's time when the machine last stopped, or when it was last
    /// set going, and since when it runs.
    spent: Duration,
    since: Option<Instant>,
    /// When this program's machine was last held, while it is.
    held: Option<Instant>,
    pub(crate) wake: Option<Duration>,
    pub(crate) config_changed: bool,
}

impl Machine {
    pub(crate) fn new(queues: u16, size: u16) -> anyhow::Result<Self> {
        Ok(Self {
            memory: None,
            rings: (0..queues)
                .map(|_| {
                    Ok(Ring {
                        queue: Queue::new(size)?,
                        kick: None,
                        call: None,
                        enabled: false,
                        answered: false,
                    })
                })
                .collect::<anyhow::Result<_>>()?,
            open: Vec::new(),
            spent: Duration::ZERO,
            since: None,
            held: None,
            wake: None,
            config_changed: false,
        })
    }

    /// The device's time: how long its machine ran with it, over every
    /// program that was this device. It does not go on while the machine is
    /// held, stored or on its way to another worker.
    #[must_use]
    pub fn now(&self) -> Duration {
        self.spent + self.since.map_or(Duration::ZERO, |since| since.elapsed())
    }

    /// Has [`crate::Device::woken`] called once the device's time is `at`; the
    /// earliest of what is asked for between two such calls.
    pub fn wake_at(&mut self, at: Duration) {
        self.wake = Some(self.wake.map_or(at, |wake| wake.min(at)));
    }

    /// Tells the driver that the device's configuration changed.
    pub fn config_changed(&mut self) {
        self.config_changed = true;
    }

    /// Every request not answered, in the order it was made.
    pub fn open(&self) -> impl Iterator<Item = Ticket> {
        self.open.iter().map(|open| open.ticket)
    }

    fn find(&self, ticket: Ticket) -> Option<&Open> {
        self.open.iter().find(|open| open.ticket == ticket)
    }

    /// How many bytes the driver gave the device to read.
    #[must_use]
    pub fn readable(&self, ticket: Ticket) -> usize {
        self.find(ticket).map_or(0, |open| size(&open.readable))
    }

    /// How many bytes the device may write for the driver.
    #[must_use]
    pub fn writable(&self, ticket: Ticket) -> usize {
        self.find(ticket).map_or(0, |open| size(&open.writable))
    }

    /// Up to `most` bytes of what the driver gave the device to read, from
    /// `offset` on.
    #[must_use]
    pub fn read(&self, ticket: Ticket, offset: usize, most: usize) -> Vec<u8> {
        let (Some(open), Some(memory)) = (self.find(ticket), &self.memory) else {
            return Vec::new();
        };
        let mut bytes = vec![0; size(&open.readable).saturating_sub(offset).min(most)];
        let done = over(&open.readable, offset, bytes.len(), |at, range| {
            memory.read_slice(&mut bytes[range], at).is_ok()
        });
        bytes.truncate(done);
        bytes
    }

    /// Writes `bytes` for the driver, from `offset` on; how many there was
    /// room for.
    pub fn write(&mut self, ticket: Ticket, offset: usize, bytes: &[u8]) -> usize {
        let (Some(open), Some(memory)) = (self.find(ticket), &self.memory) else {
            return 0;
        };
        over(&open.writable, offset, bytes.len(), |at, range| {
            memory.write_slice(&bytes[range], at).is_ok()
        })
    }

    /// The machine's memory at `at`, for what a request names by its address
    /// (a display's picture, say).
    #[must_use]
    pub fn read_at(&self, at: u64, into: &mut [u8]) -> bool {
        self.memory
            .as_ref()
            .is_some_and(|memory| memory.read_slice(into, GuestAddress(at)).is_ok())
    }

    /// Answers the request, `written` bytes of its room for the device
    /// filled. The ticket is the driver's again.
    pub fn answer(&mut self, ticket: Ticket, written: usize) {
        let Some(at) = self.open.iter().position(|open| open.ticket == ticket) else {
            return;
        };
        self.open.remove(at);
        let (Some(memory), Some(ring)) = (
            &self.memory,
            self.rings.get_mut(usize::from(ticket.queue())),
        ) else {
            return;
        };
        let written = u32::try_from(written).unwrap_or(u32::MAX);
        if ring.queue.add_used(memory, ticket.head(), written).is_ok() {
            ring.answered = true;
        }
    }

    /// Whether as many requests of the queue `index` are open as it has
    /// places: a driver has no more of them, each being in a place until it is
    /// answered.
    pub(crate) fn full(&self, index: usize) -> bool {
        let Some(ring) = self.rings.get(index) else {
            return true;
        };
        let most = usize::from(ring.queue.size());
        let of_it = |open: &&Open| usize::from(open.ticket.queue()) == index;
        self.open.len() >= most && self.open.iter().filter(of_it).count() >= most
    }

    /// The next request of the queue `index`, taken from its driver.
    pub(crate) fn take(&mut self, index: usize) -> Option<Ticket> {
        if self.full(index) {
            return None;
        }
        let memory = self.memory.as_ref()?;
        let ring = self.rings.get_mut(index)?;
        loop {
            let queue = &mut ring.queue;
            let Wrapping(made) = queue.avail_idx(memory, Ordering::Acquire).ok()?;
            let waiting = made.wrapping_sub(queue.next_avail());
            if waiting == 0 || waiting > queue.size() {
                // None waits, once the driver is asked to say when one does.
                if waiting == 0 && queue.enable_notification(memory).unwrap_or(false) {
                    continue;
                }
                return None;
            }
            let place = queue.next_avail() % queue.size();
            let head: u16 = memory
                .read_obj(GuestAddress(queue.avail_ring() + 4 + 2 * u64::from(place)))
                .ok()?;
            queue.set_next_avail(queue.next_avail().wrapping_add(1));
            let ticket = Ticket::new(index as u16, u16::from_le(head));
            match open(memory, queue, ticket) {
                Some(open) => {
                    self.open.push(open);
                    return Some(ticket);
                }
                // One that cannot be followed is given back with nothing in it.
                None => {
                    let _ = queue.add_used(memory, ticket.head(), 0);
                    ring.answered = true;
                }
            }
        }
    }

    /// Tells the drivers of the queues answered on.
    pub(crate) fn tell(&mut self) {
        let Some(memory) = &self.memory else {
            return;
        };
        for ring in &mut self.rings {
            if std::mem::take(&mut ring.answered)
                && ring.queue.needs_notification(memory).unwrap_or(true)
                && let Some(call) = &ring.call
            {
                let _ = call.write(1);
            }
        }
    }

    pub(crate) fn runs(&self) -> bool {
        self.since.is_some()
    }

    /// Sets the device's time going; how long it was held, when it was.
    pub(crate) fn go(&mut self) -> Option<Duration> {
        self.since.get_or_insert_with(Instant::now);
        self.held.take().map(|held| held.elapsed())
    }

    pub(crate) fn hold(&mut self) {
        self.spent = self.now();
        self.since = None;
        self.held = Some(Instant::now());
    }

    /// Opens again, in their order, the tickets a state had open: each names
    /// the request the machine's memory still has, since a driver leaves what
    /// it gave the device alone until it is answered.
    pub(crate) fn open_again(&mut self, tickets: &[u32]) -> anyhow::Result<()> {
        let Some(memory) = &self.memory else {
            anyhow::bail!("the machine's memory is not here");
        };
        let places: usize = (self.rings.iter())
            .map(|ring| usize::from(ring.queue.size()))
            .sum();
        anyhow::ensure!(
            tickets.len() <= places,
            "the state has {} requests open, and the device's queues have {places} places",
            tickets.len()
        );
        self.open = tickets
            .iter()
            .map(|ticket| {
                let ticket = Ticket(*ticket);
                self.rings
                    .get(usize::from(ticket.queue()))
                    .and_then(|ring| open(memory, &ring.queue, ticket))
                    .ok_or_else(|| {
                        anyhow::anyhow!("the machine has no request {ticket:?} any more")
                    })
            })
            .collect::<anyhow::Result<_>>()?;
        Ok(())
    }

    pub(crate) fn spent(&self) -> Duration {
        self.spent
    }

    pub(crate) fn set_spent(&mut self, spent: Duration) {
        self.spent = spent;
    }

    /// As the driver's reset leaves it.
    pub(crate) fn reset(&mut self) {
        self.open.clear();
        self.wake = None;
        self.since = None;
        self.held = None;
        for ring in &mut self.rings {
            ring.queue.reset();
            ring.enabled = false;
            ring.answered = false;
        }
    }
}

fn size(parts: &[Part]) -> usize {
    parts.iter().map(|part| part.size as usize).sum()
}

/// Goes over `length` bytes of `parts` from `offset` on, a piece at a time;
/// how many bytes `each` did before it failed or the parts ended.
fn over(
    parts: &[Part],
    mut offset: usize,
    length: usize,
    mut each: impl FnMut(GuestAddress, std::ops::Range<usize>) -> bool,
) -> usize {
    let mut done = 0;
    for part in parts {
        let size = part.size as usize;
        if offset >= size {
            offset -= size;
            continue;
        }
        let piece = (size - offset).min(length - done);
        if piece == 0 {
            break;
        }
        if !each(GuestAddress(part.at + offset as u64), done..done + piece) {
            break;
        }
        done += piece;
        offset = 0;
    }
    done
}

/// The request at `ticket`'s place in its queue's table: its parts, or none
/// where they cannot be followed (a link past the table's end, or round and
/// round) or are more than a request has.
fn open(memory: &GuestMemoryMmap, queue: &Queue, ticket: Ticket) -> Option<Open> {
    let mut open = Open {
        ticket,
        readable: Vec::new(),
        writable: Vec::new(),
    };
    let (mut table, mut count) = (queue.desc_table(), queue.size());
    let mut index = ticket.head();
    let mut indirect = false;
    let mut left = u32::from(count) + 1;
    let mut bytes = 0;
    loop {
        left = left.checked_sub(1)?;
        if index >= count {
            return None;
        }
        let mut descriptor = [0u8; 16];
        memory
            .read_slice(
                &mut descriptor,
                GuestAddress(table.checked_add(16 * u64::from(index))?),
            )
            .ok()?;
        let at = u64::from_le_bytes(descriptor[..8].try_into().ok()?);
        let size = u32::from_le_bytes(descriptor[8..12].try_into().ok()?);
        let flags = u16::from_le_bytes([descriptor[12], descriptor[13]]);
        let next = u16::from_le_bytes([descriptor[14], descriptor[15]]);
        if flags & INDIRECT != 0 {
            if indirect || flags & NEXT != 0 || size == 0 || !size.is_multiple_of(16) {
                return None;
            }
            (table, count) = (at, u16::try_from(size / 16).ok()?);
            (index, indirect, left) = (0, true, u32::from(count) + 1);
            continue;
        }
        let parts = match flags & WRITE {
            0 => &mut open.readable,
            _ => &mut open.writable,
        };
        parts.push(Part { at, size });
        at.checked_add(u64::from(size))?;
        bytes += u64::from(size);
        if bytes > MOST_BYTES || open.readable.len() + open.writable.len() > MOST_PARTS {
            return None;
        }
        if flags & NEXT == 0 {
            return Some(open);
        }
        index = next;
    }
}

#[cfg(test)]
#[path = "machine_tests.rs"]
mod tests;
