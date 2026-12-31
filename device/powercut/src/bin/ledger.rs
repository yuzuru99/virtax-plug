//! Every request is answered once, whatever happens to its machine.
//!
//! A machine writes and reads its disk with many requests under way at once,
//! each answered after a time of its own, so that they end in another order
//! than they came. Meanwhile it is captured at random moments and forked, and
//! so are its forks. Every machine keeps account of its requests, and its
//! disk's program does too: at the end the two are held against each other.
//! A request that was lost never ends; one answered twice, or in the wrong
//! machine, is found in the counts, in what was read back, or by the
//! machine's own driver.
//!
//! With `--moves` one machine is not forked but moved, between two workers,
//! again and again while it runs, and the same account is kept.

use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::Context;
use clap::Parser;
use tokio::sync::mpsc::{UnboundedReceiver, unbounded_channel};
use tokio::task::JoinSet;
use virtax::{Client, DiskId};
use virtax_powercut::lab::{Guest, Lab, Told, stopped};

const WORK: &str = "ledger";
const BLOCK: u64 = 4096;
const SCRIPT: &str = include_str!("../../scenarios/ledger.py");
/// How long a machine is given to end its account: one that takes longer has
/// a request that is not answered.
const PATIENCE: Duration = Duration::from_secs(300);
/// How long its first request is waited for.
const BEGUN: Duration = Duration::from_secs(30);

#[derive(Parser)]
#[command(name = "ledger", about = "Every request is answered once", version)]
struct Arguments {
    /// The disk its machines boot from a copy of: one with python3.
    #[arg(long)]
    base: String,
    /// How many requests each line of machines makes.
    #[arg(long, default_value_t = 60_000)]
    requests: u64,
    /// How many are under way at once.
    #[arg(long, default_value_t = 32)]
    threads: u64,
    #[arg(long, default_value_t = 60)]
    forks: usize,
    /// How many forks deep.
    #[arg(long, default_value_t = 4)]
    deep: usize,
    /// How many machines run at once.
    #[arg(long, default_value_t = 12)]
    at_once: usize,
    /// How long a request takes, in milliseconds: some time between these.
    #[arg(long, num_args = 2, default_values_t = [0, 15])]
    delay: Vec<u64>,
    /// What is decided at random is the same for the same seed.
    #[arg(long, default_value_t = 1)]
    seed: u64,
    /// The worker this runs on, in a cluster of several: its machines are put
    /// there, where their disks can be spoken to.
    #[arg(long)]
    on: Option<String>,
    /// Moves one machine this many times between two workers instead, the
    /// first of them this one.
    #[arg(long, value_name = "TIMES", requires = "between")]
    moves: Option<usize>,
    #[arg(long, num_args = 2, value_names = ["HERE", "THERE"])]
    between: Option<Vec<String>>,
}

/// A machine that keeps its account, on its own.
#[derive(Clone)]
struct Line {
    guest: Guest,
    deep: usize,
    /// How many bytes its disk had read and written when it began: those a
    /// fork has from its original are the original's.
    from: u64,
}

/// What a machine's account came to.
struct Account {
    deep: usize,
    requests: u64,
    wrong: Vec<String>,
}

struct Dice(u64);

impl Dice {
    fn below(&mut self, most: u64) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0 % most.max(1)
    }
}

/// The disk's own counts.
async fn counts(guest: &Guest) -> anyhow::Result<[u64; 3]> {
    let state = guest.tell("state").await?;
    Ok(["written_bytes", "read_bytes", "under_way"].map(|name| state[name].as_u64().unwrap_or(0)))
}

