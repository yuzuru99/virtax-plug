//! What was found, as it is said on the terminal and written as JSON.

use std::collections::BTreeMap;
use std::io::IsTerminal;
use std::path::Path;
use std::time::{Duration, Instant};

use serde_json::json;

use crate::lab::Ran;

/// How an end was tried.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum How {
    /// The power went and the machine started again.
    Reboot,
    /// The power went and the disk was put in another machine.
    Carry,
    /// The flush failed, the machine went on, and then the power went.
    Error,
    /// As that, with what the disk's cache held gone.
    Lost,
}

impl How {
    fn name(self) -> &'static str {
        match self {
            Self::Reboot => "reboot",
            Self::Carry => "carry",
            Self::Error => "flush failed",
            Self::Lost => "flush failed, cache lost",
        }
    }
}

/// What was found on the disk, as the check's code says.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Found {
    /// All of it is as it should be: 0.
    Whole,
    /// It is sound, and something the program said was done is not there: 2.
    Lost,
    /// It is damaged: anything else.
    Broken,
}

impl Found {
    /// How it is drawn.
    fn mark(self) -> &'static str {
        match self {
            Self::Whole => "·",
            Self::Lost => "o",
            Self::Broken => "#",
        }
    }

    fn color(self) -> &'static str {
        match self {
            Self::Whole => "32",
            Self::Lost => "1;33",
            Self::Broken => "1;31",
        }
    }

    fn name(self) -> &'static str {
        match self {
            Self::Whole => "whole",
            Self::Lost => "lost",
            Self::Broken => "broken",
        }
    }
}

pub struct Outcome {
    pub how: How,
    pub left: String,
    pub found: Found,
    /// The last thing its check said.
    pub why: String,
    /// What the program did after its flush failed.
    pub after: String,
    pub forked: Duration,
    pub took: Duration,
}

impl Outcome {
    pub fn new(
        how: How,
        left: &str,
        ran: Ran,
        after: &str,
        forked: Duration,
        took: Duration,
    ) -> Self {
        Self {
            how,
            left: left.to_owned(),
            found: match ran.code {
                Some(0) => Found::Whole,
                Some(2) => Found::Lost,
                _ => Found::Broken,
            },
            why: ran.last(),
            after: after.to_owned(),
            forked,
            took,
        }
    }
}

pub struct Stage {
    pub number: usize,
    /// Whether it is a flush under way, or the program's end.
    pub flush: bool,
    pub writes: Vec<(u64, u64)>,
    pub said: String,
    pub held: Duration,
    pub outcomes: Vec<Outcome>,
    pub took: Duration,
}

impl Stage {
    pub fn new(
        number: usize,
        flush: bool,
        writes: Vec<(u64, u64)>,
        said: &str,
        held: Duration,
    ) -> Self {
        Self {
            number,
            flush,
            writes,
            said: said.to_owned(),
            held,
            outcomes: Vec::new(),
            took: Duration::ZERO,
        }
    }

    fn cuts(&self, how: How) -> impl Iterator<Item = &Outcome> {
        self.outcomes
            .iter()
            .filter(move |outcome| outcome.how == how)
    }

    /// Both ways of looking at the same disk, where both were tried: how
    /// many, and how many say the same.
    fn agreed(&self) -> (usize, usize) {
        let carried: BTreeMap<&str, Found> = self
            .cuts(How::Carry)
            .map(|outcome| (outcome.left.as_str(), outcome.found))
            .collect();
        let both: Vec<bool> = self
            .cuts(How::Reboot)
            .filter_map(|outcome| Some(*carried.get(outcome.left.as_str())? == outcome.found))
            .collect();
        (both.len(), both.iter().filter(|same| **same).count())
    }
}

/// So many of a thing, in words.
fn some(count: usize, thing: &str) -> String {
    match count {
        1 => format!("1 {thing}"),
        _ => format!("{count} {thing}s"),
    }
}

pub struct Report {
    scenario: String,
    env: Vec<String>,
    stages: Vec<Stage>,
    /// The next stage to say, so that they are said in order.
    next: usize,
    since: Instant,
    colors: bool,
    ended: Option<i32>,
    said: String,
    took: Duration,
}

impl Report {
    pub fn new(scenario: &Path, env: &[String]) -> Self {
        Self {
            scenario: scenario.file_name().map_or_else(
                || "scenario".into(),
                |name| name.to_string_lossy().into_owned(),
            ),
            env: env.to_vec(),
            stages: Vec::new(),
            next: 1,
            since: Instant::now(),
            colors: std::io::stdout().is_terminal(),
            ended: None,
            said: String::new(),
            took: Duration::ZERO,
        }
    }

    fn paint(&self, color: &str, words: &str) -> String {
        match self.colors {
            true => format!("\x1b[{color}m{words}\x1b[0m"),
            false => words.to_owned(),
        }
    }

    pub fn began(&mut self, readied: Duration) {
        println!(
            "{}  {}  ready in {:.1} s\n",
            self.paint("1", &self.scenario),
            self.env.join(" "),
            readied.as_secs_f64()
        );
        self.since = Instant::now();
    }

    pub fn add(&mut self, stage: Stage) {
        self.stages.push(stage);
        self.stages.sort_by_key(|stage| stage.number);
        while let Some(stage) = self.stages.iter().find(|stage| stage.number == self.next) {
            self.say(stage);
            self.next += 1;
        }
    }

