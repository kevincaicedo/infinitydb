//! When a checkpoint begins for the disk pressure of the cell's tiered tables
//! (ADR-0236 A2.2, A2.3). The store says what a landing would give each table;
//! here stand the times and the counts that space two such attempts, and no
//! copy of the need: it is read again at each evaluation, so a landing by any
//! cause answers it.
//!
//! | State | Event | Next |
//! |---|---|---|
//! | quiet | a table is owed a landing | pending, one request counted |
//! | pending | the pause since the last attempt runs | pending |
//! | pending | the pause is over, a table is owed, and no walk is out | an attempt |
//! | pending | the pause is over, and none is owed | quiet, no I/O |
//! | pending, or an attempt | a checkpoint's commit lands | quiet, then asked again |
//! | an attempt | it aborts | pending |
//! | any | the stop's barrier passed | closed for the cell's life |

use inf_foundation::time::Nanos;
use inf_store::LandingOwed;

use super::CkptCause;
use crate::limits::{
    PRESSURE_CHECKPOINT_MIN_NS, PRESSURE_CHECKPOINT_REFUSED_MIN_NS, PRESSURE_THIN_BYTES_PER_S,
    PRESSURE_THIN_RATIO, PRESSURE_TIER_FILES,
};

/// What one evaluation reads of the cell's tiered tables.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct DiskNeed {
    /// A landing would give some of them something.
    pub owed: Option<LandingOwed>,
    /// Bytes of tier files and extents that left the disk in this life, by any
    /// road.
    pub given: u64,
    /// Bytes that compaction copied in this life for the tables that stand.
    pub copied: u64,
    /// What the emptied files that wait for a landing give back, net of what
    /// was copied out of them.
    pub emptied: u64,
    /// The most sealed tier files that one table holds.
    pub files: usize,
}

/// The pressure checkpoints' counters (`INFO persistence`), a cell's.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PressureStats {
    /// Times a table came to be owed a landing with no request standing.
    pub requests: u64,
    /// Checkpoints begun for it.
    pub attempts: u64,
    /// Those that ended before their commit.
    pub aborts: u64,
    /// What is left, at most, of the pause before the next; 0 with no request.
    pub wait_ms: u64,
}

impl PressureStats {
    /// The counters by their `INFO` names.
    #[must_use]
    pub const fn named(&self) -> [(&'static str, u64); 4] {
        [
            ("ckpt_pressure_requests", self.requests),
            ("ckpt_pressure_attempts", self.attempts),
            ("ckpt_pressure_aborts", self.aborts),
            ("ckpt_pressure_wait_ms", self.wait_ms),
        ]
    }
}

/// The last checkpoint that disk pressure began.
#[derive(Clone, Copy, Debug)]
struct Attempt {
    began: Nanos,
    /// `None` while it is out.
    ended: Option<Nanos>,
    /// [`DiskNeed::given`] at its begin.
    given: u64,
    /// The copies compaction made for it: since the begin before it.
    copies: u64,
    /// Its own file and `copies`; both with those of the landings before it
    /// that gave reach alone, whose room it gives.
    written: u64,
    /// Attempts in a row before it that gave nothing.
    barren: u32,
    /// It landed, and for reach alone.
    reach_landed: bool,
    reach_alone: bool,
}

impl Attempt {
    /// Whether the room it made is under an eighth of what was written for it.
    /// One that landed for reach alone is judged with the next.
    fn thin(&self, given: u64) -> bool {
        let room = given.saturating_sub(self.given).saturating_sub(self.copies);
        !self.reach_landed && room.saturating_mul(PRESSURE_THIN_RATIO) < self.written
    }
}

/// The pace of the cell's pressure checkpoints: times and counts alone.
#[derive(Debug, Default)]
pub(crate) struct PressurePace {
    pending: bool,
    /// The stop's barrier passed: no client waits, and a begin would keep the
    /// stop open for one more walk.
    closed: bool,
    last: Option<Attempt>,
    /// [`DiskNeed::copied`] at the last begin of any cause.
    copied: u64,
    stats: PressureStats,
}

impl PressurePace {
    pub fn stats(&self) -> PressureStats {
        self.stats
    }