/// Waits for the account of `line`, and holds it against the disk's.
async fn settle(
    line: Line,
    mut told: UnboundedReceiver<Told>,
    before: [u64; 3],
) -> anyhow::Result<Account> {
    let mut wrong = Vec::new();
    let mut said = None;
    let ended = tokio::time::timeout(PATIENCE, async {
        while let Some(next) = told.recv().await {
            match next {
                Told::Wrote(line) => match line.strip_prefix("wrote ") {
                    Some(_) => said = Some(line),
                    None if line == "began" => {}
                    None => wrong.push(line),
                },
                Told::Ended(code) => return code,
            }
        }
        None
    })
    .await;
    match ended {
        Err(_) => wrong.push("a request is not answered".into()),
        Ok(Some(0)) => {}
        Ok(code) => wrong.push(format!("the account ended with {code:?}")),
    }
    let [wrote, read, miss] = said
        .as_deref()
        .map(|said| {
            let words: Vec<u64> = said
                .split(' ')
                .filter_map(|word| word.parse().ok())
                .collect();
            [0, 1, 2].map(|at| words.get(at).copied().unwrap_or(0))
        })
        .unwrap_or_default();
    if miss > 0 {
        wrong.push(format!("{miss} blocks were not as written"));
    }
    let [written, reads, open] = counts(&line.guest).await?;
    if written - before[0] != wrote * BLOCK {
        wrong.push(format!(
            "the machine wrote {} bytes, and its disk {}",
            wrote * BLOCK,
            written - before[0]
        ));
    }
    if reads - before[1] != read * BLOCK {
        wrong.push(format!(
            "the machine read {} bytes, and its disk {}",
            read * BLOCK,
            reads - before[1]
        ));
    }
    if open > 0 {
        wrong.push(format!("the disk still has {open} requests"));
    }
    let kernel = line
        .guest
        .run(
            "dmesg | grep -iE 'not a head|virtio.*(error|broken)|hung task|I/O error' | head -3",
            "",
        )
        .await?;
    wrong.extend(
        kernel
            .wrote
            .lines()
            .map(|line| format!("its kernel said: {line}")),
    );
    line.guest.remove().await?;
    Ok(Account {
        deep: line.deep,
        requests: (written + reads - line.from) / BLOCK,
        wrong,
    })
}

#[tokio::main]
async fn main() -> anyhow::Result<std::process::ExitCode> {
    let arguments = Arguments::parse();
    let here = arguments
        .between
        .as_ref()
        .and_then(|workers| workers.first());
    let on = here.or(arguments.on.as_ref()).cloned();
    let lab = Lab::new(Client::from_env().await?, 1, 256, on)?;
    let done = tokio::select! {
        done = run(&arguments, &lab) => done,
        _ = stopped() => Err(anyhow::anyhow!("stopped before it was done")),
    };
    lab.sweep().await;
    Ok(match done? {
        0 => std::process::ExitCode::SUCCESS,
        _ => std::process::ExitCode::FAILURE,
    })
}

/// A machine that has the script and a disk that takes its time, and the
/// disk's counts so far.
async fn ready(arguments: &Arguments, lab: &Lab) -> anyhow::Result<(Guest, [u64; 3], String)> {
    let base: DiskId = arguments.base.as_str().into();
    let guest = lab.boot(&base, "ledger").await?;
    guest
        .run(
            &format!("cat > /root/ledger.py <<'PY'\n{SCRIPT}\nPY\nsync"),
            "",
        )
        .await?
        .well("putting the script there")?;
    let before = counts(&guest).await?;
    guest
        .tell(&format!(
            "delay {} {}",
            arguments.delay[0], arguments.delay[1]
        ))
        .await?;
    let command = format!(
        "python3 /root/ledger.py {} {}",
        arguments.requests, arguments.threads
    );
    Ok((guest, before, command))
}

