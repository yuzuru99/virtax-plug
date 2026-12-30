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
//! - `go`, `go error`, `go lost`: what is kept is answered: done, failed, or
//!   failed with what the cache held gone, as a disk that reset itself has it.
//! - `cut LEFT`: the power goes, and of the writes that were not certain, in
//!   their order, those `LEFT` says are on the medium: `all`, `none`, a mask
//!   such as `0b1011` (the first write the last digit), `seed N` for some of
//!   them, or `torn N` for some of them, and of some only a part. The disk
//!   answers nothing more until its machine resets it.
//! - `dump PATH`: writes what the disk holds to a file, the writes that are
//!   not certain apart from the rest.
//! - `wear PATH LEFT`: the disk is the one in that file from now on, after the
//!   power went as `LEFT` says: a disk taken out of one machine and put in
//!   another.
//! - `writes`: where each write that is not certain goes, and its size.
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
#[derive(Clone)]
struct Uncertain {
    /// Its place among the writes answered, from 1 on.
    number: u64,
    at: u64,
    bytes: Vec<u8>,
}

/// A request kept unanswered: until its time, or until the disk is told.
struct Kept {
    ticket: Ticket,
    due: Option<Duration>,
    /// The last write answered when it came: what a flush makes certain.
    after: u64,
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

fn put_writes(out: &mut Out, writes: &[Uncertain]) {
    out.u32(writes.len() as u32);
    for write in writes {
        out.u64(write.number).u64(write.at).bytes(&write.bytes);
    }
}

fn take_writes(from: &mut In) -> anyhow::Result<Vec<Uncertain>> {
    (0..from.u32()?)
        .map(|_| {
            Ok(Uncertain {
                number: from.u64()?,
                at: from.u64()?,
                bytes: from.bytes()?.to_vec(),
            })
        })
        .collect()
}

fn put_pages(out: &mut Out, pages: &Pages) {
    let zeros = [0; PAGE];
    let pages = || pages.0.iter().filter(|(_, page)| ***page != zeros);
    out.u32(pages().count() as u32);
    for (number, page) in pages() {
        out.u64(*number);
        out.0.extend_from_slice(&page[..]);
    }
}

fn take_pages(from: &mut In) -> anyhow::Result<Pages> {
    let pages = (0..from.u32()?)
        .map(|_| {
            let number = from.u64()?;
            let (page, left) = from
                .0
                .split_first_chunk::<PAGE>()
                .context("the state is cut short")?;
            from.0 = left;
            Ok((number, Arc::new(*page)))
        })
        .collect::<anyhow::Result<_>>()?;
    Ok(Pages(pages))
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
    /// How often this program's machine was held and went on, and for how
    /// long the last time.
    held: (u64, Duration),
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
    These(Vec<bool>),
    All,
    /// Some of them, whole.
    Seed(u64),
    /// Some of them, and of some only a part.
    Torn(u64),
}

/// How a request ends.
#[derive(Clone, Copy, PartialEq, Eq)]
enum End {
    Done,
    Error,
    /// An error, and what the cache held is gone.
    Lost,
}

fn number<T: std::str::FromStr>(word: &str) -> Result<T, String> {
    word.parse().map_err(|_| format!("{word} is no number"))
}

impl Left {
    fn parse(words: &[&str]) -> Result<Self, String> {
        Ok(match words {
            ["all"] => Self::All,
            ["none"] => Self::These(Vec::new()),
            ["seed", seed] => Self::Seed(number(seed)?),
            ["torn", seed] => Self::Torn(number(seed)?),
            [mask] => Self::These(
                mask.strip_prefix("0b")
                    .unwrap_or("?")
                    .chars()
                    .rev()
                    .map(|digit| match digit {
                        '0' => Ok(false),
                        '1' => Ok(true),
                        _ => Err(format!("{mask} is no mask, such as 0b1011")),
                    })
                    .collect::<Result<_, _>>()?,
            ),
            _ => return Err("what is left is all, none, a mask, seed N or torn N".into()),
        })
    }

