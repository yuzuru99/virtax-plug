//! A disk that takes as long as it is told, and fails when it is told.
//!
//! What it holds is its own state, so that every machine started from a point
//! has a disk of its own, as it was at the point, with the writes that were
//! under way still under way. It is told what to do at its socket, a line at
//! a time: `delay MS`, `end ok`, `end error`, `state`.

use std::collections::BTreeMap;
use std::sync::mpsc::Receiver;
use std::time::Duration;

use anyhow::Context;
use virtax_device::{Device, Machine, Ticket, argument, serve_with};
use virtax_devices::{In, Listening, Out, Said, socket, told};

const SECTOR: u64 = 512;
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

/// A request under way: when it is done, in the device's time.
struct Under {
    ticket: Ticket,
    due: Duration,
}

struct Faulty {
    sectors: u64,
    /// The pages written, by their number; the rest reads as zeros.
    pages: BTreeMap<u64, Box<[u8; PAGE]>>,
    delay: Duration,
    /// Whether what ends from now on ends with an error.
    fails: bool,
    under: Vec<Under>,
    written: u64,
    failed: u64,
    told: Receiver<Said>,
    _listening: Listening,
}

impl Faulty {
    fn copy(&self, at: u64, into: &mut [u8]) {
        for (index, byte) in into.iter_mut().enumerate() {
            let at = at + index as u64;
            *byte = self
                .pages
                .get(&(at / PAGE as u64))
                .map_or(0, |page| page[(at % PAGE as u64) as usize]);
        }
    }

    fn put(&mut self, at: u64, bytes: &[u8]) {
        for (index, byte) in bytes.iter().enumerate() {
            let at = at + index as u64;
            self.pages
                .entry(at / PAGE as u64)
                .or_insert_with(|| Box::new([0; PAGE]))[(at % PAGE as u64) as usize] = *byte;
        }
    }

    /// Does the request at `ticket` and answers it: what it is, is read from
    /// the machine now, wherever it was made.
    fn end(&mut self, machine: &mut Machine, ticket: Ticket) {
        let header = machine.read(ticket, 0, 16);
        let room = machine.writable(ticket);
        let Some(status_at) = room.checked_sub(1).filter(|_| header.len() == 16) else {
            machine.answer(ticket, 0);
            return;
        };
        let word = |at: usize| {
            u32::from_le_bytes([header[at], header[at + 1], header[at + 2], header[at + 3]])
        };
        let kind = word(0);
        let at = (u64::from(word(8)) | u64::from(word(12)) << 32).saturating_mul(SECTOR);
        let size = self.sectors * SECTOR;
        let fits = |length: usize| at.checked_add(length as u64).is_some_and(|end| end <= size);
        let mut given = 0;
        let status = match kind {
            _ if self.fails => FAILED,
            READ if fits(status_at) => {
                let mut bytes = vec![0; status_at];
                self.copy(at, &mut bytes);
                given = machine.write(ticket, 0, &bytes);
                OK
            }
            WRITE => {
                let bytes = machine.read(ticket, 16, usize::MAX);
                match fits(bytes.len()) {
                    true => {
                        self.put(at, &bytes);
                        self.written += 1;
                        OK
                    }
                    false => FAILED,
                }
            }
            FLUSH => OK,
            GET_ID => {
                given = machine.write(ticket, 0, &b"faulty\0"[..status_at.min(7)]);
                OK
            }
            READ => FAILED,
            _ => UNSUPPORTED,
        };
        self.failed += u64::from(status == FAILED);
        machine.write(ticket, status_at, &[status]);
        machine.answer(ticket, given + 1);
    }

    fn settle(&mut self, machine: &mut Machine) {
        let now = machine.now();
        while let Some(at) = self.under.iter().position(|under| under.due <= now) {
            let ticket = self.under.remove(at).ticket;
            self.end(machine, ticket);
        }
        if let Some(next) = self.under.iter().map(|under| under.due).min() {
            machine.wake_at(next);
        }
    }