    fn say(&self, stage: &Stage) {
        let what = match stage.flush {
            true => format!("flush {}", stage.number),
            false => "after its end".to_owned(),
        };
        let bytes: u64 = stage.writes.iter().map(|(_, size)| size).sum();
        println!(
            "{}  {} not certain ({} KiB), the machine held for {:.1} ms",
            self.paint("1", &what),
            some(stage.writes.len(), "write"),
            bytes / 1024,
            stage.held.as_secs_f64() * 1e3
        );
        for how in [How::Reboot, How::Carry] {
            let cuts: Vec<&Outcome> = stage.cuts(how).collect();
            if cuts.is_empty() {
                continue;
            }
            for row in cuts.chunks(64) {
                let row: String = row
                    .iter()
                    .map(|outcome| self.paint(outcome.found.color(), outcome.found.mark()))
                    .collect();
                println!("  {row}");
            }
            println!(
                "  {} ({}), {}",
                some(cuts.len(), "power cut"),
                how.name(),
                self.tally(cuts.iter().copied())
            );
            let mut reasons: BTreeMap<&str, (usize, &str)> = BTreeMap::new();
            for outcome in cuts.iter().filter(|outcome| outcome.found != Found::Whole) {
                let reason = reasons
                    .entry(outcome.why.as_str())
                    .or_insert((0, outcome.left.as_str()));
                reason.0 += 1;
            }
            for (why, (count, left)) in reasons {
                println!("    {count:>4} x  {why}   (such as {left})");
            }
        }
        let (both, same) = stage.agreed();
        if both > 0 {
            println!("  both ways of looking say the same of {same} of {both}");
        }
        for outcome in stage
            .outcomes
            .iter()
            .filter(|outcome| matches!(outcome.how, How::Error | How::Lost))
        {
            println!(
                "  {}: {}\n    then the power went: {}",
                outcome.how.name(),
                outcome.after,
                self.paint(outcome.found.color(), &outcome.why)
            );
        }
        println!();
    }

    fn outcomes(&self) -> impl Iterator<Item = &Outcome> {
        self.stages.iter().flat_map(|stage| &stage.outcomes)
    }

    /// How many ends found something wrong.
    pub fn wrong(&self) -> usize {
        self.outcomes()
            .filter(|outcome| outcome.found != Found::Whole)
            .count()
    }

    /// How many of `outcomes` are broken, and how many lost something.
    fn tally<'a>(&self, outcomes: impl Iterator<Item = &'a Outcome>) -> String {
        let (mut broken, mut lost) = (0, 0);
        for outcome in outcomes {
            match outcome.found {
                Found::Whole => {}
                Found::Lost => lost += 1,
                Found::Broken => broken += 1,
            }
        }
        let count = |number: usize, found: Found| {
            let color = match number {
                0 => Found::Whole.color(),
                _ => found.color(),
            };
            self.paint(color, &format!("{number} {}", found.name()))
        };
        format!(
            "{}, {}",
            count(broken, Found::Broken),
            count(lost, Found::Lost)
        )
    }

    pub fn end(&mut self, ended: Option<i32>, said: &str) {
        self.took = self.since.elapsed();
        self.ended = ended;
        said.clone_into(&mut self.said);
        let count = self.outcomes().count();
        let mut forked: Vec<Duration> = self.outcomes().map(|outcome| outcome.forked).collect();
        forked.sort_unstable();
        let at = |part: usize| {
            forked
                .get((forked.len() * part / 100).min(forked.len().saturating_sub(1)))
                .map_or(0.0, |took| took.as_secs_f64() * 1e3)
        };
        println!(
            "{count} ends in {:.1} s ({:.0} a minute), {}; a fork is up in {:.0} ms ({:.0} ms at worst in 99 of 100)",
            self.took.as_secs_f64(),
            count as f64 * 60.0 / self.took.as_secs_f64().max(0.001),
            self.tally(self.outcomes()),
            at(50),
            at(99),
        );
    }

    pub fn json(&self) -> anyhow::Result<String> {
        let stages: Vec<_> = self
            .stages
            .iter()
            .map(|stage| {
                json!({
                    "number": stage.number,
                    "flush": stage.flush,
                    "writes": stage.writes,
                    "said": stage.said,
                    "held_ms": stage.held.as_secs_f64() * 1e3,
                    "took_ms": stage.took.as_secs_f64() * 1e3,
                    "ends": stage.outcomes.iter().map(|outcome| json!({
                        "how": outcome.how.name(),
                        "left": outcome.left,
                        "found": outcome.found.name(),
                        "why": outcome.why,
                        "after": outcome.after,
                        "forked_ms": outcome.forked.as_secs_f64() * 1e3,
                        "took_ms": outcome.took.as_secs_f64() * 1e3,
                    })).collect::<Vec<_>>(),
                })
            })
            .collect();
        Ok(serde_json::to_string_pretty(&json!({
            "scenario": self.scenario,
            "env": self.env,
            "ended": self.ended,
            "said": self.said,
            "took_s": self.took.as_secs_f64(),
            "ends": self.outcomes().count(),
            "wrong": self.wrong(),
            "stages": stages,
        }))?)
    }
}