    /// Whether a checkpoint is to begin for disk pressure at `now`. Asked where
    /// no checkpoint is out.
    pub fn due(&mut self, now: Nanos, need: &DiskNeed) -> Option<LandingOwed> {
        // Canary: no table's pressure begins a checkpoint.
        if self.closed || cfg!(inf_canary_no_disk_pressure_cause) {
            return None;
        }
        if !self.pending {
            need.owed?;
            self.pending = true;
            self.stats.requests += 1;
        }
        let wait = self.wait(now, need);
        self.stats.wait_ms = wait.0.div_ceil(1_000_000);
        if wait > Nanos::ZERO {
            return None;
        }
        self.pending = need.owed.is_some();
        need.owed
    }

    /// What is left of the pause since the last attempt ended.
    fn wait(&self, now: Nanos, need: &DiskNeed) -> Nanos {
        let Some((last, ended)) = self.last.as_ref().and_then(|last| Some((last, last.ended?)))
        else {
            return Nanos::ZERO;
        };
        // Canary: the next begins as soon as one is owed.
        if cfg!(inf_canary_pressure_unpaced) {
            return Nanos::ZERO;
        }
        ended.saturating_add(pause(last, ended, need)).saturating_sub(now)
    }

    /// A checkpoint begins at `now`, by `cause`.
    pub fn begun(&mut self, now: Nanos, cause: CkptCause, need: &DiskNeed) {
        let copies = need.copied.saturating_sub(self.copied);
        self.copied = need.copied;
        let CkptCause::DiskPressure(owed) = cause else { return };
        let before = self.last.as_ref();
        let barren = before
            .filter(|last| need.given <= last.given)
            .map_or(0, |last| last.barren.saturating_add(1));
        let carried = before.filter(|last| last.reach_landed);
        let of_reach = carried.map_or((0, 0), |last| (last.copies, last.written));
        self.last = Some(Attempt {
            began: now,
            ended: None,
            given: need.given,
            copies: of_reach.0.saturating_add(copies),
            written: of_reach.1.saturating_add(copies),
            barren,
            reach_landed: false,
            reach_alone: owed.reach_alone(),
        });
        self.stats.attempts += 1;
    }

    /// The commit of the checkpoint that is out landed, whatever began it: each
    /// table is asked again.
    pub fn landed(&mut self) {
        self.pending = false;
        self.stats.wait_ms = 0;
        if let Some(out) = self.last.as_mut().filter(|last| last.ended.is_none()) {
            out.reach_landed = out.reach_alone;
        }
    }

    /// The checkpoint that is out gave up before its commit.
    pub fn aborted(&mut self) {
        self.stats.aborts += u64::from(self.last.is_some_and(|last| last.ended.is_none()));
    }

    /// No checkpoint is out at `now`: the attempt that was ended here, its file
    /// `bytes` long.
    pub fn at_rest(&mut self, now: Nanos, bytes: u64) {
        if let Some(last) = self.last.as_mut().filter(|last| last.ended.is_none()) {
            last.ended = Some(now);
            last.written = last.written.saturating_add(bytes);
        }
    }