    /// The power goes on a disk with `medium`: what of `uncertain` is on it.
    fn on(&self, medium: &mut Pages, uncertain: &[Uncertain]) {
        let mut dice = Dice(match self {
            Self::Seed(seed) | Self::Torn(seed) => *seed,
            _ => 0,
        });
        for (index, write) in uncertain.iter().enumerate() {
            let whole = match self {
                Self::All => true,
                Self::These(these) => these.get(index).copied().unwrap_or(false),
                Self::Seed(_) => dice.next().is_multiple_of(2),
                // Whole, not at all, or some of its sectors: a disk writes a
                // sector whole or not, and nothing more is promised of it.
                Self::Torn(_) => match dice.next() % 4 {
                    0 => false,
                    1 | 2 => true,
                    _ => {
                        for (sector, bytes) in write.bytes.chunks(SECTOR).enumerate() {
                            if dice.next().is_multiple_of(2) {
                                medium.write(write.at + (sector * SECTOR) as u64, bytes);
                            }
                        }
                        false
                    }
                },
            };
            if whole {
                medium.write(write.at, &write.bytes);
            }
        }
    }
}

impl Fickle {
    /// Answers the request with `status`, doing it first when it is to be
    /// done.
    fn answer(&mut self, machine: &mut Machine, ticket: Ticket, after: u64, end: End) {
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
            _ if end != End::Done => {
                if end == End::Lost && asked.kind == FLUSH {
                    self.cache.retain(|write| write.number > after);
                    self.look();
                }
                FAILED
            }
            READ if fits => {
                let mut bytes = vec![0; asked.size];
                self.seen.read(asked.at, &mut bytes);
                given = machine.write(ticket, 0, &bytes);
                OK
            }
            WRITE if fits => {
                let bytes = machine.read(ticket, 16, usize::MAX);
                self.seen.write(asked.at, &bytes);
                self.done[0] += 1;
                self.cache.push(Uncertain {
                    number: self.done[0],
                    at: asked.at,
                    bytes,
                });
                OK
            }
            FLUSH => {
                // What was answered before the flush came, and no more: a write
                // made while it was under way is as uncertain as before.
                let certain = self.cache.partition_point(|write| write.number <= after);
                for write in self.cache.drain(..certain) {
                    self.medium.write(write.at, &write.bytes);
                }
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
            let kept = self.kept.remove(at);
            self.answer(machine, kept.ticket, kept.after, End::Done);
        }
        if let Some(next) = self.kept.iter().filter_map(|kept| kept.due).min() {
            machine.wake_at(next);
        }
    }

    /// What a read finds, told from what the medium and the cache hold.
    fn look(&mut self) {
        self.seen = self.medium.clone();
        for write in &self.cache {
            self.seen.write(write.at, &write.bytes);
        }
    }

    /// The writes that are not certain: those in the cache, then those not
    /// answered, each in its order.
    fn uncertain(&self, machine: &Machine) -> Vec<Uncertain> {
        let under = self.kept.iter().filter_map(|kept| {
            let asked = asked(machine, kept.ticket).filter(|asked| asked.kind == WRITE)?;
            Some(Uncertain {
                number: u64::MAX,
                at: asked.at,
                bytes: machine.read(kept.ticket, 16, usize::MAX),
            })
        });
        self.cache.iter().cloned().chain(under).collect()
    }

    fn cut(&mut self, machine: &Machine, left: &Left) {
        let uncertain = self.uncertain(machine);
        left.on(&mut self.medium, &uncertain);
        self.cache.clear();
        self.look();
        self.dark = true;
    }

    fn dump(&self, machine: &Machine, path: &str) -> anyhow::Result<()> {
        let mut out = Out::default();
        out.u64(self.size);
        put_writes(&mut out, &self.uncertain(machine));
        put_pages(&mut out, &self.medium);
        std::fs::write(path, out.0).with_context(|| format!("cannot write {path}"))
    }

