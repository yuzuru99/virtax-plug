//! The device against a program made with `virtax-device`, run as the vmm
//! runs one: it is this test program itself, told what to be by its words.

use std::os::fd::FromRawFd;
use std::sync::Arc;
use std::time::{Duration, Instant};

use virtax_device::{Device, Machine, Ticket};
use virtio_queue::{Queue, QueueT};
use vm_memory::{Bytes, FileOffset, GuestAddress, GuestMemoryMmap};
use vmm_sys_util::eventfd::EventFd;

use super::super::{
    Activated, Activation, Active, Backend, Interrupt, NeedsReset, Position, VERSION_1,
};
use super::{MOST_STATE, PATIENCE, Served};
use crate::fitting::Server;
use crate::proto::saved;
use crate::vm::virtio::vhost_user::Leaving;

/// A virtio device number of the tests' own, past those there are.
const NUMBER: u16 = 63;
const SIZE: u16 = 16;
const TABLE: u64 = 0x1000;
const AVAILABLE: u64 = 0x2000;
const USED: u64 = 0x3000;
const BUFFERS: u64 = 0x1_0000;
const MEMORY: u64 = 0x4_0000;
const ANSWER: u32 = 12;

/// Answers each request once as many milliseconds as it says went by, with
/// how many it answered before it and with the number of its own process.
#[derive(Default)]
struct Slow {
    kind: String,
    answered: u64,
    kept: Vec<(Ticket, Duration)>,
}

impl Slow {
    fn settle(&mut self, machine: &mut Machine) {
        let now = machine.now();
        while let Some(at) = self.kept.iter().position(|(_, due)| *due <= now) {
            let (ticket, _) = self.kept.remove(at);
            let mut answer = self.answered.to_le_bytes().to_vec();
            answer.extend(std::process::id().to_le_bytes());
            self.answered += 1;
            let written = machine.write(ticket, 0, &answer);
            machine.answer(ticket, written);
        }
        if let Some(due) = self.kept.iter().map(|(_, due)| *due).min() {
            machine.wake_at(due);
        }
    }
}

impl Device for Slow {
    fn queues(&self) -> u16 {
        1
    }

    fn queue_size(&self) -> u16 {
        SIZE
    }

    fn request(&mut self, machine: &mut Machine, ticket: Ticket) {
        if self.kind == "dies" {
            std::process::exit(1);
        }
        let asked = machine
            .read(ticket, 0, 4)
            .try_into()
            .map_or(0, u32::from_le_bytes);
        let due = machine.now() + Duration::from_millis(asked.into());
        self.kept.push((ticket, due));
        self.settle(machine);
    }

    fn woken(&mut self, machine: &mut Machine) {
        self.settle(machine);
    }

    fn resumed(&mut self, _machine: &mut Machine, _held: Duration) {
        if self.kind == "leaves" {
            std::process::exit(1);
        }
    }

    fn save(&self) -> Vec<u8> {
        match self.kind.as_str() {
            "hangs" => std::thread::sleep(PATIENCE * 4),
            "large" => return vec![1; MOST_STATE + 1],
            _ => {}
        }
        let mut state = self.answered.to_le_bytes().to_vec();
        for (ticket, due) in &self.kept {
            state.extend(ticket.0.to_le_bytes());
            state.extend((due.as_nanos() as u64).to_le_bytes());
        }
        state
    }

    fn load(&mut self, state: &[u8]) -> anyhow::Result<()> {
        let (answered, kept) = state.split_at(8);
        self.answered = u64::from_le_bytes(answered.try_into()?);
        self.kept = kept
            .chunks(12)
            .map(|kept| {
                let (ticket, due) = kept.split_at(4);
                Ok((
                    Ticket(u32::from_le_bytes(ticket.try_into()?)),
                    Duration::from_nanos(u64::from_le_bytes(due.try_into()?)),
                ))
            })
            .collect::<anyhow::Result<_>>()?;
        Ok(())
    }

    fn reset(&mut self) {
        self.kept.clear();
        if self.kind != "remembers" {
            self.answered = 0;
        }
    }
}

