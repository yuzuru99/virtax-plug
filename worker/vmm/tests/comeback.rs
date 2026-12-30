use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use tokio::sync::mpsc;
use virtax_machine::{
    Block, BlockName, Blocks, Boot, By, Bytes, Machine, MachineId, Most, VolumeName,
};
use virtax_vmm::fitting::{self, Fittings};
use virtax_vmm::storage::Storage;
use virtax_vmm::vm::{Backing, Beginning, Ending, NotRestored, Prepared, Setup, Shape, Vm, memory};

const PATIENCE: Duration = Duration::from_secs(60);
const UP: &str = "virtax-guest: up";
const TOLD: &str = "virtax-init: told";

#[cfg(not(target_arch = "aarch64"))]
const GENERATION: &str = "od -An -tx1 -j $((0xd1000)) -N16 /dev/mem | tr -d ' \\n'";
/// On arm64 the generation id's page is kept out of the kernel's memory,
/// which /dev/mem does not read: each new id the guest takes is counted by
/// the line its kernel writes for it.
#[cfg(target_arch = "aarch64")]
const GENERATION: &str = "dmesg | grep -c 'reseeded due to virtual machine fork'";

fn wanted(name: &str) -> String {
    std::env::var(name).unwrap_or_else(|_| panic!("{name} is not set"))
}

struct Console {
    seen: Arc<Mutex<String>>,
    cursor: usize,
}

impl Console {
    fn open() -> (Self, virtax_vmm::vm::serial::Output) {
        let (out, mut written) = virtax_vmm::vm::serial::output();
        let seen = Arc::new(Mutex::new(String::new()));
        let filling = seen.clone();
        tokio::spawn(async move {
            while let Some(bytes) = written.recv().await {
                let text = String::from_utf8_lossy(&bytes).into_owned();
                print!("{text}");
                filling
                    .lock()
                    .expect("the lock is not poisoned")
                    .push_str(&text);
            }
        });
        (Self { seen, cursor: 0 }, out)
    }

    fn find(&mut self, wanted: &str) -> Option<String> {
        let seen = self.seen.lock().expect("the lock is not poisoned");
        let at = seen[self.cursor..].find(wanted)?;
        let end = self.cursor + at + seen[self.cursor + at..].find('\n')?;
        let line = seen[self.cursor + at..end].trim_end().to_owned();
        self.cursor = end;
        Some(line)
    }