    fn hear(&mut self, machine: &mut Machine, line: &str) -> Result<String, String> {
        let mut words = line.split_whitespace();
        match (words.next(), words.next()) {
            (Some("delay"), Some(ms)) => {
                self.delay = Duration::from_millis(ms.parse().map_err(|_| "not a time")?);
            }
            (Some("end"), Some("ok")) => self.fails = false,
            (Some("end"), Some("error")) => self.fails = true,
            // What is under way ends now.
            (Some("now"), None) => {
                for under in &mut self.under {
                    under.due = Duration::ZERO;
                }
                self.settle(machine);
            }
            (Some("state"), None) => {}
            _ => return Err(format!("not known: {line}")),
        }
        Ok(format!(
            "{{\"now\": {:.3}, \"delay\": {}, \"fails\": {}, \"under\": {}, \"written\": {}, \"failed\": {}, \"pages\": {}}}",
            machine.now().as_secs_f64(),
            self.delay.as_millis(),
            self.fails,
            self.under.len(),
            self.written,
            self.failed,
            self.pages.len()
        ))
    }
}

impl Device for Faulty {
    fn features(&self) -> u64 {
        BLK_SEG_MAX | BLK_BLK_SIZE | BLK_FLUSH
    }

    fn queues(&self) -> u16 {
        1
    }

    fn config(&self) -> Vec<u8> {
        let mut config = vec![0; 60];
        config[..8].copy_from_slice(&self.sectors.to_le_bytes());
        config[12..16].copy_from_slice(&SEGMENTS.to_le_bytes());
        config[20..24].copy_from_slice(&512u32.to_le_bytes());
        config[34..36].copy_from_slice(&1u16.to_le_bytes());
        config
    }

    fn request(&mut self, machine: &mut Machine, ticket: Ticket) {
        let slow = matches!(machine.read(ticket, 0, 1).first(), Some(kind) if u32::from(*kind) == WRITE);
        if !slow || self.delay.is_zero() {
            return self.end(machine, ticket);
        }
        let due = machine.now() + self.delay;
        self.under.push(Under { ticket, due });
        machine.wake_at(due);
    }

    fn woken(&mut self, machine: &mut Machine) {
        while let Ok(said) = self.told.try_recv() {
            let answer = match self.hear(machine, &said.line) {
                Ok(state) => state,
                Err(wrong) => format!("{{\"wrong\": \"{wrong}\"}}"),
            };
            said.answer(answer);
        }
        self.settle(machine);
    }

    fn save(&self) -> Vec<u8> {
        let mut out = Out::default();
        out.u64(self.sectors)
            .u64(u64::try_from(self.delay.as_nanos()).unwrap_or(u64::MAX))
            .u32(u32::from(self.fails))
            .u64(self.written)
            .u64(self.failed)
            .u32(self.under.len() as u32);
        for under in &self.under {
            out.u32(under.ticket.0)
                .u64(u64::try_from(under.due.as_nanos()).unwrap_or(u64::MAX));
        }
        out.u32(self.pages.len() as u32);
        for (number, page) in &self.pages {
            out.u64(*number);
            out.0.extend_from_slice(&page[..]);
        }
        out.0
    }

    fn load(&mut self, state: &[u8]) -> anyhow::Result<()> {
        let mut state = In(state);
        self.sectors = state.u64()?;
        self.delay = Duration::from_nanos(state.u64()?);
        self.fails = state.u32()? != 0;
        self.written = state.u64()?;
        self.failed = state.u64()?;
        self.under = (0..state.u32()?)
            .map(|_| {
                Ok(Under {
                    ticket: Ticket(state.u32()?),
                    due: Duration::from_nanos(state.u64()?),
                })
            })
            .collect::<anyhow::Result<_>>()?;
        self.pages = (0..state.u32()?)
            .map(|_| {
                let number = state.u64()?;
                let (page, left) = state
                    .0
                    .split_first_chunk::<PAGE>()
                    .context("the state is cut short")?;
                state.0 = left;
                Ok((number, Box::new(*page)))
            })
            .collect::<anyhow::Result<_>>()?;
        state.done()
    }

    fn reset(&mut self) {
        self.under.clear();
    }
}

fn main() -> anyhow::Result<()> {
    let machine = argument("--machine").context("--machine names the machine")?;
    let device = argument("--device").context("--device names the device")?;
    let size: u64 = argument("--mib").map_or(Ok(64), |mib| mib.parse())?;
    serve_with(|waker| {
        let (listening, told) = told(&socket("faulty", &machine, &device), waker)?;
        Ok(Faulty {
            sectors: (size << 20) / SECTOR,
            pages: BTreeMap::new(),
            delay: Duration::ZERO,
            fails: false,
            under: Vec::new(),
            written: 0,
            failed: 0,
            told,
            _listening: listening,
        })
    })
}
