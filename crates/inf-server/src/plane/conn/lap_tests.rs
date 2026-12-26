//! The connection lap against its two promises: every slot is read within a lap and the turns its
//! slices take, and no turn reads more than a slice.

use inf_foundation::time::Nanos;

use super::{CONN_LAP_PERIOD, Lap, LapVisit};

const PERIOD: u64 = CONN_LAP_PERIOD.0;
const MICROSECOND: u64 = 1_000;
const MILLISECOND: u64 = 1_000 * MICROSECOND;

/// A lap over `slots` slots, driven a turn at a time, with when each slot was last read.
struct Bench {
    lap: Lap,
    now: u64,
    read_at: Vec<u64>,
    visits: u64,
    laps: u64,
    /// The longest a slot waited for a visit it got.
    waited: u64,
    /// The slot a visit reads next: the one behind the last, or the first after a lap's end.
    expected: usize,
}

impl Bench {
    fn new(slots: usize) -> Bench {
        let read_at = vec![0; slots];
        Bench { lap: Lap::default(), now: 0, read_at, visits: 0, laps: 0, waited: 0, expected: 0 }
    }

    /// The most slots a turn may read.
    fn slice(&self) -> usize {
        1_024.max(self.read_at.len().div_ceil(8))
    }

    /// One turn `length` after the last: what it read is in order, each slot once, and no more
    /// than a slice.
    fn turn(&mut self, length: u64) -> usize {
        self.now += length;
        let slots = self.read_at.len();
        let mut read: Vec<LapVisit> = Vec::new();
        self.lap.turn(Nanos(self.now), slots, |visit| read.push(visit));
        assert!(read.len() <= self.slice(), "lap-slice: {} of {slots} in a turn", read.len());
        assert!(read.len() <= slots, "lap-slice: a slot of {slots} read twice in a turn");
        for visit in &read {
            assert_eq!(visit.index, self.expected, "lap-order: a slot is skipped or read twice");
            assert_eq!(visit.last, visit.index + 1 == slots, "lap-end: {visit:?} of {slots}");
            self.expected = if visit.last { 0 } else { visit.index + 1 };
            let before = std::mem::replace(&mut self.read_at[visit.index], self.now);
            self.waited = self.waited.max(self.now - before);
            self.laps += u64::from(visit.last);
        }
        self.visits += read.len() as u64;
        read.len()
    }

    /// The longest any slot waited for its visit, one that still waits included.
    fn oldest(&self) -> u64 {
        self.read_at.iter().map(|at| self.now - at).max().unwrap_or(0).max(self.waited)
    }

    /// One lap, and the turns its slices take.
    fn bound(&self, longest_turn: u64) -> u64 {
        PERIOD + longest_turn * self.read_at.len().div_ceil(self.slice()) as u64
    }
}

/// Slabs on both sides of a slice, of two, and of the size past which an eighth is the more.
const SLABS: [usize; 12] =
    [1, 2, 3, 1_023, 1_024, 1_025, 2_048, 2_049, 8_192, 8_193, 10_000, 100_000];

/// Whatever a turn's length, a slot is read once a period and the turns that the lap's slices
/// take: a turn that spins, one that works, one that sleeps the longest park, one longer than a
/// period, and a mix. The slices of a turn never pass their most.
#[test]
fn every_slot_is_read_within_a_lap_and_its_slices() {
    let mixes: [&[u64]; 6] = [
        &[37 * MICROSECOND],
        &[3 * MILLISECOND + 1],
        &[12 * MILLISECOND],
        &[PERIOD],
        &[3 * PERIOD],
        &[MICROSECOND, 100 * MILLISECOND, 7 * MILLISECOND, 40 * MICROSECOND, 300 * MILLISECOND],
    ];
    for slots in SLABS {
        for mix in mixes {
            let mut bench = Bench::new(slots);
            let longest = mix.iter().copied().max().expect("a mix has a turn");
            let bound = bench.bound(longest);
            let mut turns = mix.iter().copied().cycle();
            while bench.now < 6 * bound {
                bench.turn(turns.next().expect("a mix that repeats"));
            }
            let oldest = bench.oldest();
            assert!(oldest <= bound, "lap-period: {slots} slots, {mix:?}: {oldest} > {bound}");
            assert!(bench.laps >= 2, "engagement: {} laps of {slots}, {mix:?}", bench.laps);
            // No oftener than a period either: what a turn is not paid for it does not read.
            let paid = u128::from(bench.now) * slots as u128 / u128::from(PERIOD);
            let read = u128::from(bench.visits);
            assert!(read <= paid, "lap-unpaid: {slots} slots, {mix:?}: {read} read, {paid} paid");
        }
    }
}

/// Turns too short to pay for a visit add up: none of their time is lost.
#[test]
fn short_turns_add_up_to_a_visit() {
    let mut bench = Bench::new(3);
    let third = PERIOD / 3;
    assert_eq!(bench.turn(third - 1), 0, "a visit costs a period, of three slots a third each");
    assert_eq!(bench.turn(1), 0, "{} short of it", PERIOD - 3 * third);
    assert_eq!(bench.turn(1), 1);
    let mut read = 0;
    for _ in 0..PERIOD / (10 * MICROSECOND) {
        read += bench.turn(10 * MICROSECOND);
    }
    assert_eq!(read, 3, "a period of short turns reads each slot once");
}

/// A clock that jumps pays for one lap, however far and however often, and a slab larger than a
/// slice ends it over the turns that follow, however short.
#[test]
fn a_jump_pays_for_one_lap() {
    for (slots, slices) in [(1, 1), (1_024, 1), (1_025, 2), (10_000, 8), (100_000, 8)] {
        for (jump, jumps) in [(1_000 * PERIOD, 1), (1_000 * PERIOD, 3), (u64::MAX / 4, 3)] {
            let mut bench = Bench::new(slots);
            let mut read = 0;
            for _ in 0..jumps {
                read = bench.turn(jump);
                assert_eq!(read, slots.min(bench.slice()));
            }
            for _ in 1..slices {
                read += bench.turn(0);
            }
            assert_eq!(read, slots, "lap-unpaid: {jumps} jumps, {slots} slots in {slices} slices");
            assert_eq!(bench.turn(0), 0, "lap-unpaid: {jumps} jumps pay one lap, {slots} slots");
        }
    }
}

/// An empty slab has no slot to read and earns nothing; the slab that grows under a lap is read
/// to its new end, within one lap more.
#[test]
fn an_empty_slab_reads_nothing_and_a_grown_one_is_read_whole() {
    let mut bench = Bench::new(0);
    for length in [0, MICROSECOND, PERIOD, 9 * PERIOD] {
        assert_eq!(bench.turn(length), 0);
    }
    for slots in [1, 5, 1_500, 9_000] {
        bench.read_at.resize(slots, bench.now);
        let grown_at = bench.now;
        while bench.now - grown_at < PERIOD + bench.bound(PERIOD / 4) {
            bench.turn(PERIOD / 4);
        }
        let unread = bench.read_at.iter().filter(|&&at| at <= grown_at).count();
        assert_eq!(unread, 0, "lap-period: {unread} of {slots} slots unread since the slab grew");
        // Leaves the cursor inside a lap where there is room, for the next growth to fall there.
        bench.turn(PERIOD / 4);
    }
}
