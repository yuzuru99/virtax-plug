use super::*;

fn machine() -> MachineId {
    MachineId::from("m")
}

/// A machine moved away and back within [`SETTLED`] is settled after its
/// second run, not by the time its first run set: as soon as a second after
/// the second run, its ring may still hold what waited for it then.
#[test]
fn a_machine_back_again_is_settled_after_its_second_run_alone() {
    let first = Instant::now();
    let mut settling = Settling::default();
    settling.ran(&machine(), first);
    settling.coming(&machine());
    let second = first + SETTLED - Duration::from_secs(1);
    settling.ran(&machine(), second);
    assert!(
        settling.due(first + SETTLED, |_| Found::Runs).is_empty(),
        "not at the first run's time"
    );
    assert_eq!(settling.due(second + SETTLED, |_| Found::Runs), [machine()]);
    assert!(
        settling
            .due(second + SETTLED * 2, |_| Found::Runs)
            .is_empty(),
        "settled once"
    );
}

/// A machine on its way here again when its time comes is not settled: its
/// taps are lengthened for this way.
#[test]
fn a_machine_on_its_way_here_again_is_not_settled() {
    let ran = Instant::now();
    let mut settling = Settling::default();
    settling.ran(&machine(), ran);
    settling.coming(&machine());
    assert!(settling.due(ran + SETTLED, |_| Found::Runs).is_empty());
}

/// A machine held still when its time comes (a capture, a hibernation's
/// freeze, a move away) is settled at the first look after it runs on, and
/// one gone from here is forgotten.
#[test]
fn a_machine_held_when_its_time_comes_is_settled_once_it_runs_on() {
    let ran = Instant::now();
    let mut settling = Settling::default();
    settling.ran(&machine(), ran);
    assert!(
        settling.due(ran + SETTLED, |_| Found::Held).is_empty(),
        "not while it is held"
    );
    assert_eq!(
        settling.due(ran + SETTLED * 2, |_| Found::Runs),
        [machine()],
        "once it runs on"
    );
    settling.ran(&machine(), ran);
    assert!(settling.due(ran + SETTLED, |_| Found::Gone).is_empty());
    assert!(
        settling.due(ran + SETTLED * 2, |_| Found::Runs).is_empty(),
        "forgotten once gone"
    );
}
