use super::*;
use crate::bfd::{Bfd, Packet, Why};

/// A session that comes up after its check failed, with a switch that no
/// longer runs BFD, carries once it has waited for BFD in vain: the check an
/// earlier session failed is not held against it.
#[test]
fn a_session_after_a_failed_check_with_a_switch_without_bfd_carries_once_it_has_waited() {
    let now = Instant::now();
    let failed =
        Check::session_up(true, true, now).changed(Change::Down(Why::DetectionTimeExpired));
    assert_eq!(failed, Check::Failed);
    assert!(!failed.passes());
    let again = Check::session_up(false, true, now);
    assert!(!again.passes(), "it waits for BFD first");
    assert_eq!(again.deadline(), Some(now + WAIT));
    assert_eq!(
        again.waited(now + WAIT / 2),
        again,
        "not before the wait is over"
    );
    let waited = again.waited(now + WAIT);
    assert_eq!(waited, Check::NotRun);
    assert!(
        waited.passes(),
        "a switch that says nothing of BFD leaves the session to its hold time"
    );
    assert_eq!(waited.deadline(), None);
}

/// A switch heard speaking BFD is taken to run it: the session carries only
/// once BFD is up, as long as the switch goes on speaking, and not after a
/// path failure.
#[test]
fn a_switch_heard_speaking_bfd_carries_only_once_bfd_is_up() {
    let now = Instant::now();
    let speaking = Check::session_up(false, true, now).heard(State::Down, now);
    assert_eq!(speaking, Check::Speaking { until: now + WAIT });
    assert!(!speaking.passes());
    let again = speaking.heard(State::Down, now + WAIT / 2);
    assert_eq!(
        again.waited(now + WAIT),
        again,
        "each packet heard holds it for another wait"
    );
    assert!(!again.waited(now + WAIT).passes());
    let up = again.changed(Change::Up);
    assert!(up.passes());
    assert!(!up.changed(Change::Down(Why::DetectionTimeExpired)).passes());
    assert!(!up.changed(Change::Down(Why::NeighborSignaledDown)).passes());
    assert!(
        Check::session_up(true, true, now).passes(),
        "BFD up before the session carries at once"
    );
}

/// A switch heard speaking BFD once, whose BFD never comes up and that then
/// falls silent, is taken not to run it after the wait, as one never heard
/// is: the session is not left dark until it ends.
#[test]
fn a_switch_heard_once_then_silent_carries_after_the_wait() {
    let now = Instant::now();
    let heard_at = now + WAIT / 2;
    let speaking = Check::session_up(false, true, now).heard(State::Down, heard_at);
    assert!(
        !speaking.waited(now + WAIT).passes(),
        "the wait runs from the packet"
    );
    let silent = speaking.waited(heard_at + WAIT);
    assert_eq!(silent, Check::NotRun);
    assert!(silent.passes());
    assert!(
        !Check::session_up(true, true, now)
            .changed(Change::Down(Why::DetectionTimeExpired))
            .waited(now + WAIT * 10)
            .passes(),
        "a path BFD found dead stays dark however silent the switch"
    );
}

fn bfd() -> Bfd {
    Bfd::new(std::num::NonZeroU32::new(7).expect("not zero"))
}

fn packet(state: State, yours: u32) -> Packet {
    Packet {
        diagnostic: 0,
        state,
        poll: false,
        fin: false,
        demand: false,
        multiplier: 3,
        mine: 9,
        yours,
        min_tx: std::time::Duration::from_secs(1),
        min_rx: std::time::Duration::from_secs(1),
    }
}

/// A packet BFD throws away, for another session's discriminator, ends no
/// failure: an administrative down that is not ours leaves a path BFD found
/// dead carrying nothing, and one that is ours ends it.
#[test]
fn a_packet_bfd_throws_away_does_not_end_a_failure() {
    let now = Instant::now();
    let bfd = bfd();
    let mut checker = Checker::default();
    assert_eq!(checker.session_up(true, true, now), Some(true));
    assert_eq!(
        checker.changed(Change::Down(Why::DetectionTimeExpired)),
        Some(false)
    );
    assert!(!bfd.accepts(&packet(State::AdminDown, 8)));
    assert_eq!(checker.heard(&bfd, &packet(State::AdminDown, 8), now), None);
    assert_eq!(checker.check(), Check::Failed);
    assert_eq!(
        checker.heard(&bfd, &packet(State::AdminDown, 7), now),
        Some(true),
        "the switch's own"
    );
}

/// A packet BFD throws away does not hold a session in the wait dark: the
/// switch is not taken to speak BFD by it, and the wait ends when it would.
#[test]
fn a_packet_bfd_throws_away_does_not_hold_the_wait_dark() {
    let now = Instant::now();
    let bfd = bfd();
    let mut checker = Checker::default();
    assert_eq!(checker.session_up(false, true, now), Some(false));
    for stray in [
        packet(State::Down, 8),
        packet(State::Up, 0),
        packet(State::Init, 0),
    ] {
        assert!(!bfd.accepts(&stray));
        assert_eq!(checker.heard(&bfd, &stray, now + WAIT / 2), None);
    }
    assert_eq!(checker.deadline(), Some(now + WAIT));
    assert_eq!(checker.waited(now + WAIT), Some(true));
    assert!(
        bfd.accepts(&packet(State::Down, 0)),
        "a switch's first packet"
    );
}

/// A switch that says its BFD is administratively down, whatever came
/// before on the session, and a host that cannot run BFD, leave the session
/// to its hold time.
#[test]
fn an_admin_down_and_a_host_that_cannot_run_bfd_leave_the_session_to_its_hold_time() {
    let now = Instant::now();
    let waiting = Check::session_up(false, true, now);
    assert!(waiting.heard(State::AdminDown, now).passes());
    assert!(
        waiting
            .heard(State::Down, now)
            .heard(State::AdminDown, now)
            .passes()
    );
    assert!(
        Check::Failed.heard(State::AdminDown, now).passes(),
        "after a failure too"
    );
    assert!(
        Check::session_up(false, true, now)
            .changed(Change::Up)
            .changed(Change::Down(Why::PeerAdminDown))
            .passes(),
        "an admin down is no failure of the path"
    );
    assert!(waiting.cannot_run().passes());
    assert!(Check::Speaking { until: now }.cannot_run().passes());
    assert!(Check::Failed.cannot_run().passes());
    assert!(
        Check::session_up(false, false, now).passes(),
        "a host that runs no BFD at all"
    );
}

/// Nothing passes, and nothing heard changes it, without a session.
#[test]
fn without_a_session_nothing_passes() {
    assert!(!Check::Idle.passes());
    assert_eq!(
        Check::Idle.heard(State::AdminDown, Instant::now()),
        Check::Idle
    );
    assert_eq!(Check::Idle.changed(Change::Up), Check::Idle);
    assert_eq!(Check::Idle.cannot_run(), Check::Idle);
}
