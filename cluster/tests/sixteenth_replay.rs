//! One log at the sixteenth rules, then a raise to the sixteenth: applied by
//! a build of the sixteenth rules (0.1.28's) and by this one. Below the raise
//! the two must leave the same outcome and the same state after every change,
//! and at the raise the build of the fifteenth holds, as a node of it would.
//!
//! The log is a seed's log at the fifteenth rules (`generator::generated`),
//! kept as bytes, a change a line, in sixteenth-replay/seed-N.log, so that
//! the build of the fifteenth reads the very log this one made. What that
//! build came to on it is in sixteenth-replay/seed-N.rules-15, written by the
//! commit sixteenth-replay/written-by names (sixteenth-replay/make BASE).
//!
//! A change to the generator changes the log: it is written again by this
//! test with VIRTAX_WRITE_SIXTEENTH_REPLAY set (a change that reads as the
//! one kept keeps its bytes, as maps are written in no fixed order), and the
//! chain of the fifteenth again by `make`. A piece of the sixteenth rules
//! that adds a field to a change sets it here, as a newer node sets it below
//! the sixteenth, and clears it in `without_sixteenth_fields`.

#![allow(deprecated, reason = "tests build and read agreed states whole")]
#![allow(
    dead_code,
    reason = "the generator and the adapter are shared with same_state, which uses the rest of them"
)]

#[path = "same_state/adapter.rs"]
mod adapter;
#[path = "same_state/canonical.rs"]
mod canonical;
#[path = "same_state/generator.rs"]
mod generator;
#[path = "ninth_replay/run.rs"]
mod run;

use prost::Message;
use std::path::PathBuf;
use virtax_cluster::proto;
use virtax_cluster::proto::change::Change;
use virtax_machine::proto as model;

const SEEDS: [u64; 2] = [3, 6];
const STEPS: usize = 300;
const WRITE: &str = "VIRTAX_WRITE_SIXTEENTH_REPLAY";
/// The generator's control nodes: what the raise names as its leader's
/// configuration.
const CONTROLS: [&str; 2] = ["ctl-0", "ctl-1"];
fn here() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/sixteenth-replay")
}

fn change(change: Change) -> proto::Change {
    proto::Change {
        change: Some(change),
    }
}

/// The seed's log at the fifteenth rules, each node it names then found
/// alive and saying a build of the sixteenth (a control node of itself, as
/// it does), as a raise needs; and where its raise to the sixteenth is: its
/// last change, naming the generator's control nodes. The sixteenth rules
/// add no field to any change.
fn made(seed: u64) -> (Vec<proto::Change>, usize) {
    let mut log: Vec<proto::Change> = generator::generated(seed, STEPS, 15);
    let mut named: Vec<String> = Vec::new();
    for change in &log {
        let node = match &change.change {
            Some(Change::Join(join)) => &join.name,
            Some(Change::Built(built)) => &built.node,
            _ => continue,
        };
        if !named.contains(node) {
            named.push(node.clone());
        }
    }
    for node in named {
        log.push(change(Change::Health(proto::FoundHealth {
            node: node.clone(),
            found: proto::Found::Alive as i32,
        })));
        log.push(change(Change::Built(proto::Built {
            of_itself: CONTROLS.contains(&node.as_str()),
            node,
            build: String::from("build16"),
            applies: Some(proto::Applies { from: 5, to: 16 }),
            size: None,
        })));
    }
    let raised = log.len();
    log.push(change(Change::RaiseRules(proto::RaiseRules {
        to: 16,
        judged: Vec::new(),
        controls: CONTROLS.iter().map(|name| String::from(*name)).collect(),
    })));
    (log, raised)
}

fn kept_log(seed: u64) -> Vec<Vec<u8>> {
    let path = here().join(format!("seed-{seed}.log"));
    std::fs::read_to_string(&path)
        .unwrap_or_else(|_| panic!("{} is there", path.display()))
        .lines()
        .map(run::unhex)
        .collect()
}

fn starts() -> String {
    SEEDS
        .iter()
        .map(|seed| format!("{seed} {}\n", run::hex(&generator::start(15, *seed))))
        .collect()
}

#[test]
fn the_kept_log_is_the_one_the_generator_makes() {
    let writing = std::env::var_os(WRITE).is_some();
    if writing {
        std::fs::write(here().join("starts"), starts()).expect("the starts are written");
    } else {
        assert_eq!(
            std::fs::read_to_string(here().join("starts")).expect("the starts are kept"),
            starts(),
            "the generator makes other starts than the ones kept: write them again with {WRITE} set"
        );
    }
    for seed in SEEDS {
        let (made, _) = made(seed);
        if writing {
            let kept = std::fs::read_to_string(here().join(format!("seed-{seed}.log")))
                .map(|kept| kept.lines().map(run::unhex).collect::<Vec<_>>())
                .unwrap_or_default();
            let unchanged = |at: usize, change: &proto::Change| {
                kept.get(at).filter(|bytes| {
                    proto::Change::decode(bytes.as_slice()).is_ok_and(|kept| kept == *change)
                })
            };
            let lines: String = made
                .iter()
                .enumerate()
                .map(|(at, change)| {
                    let bytes = unchanged(at, change)
                        .cloned()
                        .unwrap_or_else(|| change.encode_to_vec());
                    run::hex(&bytes) + "\n"
                })
                .collect();
            std::fs::write(here().join(format!("seed-{seed}.log")), lines)
                .expect("the log is written");
            continue;
        }
        let kept: Vec<proto::Change> = kept_log(seed)
            .iter()
            .map(|bytes| proto::Change::decode(bytes.as_slice()).expect("a kept change reads"))
            .collect();
        let at = made.iter().zip(&kept).position(|(made, kept)| made != kept);
        assert!(
            at.is_none() && made.len() == kept.len(),
            "seed {seed}: the generator makes another log than the one kept (change {at:?}): write it again with {WRITE} set, then the chain of the fifteenth with sixteenth-replay/make"
        );
    }
}

