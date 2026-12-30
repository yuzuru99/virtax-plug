//! The machines the ends are tried in, each with a `fickle` disk of its own.

use std::os::unix::fs::DirBuilderExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use anyhow::{Context, bail};
use serde_json::Value;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::UnixStream;
use tokio::sync::mpsc::UnboundedSender;
use tokio_stream::StreamExt;
use virtax::{
    Arrival, Bytes, Client, DiskId, Ended, Exec, MachineHandle, MachineId, PointId, RemoveDisks,
    Served, Size, Written,
};

/// The disk under test, by its name in the machine and by its program's.
const DISK: &str = "odd";
const PROGRAM: &str = "fickle";
/// The label of everything a run makes, with the run's own value: what a run
/// that ends before it is done takes away again.
const RUN: &str = "powercut-run";
/// How long a machine is given to come back after its power went.
const BACK: Duration = Duration::from_secs(60);

#[derive(Clone)]
pub struct Lab {
    pub client: Client,
    pub size: Size,
    /// The worker its machines are on: this one, whose disks' programs it
    /// speaks to. Where the cluster puts them, unless given.
    on: Option<String>,
    run: String,
    /// Where the run puts what goes from one disk's program to another.
    place: PathBuf,
}

/// A machine, and the way to its disk's program.
#[derive(Clone)]
pub struct Guest {
    pub client: Client,
    pub id: MachineId,
    run: String,
}

/// How a command in a machine ended, and what it wrote.
#[derive(Debug, Clone)]
pub struct Ran {
    pub code: Option<i32>,
    pub wrote: String,
    /// What ended it, when it did not end by itself.
    pub signal: Option<String>,
}

impl Ran {
    pub fn well(self, what: &str) -> anyhow::Result<String> {
        match self.code {
            Some(0) => Ok(self.wrote),
            Some(code) => bail!("{what} ended with {code}: {}", self.wrote.trim()),
            None => bail!(
                "{what} was ended by {}: {}",
                self.signal.as_deref().unwrap_or("something"),
                self.wrote.trim()
            ),
        }
    }

    /// Whether it ran in another boot than `old`, as its first line says,
    /// which is taken off.
    fn new_boot(&mut self, old: &str) -> bool {
        let Some((now, rest)) = self.wrote.split_once('\n') else {
            return false;
        };
        if now.len() != old.len() || now == old {
            return false;
        }
        self.wrote = rest.to_owned();
        true
    }

    /// The last thing it said.
    pub fn last(&self) -> String {
        self.wrote
            .lines()
            .rev()
            .map(str::trim)
            .find(|line| !line.is_empty())
            .unwrap_or("nothing said")
            .to_owned()
    }
}

fn arrived(arrival: Arrival) -> anyhow::Result<MachineId> {
    match arrival {
        Arrival::Arrived(machine) => Ok(machine.id),
        other => bail!("the machine did not start: {other:?}"),
    }
}

