//! Write a device for a Virtax machine.
//!
//! A device is a program on the worker. It says which queues it has and
//! answers what the machine's driver puts on them; the machine sees a virtio
//! device on its PCI bus and drives it with the driver its kernel has.
//!
//! ```no_run
//! use virtax_device::{Device, Machine, Ticket};
//!
//! /// Gives the machine bytes, each one more than the last.
//! #[derive(Default)]
//! struct Counter(u64);
//!
//! impl Device for Counter {
//!     fn queues(&self) -> u16 {
//!         1
//!     }
//!     fn request(&mut self, machine: &mut Machine, ticket: Ticket) {
//!         let bytes: Vec<u8> = (0..machine.writable(ticket))
//!             .map(|_| { self.0 += 1; self.0 as u8 })
//!             .collect();
//!         let written = machine.write(ticket, 0, &bytes);
//!         machine.answer(ticket, written);
//!     }
//!     fn save(&self) -> Vec<u8> {
//!         self.0.to_le_bytes().to_vec()
//!     }
//!     fn load(&mut self, state: &[u8]) -> anyhow::Result<()> {
//!         self.0 = u64::from_le_bytes(state.try_into()?);
//!         Ok(())
//!     }
//! }
//!
//! fn main() -> anyhow::Result<()> {
//!     virtax_device::serve(Counter::default())
//! }
//! ```
//!
//! # What travels with the machine
//!
//! A machine is captured, forked, hibernated and moved at any instant, and so
//! is its device. A request may be kept unanswered for as long as the device
//! likes: it is a [`Ticket`], a number the device can put in its own state.
//! When the machine is captured, the device is stopped between two of its
//! calls and asked for its state ([`Device::save`]); every ticket it has not
//! answered is kept for it. Each machine started from that point has a program
//! of its own, which is given the state back ([`Device::load`]) and may answer
//! the same tickets, each into its own machine.
//!
//! The device's time stops with the machine's. [`Machine::now`] does not count
//! the time the machine was held or stored, and what [`Machine::wake_at`]
//! waits for comes after what was left of it.

mod machine;
mod session;
mod state;

use std::os::fd::{FromRawFd, OwnedFd};
use std::os::unix::net::{UnixListener, UnixStream};
use std::time::Duration;

use anyhow::Context;
pub use machine::{Machine, Ticket};
pub use vm_memory;
pub use session::Waker;

/// A device, as its program has it. Every call comes from one thread, one at
/// a time, and none comes while the machine is held.
pub trait Device {
    /// The bits of the device's own features it offers, as the virtio
    /// specification numbers them. Those of the queues are offered already.
    fn features(&self) -> u64 {
        0
    }

    fn queues(&self) -> u16;

    /// The most descriptors a queue may have.
    fn queue_size(&self) -> u16 {
        256
    }

    /// The device's configuration, as its driver reads it.
    fn config(&self) -> Vec<u8> {
        Vec::new()
    }

    /// The driver wrote `data` at `offset` of the configuration.
    fn write_config(&mut self, _offset: usize, _data: &[u8]) {}

    /// The driver set the device going with `features` of those it offers.
    fn started(&mut self, _machine: &mut Machine, _features: u64) {}

    /// The driver put a request on a queue. It is answered with
    /// [`Machine::answer`], now or in any later call.
    fn request(&mut self, machine: &mut Machine, ticket: Ticket);

    /// What [`Machine::wake_at`] waited for came, or a [`Waker`] woke the
    /// device.
    fn woken(&mut self, _machine: &mut Machine) {}

    /// The device's own state, with nothing of the tickets it has open but
    /// their numbers. The device goes on after it: a machine that is captured
    /// runs on.
    fn save(&self) -> Vec<u8>;

    /// The machine goes on, with this same program, after it was held for
    /// `held`: it was captured meanwhile, say.
    fn resumed(&mut self, _machine: &mut Machine, _held: Duration) {}

    /// Takes `state`, which another run of the device saved, before the
    /// machine runs. The tickets it had open then are open again.
    fn load(&mut self, state: &[u8]) -> anyhow::Result<()>;

    /// The driver reset the device: it is as it was made, and no ticket is
    /// open.
    fn reset(&mut self) {}
}

/// Serves `device` to the machine that started this program, until the
/// machine goes. The command line has `--fd N`, the descriptor the vmm's
/// session is on, or `--socket PATH`, where one is waited for.
pub fn serve(device: impl Device) -> anyhow::Result<()> {
    serve_with(|_| Ok(device))
}

/// As [`serve`], for a device that is made with a [`Waker`]: what another
/// thread of the program, such as a server of its own, wakes it by.
pub fn serve_with<D: Device>(
    make: impl FnOnce(Waker) -> anyhow::Result<D>,
) -> anyhow::Result<()> {
    serve_on(session()?, make)
}

/// As [`serve_with`], on a session the program has already.
pub fn serve_on<D: Device>(
    session: UnixStream,
    make: impl FnOnce(Waker) -> anyhow::Result<D>,
) -> anyhow::Result<()> {
    let waker = Waker::new()?;
    let device = make(waker.clone())?;
    session::Session::new(session, waker, device)?.run()
}

/// The argument after `name` on the command line, such as a device's own.
pub fn argument(name: &str) -> Option<String> {
    let mut arguments = std::env::args().skip(1);
    while let Some(argument) = arguments.next() {
        if argument == name {
            return arguments.next();
        }
        if let Some(value) = argument
            .strip_prefix(name)
            .and_then(|rest| rest.strip_prefix('='))
        {
            return Some(value.to_owned());
        }
    }
    None
}

fn session() -> anyhow::Result<UnixStream> {
    if let Some(fd) = argument("--fd") {
        let fd: i32 = fd.parse().context("--fd takes a descriptor's number")?;
        anyhow::ensure!(fd > 2, "--fd takes a descriptor of the program's own");
        // SAFETY: the vmm opened this descriptor for this program, and nothing else here has it.
        let fd = unsafe { OwnedFd::from_raw_fd(fd) };
        return Ok(UnixStream::from(fd));
    }
    let path = argument("--socket").context("the command line has neither --fd nor --socket")?;
    let _ = std::fs::remove_file(&path);
    let listener =
        UnixListener::bind(&path).with_context(|| format!("cannot listen at {path}"))?;
    Ok(listener.accept()?.0)
}