    /// The node stops and its barrier passed: pressure begins nothing more in
    /// this life.
    pub fn close(&mut self) {
        self.closed = true;
        self.stats.wait_ms = 0;
    }
}

/// How long after the end of `last` the next attempt begins at the soonest
/// (ADR-0236 A2.2).
fn pause(last: &Attempt, ended: Nanos, need: &DiskNeed) -> Nanos {
    let row = match need.owed.is_some_and(LandingOwed::refused) {
        true if need.given > last.given => PRESSURE_CHECKPOINT_REFUSED_MIN_NS,
        true => barren_pause(last.barren),
        false => PRESSURE_CHECKPOINT_MIN_NS,
    };
    let length = ended.saturating_sub(last.began);
    let mut pause = row.max(length);
    // Canary: neither the thin row nor the files' row is read.
    if cfg!(inf_canary_thin_unread) {
        return pause;
    }
    // Canary: a thin attempt's pause is paid whole, whatever is emptied in it.
    let ahead = !cfg!(inf_canary_thin_wait_stands)
        && need.emptied.saturating_mul(PRESSURE_THIN_RATIO) >= last.written;
    if last.thin(need.given) && !ahead {
        pause = pause.max(paid_off(last.written));
    }
    if need.files > PRESSURE_TIER_FILES {
        pause = pause.max(PRESSURE_CHECKPOINT_MIN_NS);
    }
    pause
}

/// 2, 4, 8, 16, then 30 s after an attempt that gave nothing, by how many
/// `before` it gave nothing either.
fn barren_pause(before: u32) -> Nanos {
    // Canary: each barren attempt waits as the first.
    let before = if cfg!(inf_canary_barren_wait_stands) { 0 } else { before };
    let doubled = PRESSURE_CHECKPOINT_REFUSED_MIN_NS.0.saturating_mul(2 << before.min(8));
    Nanos(doubled).min(PRESSURE_CHECKPOINT_MIN_NS)
}

/// The time that `written` bytes take at the thin rate.
fn paid_off(written: u64) -> Nanos {
    let ns = u128::from(written) * 1_000_000_000 / u128::from(PRESSURE_THIN_BYTES_PER_S);
    Nanos(u64::try_from(ns).unwrap_or(u64::MAX))
}

#[cfg(test)]
mod tests {
    use super::*;

    const MS: u64 = 1_000_000;
    const S: u64 = 1_000 * MS;
    const MIB: u64 = 1 << 20;

    /// A cell's pace on a clock of the test's own.
    struct Clock {
        pace: PressurePace,
        need: DiskNeed,
        now: Nanos,
    }

    impl Clock {
        /// A cell of which a table is owed a landing, a write refused or not.
        fn owed(refused: bool) -> Clock {
            let need = DiskNeed { owed: owed(refused, false), ..DiskNeed::default() };
            Clock { pace: PressurePace::default(), need, now: Nanos(7 * S) }
        }

        /// The attempt that is due now, `length` long, its image `image` long.
        /// It ends without a landing where `lands` is not.
        fn attempt(&mut self, length: u64, image: u64, lands: bool) {
            let owed = self.pace.due(self.now, &self.need).expect("an attempt is due");
            self.pace.begun(self.now, CkptCause::DiskPressure(owed), &self.need);
            self.now = Nanos(self.now.0 + length);
            match lands {
                true => self.pace.landed(),
                false => self.pace.aborted(),
            }
            self.pace.at_rest(self.now, image);
        }

        /// The pause since the attempt that ended now, to its nanosecond: none
        /// is due one before it, and one is at it, where the clock is left.
        fn pauses(&mut self, pause: u64, row: &str) {
            let end = self.now.0;
            if pause > 0 {
                let before = Nanos(end + pause - 1);
                assert_eq!(self.pace.due(before, &self.need), None, "EARLY: {row}");
            }
            self.now = Nanos(end + pause);
            assert!(self.pace.due(self.now, &self.need).is_some(), "LATE: {row}");
            assert_eq!(self.pace.stats().wait_ms, 0, "{row}");
        }
    }

    fn owed(refused: bool, reach_alone: bool) -> Option<LandingOwed> {
        Some(LandingOwed::for_test(refused, reach_alone))
    }

    /// The first attempt of a life waits for nothing. While attempts give room
    /// the next begins a second after the last one's end, or its own length,
    /// where a write stands refused; 30 s, or its length, where none does
    /// (ADR-0236 A2.2).
    #[test]
    fn two_attempts_keep_the_pause_of_their_row() {
        let rows = [
            (true, 0, S),
            (true, S, S),
            (true, S + 1, S + 1),
            (true, 90 * S, 90 * S),
            (false, 0, 30 * S),
            (false, 30 * S + 1, 30 * S + 1),
        ];
        for (refused, length, pause) in rows {
            let mut clock = Clock::owed(refused);
            for round in 0..3 {
                clock.attempt(length, MIB, true);
                clock.need.given += MIB;
                clock.pauses(pause, &format!("refused {refused}, {length} ns, round {round}"));
            }
            assert_eq!(clock.pace.stats().attempts, 3);
        }
    }