impl Lab {
    pub fn new(client: Client, cpus: u32, mib: u64, on: Option<String>) -> anyhow::Result<Self> {
        let since = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH)?;
        let run = format!("{}-{}", std::process::id(), since.as_millis());
        let place = std::env::temp_dir().join(format!("powercut-{run}"));
        std::fs::DirBuilder::new()
            .mode(0o700)
            .create(&place)
            .with_context(|| format!("cannot make {}", place.display()))?;
        Ok(Self {
            client,
            size: Size::new(cpus, Bytes::from(mib << 20)),
            on,
            run,
            place,
        })
    }

    pub fn place(&self) -> &Path {
        &self.place
    }

    fn guest(&self, id: MachineId) -> Guest {
        Guest {
            client: self.client.clone(),
            id,
            run: self.run.clone(),
        }
    }

    /// Takes away whatever is still there of the run, and says what it could
    /// not.
    pub async fn sweep(&self) {
        if let Err(error) = std::fs::remove_dir_all(&self.place) {
            eprintln!("{} is left: {error}", self.place.display());
        }
        if let Err(error) = self.take_away().await {
            eprintln!(
                "something of this run is left, with the label {RUN}={}: {error:#}",
                self.run
            );
        }
    }

    async fn take_away(&self) -> anyhow::Result<()> {
        let mut left = Ok(());
        let mut gone = tokio::task::JoinSet::new();
        let machines = self.client.machines().list();
        for machine in machines.label(RUN, &self.run).await? {
            let guest = self.guest(machine.id);
            gone.spawn(async move { guest.remove().await });
        }
        while let Some(gone) = gone.join_next().await {
            left = left.and(gone?);
        }
        let points = self.client.points().list();
        for point in points.label(RUN, &self.run).await? {
            left = left.and(self.forget(&point.id).await);
        }
        // A copy to boot from whose machine was not made.
        let disks = self.client.disks().list();
        for disk in disks.label(RUN, &self.run).await? {
            let removed = self.client.disk(&disk.id).remove().await;
            left = left.and(removed.map(drop).map_err(anyhow::Error::from));
        }
        left
    }

    /// A machine that boots from a copy of `base`, with a new disk.
    pub async fn boot(&self, base: &DiskId, name: &str) -> anyhow::Result<Guest> {
        let copy = self.client.disk(base).copy().label(RUN, &self.run);
        let boot = copy.wait().await?;
        let mut machine = self
            .client
            .machines()
            .create_oci(&boot.id, self.size)
            .name(name)
            .label(RUN, &self.run)
            .command(["sleep"])
            .args(["infinity"])
            .served(Served::new(DISK, PROGRAM));
        if let Some(on) = &self.on {
            machine = machine.on(on.as_str());
        }
        Ok(self.guest(arrived(machine.wait().await?)?))
    }

    /// A machine that goes on from `point`, in the middle of what it did.
    pub async fn fork(&self, point: &PointId) -> anyhow::Result<Guest> {
        let boot = self.client.point(point).boot_disk().await?;
        let mut machine = self
            .client
            .machines()
            .create_from_point(point, &boot.id)
            .label(RUN, &self.run)
            .served(Served::new(DISK, PROGRAM));
        if let Some(on) = &self.on {
            machine = machine.on(on.as_str());
        }
        Ok(self.guest(arrived(machine.wait().await?)?))
    }

    /// Takes a point away, and the disks it kept.
    pub async fn forget(&self, point: &PointId) -> anyhow::Result<()> {
        self.client.point(point).remove().await?;
        Ok(())
    }
}

impl Guest {
    fn machine(&self) -> MachineHandle {
        self.client.machine(&self.id)
    }

    fn socket(&self) -> PathBuf {
        PathBuf::from(format!(
            "/run/virtax/devices/{PROGRAM}/{}.{DISK}.sock",
            self.id
        ))
    }

    /// Tells the disk something, and gives what it answers.
    pub async fn tell(&self, line: &str) -> anyhow::Result<Value> {
        let path = self.socket();
        let mut stream = UnixStream::connect(&path).await.with_context(|| {
            format!(
                "cannot reach the disk at {}: this runs as root on the machine's worker",
                path.display()
            )
        })?;
        stream.write_all(format!("{line}\n").as_bytes()).await?;
        let mut answer = String::new();
        BufReader::new(&mut stream).read_line(&mut answer).await?;
        let answer: Value = serde_json::from_str(&answer)
            .with_context(|| format!("the disk answered {line} with {answer:?}"))?;
        if let Some(wrong) = answer.get("wrong") {
            bail!("the disk was told {line}: {wrong}");
        }
        Ok(answer)
    }