/// Starts a machine that keeps its account, with nothing before it.
async fn first(
    arguments: &Arguments,
    lab: &Lab,
) -> anyhow::Result<(Line, UnboundedReceiver<Told>, [u64; 3])> {
    let (guest, before, command) = ready(arguments, lab).await?;
    let (tell, told) = unbounded_channel();
    guest.start(WORK, &command, tell).await?;
    // Until its first request it is like one that is done: a slow host takes
    // a while to get there.
    let since = Instant::now();
    while counts(&guest).await?[2] == 0 && since.elapsed() < BEGUN {
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    let line = Line {
        guest,
        deep: 0,
        from: before[0] + before[1],
    };
    Ok((line, told, before))
}

async fn run(arguments: &Arguments, lab: &Lab) -> anyhow::Result<usize> {
    match (arguments.moves, arguments.between.as_deref()) {
        (Some(moves), Some([here, there])) => moved(arguments, lab, moves, here, there).await,
        _ => keep(arguments, lab).await,
    }
}

/// Moves a machine between `here` and `there` while it keeps its account.
/// The disk's program is asked only while it is here, where its socket is.
async fn moved(
    arguments: &Arguments,
    lab: &Lab,
    moves: usize,
    here: &str,
    there: &str,
) -> anyhow::Result<usize> {
    let (guest, before, command) = ready(arguments, lab).await?;
    // A call into a machine breaks when it moves: what the account comes to
    // is read from a file.
    const SAID: &str = "/root/ledger.out";
    guest
        .run(&format!("nohup {command} > {SAID} 2>&1 & sleep 0.3"), "")
        .await?
        .well("starting the account")?;
    let began = Instant::now();
    let mut dice = Dice(arguments.seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1);
    let (mut under, mut looked) = (0, 0);
    // It ends here, so an odd number of moves is made even.
    let moves = moves.next_multiple_of(2);
    for turn in 0..moves {
        tokio::time::sleep(Duration::from_micros(dice.below(500_000))).await;
        if turn % 2 == 0 {
            under += counts(&guest).await?[2];
            looked += 1;
        }
        guest
            .move_to(if turn % 2 == 0 { there } else { here })
            .await?;
    }
    let took = began.elapsed();
    let (tell, told) = unbounded_channel();
    let since = Instant::now();
    while since.elapsed() < PATIENCE {
        let said = guest.run(&format!("cat {SAID}"), "").await?.wrote;
        if said.contains("wrote ") {
            for line in said.lines() {
                let _ = tell.send(Told::Wrote(line.to_owned()));
            }
            let _ = tell.send(Told::Ended(Some(0)));
            break;
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    let line = Line {
        guest,
        deep: 0,
        from: before[0] + before[1],
    };
    let account = settle(line, told, before).await?;
    println!(
        "{moves} moves between {here} and {there} in {:.1} s, with {:.0} requests under way at one",
        took.as_secs_f64(),
        under as f64 / f64::from(looked.max(1))
    );
    println!("{} requests were made and answered", account.requests);
    println!("{} wrong", account.wrong.len());
    for what in account.wrong.iter().take(20) {
        println!("  {what}");
    }
    Ok(account.wrong.len())
}

async fn keep(arguments: &Arguments, lab: &Lab) -> anyhow::Result<usize> {
    let began = Instant::now();
    let mut dice = Dice(arguments.seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1);
    let turns = Arc::new(tokio::sync::Semaphore::new(arguments.at_once.max(1)));
    let mut accounts = JoinSet::new();
    let mut lines: Vec<(Line, [u64; 3])> = Vec::new();
    let (mut open, mut holds, mut families) = (Vec::new(), Vec::new(), 0);
    let mut done = Vec::new();
    while open.len() < arguments.forks {
        // As many at once as were asked for: the next begins as one ends.
        let turn = turns.clone().acquire_owned().await?;
        while let Some(account) = accounts.try_join_next() {
            done.push(account??);
        }
        let (line, told, before) = if lines.is_empty() {
            families += 1;
            first(arguments, lab).await?
        } else {
            tokio::time::sleep(Duration::from_micros(dice.below(150_000))).await;
            let at = dice.below(lines.len() as u64) as usize;
            let (of, before) = lines[at].clone();
            // One that is done has nothing under way, and is no moment to
            // fork.
            let under = counts(&of.guest).await.map_or(0, |[_, _, under]| under);
            if under == 0 {
                lines.remove(at);
                continue;
            }
            let Ok((point, held)) = of.guest.point().await else {
                lines.remove(at);
                continue;
            };
            let fork = lab.fork(&point).await?;
            lab.forget(&point).await?;
            open.push(under);
            holds.push(held);
            let [wrote, read, _] = counts(&fork).await?;
            let (tell, told) = unbounded_channel();
            fork.join(WORK, tell)
                .await
                .context("joining the account of a fork")?;
            let line = Line {
                guest: fork,
                deep: of.deep + 1,
                from: wrote + read,
            };
            (line, told, before)
        };
        if line.deep < arguments.deep {
            lines.push((line.clone(), before));
        }
        accounts.spawn(async move {
            let account = settle(line, told, before).await;
            drop(turn);
            account
        });
    }
    while let Some(account) = accounts.join_next().await {
        done.push(account??);
    }

    let requests: u64 = done.iter().map(|account| account.requests).sum();
    let wrong: Vec<&str> = done
        .iter()
        .flat_map(|account| account.wrong.iter().map(String::as_str))
        .collect();
    holds.sort_unstable();
    let ms = |part: usize| {
        holds
            .get((holds.len() * part / 100).min(holds.len().saturating_sub(1)))
            .map_or(0.0, |held| held.as_secs_f64() * 1e3)
    };
    println!(
        "{} machines of {families} families, up to {} forks deep, in {:.1} s",
        done.len(),
        done.iter().map(|account| account.deep).max().unwrap_or(0),
        began.elapsed().as_secs_f64()
    );
    println!(
        "{requests} requests were made and answered; {} of them were under way in a capture, {} at most in one",
        open.iter().sum::<u64>(),
        open.iter().max().copied().unwrap_or(0)
    );
    println!(
        "a machine was held for {:.1} ms ({:.1} ms at worst in 99 of 100)",
        ms(50),
        ms(99)
    );
    println!("{} wrong", wrong.len());
    for what in wrong.iter().take(20) {
        println!("  {what}");
    }
    Ok(wrong.len())
}