/// No test: what this program is when a test has the vmm run it.
#[test]
fn program() {
    let said =
        |name: &str| std::env::args().find_map(|word| Some(word.strip_prefix(name)?.to_owned()));
    let session = if let Some(socket) = said("socket=") {
        let listener = std::os::unix::net::UnixListener::bind(socket).unwrap();
        listener.accept().unwrap().0
    } else if let Some(fd) = said("fd=") {
        // SAFETY: the vmm opened this descriptor for this program, and nothing else here has it.
        unsafe { std::os::unix::net::UnixStream::from_raw_fd(fd.parse().unwrap()) }
    } else {
        return;
    };
    let stays = said("kind=").unwrap() == "stays";
    let slow = Slow {
        kind: said("kind=").unwrap(),
        ..Slow::default()
    };
    // How it ends is seen by the test that runs it.
    let _ = virtax_device::serve_on(session, |_| Ok(slow));
    if stays {
        std::thread::sleep(Duration::from_secs(60));
    }
}

fn server(kind: &str) -> Server {
    let this = std::env::current_exe().unwrap().display().to_string();
    let test = concat!(module_path!(), "::program");
    let test = test.split_once("::").unwrap().1;
    Server {
        served: "odd".into(),
        by: "slow".into(),
        device: NUMBER,
        command: [&this, "--exact", test, "fd={fd}", &format!("kind={kind}")]
            .map(str::to_owned)
            .to_vec(),
        queues: None,
        queue_size: None,
        stateless: false,
        stays: Default::default(),
    }
}

fn device(kind: &str) -> Served {
    Served::new(server(kind), "mch_test", Arc::new(Leaving::default())).expect("the program runs")
}

/// A machine as its device has it: memory with one queue in it.
struct Guest {
    memory: GuestMemoryMmap,
    kick: EventFd,
    msix: Arc<crate::vm::interrupts::Msix>,
    asked: u16,
}

impl Guest {
    fn new() -> Self {
        let vm = crate::vm::arch::machine_for_tests();
        let routes = Arc::new(
            crate::vm::interrupts::Routes::new(Arc::new(vm), Default::default()).expect("routes"),
        );
        let msix = Arc::new(crate::vm::interrupts::Msix::new(routes, 2, 0).expect("MSI-X"));
        let backing = tempfile::tempfile().unwrap();
        backing.set_len(MEMORY).unwrap();
        let guest = Self {
            memory: GuestMemoryMmap::from_ranges_with_files([(
                GuestAddress(0),
                MEMORY as usize,
                Some(FileOffset::new(backing, 0)),
            )])
            .unwrap(),
            kick: EventFd::new(0).unwrap(),
            msix,
            asked: 0,
        };
        for head in 0..SIZE / 2 {
            let at = BUFFERS + 0x100 * u64::from(head);
            guest.describe(2 * head, at, 4, 1, 2 * head + 1);
            guest.describe(2 * head + 1, at + 0x80, ANSWER, 2, 0);
        }
        guest
    }

    fn describe(&self, index: u16, at: u64, size: u32, flags: u16, next: u16) {
        let mut descriptor = at.to_le_bytes().to_vec();
        descriptor.extend(size.to_le_bytes());
        descriptor.extend(flags.to_le_bytes());
        descriptor.extend(next.to_le_bytes());
        self.memory
            .write_slice(&descriptor, GuestAddress(TABLE + 16 * u64::from(index)))
            .unwrap();
    }

    /// Another machine with the same in its memory: a fork.
    fn fork(&self) -> Self {
        let mut fork = Self::new();
        let mut bytes = vec![0; MEMORY as usize];
        self.memory.read_slice(&mut bytes, GuestAddress(0)).unwrap();
        fork.memory.write_slice(&bytes, GuestAddress(0)).unwrap();
        fork.asked = self.asked;
        fork
    }

    /// Asks for an answer after so many milliseconds; at most half a queue
    /// is asked for and not answered.
    fn ask(&mut self, milliseconds: u32) {
        let head = self.asked % (SIZE / 2);
        self.memory
            .write_obj(
                milliseconds,
                GuestAddress(BUFFERS + 0x100 * u64::from(head)),
            )
            .unwrap();
        let place = AVAILABLE + 4 + 2 * u64::from(self.asked % SIZE);
        self.memory
            .write_obj(2 * head, GuestAddress(place))
            .unwrap();
        self.asked = self.asked.wrapping_add(1);
        std::sync::atomic::fence(std::sync::atomic::Ordering::SeqCst);
        self.memory
            .write_obj(self.asked, GuestAddress(AVAILABLE + 2))
            .unwrap();
        self.kick.write(1).unwrap();
    }

