//! A disk whose every request can end in more than one way.
//!
//! It is a disk with a cache that loses what it holds when the power goes, as
//! disks have: a write is answered once it is in the cache, and is on the
//! medium for certain only once a flush after it is answered. At its socket
//! it is told how requests end: held where they are, answered, failed, or cut
//! off with the power, with any part of what was not certain on the medium.
//!
//! All it holds is its own state. A machine captured while a flush is under
//! way has the disk in its point with the flush under way in it, and each
//! machine started from there is told its own end.
//!
//! What it is told, a line at a time, each answered with what it is now:
//!
//! - `delay MS`: a write is answered this much later.
//! - `hold WHAT`: `writes`, `flushes`, `all` or `nothing` is kept unanswered.
//! - `go`, `go error`: what is kept is answered, done or failed.
//! - `cut`, then `all`, `none`, a mask such as `0b1011` (the first write the
//!   last digit), or `seed N`: the power goes, and of the writes that were not
//!   certain, in their order, those said are on the medium. `seed` leaves some
//!   of them there in part. The disk answers nothing more until its machine
//!   resets it.
//! - `state`.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::mpsc::Receiver;
use std::time::Duration;

use anyhow::Context;
use virtax_device::{Device, Machine, Ticket, argument, serve_with};
use virtax_devices::{In, Listening, Out, Said, socket, told};

const SECTOR: usize = 512;
const PAGE: usize = 4096;

const BLK_SEG_MAX: u64 = 1 << 2;
const BLK_BLK_SIZE: u64 = 1 << 6;
const BLK_FLUSH: u64 = 1 << 9;
const SEGMENTS: u32 = 126;

const READ: u32 = 0;
const WRITE: u32 = 1;
const FLUSH: u32 = 4;
const GET_ID: u32 = 8;

const OK: u8 = 0;
const FAILED: u8 = 1;
const UNSUPPORTED: u8 = 2;

/// What a disk holds, a page at a time; a page never written is zeros.
#[derive(Clone, Default)]
struct Pages(BTreeMap<u64, Arc<[u8; PAGE]>>);

impl Pages {
    fn read(&self, at: u64, into: &mut [u8]) {
        let mut done = 0;
        while done < into.len() {
            let from = (at + done as u64) as usize % PAGE;
            let piece = (PAGE - from).min(into.len() - done);
            match self.0.get(&((at + done as u64) / PAGE as u64)) {
                Some(page) => into[done..done + piece].copy_from_slice(&page[from..from + piece]),
                None => into[done..done + piece].fill(0),
            }
            done += piece;
        }
    }

    fn write(&mut self, at: u64, bytes: &[u8]) {
        let mut done = 0;
        while done < bytes.len() {
            let from = (at + done as u64) as usize % PAGE;
            let piece = (PAGE - from).min(bytes.len() - done);
            let page = self
                .0
                .entry((at + done as u64) / PAGE as u64)
                .or_insert_with(|| Arc::new([0; PAGE]));
            Arc::make_mut(page)[from..from + piece].copy_from_slice(&bytes[done..done + piece]);
            done += piece;
        }
    }
}

/// A write that is not certain on the medium.
struct Uncertain {
    at: u64,
    bytes: Vec<u8>,
}

/// A request kept unanswered: until its time, or until the disk is told.
struct Kept {
    ticket: Ticket,
    due: Option<Duration>,
}

