//! Plug's own place in a number of rules.
//!
//! Virtax numbers its rules one after another, and any release may add one.
//! What Plug adds to the state cannot take the next number: the release after
//! would give it to something else. So a number of rules has two parts, the
//! thousands, which are Plug's, and the rest, which is Virtax's: at 1015 a
//! cluster applies changes by Virtax's fifteenth rules and has served
//! devices. Plug's part is the same on every release, and either part is
//! raised without the other.
//!
//! A build of Virtax without Plug reads 1015 as rules newer than any it
//! knows. It takes no part in such a cluster, and it holds the raise to them
//! back while it is in one, as it does with the rules of any newer release.

use crate::proto::Applies;

/// One of Plug's rules, in a number of rules: a machine may have a device
/// that a program on its worker serves, and is placed and moved only where
/// its worker has the program. The raise to them repairs nothing.
pub const PLUG: u32 = 1000;

/// Virtax's part of `rules`: what every question about Virtax's own rules
/// is asked of.
pub const fn own(rules: u32) -> u32 {
    rules % PLUG
}

/// Plug's part of `rules`, in thousands.
const fn plugs(rules: u32) -> u32 {
    rules / PLUG
}

/// Whether the cluster of `state` has served devices.
pub fn served(state: &crate::state::State) -> bool {
    served_number(crate::rules_of(state))
}

/// [`served`] for a number of rules that no state holds yet.
pub const fn served_number(rules: u32) -> bool {
    plugs(rules) > 0
}

/// The rules a cluster on `agreed` needs before it has served devices.
pub const fn needed(agreed: u32) -> u32 {
    own(agreed) + PLUG
}

/// Whether a build that applies `applies` can apply `rules`: both parts.
pub const fn covers(applies: Applies, rules: u32) -> bool {
    applies.from <= own(rules) && !past(applies, rules)
}

/// Whether either part of `rules` is newer than a build that applies
/// `applies` knows.
pub const fn past(applies: Applies, rules: u32) -> bool {
    own(rules) > own(applies.to) || plugs(rules) > plugs(applies.to)
}

/// The newest rules both a build that applies up to `one` and a build that
/// applies up to `other` know.
pub fn both(one: u32, other: u32) -> u32 {
    own(one).min(own(other)) + plugs(one).min(plugs(other)) * PLUG
}

/// The newest rules that `one` or `other` knows a part of.
pub fn either(one: u32, other: u32) -> u32 {
    own(one).max(own(other)) + plugs(one).max(plugs(other)) * PLUG
}

#[cfg(test)]
mod tests;