    fn used(&self) -> u16 {
        self.memory.read_obj(GuestAddress(USED + 2)).unwrap()
    }

    /// The `number`th answer: which request it is to, how many the program
    /// had answered, and which process it was.
    fn answer(&self, number: u16) -> (u16, u64, u32) {
        let place = USED + 4 + 8 * u64::from(number % SIZE);
        let head: u32 = self.memory.read_obj(GuestAddress(place)).unwrap();
        let size: u32 = self.memory.read_obj(GuestAddress(place + 4)).unwrap();
        assert_eq!(size, ANSWER, "the whole answer was written");
        let at = BUFFERS + 0x100 * u64::from(head / 2) + 0x80;
        (
            head as u16 / 2,
            self.memory.read_obj(GuestAddress(at)).unwrap(),
            self.memory.read_obj(GuestAddress(at + 8)).unwrap(),
        )
    }

    /// Waits until `count` were answered; how long it took.
    fn wait(&self, count: u16) -> Duration {
        let since = Instant::now();
        while self.used() != count {
            assert!(
                since.elapsed() < Duration::from_secs(10),
                "{} of {count} are answered",
                self.used()
            );
            std::thread::sleep(Duration::from_micros(200));
        }
        since.elapsed()
    }

    fn start(
        &self,
        device: &mut Served,
        activated: Activated,
        at: Option<Position>,
    ) -> anyhow::Result<()> {
        let mut queue = Queue::new(SIZE).unwrap();
        queue.set_desc_table_address(Some(TABLE as u32), Some(0));
        queue.set_avail_ring_address(Some(AVAILABLE as u32), Some(0));
        queue.set_used_ring_address(Some(USED as u32), Some(0));
        queue.set_ready(true);
        if let Some(at) = at {
            queue.set_next_avail(at.next_avail);
            queue.set_next_used(at.next_used);
        }
        device.activate(Activation {
            activated,
            memory: self.memory.clone(),
            features: VERSION_1,
            queues: vec![Some(Active {
                queue,
                kick: self.kick.try_clone().unwrap(),
                interrupt: Interrupt {
                    msix: self.msix.clone(),
                    vector: 0,
                },
            })],
        })
    }
}

fn state(device: &mut Served) -> anyhow::Result<saved::Device> {
    let mut state = saved::Device::default();
    device.save_more(&mut state)?;
    Ok(state)
}

#[test]
#[ignore = "needs /dev/kvm"]
fn a_request_under_way_is_in_the_state_and_each_fork_answers_it_itself() {
    let mut guest = Guest::new();
    let mut original = device("keeps");
    guest
        .start(&mut original, Activated::ByDriver, None)
        .unwrap();
    guest.ask(0);
    guest.wait(1);
    guest.ask(400);
    guest.ask(0);
    guest.wait(2);
    assert_eq!(guest.answer(1).0, 2, "the later request was answered first");

    let at = original.quiesce().unwrap()[0].expect("the queue ran");
    assert_eq!(
        (at.next_avail, at.next_used),
        (3, 2),
        "one of three is under way"
    );
    let state = state(&mut original).unwrap();
    let mut processes = vec![guest.answer(1).2];
    let forks: Vec<(Guest, Served)> = (0..3)
        .map(|_| {
            let fork = guest.fork();
            let mut device = device("keeps");
            device.restore_more(&state).unwrap();
            fork.start(&mut device, Activated::FromState, Some(at))
                .unwrap();
            (fork, device)
        })
        .collect();
    guest
        .start(&mut original, Activated::AfterPause, Some(at))
        .unwrap();
    for machine in forks.iter().map(|(fork, _)| fork).chain([&guest]) {
        machine.wait(3);
        let (request, before, process) = machine.answer(2);
        assert_eq!((request, before), (1, 2), "the request that was under way");
        processes.push(process);
    }
    let original = processes.remove(0);
    assert_eq!(
        processes.pop(),
        Some(original),
        "the original went on with its own"
    );
    processes.push(original);
    processes.sort_unstable();
    processes.dedup();
    assert_eq!(
        processes.len(),
        4,
        "each fork's was answered by a program of its own"
    );
}

