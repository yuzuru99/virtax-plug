//! What a machine that means harm puts on a queue.

use super::*;

const SIZE: u16 = 16;
const TABLE: u64 = 0x1000;
const AVAILABLE: u64 = 0x2000;
const USED: u64 = 0x3000;
const INSIDE: u64 = 0x10_0000;

/// A machine with one queue, whose every place names the first descriptor.
fn machine() -> Machine {
    let mut machine = Machine::new(1, SIZE).unwrap();
    machine.memory = Some(GuestMemoryMmap::from_ranges(&[(GuestAddress(0), 4 << 20)]).unwrap());
    let queue = &mut machine.rings[0].queue;
    queue.set_size(SIZE);
    queue.set_desc_table_address(Some(TABLE as u32), Some(0));
    queue.set_avail_ring_address(Some(AVAILABLE as u32), Some(0));
    queue.set_used_ring_address(Some(USED as u32), Some(0));
    queue.set_ready(true);
    machine
}

fn write(machine: &Machine, bytes: &[u8], at: u64) {
    let memory = machine.memory.as_ref().unwrap();
    memory.write_slice(bytes, GuestAddress(at)).unwrap();
}

fn describe(machine: &Machine, table: u64, index: u32, (at, size): (u64, u32), flags: u16) {
    let mut descriptor = at.to_le_bytes().to_vec();
    descriptor.extend(size.to_le_bytes());
    descriptor.extend(flags.to_le_bytes());
    descriptor.extend((index as u16 + 1).to_le_bytes());
    write(machine, &descriptor, table + 16 * u64::from(index));
}

fn made(machine: &Machine, count: u16) {
    write(machine, &count.to_le_bytes(), AVAILABLE + 2);
}

fn answered(machine: &Machine) -> u16 {
    let memory = machine.memory.as_ref().unwrap();
    memory.read_obj(GuestAddress(USED + 2)).unwrap()
}

/// What becomes of a request with `count` parts of `size` bytes each.
fn parts(count: u32, part: (u64, u32)) -> Option<usize> {
    let mut machine = machine();
    describe(&machine, TABLE, 0, (INSIDE, 16 * count), INDIRECT);
    for index in 0..count {
        let next = if index + 1 < count { NEXT } else { 0 };
        describe(&machine, INSIDE, index, part, next);
    }
    made(&machine, 1);
    let taken = machine.take(0).map(|ticket| machine.readable(ticket));
    assert_eq!(answered(&machine), u16::from(taken.is_none()));
    taken
}

#[test]
fn no_more_requests_are_open_than_a_queue_has_places() {
    let mut machine = machine();
    describe(&machine, TABLE, 0, (0x5000, 4), 0);
    let mut taken = Vec::new();
    for round in 1..=4 {
        made(&machine, round * SIZE);
        taken.extend(std::iter::from_fn(|| machine.take(0)));
        assert_eq!(taken.len(), usize::from(SIZE), "round {round}");
    }
    assert!(machine.full(0));
    machine.answer(taken[0], 0);
    assert!(!machine.full(0));
}

#[test]
fn a_request_of_too_many_parts_or_bytes_is_given_back() {
    assert_eq!(parts(1024, (0x100, 4)), Some(4096));
    assert_eq!(parts(1025, (0x100, 4)), None);
    assert_eq!(parts(32768, (0x100, 4)), None);
    assert_eq!(parts(64, (0, 1 << 20)), Some(64 << 20));
    assert_eq!(parts(65, (0, 1 << 20)), None);
    assert_eq!(parts(1, (0, u32::MAX)), None);
}

#[test]
fn a_part_past_the_last_address_is_given_back() {
    assert_eq!(parts(1, (u64::MAX - 1, 4)), None);
}

#[test]
fn a_state_with_more_open_than_there_are_places_is_refused() {
    let mut machine = machine();
    describe(&machine, TABLE, 0, (0x5000, 4), 0);
    let tickets = |count: u16| vec![0; usize::from(count)];
    machine.open_again(&tickets(SIZE)).unwrap();
    machine.open_again(&tickets(SIZE + 1)).unwrap_err();
}