    /// Attempts in a row since which no byte left the disk wait 2, 4, 8, 16,
    /// then 30 s, or their length; the first byte given back ends the row.
    #[test]
    fn attempts_that_give_nothing_wait_twice_as_long_each() {
        for lands in [true, false] {
            let mut clock = Clock::owed(true);
            for pause in [2, 4, 8, 16, 30, 30, 30] {
                clock.attempt(0, 0, lands);
                clock.pauses(pause * S, &format!("a barren pause of {pause} s, lands {lands}"));
            }
            clock.attempt(0, 0, lands);
            clock.need.given += 1;
            clock.pauses(S, "a byte came back");
            clock.attempt(5 * S, 0, lands);
            clock.pauses(5 * S, "the row begins again at 2 s, and its length is longer");
            let aborts = if lands { 0 } else { 9 };
            assert_eq!((clock.pace.stats().attempts, clock.pace.stats().aborts), (9, aborts));
        }
        for before in [4, 63, 64, u32::MAX] {
            assert_eq!(barren_pause(before), Nanos(30 * S), "{before} before it");
        }
    }

    /// An attempt that made less room than an eighth of what was written for it
    /// is paid off at 8 MiB a second before the next: its image, and what
    /// compaction copied since the begin before it, which its room is net of.
    #[test]
    fn a_thin_attempt_is_paid_off_before_the_next() {
        let rows = [
            ("an eighth", 64 * MIB, 0, 8 * MIB, S),
            ("a byte under it", 64 * MIB, 0, 8 * MIB - 1, 8 * S),
            ("an eighth net of copies", 48 * MIB, 16 * MIB, 24 * MIB, S),
            ("a byte under it, net of copies", 48 * MIB, 16 * MIB, 24 * MIB - 1, 8 * S),
            ("copies past the room", 0, 80 * MIB, 40 * MIB, 10 * S),
            ("shorter than the row's own", 8 * MIB - 1, 0, 1, S),
        ];
        for (row, image, copies, room, pause) in rows {
            let mut clock = Clock::owed(true);
            clock.need.copied += copies;
            clock.attempt(0, image, true);
            clock.need.given += room;
            clock.pauses(pause, row);
        }
        // Not refused, the longer of the two holds.
        for (image, pause) in [(64 * MIB, 30 * S), (256 * MIB, 32 * S)] {
            let mut clock = Clock::owed(false);
            clock.attempt(0, image, true);
            clock.pauses(pause, "thin, with no write refused");
        }
        assert_eq!(paid_off(1 << 50), Nanos((1 << 27) * S), "a pebibyte");
        assert_eq!(paid_off(u64::MAX), Nanos(u64::MAX), "saturates");
    }

    /// What compaction copied is written for the attempt after it, once.
    #[test]
    fn what_was_copied_is_paid_off_by_one_attempt() {
        let mut clock = Clock::owed(true);
        clock.need.copied = 64 * MIB;
        clock.attempt(0, 0, true);
        clock.need.given += 72 * MIB;
        clock.pauses(S, "an eighth of what was copied, net of it");
        clock.attempt(0, 8 * MIB, true);
        clock.need.given += MIB;
        clock.pauses(S, "an eighth of its image, and nothing was copied since");
        // A manual checkpoint begins: what was copied before it is not the next's.
        clock.need.copied += 64 * MIB;
        clock.pace.begun(clock.now, CkptCause::Manual, &clock.need);
        clock.pace.landed();
        clock.pace.at_rest(clock.now, MIB);
        clock.attempt(0, 8 * MIB, true);
        clock.need.given += MIB;
        clock.pauses(S, "ANOTHER'S COPIES: an eighth of its image, and none copied since");
    }

    /// The thin wait ends at the byte that makes the emptied files' room an
    /// eighth of what was written; the refused client's second stands.
    #[test]
    fn a_thin_wait_ends_once_an_eighth_is_emptied() {
        let mut clock = Clock::owed(true);
        clock.attempt(0, 800 * MIB, true);
        clock.need.given += 1;
        let end = clock.now.0;
        for (at, emptied, begins) in [
            (S - 1, 100 * MIB, false),
            (S, 100 * MIB - 1, false),
            (50 * S, 100 * MIB - 1, false),
            (50 * S, 100 * MIB, true),
        ] {
            clock.need.emptied = emptied;
            let due = clock.pace.due(Nanos(end + at), &clock.need).is_some();
            assert_eq!(due, begins, "THIN WAIT: {emptied} bytes emptied, {at} ns after the end");
            let left = if begins { 0 } else { (100 * S - at).div_ceil(MS) };
            let left = if at < S { 1 } else { left };
            assert_eq!(clock.pace.stats().wait_ms, left, "THIN WAIT: what INFO says is left");
        }
    }