#[test]
#[ignore = "needs /dev/kvm"]
fn a_devices_time_stops_while_its_machine_is_held() {
    let mut guest = Guest::new();
    let mut first = device("keeps");
    guest.start(&mut first, Activated::ByDriver, None).unwrap();
    guest.ask(600);
    std::thread::sleep(Duration::from_millis(100));
    let at = first.quiesce().unwrap()[0];
    let state = state(&mut first).unwrap();
    std::thread::sleep(Duration::from_millis(900));
    let mut second = device("keeps");
    second.restore_more(&state).unwrap();
    guest.start(&mut second, Activated::FromState, at).unwrap();
    let took = guest.wait(1);
    assert!(
        took > Duration::from_millis(350) && took < Duration::from_millis(900),
        "it had half a second left, and was answered after {took:?}"
    );
}

#[test]
#[ignore = "needs /dev/kvm"]
fn every_request_is_answered_once_over_many_stops() {
    let mut guest = Guest::new();
    let mut device = device("keeps");
    guest.start(&mut device, Activated::ByDriver, None).unwrap();
    let mut under_way = 0;
    for round in 0..200u16 {
        for turn in 0..SIZE / 2 {
            guest.ask(u32::from(turn % 3));
        }
        let at = device.quiesce().unwrap()[0].unwrap();
        under_way += at.next_avail.wrapping_sub(at.next_used);
        // Now and then the machine goes on with another program.
        if round % 20 == 0 {
            let state = state(&mut device).unwrap();
            device = self::device("keeps");
            device.restore_more(&state).unwrap();
            guest
                .start(&mut device, Activated::FromState, Some(at))
                .unwrap();
        } else {
            guest
                .start(&mut device, Activated::AfterPause, Some(at))
                .unwrap();
        }
        guest.wait(guest.asked);
        let mut answered: Vec<u16> = (0..SIZE / 2)
            .map(|back| guest.answer(guest.asked.wrapping_sub(back + 1)).0)
            .collect();
        answered.sort_unstable();
        assert_eq!(answered, (0..SIZE / 2).collect::<Vec<_>>(), "round {round}");
    }
    assert!(under_way > 100, "{under_way} were under way at a stop");
}

#[test]
#[ignore = "needs /dev/kvm"]
fn a_program_that_does_not_give_its_state_is_not_waited_for() {
    let guest = Guest::new();
    let mut device = device("hangs");
    guest.start(&mut device, Activated::ByDriver, None).unwrap();
    let since = Instant::now();
    let positions = device.quiesce().expect("the machine is held");
    assert!(since.elapsed() < PATIENCE * 2, "{:?}", since.elapsed());
    let error = state(&mut device).expect_err("no state came");
    assert!(format!("{error:#}").contains("odd"), "{error:#}");
    let error = guest
        .start(&mut device, Activated::AfterPause, positions[0])
        .expect_err("its session is closed, and what it was in the middle of lost");
    assert!(error.downcast_ref::<NeedsReset>().is_some(), "{error:#}");
}

#[test]
#[ignore = "needs /dev/kvm"]
fn a_state_too_large_is_refused_and_its_device_goes_on() {
    let mut guest = Guest::new();
    let mut device = device("large");
    guest.start(&mut device, Activated::ByDriver, None).unwrap();
    guest.ask(300);
    let mut at = None;
    for _ in 0..2 {
        at = device.quiesce().expect("the machine is held")[0];
        let error = state(&mut device).expect_err("it is too large");
        assert!(format!("{error:#}").contains("more to say"), "{error:#}");
        guest
            .start(&mut device, Activated::AfterPause, at)
            .expect("the device goes on");
    }
    assert_eq!(at.unwrap().next_avail, 1, "it was under way at each stop");
    guest.wait(1);
    guest.ask(0);
    guest.wait(2);
}

#[test]
#[ignore = "needs /dev/kvm"]
fn a_reset_after_a_state_was_refused_leaves_no_old_request() {
    let mut guest = Guest::new();
    let mut device = device("large");
    guest.start(&mut device, Activated::ByDriver, None).unwrap();
    guest.ask(200);
    device.quiesce().expect("the machine is held");
    state(&mut device).expect_err("it is too large");
    // The driver of the next kernel, in memory of its own by now.
    let _ = device.reset();
    let mut guest = Guest::new();
    guest.start(&mut device, Activated::ByDriver, None).unwrap();
    std::thread::sleep(Duration::from_millis(400));
    assert_eq!(guest.used(), 0, "a request of before is answered in it");
    guest.ask(0);
    guest.wait(1);
    assert_eq!(guest.answer(0).1, 0, "and the device is as one just made");
}

