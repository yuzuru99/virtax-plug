# Plug

**Devices for [Virtax](README.virtax.md) machines that you write as an ordinary program, and that fork with their machine in the middle of a request.**

Virtax captures a running machine and starts any number of forks from it. That works because everything in the machine is Virtax's own: a disk and a network card, whose requests are finished before the capture is. Plug adds a third kind of device: a program of yours on the worker. The machine sees a virtio device and drives it with the driver its kernel already has. When the machine is captured, the program is not asked to finish anything. A request it took and has not answered goes into the point as it is, and every fork gets a program of its own that answers the same request, each in its own way.

```
                         ┌─ fork 1 ── flush done ──────────► the program goes on
machine ── flush ──●─────┼─ fork 2 ── flush failed ────────► what does it do now?
             captured    ├─ fork 3 ── power gone, 000101 ──► does it start again?
          in the middle  └─ fork 4 ── power gone, 110100 ──► is what it promised there?
```

The first thing built on it is `powercut`: **one fsync, every power failure.** It stops a real program at each flush, forks the machine there, and ends that one flush in every way a power cut can end it, some 400 a minute.

| Program, as it comes | What was found |
|---|---|
| A journal that is wrong on purpose | broken in 31 of the 64 ways its flush can end; with one more fsync, in 0 |
| **SQLite** (`synchronous=FULL`, its default) | it says a transaction is committed, and after a power cut it can be gone. `synchronous=EXTRA`: 0 of 29 |
| **git** (its defaults) | seconds after `git commit`, a power cut leaves `fatal: bad object HEAD` |

Neither is news to its authors: SQLite's documentation says so of `FULL`, and git's list has had it for years. Nobody told `powercut`. It ran `git commit`.

## A device

This is all of a device, and it forks, hibernates and moves:

```rust
use virtax_device::{Device, Machine, Ticket};

/// Gives the machine bytes, each one more than the last.
#[derive(Default)]
struct Counter(u64);

impl Device for Counter {
    fn queues(&self) -> u16 {
        1
    }
    fn request(&mut self, machine: &mut Machine, ticket: Ticket) {
        let bytes: Vec<u8> = (0..machine.writable(ticket))
            .map(|_| { self.0 += 1; self.0 as u8 })
            .collect();
        let written = machine.write(ticket, 0, &bytes);
        machine.answer(ticket, written);
    }
    fn save(&self) -> Vec<u8> {
        self.0.to_le_bytes().to_vec()
    }
    fn load(&mut self, state: &[u8]) -> anyhow::Result<()> {
        self.0 = u64::from_le_bytes(state.try_into()?);
        Ok(())
    }
}

fn main() -> anyhow::Result<()> {
    virtax_device::serve(Counter::default())
}
```

A `Ticket` is a request that is not answered. It is a number, so a device can keep it as long as it likes and put it in its state, and it names the same request in every fork. A device's clock (`machine.now()`) stops while its machine is held or stored: a request that has two seconds left when the machine hibernates has two seconds left when it wakes.

A worker lists the programs it has, one file each. `/etc/virtax/devices/fickle.toml`:

```toml
device = "block"
command = ["/usr/lib/virtax/devices/fickle", "--fd", "{fd}", "--machine", "{machine}", "--device", "{device}"]
```

and a machine is made with one, or given one while it runs:

```sh
vx machine create DISK --device odd=fickle
vx machine plug MACHINE served odd fickle
```

The session between the two is vhost-user, so a program does not have to be written for Plug or in Rust.

## powercut

A disk answers a write once it has it in its cache. It is on the medium for certain only when a flush made after it is answered. When the power goes between the two, any of those writes may be there and any may be missing, in any combination. A program that says "saved" has to be right in all of them.

`powercut` asks it about all of them. Its disk is [`fickle`](device/programs/src/bin/fickle.rs), a device program: a disk with a cache that forgets, told how each request ends.

1. A machine is set up, and the program under test is started in it. Every flush is held where it is.
2. At a flush the machine is captured, with the flush under way and *n* writes that are not certain. The machine itself then goes on, to its next flush.
3. From that one point a fork is started for each way the power can leave the disk: all 2ⁿ of them, or the telling ones and a sample when there are too many. In each the power goes. Then the fork starts again (`--how reboot`), or its disk is put in a machine that is up already (`--how carry`), and a script looks whether the data is whole and whether everything the program had said was done is there.
4. With `--live`, two more forks do not lose their power: their flush *fails*. They go on running, the program is told no, does what it does then, and only afterwards does its power go.

```console
$ powercut --base DISK scenarios/journal --env HOW=wrong --how carry
flush 1  6 writes not certain (24 KiB), the machine held for 6.5 ms
  ································###############################·
  64 power cuts (carry), 31 broken
       1 x  committed with 0 of 5 records   (such as 0b100000)
       5 x  committed with 1 of 5 records   (such as 0b100001)
      10 x  committed with 2 of 5 records   (such as 0b100011)
      10 x  committed with 3 of 5 records   (such as 0b100111)
       5 x  committed with 4 of 5 records   (such as 0b101111)
```

That journal writes five records and a mark, then flushes once. The mark can land without the records in exactly 31 ways, and 31 were found.

@@TABEL@@

