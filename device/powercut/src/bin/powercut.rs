//! One fsync, every power failure.
//!
//! A program that says "saved" has to be right about it whenever the power
//! goes. `powercut` runs one in a machine whose disk is a `fickle` one, a
//! program on the worker, and stops at each flush while it is under way:
//! there every write since the last flush may or may not be on the medium. It
//! captures the machine there, disk, flush and all, and starts a fork for
//! each way the power can leave the disk. Each fork loses its power, starts
//! again, and is asked whether its data is whole and whether what the program
//! promised is there. The machine itself goes on to its next flush.
//!
//! With `--live` a flush also ends in an error, in forks that go on running:
//! the program is told no, does what it does then, and only after it is done
//! does its power go.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::Context;
use clap::{Parser, ValueEnum};
use tokio::sync::Semaphore;
use tokio::sync::mpsc::{UnboundedReceiver, unbounded_channel};
use tokio::task::JoinSet;
use virtax::{Client, DiskId, PointId};
use virtax_powercut::ends;
use virtax_powercut::lab::{Guest, Lab, Told};
use virtax_powercut::report::{How, Outcome, Report, Stage};

/// How long the program under test is given to come to its next flush, or to
/// its end.
const PATIENCE: Duration = Duration::from_secs(120);
/// The name of its command, by which a fork is asked for it.
const WORK: &str = "work";

#[derive(Parser)]
#[command(name = "powercut", about = "One fsync, every power failure", version)]
struct Arguments {
    /// The scenario: a directory with setup.sh, work.sh and check.sh, and
    /// prepare.sh when its machines need more than their disk has.
    scenario: PathBuf,
    /// The disk its machines boot from a copy of: one with what the scenario
    /// needs.
    #[arg(long)]
    base: String,
    /// A variable for the scenario's scripts.
    #[arg(long = "env", value_name = "NAME=VALUE")]
    env: Vec<String>,
    /// The most power cuts tried at one flush: every one there is when there
    /// are no more than this.
    #[arg(long, default_value_t = 64)]
    most: usize,
    /// How many forks run at once.
    #[arg(long, default_value_t = 12)]
    at_once: usize,
    /// How a disk is looked at after its power went.
    #[arg(long, value_enum, default_value = "reboot")]
    how: Look,
    /// Also ends each flush in an error, in forks that go on running.
    #[arg(long)]
    live: bool,
    /// Where all of it is written, as JSON.
    #[arg(long)]
    json: Option<PathBuf>,
    /// The worker this runs on, in a cluster of several: its machines are put
    /// there, where their disks can be spoken to.
    #[arg(long)]
    on: Option<String>,
    #[arg(long, default_value_t = 1)]
    cpus: u32,
    /// The machines' memory, in MiB.
    #[arg(long, default_value_t = 256)]
    memory: u64,
}

#[derive(Clone, Copy, PartialEq, Eq, ValueEnum)]
enum Look {
    /// The fork itself starts again, on the disk the power cut left it.
    Reboot,
    /// The disk is put in a fork of a machine that is up already: the same
    /// disk, without the wait for a start.
    Carry,
    /// Both, and whether they say the same.
    Both,
}

struct Scenario {
    /// What every machine of it needs on its own boot disk, if anything.
    prepare: String,
    setup: String,
    work: String,
    check: String,
}

impl Scenario {
    fn read(place: &Path, env: &[String]) -> anyhow::Result<Self> {
        let mut given = String::new();
        for pair in env {
            let (name, value) = pair
                .split_once('=')
                .with_context(|| format!("--env takes NAME=VALUE, not {pair}"))?;
            given.push_str(&format!(
                "export {name}='{}'\n",
                value.replace('\'', r"'\''")
            ));
        }
        let script = |name: &str| {
            let path = place.join(name);
            std::fs::read_to_string(&path)
                .map(|script| format!("{given}{script}"))
                .with_context(|| format!("cannot read {}", path.display()))
        };
        Ok(Self {
            prepare: match place.join("prepare.sh").exists() {
                true => script("prepare.sh")?,
                false => String::new(),
            },
            setup: script("setup.sh")?,
            work: script("work.sh")?,
            check: script("check.sh")?,
        })
    }
}

/// What every end is tried with.
struct Bench {
    lab: Lab,
    scenario: Scenario,
    /// The boot the original is in: a fork that is still in it has not
    /// started again.
    boot: String,
    /// A machine that is up and has not looked at its disk.
    checker: Option<PointId>,
    turns: Arc<Semaphore>,
}

/// A flush under way, or the program's end, as it is tried.
struct Moment {
    point: PointId,
    said: String,
    dump: PathBuf,
}