#[test]
#[ignore = "needs /dev/kvm"]
fn a_device_no_driver_runs_is_in_the_state_too() {
    let mut guest = Guest::new();
    let mut original = device("remembers");
    guest
        .start(&mut original, Activated::ByDriver, None)
        .unwrap();
    for number in 0..3 {
        guest.ask(0);
        guest.wait(number + 1);
    }
    // The machine restarts, and is captured before its driver is back.
    let _ = original.reset();
    let state = state(&mut original).unwrap();
    assert!(state.served.as_ref().unwrap().state.is_some());
    let mut fork = device("remembers");
    fork.restore_more(&state).unwrap();
    let _ = fork.reset();
    let mut guest = Guest::new();
    guest.start(&mut fork, Activated::ByDriver, None).unwrap();
    guest.ask(0);
    guest.wait(1);
    assert_eq!(guest.answer(0).1, 3, "it is the device it was");
}

#[test]
#[ignore = "needs /dev/kvm"]
fn a_program_that_cannot_be_had_back_leaves_the_machine_going() {
    let mut guest = Guest::new();
    let mut device = device("dies");
    guest.start(&mut device, Activated::ByDriver, None).unwrap();
    guest.ask(0);
    let since = Instant::now();
    while device.link.as_ref().is_some_and(|link| !link.gone()) {
        assert!(since.elapsed() < Duration::from_secs(5), "it does not end");
        std::thread::sleep(Duration::from_millis(1));
    }
    let was = std::mem::replace(
        &mut device.server.command,
        vec!["/nowhere/at/all".into(), "{fd}".into()],
    );
    let error = guest
        .start(&mut device, Activated::AfterPause, None)
        .expect_err("it is gone, and so is its program");
    assert!(error.downcast_ref::<NeedsReset>().is_some(), "{error:#}");
    let _ = device.reset();
    guest
        .start(&mut device, Activated::ByDriver, None)
        .expect_err("its program is still not there");
    device.server.command = was;
    let _ = device.reset();
    guest
        .start(&mut device, Activated::ByDriver, None)
        .expect("and once it is, a driver that starts it finds it as new");
}

#[test]
#[ignore = "needs /dev/kvm"]
fn a_state_whose_requests_are_not_there_is_refused() {
    let mut guest = Guest::new();
    let mut original = device("keeps");
    guest
        .start(&mut original, Activated::ByDriver, None)
        .unwrap();
    guest.ask(60_000);
    std::thread::sleep(Duration::from_millis(20));
    let at = original.quiesce().unwrap()[0];
    let state = state(&mut original).unwrap();
    // A copy whose memory has no such request.
    let other = Guest::new();
    other
        .memory
        .write_slice(&[0xff; 16], GuestAddress(TABLE))
        .unwrap();
    let mut fork = device("keeps");
    fork.restore_more(&state).unwrap();
    let error = other
        .start(&mut fork, Activated::FromState, at)
        .expect_err("the program says that the request is not there");
    assert!(error.downcast_ref::<NeedsReset>().is_none(), "{error:#}");
}

#[test]
#[ignore = "needs /dev/kvm"]
fn a_program_that_ends_as_its_machine_goes_on_leaves_a_device_that_needs_a_reset() {
    let guest = Guest::new();
    let mut device = device("leaves");
    guest.start(&mut device, Activated::ByDriver, None).unwrap();
    let at = device.quiesce().unwrap()[0];
    let error = guest
        .start(&mut device, Activated::AfterPause, at)
        .expect_err("it ends as it is told to go on");
    assert!(error.downcast_ref::<NeedsReset>().is_some(), "{error:#}");
    let _ = device.reset();
    guest
        .start(&mut device, Activated::ByDriver, None)
        .expect("a driver that starts it finds it as new");
}