Point 4 is what a recording of the disk's writes cannot do. Tools that replay one can build the disks a crash leaves, but the program in them is dead. Here it is alive in every branch, with its memory, its open files and its flush.

Both ways of looking are run against each other with `--how both`: @@BOTH@@.

## Every request is answered once

`ledger` is the test of the claim under all of this. A machine keeps 32 requests under way on a disk that answers each after a time of its own, so that they end out of order. It is captured at random moments and forked, and so are its forks, four deep. Every machine keeps account of what it wrote and what it read back, and every disk of what it was asked:

@@LEDGER@@

## How it works

**In the monitor.** [`served.rs`](worker/vmm/src/vm/virtio/served.rs) is a front end for any vhost-user device: it starts the program, checks what it says of itself, and shows it on the machine's PCI bus. At a capture it stops the program's queues and asks for its state through vhost-user's `DEVICE_STATE`. The state and the queues' places go into the machine's saved state, next to those of Virtax's own devices. In a fork, a new program is given the state before any queue starts. No answer of a program is waited for longer than five seconds, so one that hangs does not hold its machine.

**In the program.** [`virtax-device`](device/src/lib.rs) is the other side. It does not drain a queue when it is stopped. The requests it took and did not answer are tickets in its state, by their place in the queue, and a driver leaves what it gave the device alone until it is answered. So the same ticket opens the same request in any copy of that memory.

**In the cluster.** A machine names its programs, so a worker reports which it has, and the cluster places a machine, starts it from a point, wakes it or moves it only where they are. When no worker has one, the refusal says which. As every change of what the cluster keeps, this waits for all of its nodes to know it: rules 15.

**When a program ends** under a running machine, the machine is told that its device needs a reset, its driver starts it again, and a new program is there for it. The monitor and the machine go on.

**When a machine restarts itself**, its program stays: a reboot does not take a disk out. That is how a power cut and the start after it can be one test.

| Where | What |
|---|---|
| [`device/`](device) | the library a device is written with |
| [`device/programs/`](device/programs) | `fickle`, the disk |
| [`device/powercut/`](device/powercut) | `powercut`, `ledger`, and the scenarios |
| [`worker/vmm/`](worker/vmm/src/vm/virtio/served.rs) | the monitor's side |
| [`worker/bin/src/devices.rs`](worker/bin/src/devices.rs) | the worker's list of programs |
| [`cluster/`](cluster/src/apply/place.rs), [`control/`](control), [`sdk/rust`](sdk/rust), [`cli/`](cli) | placement and refusals, and the device in the API, the SDK and `vx` |

## What is new

Everything in the table above is new here, on top of Virtax 0.1.26: @@BARIS@@. Virtax had two kinds of device, block and net, both its own.

What others do, as far as we could find:

- **QEMU** moves the state of a vhost-user device to one other host, and since early 2026 has patches to move a `vhost-user-blk`'s requests under way without draining them, by submitting them again there. Plug keeps what the device had done of a request, for any kind of device, and for as many forks as are started.
- **Firecracker**'s documentation says that a machine with a vhost-user block device cannot be snapshotted.
- **Crash testers** such as ALICE, CrashMonkey and `dm-log-writes` record what a program writes and build the disks a crash could leave. `powercut` needs no recording and no model of the file system: it ends a real flush, and it can also let the program live on.

## Run it

You need one Linux server with KVM, set up as [a Virtax cluster of one](https://docs.virtax.dev/setup/install) with version 0.1.26. Then, from this repository:

```sh
./setup --release                    # the build tools Virtax needs
cargo build --release -p virtax-control -p virtax-worker -p virtax-vmm -p virtax-ingress -p virtax-cli \
    -p virtax-devices -p virtax-powercut
sudo device/install                  # puts them in place of the installed ones, and lists fickle
```

The cluster takes up served devices once all its nodes run this build and its rules are raised, by itself after a while (`raise_after` in the nodes' configuration says how long).

```sh
# A disk with git, sqlite3 and python3 for the scenarios to boot from.
device/powercut/base

sudo -E powercut --base DISK device/powercut/scenarios/sqlite --how carry --live
sudo -E powercut --base DISK device/powercut/scenarios/git --env THEN=8 --how carry
sudo -E ledger --base DISK
```

A scenario is three scripts: `setup.sh` makes the disk, `work.sh` is the program under test, and `check.sh` ends with 1 when what it finds is damaged and with 2 when it is sound but something `work.sh` had said was done (it is in `$SAID`) is not there.

## Tests

```sh
cargo test -p virtax-device -p virtax-powercut
sudo -E cargo test -p virtax-vmm --lib -- --ignored served     # needs /dev/kvm
```

@@TES@@

## What it does not do

- A program's state is at most 32 MiB, and it is copied while the machine is held: @@STATE@@.
- A program not made with `virtax-device` finishes what it took before it gives its state, as vhost-user says it must. It forks, but not in the middle of a request.
- A move between two servers with a request under way takes the same path as a fork, and has not been tried on two servers yet.
- x86-64 only so far. Nothing in it is of one architecture, but it ran on no other.

## License

This is a fork of [Virtax](https://github.com/boxd-sh/virtax) by Boxd, whose own README is [README.virtax.md](README.virtax.md). Its licenses stay as they are: see [LICENSE](LICENSE), [NOTICE](NOTICE) and [LICENSES](LICENSES). `device/` is under Apache-2.0.