    /// An attempt that landed for reach alone is not judged by itself: what it
    /// wrote is added to the next one's, which gives the room.
    #[test]
    fn a_landing_for_reach_alone_is_judged_with_the_next() {
        for (room, pause) in [(8 * MIB + 4 * MIB, S), (8 * MIB + 4 * MIB - 1, 8 * S)] {
            let mut clock = Clock::owed(true);
            clock.need.owed = owed(true, true);
            clock.attempt(0, 40 * MIB, true);
            clock.pauses(2 * S, "it gave no byte, and is not thin");
            clock.need.owed = owed(true, false);
            clock.need.copied += 4 * MIB;
            clock.attempt(0, 20 * MIB, true);
            clock.need.given += room;
            clock.pauses(pause, "thin by both: 40, 4 and 20 MiB written");
        }
        // One that did not land gave no reach, and is judged as any.
        let mut clock = Clock::owed(true);
        clock.need.owed = owed(true, true);
        clock.attempt(0, 40 * MIB, false);
        clock.pauses(5 * S, "40 MiB for nothing");
    }

    /// A table of more than 1,024 sealed files holds its cell's attempts 30 s
    /// apart, whatever is refused.
    #[test]
    fn a_table_of_many_files_holds_the_attempts_apart() {
        for (files, pause) in [(1_024, S), (1_025, 30 * S)] {
            let mut clock = Clock::owed(true);
            clock.need.files = files;
            clock.attempt(0, 0, true);
            clock.need.given += MIB;
            clock.pauses(pause, &format!("{files} files in one table"));
        }
    }

    /// A request stands from the evaluation that finds a table owed until a
    /// landing of any cause, or until nothing is owed once its pause is over;
    /// it is counted once. Past the stop's barrier none is made.
    #[test]
    fn a_request_is_counted_once_and_any_landing_answers_it() {
        let mut clock = Clock::owed(true);
        clock.attempt(0, 0, true);
        for _ in 0..3 {
            assert_eq!(clock.pace.due(clock.now, &clock.need), None, "within the pause");
        }
        let stats = clock.pace.stats();
        assert_eq!((stats.requests, stats.attempts, stats.wait_ms), (2, 1, 2_000));
        // A manual checkpoint lands: asked again, and owed again.
        clock.pace.begun(clock.now, CkptCause::Manual, &clock.need);
        clock.pace.landed();
        clock.pace.at_rest(clock.now, MIB);
        assert_eq!((clock.pace.stats().wait_ms, clock.pace.stats().attempts), (0, 1));
        clock.pauses(2 * S, "another's landing neither ends the pause nor moves it");
        assert_eq!(clock.pace.stats().requests, 3);
        // What was owed is gone by the time the pause is over.
        clock.attempt(0, 0, true);
        assert_eq!(clock.pace.due(clock.now, &clock.need), None);
        clock.need.owed = None;
        assert_eq!(clock.pace.due(Nanos(clock.now.0 + 30 * S), &clock.need), None);
        assert_eq!((clock.pace.stats().requests, clock.pace.stats().wait_ms), (4, 0));
        clock.need.owed = owed(true, false);
        clock.now = Nanos(clock.now.0 + 30 * S);
        assert!(clock.pace.due(clock.now, &clock.need).is_some());
        assert_eq!(clock.pace.stats().requests, 5, "a new one");
        clock.attempt(0, 0, true);
        assert_eq!(clock.pace.due(clock.now, &clock.need), None);
        assert!(clock.pace.stats().wait_ms > 0, "VACUOUS: no pause runs");
        clock.pace.close();
        assert_eq!(clock.pace.stats().wait_ms, 0, "nothing is waited for");
        assert_eq!(clock.pace.due(Nanos(u64::MAX), &clock.need), None, "past the stop's barrier");
        assert_eq!(clock.pace.stats().requests, 6);
    }
}