#[test]
fn a_program_that_hangs_ends_with_its_machine() {
    let leaving = Arc::new(Leaving::default());
    let mut device = Served::new(server("stays"), "mch_test", leaving.clone()).unwrap();
    let program = device.link.as_ref().unwrap().program.child.as_ref();
    let process = std::path::PathBuf::from(format!("/proc/{}", program.unwrap().id()));
    assert!(process.exists());
    leaving.gone();
    let ending = device.end();
    assert!(process.exists(), "it does not end by itself");
    ending.end();
    assert!(!process.exists(), "the vmm may go now: the program is gone");
}

#[test]
fn a_session_at_a_socket_is_where_nobody_else_may_enter() {
    use std::os::unix::fs::PermissionsExt;
    let mut server = server("keeps");
    server.command = server
        .command
        .iter()
        .map(|word| word.replace("fd={fd}", "socket={socket}"))
        .collect();
    let leaving = Arc::new(Leaving::default());
    let mut device = Served::new(server, "mch_test", leaving.clone()).expect("the program runs");
    let place = device.link.as_ref().unwrap().program.place.clone().unwrap();
    let mode = std::fs::metadata(&place).unwrap().permissions().mode();
    assert_eq!(mode & 0o777, 0o700, "{}", place.display());
    std::fs::write(place.join("session.sock.pid"), "1").expect("as virtiofsd does");
    leaving.gone();
    device.end().end();
    assert!(!place.exists(), "it goes with the device");
}

#[test]
fn a_name_that_is_a_path_runs_nothing() {
    for name in ["", "../link", "a/b", "a b", "\u{e9}", ".", &"a".repeat(64)] {
        let mut server = server("keeps");
        server.served = name.into();
        let error = Served::new(server, "mch_test", Arc::new(Leaving::default()))
            .err()
            .expect("it is refused");
        assert!(format!("{error:#}").contains("name"), "{name}: {error:#}");
    }
}

#[test]
#[ignore = "needs /dev/kvm"]
fn a_program_that_ended_leaves_a_device_for_its_driver_to_start_again() {
    let mut guest = Guest::new();
    let mut device = device("dies");
    guest.start(&mut device, Activated::ByDriver, None).unwrap();
    guest.ask(0);
    let since = Instant::now();
    while device.link.as_ref().is_some_and(|link| !link.gone()) {
        assert!(since.elapsed() < Duration::from_secs(5), "it does not end");
        std::thread::sleep(Duration::from_millis(1));
    }
    let error = guest
        .start(&mut device, Activated::AfterPause, None)
        .expect_err("what it was in the middle of is lost");
    assert!(error.downcast_ref::<NeedsReset>().is_some(), "{error:#}");
    guest
        .start(&mut device, Activated::ByDriver, None)
        .expect("a driver that starts it finds it as new");
}

#[test]
#[ignore = "needs /dev/kvm"]
fn a_state_of_another_program_is_refused() {
    let guest = Guest::new();
    let mut device = device("keeps");
    guest.start(&mut device, Activated::ByDriver, None).unwrap();
    device.quiesce().unwrap();
    let mut state = state(&mut device).unwrap();
    state.served.as_mut().unwrap().by = "other".into();
    let error = self::device("keeps")
        .restore_more(&state)
        .expect_err("refused");
    assert!(format!("{error:#}").contains("other"), "{error:#}");
}

#[test]
#[ignore = "needs /dev/kvm"]
fn a_program_stays_while_its_machine_restarts_and_goes_with_it() {
    let leaving = Arc::new(Leaving::default());
    let server = server("keeps");
    let mut guest = Guest::new();
    let mut before = Served::new(server.clone(), "mch_test", leaving.clone()).unwrap();
    guest.start(&mut before, Activated::ByDriver, None).unwrap();
    guest.ask(0);
    guest.wait(1);
    let process = guest.answer(0).2;
    let _ = before.end();

    let mut guest = Guest::new();
    let mut after = Served::new(server.clone(), "mch_test", leaving.clone()).unwrap();
    guest.start(&mut after, Activated::ByDriver, None).unwrap();
    guest.ask(0);
    guest.wait(1);
    let (_, answered, same) = guest.answer(0);
    assert_eq!(same, process, "the program is the one it was");
    assert_eq!(answered, 0, "and its device was reset");

    leaving.gone();
    let _ = after.end();
    assert!(
        server.stays.take().is_none(),
        "nothing waits for a machine that is gone"
    );
}