    async fn wait(&mut self, wanted: &str) -> String {
        let started = Instant::now();
        loop {
            if let Some(line) = self.find(wanted) {
                return line;
            }
            assert!(
                started.elapsed() < PATIENCE,
                "the machine never wrote {wanted:?}"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    async fn run(&mut self, vm: &Vm, command: &str, mark: &str) -> String {
        type_line(
            vm,
            &format!("echo virtax-try: {mark}-$((40 + 2)) $({command})"),
        )
        .await;
        self.wait(&format!("virtax-try: {mark}-42")).await
    }
}

async fn type_line(vm: &Vm, line: &str) {
    let line = format!("{line}\n");
    let mut rest = line.as_bytes();
    while !rest.is_empty() {
        rest = &rest[vm.type_in(rest)..];
        if !rest.is_empty() {
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
    }
}

fn seconds(line: &str) -> u64 {
    line.split_whitespace()
        .nth(2)
        .and_then(|seconds| seconds.parse().ok())
        .unwrap_or_else(|| panic!("no seconds in {line:?}"))
}

fn host_seconds() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("the host's clock is after 1970")
        .as_secs()
}

fn start(
    machine: &Machine,
    fittings: &Fittings,
    backing: &Backing,
    storage: &Storage,
    out: virtax_vmm::vm::serial::Output,
    state: Option<&virtax_vmm::proto::saved::State>,
    paused: bool,
) -> Vm {
    let (endings, _ended) = mpsc::unbounded_channel::<Ending>();
    let setup = Setup {
        machine,
        fittings,
        memory: backing,
        storage,
        assets: None,
        out,
        endings,
    };
    let beginning = match state {
        Some(state) => Beginning::Carry(state),
        None => Beginning::Boot,
    };
    match paused {
        true => Vm::start_paused(setup, beginning),
        false => Vm::start(setup, beginning),
    }
    .expect("the machine starts")
}

struct Try {
    _directory: tempfile::TempDir,
    machine: Machine,
    fittings: Fittings,
    storage: Storage,
    backing: Backing,
}

impl Try {
    fn new() -> Self {
        Self::with_arguments("")
    }

    /// A try whose kernel is given `more` on its command line beside what it
    /// always has.
    fn with_arguments(more: &str) -> Self {
        let directory = tempfile::tempdir().expect("a directory is made");
        let disk = directory.path().join("boot.ext4");
        std::fs::copy(wanted("VIRTAX_TRY_ROOT"), &disk).expect("the root is copied");
        let size = 512 << 20;
        let boot = BlockName::from("boot");
        let machine = Machine {
            served: Vec::new(),
            id: MachineId::from("virtax-try-comeback"),
            cpus: 2,
            memory: Bytes(size),
            most: Most {
                cpus: 2,
                memory: Bytes(size),
            },
            blocks: Blocks {
                first: Block {
                    name: boot.clone(),
                    volume: VolumeName::from("virtax-try-comeback"),
                },
                rest: Vec::new(),
            },
            boot: Boot {
                by: By::Kernel,
                block: boot.clone(),
            },
            nets: Vec::new(),
        };
        let fittings = Fittings {
            servers: Default::default(),
            interrupt_controller: fitting::InterruptController::GicV3,
            boot: fitting::Boot::Kernel {
                kernel: wanted("VIRTAX_TRY_KERNEL").into(),
                command_line: format!("console=ttyS0 root=/dev/vda rw init=/init panic=-1 {more}"),
                initramfs: None,
            },
            taps: Default::default(),
            memory: None,
            files: [(boot, disk.display().to_string().into())].into(),
            state: None,
            seen: None,
            assets: None,
        };
        let storage = Storage::new(
            &directory.path().join("no-storage.sock"),
            tokio::runtime::Handle::current(),
        );
        let backing = Backing::File(Arc::new(memory::plain(size).expect("memory is made")));
        Self {
            _directory: directory,
            machine,
            fittings,
            storage,
            backing,
        }
    }

    async fn start(
        &self,
        state: Option<virtax_vmm::proto::saved::State>,
        paused: bool,
    ) -> (Vm, Console) {
        self.start_on(self.backing.clone(), state, paused).await
    }

    /// A copy of the machine's memory as it is now: to start a machine from a
    /// point while the one it was taken from runs on in its own memory.
    fn copy_of_memory(&self) -> Backing {
        let Backing::File(file) = &self.backing else {
            panic!("the try's memory is a file")
        };
        let copy = memory::plain(file.metadata().expect("its size").len()).expect("memory is made");
        std::io::copy(&mut &**file, &mut &copy).expect("the memory is copied");
        Backing::File(Arc::new(copy))
    }

    async fn start_on(
        &self,
        backing: Backing,
        state: Option<virtax_vmm::proto::saved::State>,
        paused: bool,
    ) -> (Vm, Console) {
        let (console, out) = Console::open();
        let (machine, fittings, storage) = (
            self.machine.clone(),
            self.fittings.clone(),
            self.storage.clone(),
        );
        let vm = tokio::task::spawn_blocking(move || {
            start(
                &machine,
                &fittings,
                &backing,
                &storage,
                out,
                state.as_ref(),
                paused,
            )
        })
        .await
        .expect("the machine's start is not cancelled");
        (vm, console)
    }
}

impl Try {
    async fn prepare(&self, shape: Shape) -> (Prepared, Console) {
        let (console, out) = Console::open();
        let (machine, fittings, backing, storage) = (
            self.machine.clone(),
            self.fittings.clone(),
            self.backing.clone(),
            self.storage.clone(),
        );
        let prepared = tokio::task::spawn_blocking(move || {
            let (endings, _ended) = mpsc::unbounded_channel::<Ending>();
            Vm::prepare(
                Setup {
                    machine: &machine,
                    fittings: &fittings,
                    memory: &backing,
                    storage: &storage,
                    assets: None,
                    out,
                    endings,
                },
                shape,
            )
        })
        .await
        .expect("the machine's preparing is not cancelled")
        .expect("the machine is prepared");
        (prepared, console)
    }
}

async fn loaded(vm: &Vm, console: &mut Console) {
    console.wait(UP).await;
    let loaded = console
        .run(
            vm,
            "insmod /virtax_guest.ko && cat /sys/kernel/virtax/restored",
            "loaded",
        )
        .await;
    println!("\nvirtax-try: the guest module is loaded: {loaded}");
}

fn saved(vm: &Vm) -> virtax_vmm::proto::saved::State {
    virtax_vmm::saved::decode(&virtax_vmm::saved::encode(
        &vm.save().expect("the machine is saved"),
    ))
    .expect("the state comes back as it was saved")
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "boots a machine with the guest module: needs root, KVM and VIRTAX_TRY_KERNEL, VIRTAX_TRY_ROOT and VIRTAX_TRY_ASLEEP"]
async fn a_machine_carried_on_is_told_and_puts_its_clock_and_randomness_right() {
    virtax_program::logs();
    let asleep = Duration::from_secs(wanted("VIRTAX_TRY_ASLEEP").parse().unwrap());
    let machine = Try::new();
    let (vm, mut console) = machine.start(None, false).await;
    loaded(&vm, &mut console).await;
    let generation = GENERATION;
    let first = console.run(&vm, generation, "generation").await;
    let before = seconds(&console.run(&vm, "date +%s", "before").await);

    let _ = vm.pause();
    let state = saved(&vm);
    tokio::task::spawn_blocking(move || drop(vm)).await.unwrap();
    println!(
        "\nvirtax-try: the machine is saved at {before} and gone; carrying it on in {asleep:?}"
    );
    tokio::time::sleep(asleep).await;

    let host = host_seconds();
    let (vm, mut console) = machine.start(Some(state), false).await;
    let told = console.wait(TOLD).await;
    println!("\nvirtax-try: init was told: {told}");
    let after = seconds(&console.run(&vm, "date +%s", "after").await);
    println!("virtax-try: the clock was {before} before, {after} after, the host's {host}");
    assert!(
        after >= host && after <= host + 5,
        "the clock is not the host's"
    );
    assert!(after >= before + asleep.as_secs(), "the clock did not jump");
    let second = console.run(&vm, generation, "generation").await;
    println!("virtax-try: the generation id was {first} and is {second}");
    assert_ne!(
        first.split_whitespace().nth(2),
        second.split_whitespace().nth(2)
    );
    let restored = console
        .run(&vm, "cat /sys/kernel/virtax/restored", "restored")
        .await;
    assert!(restored.ends_with("1 carried"), "{restored}");
    let logged = console
        .run(
            &vm,
            "dmesg | grep -E 'virtax_guest|virtual machine fork' | tr '\\n' '|'",
            "logged",
        )
        .await;
    println!("virtax-try: the kernel logged {logged}");
    assert!(logged.contains("carried 1: clock set"), "{logged}");
    assert!(
        logged.contains("crng reseeded due to virtual machine fork"),
        "{logged}"
    );
    tokio::task::spawn_blocking(move || drop(vm)).await.unwrap();
}

async fn dmesg(vm: &Vm, console: &mut Console) -> String {
    let logged = console
        .run(
            vm,
            "dmesg | grep -E 'virtax_guest|virtual machine fork|NMI' | tr '\\n' '|'",
            "logged",
        )
        .await;
    println!("virtax-try: the kernel logged {logged}");
    logged
}

fn told(console: &Console) -> usize {
    console
        .seen
        .lock()
        .expect("the lock is not poisoned")
        .matches(TOLD)
        .count()
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "boots a machine with the guest module: needs root, KVM and VIRTAX_TRY_KERNEL, VIRTAX_TRY_ROOT and VIRTAX_TRY_ASLEEP"]
async fn a_machine_resumed_after_a_pause_has_the_host_s_clock_and_nothing_more() {
    virtax_program::logs();
    let asleep = Duration::from_secs(wanted("VIRTAX_TRY_ASLEEP").parse().unwrap());
    let machine = Try::new();
    let (vm, mut console) = machine.start(None, false).await;
    loaded(&vm, &mut console).await;
    let generation = GENERATION;
    let first = console.run(&vm, generation, "generation").await;
    let before = seconds(&console.run(&vm, "date +%s", "before").await);

    let _ = vm.pause();
    println!("\nvirtax-try: paused at {before}; resuming in {asleep:?}");
    tokio::time::sleep(asleep).await;
    let host = host_seconds();
    vm.resume().expect("the machine resumes");
    let after = seconds(&console.run(&vm, "date +%s", "after").await);
    println!("virtax-try: the clock was {before} before, {after} after, the host's {host}");
    assert!(
        after >= host && after <= host + 2,
        "the clock is not the host's"
    );
    let second = console.run(&vm, generation, "generation").await;
    assert_eq!(
        first.split_whitespace().nth(2),
        second.split_whitespace().nth(2),
        "a resume changed the generation"
    );
    let restored = console
        .run(&vm, "cat /sys/kernel/virtax/restored", "restored")
        .await;
    assert!(restored.ends_with("0 booted"), "{restored}");
    let logged = dmesg(&vm, &mut console).await;
    assert!(logged.contains("resumed 1: clock set"), "{logged}");
    assert!(!logged.contains("random bytes given"), "{logged}");
    assert!(!logged.contains("virtual machine fork"), "{logged}");
    assert!(
        !logged.contains("NMI received for unknown reason"),
        "{logged}"
    );
    assert_eq!(told(&console), 0, "init was told of a resume");
    tokio::task::spawn_blocking(move || drop(vm)).await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "boots a machine with the guest module: needs root, KVM and VIRTAX_TRY_KERNEL, VIRTAX_TRY_ROOT and VIRTAX_TRY_ASLEEP"]
async fn a_machine_carried_on_paused_and_resumed_is_told_once_with_the_host_s_clock() {
    virtax_program::logs();
    let asleep = Duration::from_secs(wanted("VIRTAX_TRY_ASLEEP").parse().unwrap());
    let machine = Try::new();
    let (vm, mut console) = machine.start(None, false).await;
    loaded(&vm, &mut console).await;
    let before = seconds(&console.run(&vm, "date +%s", "before").await);
    let _ = vm.pause();
    let state = saved(&vm);
    tokio::task::spawn_blocking(move || drop(vm)).await.unwrap();

    let (vm, mut console) = machine.start(Some(state), true).await;
    println!("\nvirtax-try: carried on paused at {before}; resuming in {asleep:?}");
    tokio::time::sleep(asleep).await;
    let host = host_seconds();
    vm.resume().expect("the machine resumes");
    let told_line = console.wait(TOLD).await;
    println!("\nvirtax-try: init was told: {told_line}");
    let after = seconds(&console.run(&vm, "date +%s", "after").await);
    println!("virtax-try: the clock was {before} before, {after} after, the host's {host}");
    assert!(
        after >= host && after <= host + 2,
        "the clock is not the host's"
    );
    let logged = dmesg(&vm, &mut console).await;
    assert!(logged.contains("carried 1: clock set"), "{logged}");
    assert!(!logged.contains("resumed 1:"), "{logged}");
    assert!(
        !logged.contains("NMI received for unknown reason"),
        "{logged}"
    );
    assert_eq!(told(&console), 1, "init was told other than once");
    tokio::task::spawn_blocking(move || drop(vm)).await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "boots a machine with the guest module: needs root, KVM and VIRTAX_TRY_KERNEL, VIRTAX_TRY_ROOT and VIRTAX_TRY_ASLEEP"]
async fn a_machine_prepared_and_restored_runs_on_with_the_host_s_clock_and_is_told_as_a_resume() {
    virtax_program::logs();
    let asleep = Duration::from_secs(wanted("VIRTAX_TRY_ASLEEP").parse().unwrap());
    let machine = Try::new();
    let (vm, mut console) = machine.start(None, false).await;
    loaded(&vm, &mut console).await;
    let before = seconds(&console.run(&vm, "date +%s", "before").await);
    let shape = vm.shape();
    let _ = vm.pause();
    let state = saved(&vm);
    tokio::task::spawn_blocking(move || drop(vm)).await.unwrap();

    let mut other = shape.clone();
    other.reporting = !other.reporting;
    let (wrong, _) = machine.prepare(other.clone()).await;
    let refused = {
        let state = state.clone();
        tokio::task::spawn_blocking(move || wrong.restore(&state, false).err())
            .await
            .unwrap()
    };
    assert!(
        matches!(&refused, Some(NotRestored::NotAsBuilt(prepared)) if *prepared == other),
        "a state of a machine built otherwise is not restored"
    );

    let (prepared, mut console) = machine.prepare(shape).await;
    println!("\nvirtax-try: prepared at {before}; restoring in {asleep:?}");
    tokio::time::sleep(asleep).await;
    let host = host_seconds();
    let started = std::time::Instant::now();
    let vm = tokio::task::spawn_blocking(move || prepared.restore(&state, false).ok())
        .await
        .unwrap()
        .expect("the machine is restored");
    let took = started.elapsed();
    println!("virtax-try: the machine was restored in {took:?}");
    let after = seconds(&console.run(&vm, "date +%s", "after").await);
    println!("virtax-try: the clock was {before} before, {after} after, the host's {host}");
    assert!(
        after >= host && after <= host + 2,
        "the clock is not the host's"
    );
    let logged = dmesg(&vm, &mut console).await;
    assert!(logged.contains("resumed 1: clock set"), "{logged}");
    assert!(!logged.contains("carried"), "{logged}");
    assert_eq!(told(&console), 0, "init was told of a restore");
    assert!(took < Duration::from_millis(50), "restoring took {took:?}");
    tokio::task::spawn_blocking(move || drop(vm)).await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "boots a machine with the guest module: needs root, KVM and VIRTAX_TRY_KERNEL, VIRTAX_TRY_ROOT and VIRTAX_TRY_ASLEEP"]
async fn a_throttled_machine_runs_a_share_of_the_time_and_its_clock_keeps_time() {
    virtax_program::logs();
    let machine = Try::new();
    let (vm, mut console) = machine.start(None, false).await;
    loaded(&vm, &mut console).await;
    let busy = "i=0; end=$(( $(date +%s) + 3 )); while [ $(date +%s) -lt $end ]; do i=$((i + 1)); done; echo $i";
    let count = |line: String| -> u64 {
        line.split_whitespace()
            .nth(2)
            .and_then(|count| count.parse().ok())
            .unwrap_or_else(|| panic!("no count in {line:?}"))
    };
    let free = count(console.run(&vm, busy, "free").await);
    vm.throttle(0.25);
    let before = host_seconds();
    let throttled = count(console.run(&vm, busy, "throttled").await);
    let after = host_seconds();
    vm.throttle(1.0);
    let again = count(console.run(&vm, busy, "again").await);
    println!(
        "virtax-try: busy turns in 3 s: {free} free, {throttled} at a quarter, {again} free again; the throttled run took {} s of the host's",
        after - before
    );
    assert!(
        throttled * 2 < free,
        "a quarter share ran {throttled} turns against {free} free"
    );
    assert!(
        again * 3 > free * 2,
        "free again ran {again} turns against {free}"
    );
    assert!(
        after - before <= 5,
        "the guest's 3 seconds took {} of the host's: its clock kept time",
        after - before
    );
    tokio::task::spawn_blocking(move || drop(vm)).await.unwrap();
}

/// What a machine counts for itself leaves a pause out, and our part inside
/// puts its hour right at the resume: after a pause of VIRTAX_TRY_ASLEEP,
/// the time since it booted has moved by less than a second, and its hour is
/// the host's.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "boots a machine with the guest module: needs root, KVM and VIRTAX_TRY_KERNEL, VIRTAX_TRY_ROOT and VIRTAX_TRY_ASLEEP"]
async fn a_pause_is_left_out_of_what_the_machine_counts_and_its_hour_is_put_right() {
    virtax_program::logs();
    let asleep = Duration::from_secs(wanted("VIRTAX_TRY_ASLEEP").parse().unwrap());
    let machine = Try::new();
    let (vm, mut console) = machine.start(None, false).await;
    loaded(&vm, &mut console).await;
    let uptime = |line: &str| -> f64 {
        line.split_whitespace()
            .nth(2)
            .and_then(|seconds| seconds.parse().ok())
            .unwrap_or_else(|| panic!("no uptime in {line:?}"))
    };
    let before = uptime(
        &console
            .run(&vm, "cut -d' ' -f1 /proc/uptime", "before")
            .await,
    );
    let _ = vm.pause();
    tokio::time::sleep(asleep).await;
    vm.resume().expect("the machine resumes");
    let after = uptime(
        &console
            .run(&vm, "cut -d' ' -f1 /proc/uptime", "after")
            .await,
    );
    let host = host_seconds();
    let hour = seconds(&console.run(&vm, "date +%s", "hour").await);
    println!(
        "virtax-try: paused {asleep:?}: the time since boot went from {before} to {after}; the clock says {hour}, the host {host}"
    );
    assert!(
        after - before < 1.0,
        "the pause is counted in the time since the machine booted"
    );
    assert!(
        hour >= host && hour <= host + 2,
        "the clock is not the host's"
    );
    tokio::task::spawn_blocking(move || drop(vm)).await.unwrap();
}

fn uptime(line: &str) -> f64 {
    line.split_whitespace()
        .nth(2)
        .and_then(|seconds| seconds.parse().ok())
        .unwrap_or_else(|| panic!("no uptime in {line:?}"))
}

/// The time since the machine booted, and its hour against the host's.
async fn counted(vm: &Vm, console: &mut Console, mark: &str) -> (f64, u64, u64) {
    let since = uptime(&console.run(vm, "cut -d' ' -f1 /proc/uptime", mark).await);
    let host = host_seconds();
    let hour = seconds(&console.run(vm, "date +%s", &format!("{mark}-hour")).await);
    (since, hour, host)
}

fn left_out(what: &str, before: f64, (after, hour, host): (f64, u64, u64)) {
    println!(
        "virtax-try: {what}: the time since boot went from {before} to {after}; the clock says {hour}, the host {host}"
    );
    assert!(
        after - before < 2.0,
        "{what}: the pause is counted in the time since the machine booted"
    );
    assert!(
        hour >= host && hour <= host + 2,
        "{what}: the clock is not the host's"
    );
}

/// A machine paused a while and then hibernated carries its clocks as they
/// were at the pause: woken, the time since it booted has moved by what it
/// ran, not by the pause, and its hour is the host's.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "boots a machine with the guest module: needs root, KVM and VIRTAX_TRY_KERNEL, VIRTAX_TRY_ROOT and VIRTAX_TRY_ASLEEP"]
async fn a_pause_before_a_hibernation_is_left_out_of_what_the_woken_machine_counts() {
    virtax_program::logs();
    let asleep = Duration::from_secs(wanted("VIRTAX_TRY_ASLEEP").parse().unwrap());
    let machine = Try::new();
    let (vm, mut console) = machine.start(None, false).await;
    loaded(&vm, &mut console).await;
    let before = uptime(
        &console
            .run(&vm, "cut -d' ' -f1 /proc/uptime", "before")
            .await,
    );
    let _ = vm.pause();
    tokio::time::sleep(asleep).await;
    let state = saved(&vm);
    tokio::task::spawn_blocking(move || drop(vm)).await.unwrap();
    let (vm, mut console) = machine.start(Some(state), false).await;
    console.wait(TOLD).await;
    left_out(
        "paused, hibernated and woken",
        before,
        counted(&vm, &mut console, "woken").await,
    );
    tokio::task::spawn_blocking(move || drop(vm)).await.unwrap();
}

/// A machine paused a while and then captured carries its clocks as they
/// were at the pause into the point: resumed, it counts no pause, and nor
/// does a machine started from the point.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "boots a machine with the guest module: needs root, KVM and VIRTAX_TRY_KERNEL, VIRTAX_TRY_ROOT and VIRTAX_TRY_ASLEEP"]
async fn a_pause_before_a_capture_is_left_out_of_the_point_and_of_the_machine_resumed() {
    virtax_program::logs();
    let asleep = Duration::from_secs(wanted("VIRTAX_TRY_ASLEEP").parse().unwrap());
    let machine = Try::new();
    let (vm, mut console) = machine.start(None, false).await;
    loaded(&vm, &mut console).await;
    let before = uptime(
        &console
            .run(&vm, "cut -d' ' -f1 /proc/uptime", "before")
            .await,
    );
    let _ = vm.pause();
    tokio::time::sleep(asleep).await;
    let state = saved(&vm);
    let point = machine.copy_of_memory();
    vm.resume().expect("the machine resumes");
    left_out(
        "paused, captured and resumed",
        before,
        counted(&vm, &mut console, "resumed").await,
    );
    tokio::task::spawn_blocking(move || drop(vm)).await.unwrap();
    let (vm, mut console) = machine.start_on(point, Some(state), false).await;
    console.wait(TOLD).await;
    left_out(
        "started from the point",
        before,
        counted(&vm, &mut console, "started").await,
    );
    tokio::task::spawn_blocking(move || drop(vm)).await.unwrap();
}

/// A machine paused, captured and then resumed some time after the capture
/// counts none of the pause, whether its kernel keeps time by kvm-clock or by
/// the TSC (on x86-64; arm64's by its counter): the clocks put back at the capture are put back again at the
/// resume, with the TSC and kvm-clock agreeing, so that the guest's
/// clocksource watchdog finds nothing to say.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "boots a machine with the guest module: needs root, KVM and VIRTAX_TRY_KERNEL, VIRTAX_TRY_ROOT and VIRTAX_TRY_ASLEEP"]
async fn a_machine_captured_while_paused_and_resumed_later_counts_none_of_the_pause() {
    virtax_program::logs();
    let asleep = Duration::from_secs(wanted("VIRTAX_TRY_ASLEEP").parse().unwrap());
    let sources: &[(&str, &str)] = if cfg!(target_arch = "x86_64") {
        &[("kvm-clock", ""), ("tsc", "clocksource=tsc")]
    } else {
        &[("arch_sys_counter", "")]
    };
    for &(source, more) in sources {
        let machine = Try::with_arguments(more);
        let (vm, mut console) = machine.start(None, false).await;
        loaded(&vm, &mut console).await;
        let current = console
            .run(
                &vm,
                "cat /sys/devices/system/clocksource/clocksource0/current_clocksource",
                &format!("{source}-source"),
            )
            .await;
        assert!(
            current.ends_with(source),
            "the machine keeps time by {current:?}"
        );
        let before = uptime(
            &console
                .run(
                    &vm,
                    "cut -d' ' -f1 /proc/uptime",
                    &format!("{source}-before"),
                )
                .await,
        );
        let logged = console
            .run(&vm, "dmesg | wc -l", &format!("{source}-logged"))
            .await;
        let logged: usize = logged
            .split_whitespace()
            .nth(2)
            .and_then(|lines| lines.parse().ok())
            .unwrap_or_else(|| panic!("no count in {logged:?}"));
        let _ = vm.pause();
        tokio::time::sleep(asleep).await;
        let _state = saved(&vm);
        tokio::time::sleep(asleep).await;
        vm.resume().expect("the machine resumes");
        left_out(
            &format!("on {source}, paused, captured and resumed {asleep:?} later"),
            before,
            counted(&vm, &mut console, &format!("{source}-resumed")).await,
        );
        tokio::time::sleep(Duration::from_secs(3)).await;
        let said = console
            .run(
                &vm,
                &format!(
                    "dmesg | tail -n +{} | grep -iE 'clocksource|tsc|unstable|skew|sched_clock' | tr '\\n' '|'",
                    logged + 1
                ),
                &format!("{source}-watchdog"),
            )
            .await;
        let said = said.splitn(3, ' ').nth(2).unwrap_or_default();
        println!("virtax-try: on {source}, the kernel said after the pause: {said:?}");
        assert!(
            said.is_empty(),
            "on {source}, the guest saw its clocks disagree after the pause: {said}"
        );
        tokio::task::spawn_blocking(move || drop(vm)).await.unwrap();
    }
}