    fn wear(&mut self, path: &str, left: &Left) -> anyhow::Result<()> {
        let bytes = std::fs::read(path).with_context(|| format!("cannot read {path}"))?;
        let mut worn = In(&bytes);
        let size = worn.u64()?;
        anyhow::ensure!(
            size == self.size,
            "the disk in {path} has {size} bytes, and this one {}",
            self.size
        );
        let uncertain = take_writes(&mut worn)?;
        self.medium = take_pages(&mut worn)?;
        worn.done()?;
        left.on(&mut self.medium, &uncertain);
        self.cache.clear();
        self.look();
        Ok(())
    }

    fn hear(&mut self, machine: &mut Machine, line: &str) -> Result<(), String> {
        let words: Vec<&str> = line.split_whitespace().collect();
        match words.as_slice() {
            ["state" | "writes"] => {}
            ["delay", ms] => {
                self.delay = Duration::from_millis(number(ms)?);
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
                let end = match how {
                    [] => End::Done,
                    ["error"] => End::Error,
                    ["lost"] => End::Lost,
                    _ => return Err("go says error, lost or nothing".into()),
                };
                if !self.dark {
                    for kept in std::mem::take(&mut self.kept) {
                        self.answer(machine, kept.ticket, kept.after, end);
                    }
                }
            }
            ["cut", what @ ..] => {
                self.cut(machine, &Left::parse(what)?);
            }
            ["dump", path] => self
                .dump(machine, path)
                .map_err(|error| format!("{error:#}"))?,
            ["wear", path, left @ ..] => self
                .wear(path, &Left::parse(left)?)
                .map_err(|error| format!("{error:#}"))?,
            _ => return Err(format!("not known: {line}")),
        }
        Ok(())
    }

    fn writes(&self, machine: &Machine) -> String {
        let writes: Vec<String> = self
            .uncertain(machine)
            .iter()
            .map(|write| format!("[{}, {}]", write.at, write.bytes.len()))
            .collect();
        format!("[{}]", writes.join(", "))
    }

    fn state(&self, machine: &Machine) -> String {
        let under = |of: u32| {
            self.kept
                .iter()
                .filter(|kept| asked(machine, kept.ticket).is_some_and(|asked| asked.kind == of))
                .count()
        };
        format!(
            "{{\"now\": {:.6}, \"dark\": {}, \"uncertain\": {}, \"cached\": {}, \"writes_under_way\": {}, \"flushes_under_way\": {}, \"written\": {}, \"flushed\": {}, \"failed\": {}, \"pages\": {}, \"held\": {}, \"held_ms\": {:.3}}}",
            machine.now().as_secs_f64(),
            self.dark,
            self.cache.len() + under(WRITE),
            self.cache.len(),
            under(WRITE),
            under(FLUSH),
            self.done[0],
            self.done[1],
            self.done[2],
            self.medium.0.len(),
            self.held.0,
            self.held.1.as_secs_f64() * 1e3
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
            _ => return self.answer(machine, ticket, self.done[0], End::Done),
        };
        self.kept.push(Kept {
            ticket,
            due,
            after: self.done[0],
        });
        if let Some(due) = due {
            machine.wake_at(due);
        }
    }

    fn woken(&mut self, machine: &mut Machine) {
        while let Ok(said) = self.told.try_recv() {
            let answer = match self.hear(machine, &said.line) {
                Ok(()) if said.line.trim() == "writes" => self.writes(machine),
                Ok(()) => self.state(machine),
                Err(wrong) => format!("{{\"wrong\": \"{wrong}\"}}"),
            };
            said.answer(answer);
        }
        self.settle(machine);
    }

    fn resumed(&mut self, _machine: &mut Machine, held: Duration) {
        self.held = (self.held.0 + 1, held);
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
                }))
                .u64(kept.after);
        }
        put_writes(&mut out, &self.cache);
        put_pages(&mut out, &self.medium);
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
                    after: state.u64()?,
                })
            })
            .collect::<anyhow::Result<_>>()?;
        self.cache = take_writes(&mut state)?;
        self.medium = take_pages(&mut state)?;
        self.look();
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
            held: (0, Duration::ZERO),
            told,
            _listening: listening,
        })
    })
}
