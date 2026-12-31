//! When the taps of a machine that moved here are given back the length a
//! tap has: [`super::redirect::COMING_QUEUE`] is for its way only, and a ring
//! shortened frees, uncounted, what it holds beyond its new length. So each
//! run here sets its own time, [`SETTLED`] after it, which a later run or a
//! new way here takes the place of, and the taps are settled at the first
//! look after that time at which the machine runs here and nothing works on
//! it (no hold still for a capture, a hibernation or a move away).

use std::collections::BTreeMap;
use std::time::Duration;

use std::time::Instant;

use crate::names::MachineId;

/// How long after a moved machine runs here its taps keep
/// [`super::redirect::COMING_QUEUE`]: its vmm reads the frames that waited
/// for it in well under a second.
pub(super) const SETTLED: Duration = Duration::from_secs(10);

/// What a look finds of a machine whose taps are due to be settled.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Found {
    /// It runs here and nothing works on it: its taps are settled.
    Runs,
    /// Something works on it, or it does not run: they wait for a later look.
    Held,
    /// It is not here any more: there is nothing to settle.
    Gone,
}

/// The time each machine that moved here has its taps settled at.
#[derive(Debug, Default)]
pub(super) struct Settling(BTreeMap<MachineId, Instant>);

impl Settling {
    /// The machine ran here at `now`, after a move: its taps are settled
    /// [`SETTLED`] after this run, whatever an earlier run set.
    pub(super) fn ran(&mut self, id: &MachineId, now: Instant) {
        self.0.insert(id.clone(), now + SETTLED);
    }

    /// The machine is on its way here again: what an earlier run set is over,
    /// its taps lengthened for this way.
    pub(super) fn coming(&mut self, id: &MachineId) {
        self.0.remove(id);
    }

    /// The machines whose taps are to be settled now, at `now`, each found
    /// by `found`; those held wait for a later look, and those gone are
    /// forgotten.
    pub(super) fn due(
        &mut self,
        now: Instant,
        found: impl Fn(&MachineId) -> Found,
    ) -> Vec<MachineId> {
        let mut settled = Vec::new();
        self.0.retain(|id, at| {
            if now < *at {
                return true;
            }
            match found(id) {
                Found::Runs => {
                    settled.push(id.clone());
                    false
                }
                Found::Held => true,
                Found::Gone => false,
            }
        });
        settled
    }
}

#[cfg(test)]
#[path = "settling_tests.rs"]
mod tests;
