//! A device a program on the worker serves, once the rules have Plug's part:
//! its machine goes only where the program is.

use super::*;
use crate::rules::plug::{PLUG, own};

/// The newest of Virtax's own rules this build applies, with Plug's part.
const PLUGGED: u32 = crate::APPLIES.to;

/// A worker that has these device programs.
fn worker_with(state: &mut State, name: &str, programs: &[&str]) {
    worker(state, name, X86);
    done::<proto::Noted>(&apply_to(
        state,
        change(Change::HasSaid(proto::HasSaid {
            node: String::from(name),
            has: Some(Has {
                architecture: X86,
                interrupt_controllers: Vec::new(),
                device_programs: programs.iter().map(|program| (*program).into()).collect(),
            }),
        })),
    ));
}

fn served(name: &str, by: &str) -> proto::NewDevice {
    proto::NewDevice {
        kind: Some(proto::new_device::Kind::Served(model::ServedDevice {
            name: name.into(),
            by: by.into(),
        })),
    }
}

fn made(state: &mut State, id: &str, devices: Vec<proto::NewDevice>, on: &str) -> Outcome {
    let disk = format!("dsk-{id}");
    image_disk(state, &disk, Some(X86));
    apply_to(
        state,
        change(Change::CreateMachine(proto::CreateMachine {
            id: String::from(id),
            start: Some(model::Start {
                from: Some(model::start::From::Oci(Box::new(model::FromOci {
                    interrupt_controller: None,
                    disk,
                    size: size(),
                    inside: None,
                }))),
            }),
            devices,
            on: String::from(on),
            ..Default::default()
        })),
    )
}

fn runs(state: &mut State, machine: &str, on: &str) {
    done::<proto::Placed>(&apply_to(
        state,
        change(Change::Reported(proto::Reported {
            reported: Some(proto::reported::Reported::Transition(proto::Transition {
                machine: String::from(machine),
                to: Phase::Running as i32,
                on: String::from(on),
            })),
            ..Default::default()
        })),
    ));
}

fn moved(state: &mut State, machine: &str, to: &str) -> Outcome {
    apply_to(
        state,
        change(Change::MoveMachine(proto::MoveMachine {
            machine: String::from(machine),
            to: String::from(to),
            ..Default::default()
        })),
    )
}

/// The programs a machine's worker lacks, as its refusal names them.
fn programs(lacks: &[Lacking]) -> Vec<String> {
    lacks
        .iter()
        .filter_map(|lacking| match lacking.key.as_ref()? {
            lacking::Key::DeviceProgram(program) => Some(program.needs.clone()),
            _ => None,
        })
        .collect()
}

#[test]
fn without_plugs_part_no_machine_has_a_served_device() {
    let mut state = at(own(PLUGGED));
    worker_with(&mut state, "w-1", &["odd"]);
    refused(&made(&mut state, "m-1", vec![served("disk", "odd")], ""));
    let mut state = at(PLUGGED);
    worker_with(&mut state, "w-1", &["odd"]);
    done::<proto::Placed>(&made(&mut state, "m-1", vec![served("disk", "odd")], ""));
}

#[test]
fn a_served_device_has_a_name_that_is_no_path() {
    let mut state = at(PLUGGED);
    worker_with(&mut state, "w-1", &["odd"]);
    let long = "a".repeat(64);
    for (number, name) in ["", ".", "..", "../../storage/link", "a/b", "a b", &long]
        .into_iter()
        .enumerate()
    {
        let devices = vec![served(name, "odd")];
        refused(&made(&mut state, &format!("m-{number}"), devices, ""));
    }
    for (number, name) in ["disk", "disk-0", "Disk_0", &long[1..]]
        .into_iter()
        .enumerate()
    {
        let devices = vec![served(name, "odd")];
        done::<proto::Placed>(&made(&mut state, &format!("n-{number}"), devices, ""));
    }
}

#[test]
fn without_plugs_part_the_state_has_no_device_program() {
    for (rules, kept) in [(14, 0), (own(PLUGGED), 0), (14 + PLUG, 1), (PLUGGED, 1)] {
        let mut state = at(rules);
        worker_with(&mut state, "w-1", &["odd"]);
        let members = state.table::<crate::state::Members>();
        let has = members.get(&String::from("w-1")).unwrap().has.clone();
        assert_eq!(has.unwrap().device_programs.len(), kept, "rules {rules}");
    }
}

#[test]
fn a_machine_is_placed_where_every_program_of_its_devices_is() {
    let mut state = at(PLUGGED);
    worker_with(&mut state, "w-none", &[]);
    worker_with(&mut state, "w-one", &["odd"]);
    worker_with(&mut state, "w-both", &["even", "odd"]);
    let both = || vec![served("a", "odd"), served("b", "even"), served("c", "odd")];
    for number in 0..3 {
        let placed: proto::Placed = done(&made(&mut state, &format!("m-{number}"), both(), ""));
        assert_eq!(placed.on.as_deref(), Some("w-both"));
    }

    let (words, detail) = why(&made(&mut state, "m-named", both(), "w-one"));
    assert_eq!(
        words,
        "w-one does not have what serves the machine's devices: the program even"
    );
    assert_eq!(programs(&detail.lacks), ["even"]);

    let (words, _) = why(&made(&mut state, "m-other", vec![served("a", "new")], ""));
    assert_eq!(
        words,
        "no worker that takes machines has what serves the machine's devices: the program new"
    );
}

#[test]
fn a_machine_moves_only_to_a_worker_that_has_its_programs() {
    let mut state = at(PLUGGED);
    worker_with(&mut state, "w-1", &["odd"]);
    worker_with(&mut state, "w-2", &[]);
    worker_with(&mut state, "w-3", &["odd"]);
    let placed: proto::Placed = done(&made(&mut state, "m-1", vec![served("disk", "odd")], "w-1"));
    assert_eq!(placed.on.as_deref(), Some("w-1"));
    runs(&mut state, "m-1", "w-1");
    let (words, detail) = why(&moved(&mut state, "m-1", "w-2"));
    assert_eq!(
        words,
        "w-2 does not have what serves the machine's devices: the program odd"
    );
    assert_eq!(programs(&detail.lacks), ["odd"]);
    let moving: proto::Placed = done(&moved(&mut state, "m-1", "w-3"));
    assert_eq!(moving.moving.as_deref(), Some("w-3"));
}

#[test]
fn a_running_machine_is_given_a_served_device_only_where_its_program_is() {
    let mut state = at(PLUGGED);
    worker_with(&mut state, "w-1", &["odd"]);
    done::<proto::Placed>(&made(&mut state, "m-1", Vec::new(), ""));
    runs(&mut state, "m-1", "w-1");
    let mut plug = |by: &str| {
        apply_to(
            &mut state,
            change(Change::PlugDevice(proto::PlugDevice {
                machine: String::from("m-1"),
                device: Some(served("disk", by)),
            })),
        )
    };
    let (words, detail) = why(&plug("even"));
    assert_eq!(
        words,
        "w-1 does not have what serves the machine's devices: the program even"
    );
    assert_eq!(programs(&detail.lacks), ["even"]);
    done::<proto::Placed>(&plug("odd"));
}