impl Bench {
    async fn reboot(&self, moment: &Moment, left: &str) -> anyhow::Result<Outcome> {
        let _turn = self.turns.acquire().await?;
        let began = Instant::now();
        let fork = self.lab.fork(&moment.point).await?;
        let forked = began.elapsed();
        let ran = fork
            .cut(left, &self.boot, &self.scenario.check, &moment.said)
            .await;
        let took = began.elapsed();
        fork.remove().await?;
        Ok(Outcome::new(How::Reboot, left, ran?, "", forked, took))
    }

    async fn carry(&self, moment: &Moment, left: &str) -> anyhow::Result<Outcome> {
        let checker = self.checker.as_ref().context("there is no checker")?;
        let _turn = self.turns.acquire().await?;
        let began = Instant::now();
        let fork = self.lab.fork(checker).await?;
        let forked = began.elapsed();
        fork.tell(&format!("wear {} {left}", moment.dump.display()))
            .await?;
        let ran = fork.run(&self.scenario.check, &moment.said).await;
        let took = began.elapsed();
        fork.remove().await?;
        Ok(Outcome::new(How::Carry, left, ran?, "", forked, took))
    }

    /// The flush ends in an error and the machine goes on: the program does
    /// what it does then, and once it is done the power goes.
    async fn live(&self, moment: &Moment, end: &str) -> anyhow::Result<Outcome> {
        let _turn = self.turns.acquire().await?;
        let began = Instant::now();
        let fork = self.lab.fork(&moment.point).await?;
        let forked = began.elapsed();
        let (tell, mut told) = unbounded_channel();
        fork.join(WORK, tell).await?;
        fork.tell("hold nothing").await?;
        fork.tell(&format!("go {end}")).await?;
        let mut said = moment.said.clone();
        let code = tokio::time::timeout(PATIENCE, async {
            while let Some(next) = told.recv().await {
                match next {
                    Told::Wrote(line) => {
                        said.push_str(&line);
                        said.push('\n');
                    }
                    Told::Ended(code) => return code,
                }
            }
            None
        })
        .await
        .context("the program did not end after its flush failed")?;
        let after = format!(
            "it ended with {}, and said last: {}",
            code.map_or("a signal".to_owned(), |code| code.to_string()),
            said.lines().last().unwrap_or("nothing").trim()
        );
        let ran = fork
            .cut("none", &self.boot, &self.scenario.check, &said)
            .await;
        let took = began.elapsed();
        fork.remove().await?;
        let how = if end == "lost" { How::Lost } else { How::Error };
        Ok(Outcome::new(how, "none", ran?, &after, forked, took))
    }
}