#[test]
fn below_the_raise_a_build_of_the_fifteenth_leaves_what_this_one_leaves_and_holds_at_the_raise() {
    let pool = canonical::descriptors();
    let shape = canonical::Shape::of(&pool);
    for seed in SEEDS {
        let (_, raised) = made(seed);
        let log = kept_log(seed);
        let mut raise = None;
        let sixteenth = run::run(
            &shape,
            &generator::start(15, seed),
            &log,
            |at, outcome, state| {
                if at == raised {
                    raise = Some((
                        matches!(outcome, virtax_cluster::apply::Outcome::Done(_)),
                        virtax_cluster::rules::sixteenth(state),
                    ));
                }
            },
        );
        assert_eq!(
            sixteenth.held, None,
            "seed {seed}: this build applies the sixteenth rules"
        );
        assert_eq!(
            raise,
            Some((true, true)),
            "seed {seed}: this build takes the raise, and is at the sixteenth rules"
        );
        let path = here().join(format!("seed-{seed}.rules-15"));
        let fifteenth = std::fs::read_to_string(&path)
            .unwrap_or_else(|_| panic!("{} is there", path.display()));
        let (marks, held): (Vec<&str>, Vec<&str>) = fifteenth
            .lines()
            .partition(|line| !line.starts_with("held at "));
        assert_eq!(
            held,
            [format!(
                "held at {raised}: a raise to rules 16, past the rules 15 this build applies"
            )],
            "seed {seed}: the build of the fifteenth holds at the raise and nowhere else"
        );
        assert_eq!(marks.len(), raised, "seed {seed}");
        if let Some(at) = (0..raised).find(|at| sixteenth.marks[*at] != marks[*at]) {
            panic!(
                "seed {seed}: change {at} of {raised} before the raise leaves another state or outcome than the build of the fifteenth left ({} here, {} there): {:?}",
                sixteenth.marks[at],
                marks[at],
                proto::Change::decode(log[at].as_slice()).expect("it reads")
            );
        }
    }
}

/// The sixteenth raise has no step of its own: it changes the rules and
/// nothing else of the state. From it on, what each worker has given counts
/// the machines that still run there while they are wanted stopped or
/// hibernated, which below it counted nowhere.
#[test]
fn at_the_raise_only_the_rules_change_and_a_machine_still_leaving_counts_after_it() {
    use prost_reflect::{DynamicMessage, ReflectMessage};
    use virtax_cluster::state::Machines;
    let pool = canonical::descriptors();
    let shape = canonical::Shape::of(&pool);
    let state_kind = pool
        .get_message_by_name("virtax.cluster.State")
        .expect("the state's descriptor");
    let workers = ["w1", "w2", "w3"];
    let mut counted_anew = 0;
    for seed in SEEDS {
        let (_, raised) = made(seed);
        let log = kept_log(seed);
        let (mut before, mut after) = (None, None);
        run::run(&shape, &generator::start(15, seed), &log, |at, _, state| {
            let whole = canonical::canonical(&shape, &adapter::whole(state));
            let given: Vec<u64> = workers
                .iter()
                .map(|worker| virtax_cluster::apply::memory_given(state, worker))
                .collect();
            if at + 1 == raised {
                before = Some((whole, given));
            } else if at == raised {
                let leaving: u64 = state
                    .table::<Machines>()
                    .in_order()
                    .filter(|machine| {
                        let up = |phase: model::Phase| {
                            matches!(phase, model::Phase::Running | model::Phase::Paused)
                        };
                        machine.on.is_some() && up(machine.phase()) && !up(machine.wanted())
                    })
                    .count() as u64;
                counted_anew += leaving;
                // Whether a worker has given more than its whole memory now:
                // said, as the run finds it, and not required either way.
                for worker in workers {
                    let total = state
                        .table::<virtax_cluster::state::Members>()
                        .get(&String::from(worker))
                        .and_then(|member| member.memory_total);
                    let given = virtax_cluster::apply::memory_given(state, worker);
                    eprintln!(
                        "seed {seed}: {worker} has given {given} of a total of {total:?}: over it: {}",
                        total.is_some_and(|total| given > total)
                    );
                }
                after = Some((whole, given));
            }
        });
        let (before, given_before) = before.expect("before the raise");
        let (after, given_after) = after.expect("after it");
        let before = DynamicMessage::decode(state_kind.clone(), before.as_slice()).expect("reads");
        let after = DynamicMessage::decode(state_kind.clone(), after.as_slice()).expect("reads");
        let changed: Vec<String> = before
            .descriptor()
            .fields()
            .filter(|field| before.get_field(field) != after.get_field(field))
            .map(|field| field.name().to_owned())
            .collect();
        assert_eq!(
            changed,
            ["rules"],
            "seed {seed}: the raise changed {changed:?}"
        );
        assert!(
            given_before
                .iter()
                .zip(&given_after)
                .all(|(before, after)| after >= before),
            "seed {seed}: no worker has given less after the raise: {given_before:?} then {given_after:?}"
        );
        eprintln!("seed {seed}: given {given_before:?} then {given_after:?}");
    }
    eprintln!("machines still leaving at the raise, counted from it on: {counted_anew}");
    assert!(
        counted_anew > 0,
        "the log leaves no machine still running while wanted stopped or hibernated at the raise: the raise test proves nothing"
    );
}
