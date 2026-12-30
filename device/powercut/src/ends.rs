//! Which ends a flush is given: what of the writes that were not certain the
//! power leaves on the medium.

/// The ends of a power cut with `writes` not certain, at most about `most` of
/// them: every one there is where they are few enough, and otherwise the ones
/// that find most (nothing and everything; all but one; each first part) and
/// then others at random, the same each time.
pub fn of(writes: usize, most: usize) -> Vec<String> {
    if writes < 40
        && 1usize
            .checked_shl(writes as u32)
            .is_some_and(|all| all <= most)
    {
        return match writes {
            0 => vec!["none".into()],
            _ => (0..1u64 << writes)
                .map(|mask| format!("0b{mask:0writes$b}"))
                .collect(),
        };
    }
    let mask = |on: &dyn Fn(usize) -> bool| -> String {
        let digits: String = (0..writes)
            .rev()
            .map(|index| if on(index) { '1' } else { '0' })
            .collect();
        format!("0b{digits}")
    };
    let mut ends = vec![mask(&|_| false), mask(&|_| true)];
    let room = most.saturating_sub(ends.len()) / 3;
    let step = writes.div_ceil(room.max(1)).max(1);
    ends.extend(
        (0..writes)
            .step_by(step)
            .map(|but| mask(&|index| index != but)),
    );
    ends.extend(
        (1..writes)
            .step_by(step)
            .map(|first| mask(&|index| index < first)),
    );
    ends.dedup();
    let left = most.saturating_sub(ends.len());
    ends.extend((1..=left).map(|seed| format!("seed {seed}")));
    ends
}

#[cfg(test)]
mod tests {
    use super::of;

    #[test]
    fn few_writes_are_ended_in_every_way() {
        let ends = of(6, 64);
        assert_eq!(ends.len(), 64);
        assert_eq!(ends.first().map(String::as_str), Some("0b000000"));
        assert_eq!(ends.last().map(String::as_str), Some("0b111111"));
        assert_eq!(of(0, 64), ["none"]);
    }

    #[test]
    fn many_writes_are_ended_as_often_as_said() {
        for writes in [7, 40, 130, 1000] {
            let ends = of(writes, 64);
            assert!((50..=66).contains(&ends.len()), "{writes}: {}", ends.len());
            assert!(ends.iter().any(|end| !end.contains('1')), "nothing left");
            assert!(
                ends.iter()
                    .any(|end| !end.contains("0b") || !end[2..].contains('0'))
            );
        }
    }
}
