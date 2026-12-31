//! Whether a link's session may carry routes, as its check (BFD) says of
//! it, session by session. A switch that is heard speaking BFD on a session
//! is taken to run it, and the session carries once BFD is up on it and
//! until BFD finds the path gone; one that says nothing of BFD a while after
//! the session came up, falls silent for as long while BFD is not up, says
//! its BFD is administratively down, or a host that cannot run BFD itself,
//! leaves the session to its own hold time, and
//! it carries from then on (RFC 5882 4.1 and 5: a client blocks nothing for
//! a neighbour taken not to run BFD, and withdraws a route while BFD is not
//! up with one taken to run it). Each session begins anew: what an earlier
//! session's check came to is not held against the next.

use std::time::Duration;

use tokio::time::Instant;

use crate::bfd::{Bfd, Change, Packet, State};

/// How long a session that came up waits to hear BFD from its switch before
/// it takes the switch not to run it: three of the slowest packets a switch
/// sends while its session is not up (RFC 5880 6.8.3: one a second at most).
/// A switch heard speaking BFD whose BFD is not up is taken not to run it once
/// it is silent as long.
pub const WAIT: Duration = Duration::from_secs(3);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Check {
    /// No session.
    Idle,
    /// The session is up and nothing of BFD has been heard on it yet: it
    /// carries nothing until `until`, when the switch is taken not to run it.
    Waiting { until: Instant },
    /// The switch speaks BFD on this session, and its check has not come up:
    /// it carries nothing, and if nothing more is heard by `until` the switch
    /// is taken not to run it.
    Speaking { until: Instant },
    /// BFD is up on this session.
    Up,
    /// BFD does not check this session: the switch said nothing of it in
    /// time or says it is administratively down, or this host cannot run it.
    NotRun,
    /// BFD was up on this session and found the path gone.
    Failed,
}

impl Check {
    /// Whether the session carries, as far as its check goes.
    #[must_use]
    pub const fn passes(self) -> bool {
        matches!(self, Self::Up | Self::NotRun)
    }

    /// A session that comes up at `now`, with BFD up already or not, on a
    /// link where this host runs BFD or does not.
    #[must_use]
    pub fn session_up(bfd_up: bool, runs_here: bool, now: Instant) -> Self {
        match (runs_here, bfd_up) {
            (false, _) => Self::NotRun,
            (true, true) => Self::Up,
            (true, false) => Self::Waiting { until: now + WAIT },
        }
    }

    /// A packet of BFD that BFD took in from the switch, at `now`, in the
    /// state it says.
    #[must_use]
    pub fn heard(self, state: State, now: Instant) -> Self {
        match (self, state) {
            (Self::Idle, _) => Self::Idle,
            (Self::Waiting { .. } | Self::Speaking { .. } | Self::Failed, State::AdminDown) => {
                Self::NotRun
            }
            (
                Self::Waiting { .. } | Self::Speaking { .. },
                State::Down | State::Init | State::Up,
            ) => Self::Speaking { until: now + WAIT },
            (check, _) => check,
        }
    }

    /// BFD's own change on the link.
    #[must_use]
    pub const fn changed(self, change: Change) -> Self {
        match (self, change) {
            (Self::Idle, _) => Self::Idle,
            (_, Change::Up) => Self::Up,
            (Self::Up, Change::Down(why)) if why.is_path_failure() => Self::Failed,
            (Self::Up, Change::Down(_)) => Self::NotRun,
            (check, Change::Down(_)) => check,
        }
    }

    /// The session's wait for BFD, at `now`.
    #[must_use]
    pub fn waited(self, now: Instant) -> Self {
        match self {
            Self::Waiting { until } | Self::Speaking { until } if now >= until => Self::NotRun,
            check => check,
        }
    }

    /// This host cannot run BFD on the link (its sockets cannot be bound).
    #[must_use]
    pub const fn cannot_run(self) -> Self {
        match self {
            Self::Idle => Self::Idle,
            _ => Self::NotRun,
        }
    }

    #[must_use]
    pub const fn deadline(self) -> Option<Instant> {
        match self {
            Self::Waiting { until } | Self::Speaking { until } => Some(until),
            _ => None,
        }
    }
}

/// A link's [`Check`], and whether it last said the link's session passes:
/// each step answers what to say anew, when that changed, and a session that
/// comes up always has it said.
#[derive(Clone, Copy, Debug)]
pub struct Checker {
    check: Check,
    said: Option<bool>,
}

impl Default for Checker {
    fn default() -> Self {
        Self {
            check: Check::Idle,
            said: None,
        }
    }
}

impl Checker {
    #[must_use]
    pub const fn check(&self) -> Check {
        self.check
    }

    #[must_use]
    pub const fn deadline(&self) -> Option<Instant> {
        self.check.deadline()
    }

    fn to(&mut self, next: Check) -> Option<bool> {
        self.check = next;
        // Without a session there is nothing to say.
        if next == Check::Idle {
            return None;
        }
        let passes = next.passes();
        (self.said != Some(passes)).then(|| {
            self.said = Some(passes);
            passes
        })
    }

    pub fn session_up(&mut self, bfd_up: bool, runs_here: bool, now: Instant) -> Option<bool> {
        self.said = None;
        self.to(Check::session_up(bfd_up, runs_here, now))
    }

    pub fn session_down(&mut self) {
        self.check = Check::Idle;
        self.said = None;
    }

    /// A packet heard from the switch: only one `bfd` takes in counts, so a
    /// stray packet neither ends a failure nor holds a session dark.
    pub fn heard(&mut self, bfd: &Bfd, packet: &Packet, now: Instant) -> Option<bool> {
        if !bfd.accepts(packet) {
            return None;
        }
        self.to(self.check.heard(packet.state, now))
    }

    pub fn changed(&mut self, change: Change) -> Option<bool> {
        self.to(self.check.changed(change))
    }

    pub fn waited(&mut self, now: Instant) -> Option<bool> {
        self.to(self.check.waited(now))
    }

    pub fn cannot_run(&mut self) -> Option<bool> {
        self.to(self.check.cannot_run())
    }
}

#[cfg(test)]
#[path = "check_tests.rs"]
mod tests;
