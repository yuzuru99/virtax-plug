# Plug

**Git says your commit is saved. Then the power goes out.**

[![A snowy village of 64 houses, 31 of them broken: 64 forks of one machine, each after its own power cut](device/video.jpg)](https://youtu.be/fmyaAXSoJ8w)

<p align="center"><a href="https://youtu.be/fmyaAXSoJ8w">Watch it in 98 seconds</a>. One house is one machine, one lit window is one write that reached the disk.<br>The terminal in it is the real tool, recorded on our servers.</p>

<p align="center">Runs on Virtax <b>0.1.26</b>, <b>0.1.27</b>, <b>0.1.28</b>, <b>0.1.29</b> and <b>0.1.30</b> (<a href="#which-virtax-it-runs-on">which branch for which</a>).</p>

[Virtax](README.virtax.md) can freeze a running machine and start as many copies of it as you like. **Plug lets you do that in the middle of a disk request.** You write the disk, or another device, as an ordinary program, and it forks along with its machine. The request it was working on comes along too, and every copy can end it in its own way.

```
                         ┌─ fork 1 ── flush done ──────────► the program goes on
machine ── flush ──●─────┼─ fork 2 ── flush failed ────────► what does it do now?
             captured    ├─ fork 3 ── power gone, 000101 ──► does it start again?
          in the middle  └─ fork 4 ── power gone, 110100 ──► is what it promised there?
```

So we asked real programs a rude question: *you said it was saved, but what if the power had gone right then?* And we asked it for every way that moment can end.

## What we found

| Program | After a power cut |
|---|---|
| **git**, with its defaults | Seconds after `git commit`, the repository can be broken: `fatal: bad object HEAD` |
| **SQLite**, with its defaults | It says a transaction is committed, and the transaction can be gone. With `synchronous=EXTRA`, never |
| **LevelDB**, **LMDB**, **Redis**, with their logs flushed | Nothing lost. They keep every promise, also when a flush fails |
| A journal we broke on purpose | Damaged in 31 of the 64 ways its flush can end. With one more fsync, in none |

The first two are known. SQLite's documentation [offers `EXTRA`](https://www.sqlite.org/pragma.html#pragma_synchronous) for exactly this, and git's mailing list has talked of its empty objects for years. But nobody told our tool. It ran `git commit` and cut the power.

**Read on:** [one flush, 64 endings](#one-flush-64-endings) · [write a device](#write-a-device) · [it even moves](#it-even-moves) · [does it hold?](#does-it-hold) · [under the hood](#under-the-hood) · [what is new](#what-is-new) · [run it](#run-it) · [which Virtax](#which-virtax-it-runs-on) · [limits](#what-it-does-not-do)

## One flush, 64 endings

A disk says "got it" as soon as a write is in its cache. The write is safe only once a *flush* made after it is answered. If the power goes in between, any of those writes may be there and any may be missing, in any combination. Six writes make 64 combinations. A program that says "saved" has to be right in all of them.

`powercut` tries all of them:

![One house becomes 64, the power goes out, and 31 come back broken](device/images/fork.webp)

1. **Freeze.** It runs a real program and stops the machine in the middle of a flush.
2. **Fork.** It starts one copy for each way the power can leave the disk. When there are too many, it takes the telling ones and a sample.
3. **Cut the power** in every copy, start it again, and look: is the data whole, and is everything there that the program said was done?
4. **Or let the flush fail.** With `--live`, two more copies keep their power and are told *no* instead. The program in them is still alive. It does what it does then, and only afterwards does its power go.

That goes at some 400 power cuts a minute. This is the village from the video, as the tool prints it:

```console
$ sudo -E powercut --base DISK device/powercut/scenarios/journal --env HOW=wrong --how carry
flush 1  6 writes not certain (24 KiB), the machine held for 6.5 ms
  ································###############################·
  64 power cuts (carry), 31 broken
       1 x  committed with 0 of 5 records   (such as 0b100000)
       5 x  committed with 1 of 5 records   (such as 0b100001)
      10 x  committed with 2 of 5 records   (such as 0b100011)
      10 x  committed with 3 of 5 records   (such as 0b100111)
       5 x  committed with 4 of 5 records   (such as 0b101111)
```

The journal writes five records and a mark that says they are all there, then flushes once. The mark can land without the records in exactly 31 ways, and 31 were found.

Step 4 is what a recording of the disk's writes cannot do. Tools that replay one can build the disks a crash leaves, but the program in them is dead. Here it is alive in every copy, with its memory, its open files and its flush.

<details>
<summary><b>Every scenario we ran, in numbers</b></summary>

<br>

On ext4 and Debian 13, with at most 64 power cuts at one flush. *Lost* is a disk that is sound, without something the program had said was done.

| Scenario | Flushes | Power cuts | Damaged | Lost | Failed flushes | Damaged or lost after |
|---|---:|---:|---:|---:|---:|---:|
| journal, one fsync | 1 | 65 | **31** | 0 | | |
| journal, two | 2 | 35 | 0 | 0 | | |
| a file saved: written over | 3 | 90 | 0 | **73** | | |
| … written beside it and renamed | 3 | 138 | 0 | **73** | | |
| … with an fsync before the rename | 5 | 77 | 0 | **69** | | |
| … and one of the directory after | 5 | 78 | 0 | 0 | | |
| SQLite, `DELETE` and `FULL`: its defaults | 8 | 21 | 0 | **6** | 16 | **7** |
| SQLite, `DELETE` and `EXTRA` | 13 | 33 | 0 | 0 | 26 | 0 |
| SQLite, `WAL` and `FULL` | 12 | 31 | 0 | 0 | 24 | 0 |
| SQLite, `WAL` and `NORMAL` | 10 | 29 | 0 | 0 | 20 | **6** |
| git, its defaults, and 8 s after | 3 | 114 | **17** | **97** | 6 | **6** |
| git, `core.fsync=all`, and 8 s after | 15 | 109 | 0 | **67** | 30 | **3** |
| LevelDB, `sync` | 15 | 45 | 0 | 0 | 30 | 0 |
| LevelDB, without, and 8 s after | 11 | 93 | 0 | **71** | | |
| LMDB, its defaults | 9 | 29 | 0 | 0 | 18 | 0 |
| Redis, `appendfsync always` | 6 | 19 | 0 | 0 | 12 | 0 |

How often a loss is found says how many of the moments we looked at were bad ones, not how likely it is.

A program that waits for its flushes comes out clean, whatever the disk does, so `powercut` raises no false alarm. It can look at a disk in two ways: by starting the copy again (`--how reboot`), or by putting its disk in a machine that is up already (`--how carry`). We ran both against each other (`--how both`) on 154 disks, and all 154 came out the same, to the word.

</details>

## Write a device

This is a whole device. It forks, hibernates and moves with its machine:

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

The trick is the `Ticket`. It is a request that has no answer yet, and it is just a number. A device can keep it as long as it likes and save it with its state, and it names the same request in every fork.

![Three copies of a machine and its program, caught halfway through one request: it failed in one, was answered in one, and the power is gone in one](device/images/request.jpg)

A device's clock (`machine.now()`) stops while its machine is held or stored. A request with two seconds left when the machine hibernates has two seconds left when it wakes.

Tell a worker about your program with a small file in `/etc/virtax/devices`. This one, `counter.toml`, makes it the program `counter`:

```toml
device = "rng"
command = ["/usr/local/bin/counter", "--fd", "{fd}"]
```

Then give it to a new machine, or to one that is running:

```sh
vx machine create DISK --device odd=counter -- sleep infinity
vx machine plug MACHINE served odd counter
```

**It also takes programs nobody wrote for it.** The session between the two is vhost-user, so programs that speak it work as they are. Virtax has no shared directories. With [virtiofsd](https://gitlab.com/virtio-fs/virtiofsd) as it is published (1.15.0) and this file, it has:

```toml
device = "fs"
command = ["/usr/local/bin/virtiofsd", "--socket-path={socket}", "--shared-dir", "/srv/shared", "--tag", "shared", "--sandbox", "none"]
```

We forked a machine while it was appending to a file there, and both copies went on appending to the file they had open. We hibernated it, and after it woke it wrote on where it had been.

## It even moves

![A machine and its disk on their way from one server to the other, with a request halfway between them](device/images/move.jpg)

This write takes eight seconds. It began on one server and was answered on another. The lines in between are what `sudo fickle tell MACHINE odd state` said on the worker that had it:

```console
$ sudo fickle tell MACHINE odd delay 8000
$ vx machine exec MACHINE -- dd if=/dev/zero of=/dev/vdb bs=4k count=1 oflag=direct &
  the disk on worker-0:  its time 4.3 s   writes under way: 1   answered: 0
$ vx machine move MACHINE --to worker-1 --wait
The machine MACHINE is on worker-1.
  the disk on worker-1:  its time 5.1 s   writes under way: 1   answered: 0
  the disk on worker-1:  its time 11.8 s   writes under way: 0   answered: 1
4096 bytes (4.1 kB, 4.0 KiB) copied, 8.00726 s, 0.5 kB/s
```

## Does it hold?

A request that was lost would never end. One answered twice, or in the wrong machine, would show in the counts, in what was read back, or in the driver's own words in the kernel's log. `ledger` looks for all of it: it keeps 32 requests under way that end out of order, and captures, forks or moves the machine meanwhile.

| What we did | Result |
|---|---|
| **5,738,399 requests** over 108 machines, forked four deep | 0 wrong |
| **900,000 requests** over 100 live moves between two servers | 0 wrong |
| Captured a machine 25 times with a ten-second request under way | it was held for 3.1 ms at the median, 7.0 ms at worst |
| Looked at 154 disks in two different ways | 154 came out the same |
| Ran Virtax's own tests with the change | some 5,800 pass, none fails for it ([more](#tests)) |

```console
$ sudo -E ledger --base DISK --forks 60 --seed 7
108 machines of 48 families, up to 4 forks deep, in 213.8 s
5738399 requests were made and answered; 1859 of them were under way in a capture, 32 at most in one
0 wrong

$ sudo -E ledger --base DISK --moves 100 --between worker-0 worker-1 --requests 900000
100 moves between worker-0 and worker-1 in 118.2 s, with 30 requests under way at one
900000 requests were made and answered
0 wrong
```

## Under the hood

**In the monitor.** [`served.rs`](worker/vmm/src/vm/virtio/served.rs) is a front end for any vhost-user device. It starts the program, checks what it says of itself, and shows it on the machine's PCI bus. At a capture it stops the program's queues and asks for its state through vhost-user's `DEVICE_STATE`. The state and the queues' places go into the machine's saved state, next to those of Virtax's own devices. In a fork, a new program is given the state before any queue starts. Each thing asked of a program is waited for at most five seconds, so one that hangs does not hold its machine. If it does not give its state, the machine goes on, and `vx machine get` says why the capture does not go through.

**In the program.** [`virtax-device`](device/src/lib.rs) does not drain a queue when it is stopped. The requests it took and did not answer are tickets in its state, by their place in the queue. A driver leaves what it gave the device alone until it is answered, so the same ticket opens the same request in any copy of that memory. A machine cannot have a device hold more than a queue has places for, nor more than 64 MiB in one request.

**In the cluster.** A worker reports which programs it has. The cluster places a machine, starts it from a point, wakes it or moves it only where they are, and when no worker has one, the refusal says which. This waits for all of the cluster's nodes to know it. Virtax numbers the rules a cluster keeps its state by, and a release may add one, so Plug counts [beside them](cluster/src/rules/plug.rs), in thousands: a cluster at rules 1016 keeps Virtax's sixteenth and has Plug. That is what lets Plug go on more than one release.

**When a program ends** under a running machine, the monitor and the machine go on. The device says that it needs a reset, and a new program is there for the next driver that starts it. Linux's own does at the machine's next start.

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

Everything in the table above, on top of Virtax 0.1.30: about 2,500 lines in the platform, 5,000 in `device/`, and 1,400 of tests. Virtax had two kinds of device, block and net, both its own, and finishes their requests before a capture is done.

What others do, as far as we could find:

- **QEMU** moves the state of a vhost-user device to one other host, and [since February 2026](https://qemu.googlesource.com/qemu/+/3dfd711ea9eeda8a0b44f73a65e19f3c1f7d428d) the requests a `vhost-user-blk` has under way too, without draining them first. Plug has them in the device's own state, with what was done of each, for any kind of device, and for as many forks as are started.
- **Firecracker** does [not snapshot](https://github.com/firecracker-microvm/firecracker/blob/main/docs/api_requests/block-vhost-user.md) a machine with a vhost-user device.
- **Crash testers** such as ALICE, CrashMonkey and `dm-log-writes` record what a program writes and build the disks a crash could leave. `powercut` needs no recording and no model of the file system: it ends a real flush, and it can also let the program live on.

## Run it

You need one x86-64 Linux server that you can spare, with KVM and a kernel of 6.17 or later, and the `cluster.toml` of [Virtax's page for one server](https://docs.virtax.dev/setup/install/one-server). The server may have nothing on it, or Virtax, or Plug on an older release. Then, on it, from this repository:

```sh
./setup --release                    # Rust, and the other build tools Virtax needs
. ~/.cargo/env
cargo build --release -p virtax-control -p virtax-worker -p virtax-vmm -p virtax-ingress -p virtax-cli \
    -p virtax-devices -p virtax-powercut
device/install ~/cluster.toml        # in place of: virtax-install up ~/cluster.toml
sudo install target/release/{vx,powercut,ledger,fickle} /usr/local/bin/
```

The build takes about 11 minutes on 4 processors and 16 GB. `device/install` runs Virtax's own installer, with a release that has Plug's programs in place of Virtax's. So it does what that does: it sets up what is not there, and changes the release of what is. The same command puts Plug on a cluster of several servers, and takes a cluster with Plug to the next release. Several servers change one after another, and their machines are moved out of the way. On one server they have nowhere to go: stop or hibernate them first (it says so otherwise, and changes nothing), and they wake where they were.

With `VIRTAX_API` and `VIRTAX_API_KEY` set as in the last step of Virtax's page, `vx node list` shows `fickle` among the worker's features. A cluster that had Virtax has it 10 seconds after the last server has Plug. From then on it does not go back to Virtax without Plug, and Virtax's installer says so and changes nothing.

A cluster with our first build of Plug, from before 31 December, comes along too. Only machines and points that have a program's device do not, because that build kept them in another form: `device/install` names them and changes nothing until they are gone.

### Which Virtax it runs on

| Virtax | Plug for it | |
|---|---|---|
| **0.1.30** | the `main` branch | installed and tested, takes an older cluster there |
| **0.1.29** | the `virtax-0.1.29` branch | installed and tested |
| **0.1.28** | the `virtax-0.1.28` branch | installed and tested |
| **0.1.27** | the `virtax-0.1.27` branch | installed and tested |
| **0.1.26** | the `virtax-0.1.26` branch | installed and tested |
| newer than 0.1.30 | not yet | Plug needs an update of its own for each release of Virtax |

Plug changes Virtax itself, so a new Virtax does not have it until we have put it there and tested it. A cluster with Plug stays on its release until then. `device/install` looks at what the servers have, and refuses one whose Virtax is newer than its own before it changes anything.

`device/onto` makes Plug for another release, in a directory beside this one:

```sh
device/onto 0.1.27                   # in ../virtax-plug-0.1.27: build and install from there
```

For 0.1.26 to 0.1.29 it takes the branch. For a release newer than this table, after `./setup --release` here, it fetches the release from Virtax, makes Plug's change to it, and has the compiler look at the result. If that release changed the very lines Plug changes, it stops and names them. What it makes compiles, but we have not tested it.

### Try it

Now break something:

```sh
# A disk with git, sqlite3 and python3 for the scenarios to boot from: its id is printed.
device/powercut/base

sudo -E powercut --base DISK device/powercut/scenarios/sqlite --how carry --live
sudo -E powercut --base DISK device/powercut/scenarios/git --env THEN=8 --how carry
sudo -E ledger --base DISK
```

In a cluster of several workers, `--on NAME` says which one this is: the tools speak to the disks' programs, which are on their machine's worker.

**Test your own program.** A scenario is three scripts:

- `setup.sh` makes the disk.
- `work.sh` is the program under test.
- `check.sh` looks at what is left. It ends with 1 when the data is damaged, and with 2 when it is sound but something `work.sh` had said was done (it is in `$SAID`) is not there.

## Tests

```sh
cargo test -p virtax-device -p virtax-powercut
sudo -E env "PATH=$PATH" cargo test -p virtax-vmm --lib -- --ignored served::tests     # needs /dev/kvm
```

The first has a machine that means harm put on a queue what no driver would. The second is thirteen tests of the monitor's side against a program that runs as a worker's would: a request under way in three forks, a device's clock over a hold, every request answered once over 200 stops, and programs that hang, say too much, or end at the worst moment.

Each of 0.1.26 to 0.1.30 was installed with Plug on Ubuntu 24.04 with Linux 7.0, and the village, the SQLite scenario and `ledger` run. The village lost the same 31 of 64 houses each time.

`device/install` was also run over all it may find: nothing, Virtax without Plug, Plug on an older release, and our first build. A machine hibernated before woke after it with its memory and its disks as they were, and a point captured before could still be forked. On two servers a machine kept running while both were changed from Virtax to Plug, and stood still for a second and a half at most. After that, 40 moves with requests under way had none answered wrong. Stopped at seven moments, it went through each time when it was run again. Once a worker was left drained, and `vx node undrain` brought it back, as `device/install` says when it is stopped.

Virtax's own tests pass with the change on 0.1.30: 310 of the monitor and 122 that need KVM, 15 that save a whole machine and carry it on, 1,281 of the cluster's library, and some 4,000 of the worker, storage, ingress, control plane, installer, guest's init and `vx`. Two did not pass every time. One of the ingress node failed once, and then passed 15 times of 15. The tests of `vx` at a terminal failed 2 times in some 300, and do so without Plug too, 2 times in 250. The one of certificates over ACME was not run, for want of its test server, and none was run on arm64. The suite was worth having. One of its KVM tests failed beside ours and never alone, and showed that starting a device's program forked the monitor, which takes private memory out of the machine's sight. It is started without a fork now.

## What it does not do

- A program's state is at most 32 MiB, and it is copied while the machine is held: about 3.5 ms for each MiB (105 ms for 28 MiB).
- A program not made with `virtax-device` finishes what it took before it gives its state, as vhost-user says it must. It forks, but not in the middle of a request.
- At a move the machine stands still for as long as it takes to send that state too: 17 to 23 ms with a device that has little to say, as without one, and about 290 ms with 16 MiB.
- The Rust SDK, `vx` and the API know such devices. The Python and TypeScript SDKs do not yet.
- It does not follow Virtax by itself: [each release needs an update of Plug](#which-virtax-it-runs-on).
- x86-64 only so far. Nothing in it is of one architecture, but it ran on no other.

## License

This is a fork of [Virtax](https://github.com/boxd-sh/virtax) by Boxd, whose own README is [README.virtax.md](README.virtax.md). Its licenses stay as they are: see [LICENSE](LICENSE), [NOTICE](NOTICE) and [LICENSES](LICENSES). `device/` is under Apache-2.0.
