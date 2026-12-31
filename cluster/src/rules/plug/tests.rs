use super::*;
use crate::proto::{self, change::Change};
use crate::rules::{can, raisable, raise};
use crate::state::members::with_members;
use crate::state::{ControlApplied, ControlApplies, ControlBuild, ControlBuilds, State};

const fn up_to(to: u32) -> Applies {
    Applies { from: 5, to }
}

/// A cluster at `rules` of the control node ctl-0 and the worker w-1, whose
/// builds apply up to these.
fn cluster(rules: u32, control: u32, worker: u32) -> State {
    let mut member = proto::Member {
        node: Some(proto::Learner {
            kind: Some(proto::learner::Kind::Worker(proto::Worker {
                name: String::from("w-1"),
                ..Default::default()
            })),
        }),
        applies: Some(up_to(worker)),
        ..Default::default()
    };
    member.set_health(proto::Health::Alive);
    let mut state = with_members(
        proto::State {
            rules,
            ..Default::default()
        },
        vec![member],
    );
    let name = String::from("ctl-0");
    let _ = state.put::<ControlApplies>(ControlApplied::new(name.clone(), up_to(control)));
    let _ = state.put::<ControlBuilds>(ControlBuild::new(name, String::from("b")));
    state
}

fn to(state: &State) -> Option<u32> {
    raisable(state, &[String::from("ctl-0")])
}

fn raised(state: &mut State, to: u32) -> bool {
    let raise = proto::Change {
        change: Some(Change::RaiseRules(proto::RaiseRules {
            to,
            ..Default::default()
        })),
    };
    matches!(
        crate::apply::apply_to(state, raise),
        crate::apply::Outcome::Done(_)
    )
}

#[test]
fn this_build_has_both_parts() {
    assert!(served_number(crate::APPLIES.to));
    assert!(crate::rules::fifth_number(own(crate::APPLIES.to)));
}

#[test]
fn a_build_applies_rules_only_when_it_knows_both_parts() {
    for (applies, rules, expected) in [
        (up_to(1015), 15, true),
        (up_to(1015), 1015, true),
        (up_to(1015), 1014, true),
        (up_to(1015), 16, false),
        (up_to(1015), 1016, false),
        (up_to(1015), 4, false),
        (up_to(1015), 1004, false),
        (up_to(1015), 2015, false),
        (up_to(15), 1015, false),
        (up_to(16), 1015, false),
        (up_to(16), 15, true),
    ] {
        assert_eq!(covers(applies, rules), expected, "{applies:?} at {rules}");
        assert_eq!(can(Some(applies), rules), expected);
    }
}

#[test]
fn a_cluster_has_served_devices_once_every_node_has_plug() {
    let ours = crate::APPLIES.to;
    let stock = own(ours);
    assert_eq!(to(&cluster(stock, ours, stock)), None);
    assert_eq!(to(&cluster(stock, stock, ours)), None);
    assert_eq!(to(&cluster(stock - 1, ours, stock)), Some(stock));
    assert_eq!(to(&cluster(stock, ours, ours)), Some(ours));
    let waits = raise(&cluster(stock, ours, stock), &[String::from("ctl-0")]).expect("one waits");
    assert_eq!(waits.to, ours);
    assert_eq!(waits.waits_for.len(), 1);
    assert_eq!(waits.waits_for[0].node, "w-1");
}

#[test]
fn either_part_is_raised_without_the_other_and_none_is_lowered() {
    let ours = crate::APPLIES.to;
    let stock = own(ours);
    let mut state = cluster(stock - 1, ours, ours - 1);
    assert_eq!(to(&state), Some(ours - 1));
    assert!(raised(&mut state, ours - 1));
    assert!(served(&state));
    assert_eq!(crate::rules_of(&state), ours - 1);

    let mut state = cluster(ours - 1, ours, ours);
    assert!(
        !raised(&mut state, stock),
        "Plug's part would be taken back"
    );
    assert_eq!(to(&state), Some(ours));
    assert!(raised(&mut state, ours));
    assert_eq!(crate::rules_of(&state), ours);
    assert!(!raised(&mut state, ours));

    let mut state = cluster(stock, ours, ours);
    assert!(
        !raised(&mut state, ours - 1),
        "Virtax's part would be lowered"
    );
}

/// A release of Virtax that adds rules adds a question to `rules.rs` that
/// compares a number with theirs: taken over as it is, it would find Plug's
/// thousand past any of them.
#[test]
fn every_question_about_virtaxs_rules_leaves_plugs_part_out() {
    let text = include_str!("../../rules.rs");
    let compared: Vec<&str> = text
        .lines()
        .map(str::trim)
        .filter(|line| !line.starts_with("//"))
        .filter(|line| line.starts_with("rules") && line.contains(">="))
        .collect();
    assert_eq!(compared, [""; 0], "ask it of plug::own(rules)");
    let asked = text.matches("_number(rules: u32) -> bool {").count();
    assert_eq!(text.matches("plug::own(rules)").count(), asked);
    assert!(asked > 10);
}