/// Waits for the next flush under way, or for the program's end; what it said
/// is added to `said`. Whether it is a flush.
async fn next(
    guest: &Guest,
    told: &mut UnboundedReceiver<Told>,
    said: &mut String,
    ended: &mut Option<Option<i32>>,
) -> anyhow::Result<bool> {
    let since = Instant::now();
    let mut last = None;
    loop {
        while let Ok(next) = told.try_recv() {
            match next {
                Told::Wrote(line) => {
                    said.push_str(&line);
                    said.push('\n');
                }
                Told::Ended(code) => *ended = Some(code),
            }
        }
        let state = guest.tell("state").await?;
        let count = |name: &str| state[name].as_u64().unwrap_or(0);
        let now = (count("written"), count("flushes_under_way"));
        // A flush others still write past is looked at once they are done.
        if now.1 > 0 && last == Some(now) {
            return Ok(true);
        }
        if now.1 == 0 && ended.is_some() && last == Some(now) {
            return Ok(false);
        }
        last = Some(now);
        anyhow::ensure!(
            since.elapsed() < PATIENCE,
            "the program neither flushes nor ends"
        );
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

#[tokio::main]
async fn main() -> anyhow::Result<std::process::ExitCode> {
    let arguments = Arguments::parse();
    let lab = Lab::new(
        Client::from_env().await?,
        arguments.cpus,
        arguments.memory,
        arguments.on.clone(),
    );
    let done = tokio::select! {
        done = explore(&arguments, &lab) => done,
        _ = stopped() => Err(anyhow::anyhow!("stopped before it was done")),
    };
    lab.sweep().await;
    Ok(match done? {
        0 => std::process::ExitCode::SUCCESS,
        _ => std::process::ExitCode::FAILURE,
    })
}

/// Told to stop, by a key or by a signal.
async fn stopped() {
    use tokio::signal::unix::{SignalKind, signal};
    let Ok(mut terminated) = signal(SignalKind::terminate()) else {
        return std::future::pending().await;
    };
    tokio::select! {
        _ = tokio::signal::ctrl_c() => {}
        _ = terminated.recv() => {}
    }
}

/// Tries every end of every flush of the scenario; how many found something
/// wrong.
async fn explore(arguments: &Arguments, lab: &Lab) -> anyhow::Result<usize> {
    let scenario = Scenario::read(&arguments.scenario, &arguments.env)?;
    let base: DiskId = arguments.base.as_str().into();
    let carries = arguments.how != Look::Reboot;
    let began = Instant::now();

    let checker = async {
        if !carries {
            return Ok(None);
        }
        let checker = lab.boot(&base, "powercut checker").await?;
        // Nothing of its own new disk stays in its memory.
        checker
            .run(
                &format!(
                    "(\n:\n{}\n) || exit 1\nsync\nblockdev --flushbufs /dev/vdb",
                    scenario.prepare
                ),
                "",
            )
            .await?
            .well("readying the checker")?;
        let (point, _) = checker.point().await?;
        lab.client.point(&point).ready().await?;
        checker.remove().await?;
        anyhow::Ok(Some(point))
    };
    let original = async {
        let guest = lab.boot(&base, "powercut").await?;
        // Its boot disk is no part of the test, and loses nothing.
        guest
            .run(
                &format!(
                    "(\n:\n{}\n) || exit 1\n(\n:\n{}\n) || exit 1\nsync",
                    scenario.prepare, scenario.setup
                ),
                "",
            )
            .await?
            .well("the scenario's setup")?;
        let boot = guest.boot_id().await?;
        anyhow::Ok((guest, boot))
    };
    let (checker, (guest, boot)) = tokio::try_join!(checker, original)?;
    let bench = Arc::new(Bench {
        lab: lab.clone(),
        scenario,
        boot,
        checker,
        turns: Arc::new(Semaphore::new(arguments.at_once.max(1))),
    });

    let mut report = Report::new(&arguments.scenario, &arguments.env);
    report.began(began.elapsed());
    let (tell, mut told) = unbounded_channel();
    guest.tell("hold flushes").await?;
    guest.start(WORK, &bench.scenario.work, tell).await?;

    let (mut said, mut ended) = (String::new(), None);
    let mut stages = JoinSet::new();
    for number in 1.. {
        let flush = next(&guest, &mut told, &mut said, &mut ended).await?;
        let writes = guest.tell("writes").await?;
        let writes: Vec<(u64, u64)> = serde_json::from_value(writes)?;
        let dump = std::env::temp_dir().join(format!("powercut-{}-{number}", guest.id));
        if carries {
            guest.tell(&format!("dump {}", dump.display())).await?;
        }
        let (point, held) = guest.point().await?;
        if flush {
            guest.tell("go").await?;
        }
        let moment = Arc::new(Moment {
            point,
            said: said.clone(),
            dump,
        });
        stages.spawn(stage(
            bench.clone(),
            moment,
            Stage::new(number, flush, writes, &said, held),
            arguments.most,
            arguments.how,
            arguments.live && flush,
        ));
        if !flush {
            break;
        }
        while let Some(done) = stages.try_join_next() {
            report.add(done??);
        }
    }
    let removed = guest.remove();
    while let Some(done) = stages.join_next().await {
        report.add(done??);
    }
    removed.await?;
    if let Some(checker) = &bench.checker {
        lab.forget(checker).await?;
    }
    report.end(ended.flatten(), &said);
    if let Some(path) = &arguments.json {
        std::fs::write(path, report.json()?)
            .with_context(|| format!("cannot write {}", path.display()))?;
    }
    Ok(report.wrong())
}

/// Tries every end of one moment.
async fn stage(
    bench: Arc<Bench>,
    moment: Arc<Moment>,
    mut stage: Stage,
    most: usize,
    how: Look,
    live: bool,
) -> anyhow::Result<Stage> {
    let began = Instant::now();
    let mut tried = JoinSet::new();
    let lefts = ends::of(stage.writes.len(), most);
    let mut order = 0;
    for left in lefts {
        for look in [Look::Reboot, Look::Carry] {
            if how != look && how != Look::Both {
                continue;
            }
            let (bench, moment, left) = (bench.clone(), moment.clone(), left.clone());
            let place = order;
            order += 1;
            tried.spawn(async move {
                let done = match look {
                    Look::Carry => bench.carry(&moment, &left).await,
                    _ => bench.reboot(&moment, &left).await,
                };
                (place, done.with_context(|| format!("with {left} left")))
            });
        }
    }
    if live {
        for end in ["error", "lost"] {
            let (bench, moment) = (bench.clone(), moment.clone());
            let place = order;
            order += 1;
            tried.spawn(async move {
                let done = bench.live(&moment, end).await;
                (
                    place,
                    done.with_context(|| format!("with the flush's {end}")),
                )
            });
        }
    }
    let mut outcomes = Vec::new();
    while let Some(done) = tried.join_next().await {
        let (place, outcome) = done?;
        outcomes.push((place, outcome?));
    }
    outcomes.sort_by_key(|(place, _)| *place);
    stage.outcomes = outcomes.into_iter().map(|(_, outcome)| outcome).collect();
    stage.took = began.elapsed();
    bench.lab.forget(&moment.point).await?;
    let _ = std::fs::remove_file(&moment.dump);
    Ok(stage)
}