/// What a request is, read from the machine.
struct Asked {
    kind: u32,
    at: u64,
    /// The bytes it may read into, or that it writes.
    size: usize,
    /// Where its status goes.
    status: usize,
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct Holds {
    writes: bool,
    flushes: bool,
}

struct Fickle {
    size: u64,
    /// What is on the medium for certain.
    medium: Pages,
    /// The medium with the cache over it: what a read finds.
    seen: Pages,
    cache: Vec<Uncertain>,
    delay: Duration,
    holds: Holds,
    kept: Vec<Kept>,
    /// The power is gone: nothing is answered until a reset.
    dark: bool,
    done: [u64; 3],
    told: Receiver<Said>,
    _listening: Listening,
}

fn asked(machine: &Machine, ticket: Ticket) -> Option<Asked> {
    let header: [u8; 16] = machine.read(ticket, 0, 16).try_into().ok()?;
    let status = machine.writable(ticket).checked_sub(1)?;
    let word = |at: usize| u32::from_le_bytes([header[at], header[at + 1], header[at + 2], header[at + 3]]);
    let kind = word(0);
    Some(Asked {
        kind,
        at: (u64::from(word(8)) | u64::from(word(12)) << 32).checked_mul(SECTOR as u64)?,
        size: match kind {
            WRITE => machine.readable(ticket) - 16,
            _ => status,
        },
        status,
    })
}

/// Numbers that look random, the same for the same seed (splitmix64).
struct Dice(u64);

impl Dice {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut mixed = self.0;
        mixed = (mixed ^ (mixed >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        mixed = (mixed ^ (mixed >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        mixed ^ (mixed >> 31)
    }
}

/// Which of the writes that are not certain are on the medium once the power
/// is gone.
enum Left {
    Mask(u128),
    All,
    Seed(u64),
}

impl Fickle {
    /// Answers the request with `status`, doing it first when it is to be
    /// done.
    fn answer(&mut self, machine: &mut Machine, ticket: Ticket, fails: bool) {
        let Some(asked) = asked(machine, ticket) else {
            machine.answer(ticket, 0);
            return;
        };
        let fits = asked
            .at
            .checked_add(asked.size as u64)
            .is_some_and(|end| end <= self.size);
        let mut given = 0;
        let status = match asked.kind {
            _ if fails => FAILED,
            READ if fits => {
                let mut bytes = vec![0; asked.size];
                self.seen.read(asked.at, &mut bytes);
                given = machine.write(ticket, 0, &bytes);
                OK
            }
            WRITE if fits => {
                let bytes = machine.read(ticket, 16, usize::MAX);
                self.seen.write(asked.at, &bytes);
                self.cache.push(Uncertain {
                    at: asked.at,
                    bytes,
                });
                self.done[0] += 1;
                OK
            }
            FLUSH => {
                self.cache.clear();
                self.medium = self.seen.clone();
                self.done[1] += 1;
                OK
            }
            GET_ID => {
                given = machine.write(ticket, 0, &b"fickle\0"[..asked.size.min(7)]);
                OK
            }
            READ | WRITE => FAILED,
            _ => UNSUPPORTED,
        };
        self.done[2] += u64::from(status == FAILED);
        machine.write(ticket, asked.status, &[status]);
        machine.answer(ticket, given + 1);
    }

    fn settle(&mut self, machine: &mut Machine) {
        if self.dark {
            return;
        }
        let now = machine.now();
        while let Some(at) = self
            .kept
            .iter()
            .position(|kept| kept.due.is_some_and(|due| due <= now))
        {
            let ticket = self.kept.remove(at).ticket;
            self.answer(machine, ticket, false);
        }
        if let Some(next) = self.kept.iter().filter_map(|kept| kept.due).min() {
            machine.wake_at(next);
        }
    }

    /// The writes that are not certain: those in the cache, then those not
    /// answered, each in its order.
    fn uncertain(&self, machine: &Machine) -> Vec<Uncertain> {
        let under = self.kept.iter().filter_map(|kept| {
            let asked = asked(machine, kept.ticket).filter(|asked| asked.kind == WRITE)?;
            Some(Uncertain {
                at: asked.at,
                bytes: machine.read(kept.ticket, 16, usize::MAX),
            })
        });
        self.cache
            .iter()
            .map(|write| Uncertain {
                at: write.at,
                bytes: write.bytes.clone(),
            })
            .chain(under)
            .collect()
    }

    fn cut(&mut self, machine: &Machine, left: &Left) {
        let uncertain = self.uncertain(machine);
        let mut dice = Dice(match left {
            Left::Seed(seed) => *seed,
            _ => 0,
        });
        for (index, write) in uncertain.iter().enumerate() {
            match left {
                Left::All => self.medium.write(write.at, &write.bytes),
                Left::Mask(mask) if index < 128 && mask >> index & 1 != 0 => {
                    self.medium.write(write.at, &write.bytes);
                }
                Left::Mask(_) => {}
                // Whole, not at all, or some of its sectors: a disk writes a
                // sector whole or not, and nothing more is promised of it.
                Left::Seed(_) => match dice.next() % 4 {
                    0 => {}
                    1 | 2 => self.medium.write(write.at, &write.bytes),
                    _ => {
                        for (sector, bytes) in write.bytes.chunks(SECTOR).enumerate() {
                            if dice.next().is_multiple_of(2) {
                                self.medium
                                    .write(write.at + (sector * SECTOR) as u64, bytes);
                            }
                        }
                    }
                },
            }
        }
        self.seen = self.medium.clone();
        self.cache.clear();
        self.dark = true;
    }

    fn hear(&mut self, machine: &mut Machine, line: &str) -> Result<(), String> {
        let words: Vec<&str> = line.split_whitespace().collect();
        let number = |word: &str| -> Result<u128, String> {
            match word.strip_prefix("0b") {
                Some(digits) => u128::from_str_radix(digits, 2),
                None => word.parse(),
            }
            .map_err(|_| format!("{word} is no number"))
        };
        match words.as_slice() {
            ["state"] => {}
            ["delay", ms] => {
                self.delay = Duration::from_millis(u64::try_from(number(ms)?).unwrap_or(u64::MAX));
            }
            ["hold", what] => {
                self.holds = match *what {
                    "writes" => Holds {
                        writes: true,
                        flushes: false,
                    },
                    "flushes" => Holds {
                        writes: false,
                        flushes: true,
                    },
                    "all" => Holds {
                        writes: true,
                        flushes: true,
                    },
                    "nothing" => Holds {
                        writes: false,
                        flushes: false,
                    },
                    _ => return Err(format!("nothing is held by {what}")),
                };
            }
            ["go", how @ ..] => {
                let fails = match how {
                    [] => false,
                    ["error"] => true,
                    _ => return Err("go says error or nothing".into()),
                };
                if !self.dark {
                    for kept in std::mem::take(&mut self.kept) {
                        self.answer(machine, kept.ticket, fails);
                    }
                }
            }
            ["cut", what @ ..] => {
                let left = match what {
                    ["all"] => Left::All,
                    ["none"] => Left::Mask(0),
                    ["seed", seed] => Left::Seed(number(seed)? as u64),
                    [mask] => Left::Mask(number(mask)?),
                    _ => return Err("cut says what is left on the medium".into()),
                };
                self.cut(machine, &left);
            }
            _ => return Err(format!("not known: {line}")),
        }
        Ok(())
    }

    fn state(&self, machine: &Machine) -> String {
        let under = |of: u32| {
            self.kept
                .iter()
                .filter(|kept| asked(machine, kept.ticket).is_some_and(|asked| asked.kind == of))
                .count()
        };
        format!(
            "{{\"now\": {:.6}, \"dark\": {}, \"uncertain\": {}, \"cached\": {}, \"writes_under_way\": {}, \"flushes_under_way\": {}, \"written\": {}, \"flushed\": {}, \"failed\": {}, \"pages\": {}}}",
            machine.now().as_secs_f64(),
            self.dark,
            self.cache.len() + under(WRITE),
            self.cache.len(),
            under(WRITE),
            under(FLUSH),
            self.done[0],
            self.done[1],
            self.done[2],
            self.medium.0.len()
        )
    }
}

impl Device for Fickle {
    fn features(&self) -> u64 {
        BLK_SEG_MAX | BLK_BLK_SIZE | BLK_FLUSH
    }

    fn queues(&self) -> u16 {
        1
    }

    fn config(&self) -> Vec<u8> {
        let mut config = vec![0; 60];
        config[..8].copy_from_slice(&(self.size / SECTOR as u64).to_le_bytes());
        config[12..16].copy_from_slice(&SEGMENTS.to_le_bytes());
        config[20..24].copy_from_slice(&(SECTOR as u32).to_le_bytes());
        config[34..36].copy_from_slice(&1u16.to_le_bytes());
        config
    }

    fn request(&mut self, machine: &mut Machine, ticket: Ticket) {
        let kind = asked(machine, ticket).map(|asked| asked.kind);
        let held = self.dark
            || match kind {
                Some(WRITE) => self.holds.writes,
                Some(FLUSH) => self.holds.flushes,
                _ => false,
            };
        let due = match kind {
            _ if held => None,
            Some(WRITE) if !self.delay.is_zero() => Some(machine.now() + self.delay),
            _ => return self.answer(machine, ticket, false),
        };
        self.kept.push(Kept { ticket, due });
        if let Some(due) = due {
            machine.wake_at(due);
        }
    }

    fn woken(&mut self, machine: &mut Machine) {
        while let Ok(said) = self.told.try_recv() {
            let answer = match self.hear(machine, &said.line) {
                Ok(()) => self.state(machine),
                Err(wrong) => format!("{{\"wrong\": \"{wrong}\"}}"),
            };
            said.answer(answer);
        }
        self.settle(machine);
    }

    fn save(&self) -> Vec<u8> {
        let mut out = Out::default();
        out.u64(self.size)
            .u64(u64::try_from(self.delay.as_nanos()).unwrap_or(u64::MAX))
            .u32(
                u32::from(self.holds.writes)
                    | u32::from(self.holds.flushes) << 1
                    | u32::from(self.dark) << 2,
            );
        for done in self.done {
            out.u64(done);
        }
        out.u32(self.kept.len() as u32);
        for kept in &self.kept {
            out.u32(kept.ticket.0)
                .u64(kept.due.map_or(u64::MAX, |due| {
                    u64::try_from(due.as_nanos()).unwrap_or(u64::MAX - 1)
                }));
        }
        out.u32(self.cache.len() as u32);
        for write in &self.cache {
            out.u64(write.at).bytes(&write.bytes);
        }
        let zeros = [0; PAGE];
        let pages = || self.medium.0.iter().filter(|(_, page)| ***page != zeros);
        out.u32(pages().count() as u32);
        for (number, page) in pages() {
            out.u64(*number);
            out.0.extend_from_slice(&page[..]);
        }
        out.0
    }

    fn load(&mut self, state: &[u8]) -> anyhow::Result<()> {
        let mut state = In(state);
        self.size = state.u64()?;
        self.delay = Duration::from_nanos(state.u64()?);
        let flags = state.u32()?;
        self.holds = Holds {
            writes: flags & 1 != 0,
            flushes: flags & 2 != 0,
        };
        self.dark = flags & 4 != 0;
        for done in &mut self.done {
            *done = state.u64()?;
        }
        self.kept = (0..state.u32()?)
            .map(|_| {
                Ok(Kept {
                    ticket: Ticket(state.u32()?),
                    due: Some(state.u64()?)
                        .filter(|due| *due != u64::MAX)
                        .map(Duration::from_nanos),
                })
            })
            .collect::<anyhow::Result<_>>()?;
        self.cache = (0..state.u32()?)
            .map(|_| {
                Ok(Uncertain {
                    at: state.u64()?,
                    bytes: state.bytes()?.to_vec(),
                })
            })
            .collect::<anyhow::Result<_>>()?;
        self.medium = Pages(
            (0..state.u32()?)
                .map(|_| {
                    let number = state.u64()?;
                    let (page, left) = state
                        .0
                        .split_first_chunk::<PAGE>()
                        .context("the state is cut short")?;
                    state.0 = left;
                    Ok((number, Arc::new(*page)))
                })
                .collect::<anyhow::Result<_>>()?,
        );
        self.seen = self.medium.clone();
        for write in &self.cache {
            self.seen.write(write.at, &write.bytes);
        }
        state.done()
    }

    /// The machine reset its disk: the power is back, if it was gone. A disk
    /// that kept its power keeps its cache.
    fn reset(&mut self) {
        self.kept.clear();
        self.holds = Holds {
            writes: false,
            flushes: false,
        };
        self.dark = false;
    }
}

fn main() -> anyhow::Result<()> {
    let machine = argument("--machine").context("--machine names the machine")?;
    let device = argument("--device").context("--device names the device")?;
    let mib: u64 = argument("--mib").map_or(Ok(64), |mib| mib.parse())?;
    serve_with(|waker| {
        let (listening, told) = told(&socket("fickle", &machine, &device), waker)?;
        Ok(Fickle {
            size: mib << 20,
            medium: Pages::default(),
            seen: Pages::default(),
            cache: Vec::new(),
            delay: Duration::ZERO,
            holds: Holds {
                writes: false,
                flushes: false,
            },
            kept: Vec::new(),
            dark: false,
            done: [0; 3],
            told,
            _listening: listening,
        })
    })
}