    /// Captures the machine, and waits until it goes on: the point, and how
    /// long the machine was held for it, as its disk saw it.
    pub async fn point(&self) -> anyhow::Result<(PointId, Duration)> {
        let held = |state: &Value| state["held"].as_u64().unwrap_or(0);
        let before = held(&self.tell("state").await?);
        let point = self.machine().capture().label(RUN, &self.run).await?.id;
        let since = Instant::now();
        loop {
            let state = self.tell("state").await?;
            if held(&state) > before {
                let held = state["held_ms"].as_f64().unwrap_or(0.0);
                return Ok((point, Duration::from_secs_f64(held / 1e3)));
            }
            anyhow::ensure!(since.elapsed() < BACK, "the machine was not captured");
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    }

    /// Runs a shell script and waits for its end.
    pub async fn run(&self, script: &str, said: &str) -> anyhow::Result<Ran> {
        let exec = Exec::new(["sh", "-c", script])
            .env("SAID", said)
            .env(
                "PATH",
                "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin",
            )
            .env("HOME", "/root");
        let mut written = self.machine().exec(exec, tokio_stream::empty()).await?;
        let mut wrote = Vec::new();
        while let Some(next) = written.next().await {
            match next? {
                Written::Output(bytes) | Written::Errors(bytes) => wrote.extend(bytes),
                Written::Exited(ended) => {
                    return Ok(Ran {
                        code: code(&ended),
                        wrote: String::from_utf8_lossy(&wrote).into_owned(),
                        signal: match ended {
                            Ended::Signal(signal) => Some(signal),
                            Ended::Code(_) => None,
                        },
                    });
                }
                _ => {}
            }
        }
        bail!("the machine went before the command ended")
    }

    /// Starts `script` under `name`, by which a fork of the machine is asked
    /// for the same command. What it writes is told as it comes, then how it
    /// ended.
    pub async fn start(
        &self,
        name: &str,
        script: &str,
        tell: UnboundedSender<Told>,
    ) -> anyhow::Result<()> {
        let exec = Exec::new(["sh", "-c", script])
            .env(
                "PATH",
                "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin",
            )
            .env("HOME", "/root")
            .name(name)
            .keep();
        let written = self.machine().exec(exec, tokio_stream::pending()).await?;
        tokio::spawn(listen(written, tell));
        Ok(())
    }

    /// Goes on hearing, in this fork, the command its original started.
    pub async fn join(&self, name: &str, tell: UnboundedSender<Told>) -> anyhow::Result<()> {
        let written = self.machine().join(name, tokio_stream::pending()).await?;
        tokio::spawn(listen(written, tell));
        Ok(())
    }

    pub async fn boot_id(&self) -> anyhow::Result<String> {
        Ok(self
            .run("cat /proc/sys/kernel/random/boot_id", "")
            .await?
            .well("reading the boot's id")?
            .trim()
            .to_owned())
    }

    /// The power goes: the disk keeps what `left` says, and the machine
    /// starts again with nothing of what it had in memory. Its new kernel
    /// then runs `check`.
    pub async fn cut(
        &self,
        left: &str,
        boot: &str,
        check: &str,
        said: &str,
    ) -> anyhow::Result<Ran> {
        self.tell(&format!("cut {left}")).await?;
        let gone = self.clone();
        // It never answers: its kernel is gone before it could.
        let gone = tokio::spawn(async move {
            let _ = gone.run("echo b > /proc/sysrq-trigger", "").await;
        });
        // Its first line says which boot it runs in: none until the machine's
        // own files are there, and the old one until the machine is gone.
        let check = format!(
            "now=$(cat /proc/sys/kernel/random/boot_id)\necho \"$now\"\n[ \"$now\" != {boot} ] || exit 1\n{check}"
        );
        let since = Instant::now();
        let ran = loop {
            if let Ok(Ok(mut ran)) = tokio::time::timeout(BACK, self.run(&check, said)).await
                && ran.new_boot(boot)
            {
                break ran;
            }
            anyhow::ensure!(since.elapsed() < BACK, "the machine did not come back");
            tokio::time::sleep(Duration::from_millis(20)).await;
        };
        gone.abort();
        Ok(ran)
    }

    /// Moves the machine to the worker `to` while it runs, and waits until it
    /// runs there.
    pub async fn move_to(&self, to: &str) -> anyhow::Result<()> {
        arrived(self.machine().move_().to(to).wait().await?)?;
        Ok(())
    }

    /// Ends the machine, and its disk with it.
    pub async fn remove(&self) -> anyhow::Result<()> {
        // One that ended already, or never started, is only removed.
        let _ = self.machine().stop().force().wait().await;
        self.machine().remove().disks(RemoveDisks::All).await?;
        Ok(())
    }
}

/// What a command that goes on tells.
#[derive(Debug)]
pub enum Told {
    Wrote(String),
    Ended(Option<i32>),
}

/// Told to stop, by a key or by a signal.
pub async fn stopped() {
    use tokio::signal::unix::{SignalKind, signal};
    let Ok(mut terminated) = signal(SignalKind::terminate()) else {
        return std::future::pending().await;
    };
    tokio::select! {
        _ = tokio::signal::ctrl_c() => {}
        _ = terminated.recv() => {}
    }
}

fn code(ended: &Ended) -> Option<i32> {
    match ended {
        Ended::Code(code) => Some(*code),
        Ended::Signal(_) => None,
    }
}

async fn listen(
    mut written: impl tokio_stream::Stream<Item = Result<Written, virtax::Error>> + Unpin,
    tell: UnboundedSender<Told>,
) {
    let mut line = Vec::new();
    while let Some(next) = written.next().await {
        match next {
            Ok(Written::Output(bytes) | Written::Errors(bytes)) => {
                for byte in bytes {
                    if byte == b'\n' {
                        let whole = String::from_utf8_lossy(&line).into_owned();
                        line.clear();
                        if tell.send(Told::Wrote(whole)).is_err() {
                            return;
                        }
                    } else {
                        line.push(byte);
                    }
                }
            }
            Ok(Written::Exited(ended)) => {
                let _ = tell.send(Told::Ended(code(&ended)));
                return;
            }
            Ok(_) => {}
            Err(_) => break,
        }
    }
    let _ = tell.send(Told::Ended(None));
}
