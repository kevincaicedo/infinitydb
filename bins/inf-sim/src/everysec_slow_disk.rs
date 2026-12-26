//! `m2-everysec-slow-disk` (ADR-0263 D1, D3): `everysec` writes on a disk
//! whose flush is longer than the tolerance every other oracle allows. A
//! write is answered when it is applied, so a flush that comes late shows in
//! no reply and, once it has come, in no power cut either: the run ages each
//! answered write itself, at every step, until the disk has it.
//!
//! One seed is one disk, one cell shape and one row of traffic. In a **slow**
//! row a segment takes longer to fill than any wait to rotate can last, and
//! its rotation is timed against the cell's tick; then the traffic stops, and
//! single writes go behind a tick's flush. In a **fast** row one rotation
//! stands behind another.
//!
//! Oracles, each the harness's own reading:
//!
//! - no answered write is older than ADR-0263 D1's bound allows, `F` and `W`
//!   the longest flush and write the cell's own device had in the run and
//!   never a constant (`everysec-age-over`). A write is covered when the
//!   durable layer of the disk holds its bytes under a durable name;
//! - neither `F` nor `W` is longer than the row's disk draws, `F` behind all
//!   the other cells can have ahead (`everysec-bound-wide`): no run excuses
//!   an age by the flushes it sends;
//! - `INFO`'s age is never under the harness's (`everysec-info-under`), its
//!   maximum is the greatest the harness saw (`everysec-info-max`), and at
//!   rest its age is 0 on every cell (`everysec-age-at-rest`);
//! - a node booted on a power cut of the disk, taken at a drawn instant,
//!   serves every cell's newest covered write (`everysec-covered-lost`): what
//!   the first oracle calls covered is what a cut leaves.
//!
//! A run that does not reach what its row is for is red as `VACUOUS`: in a
//! slow row a rotation while a due stands, a flush of the next segment ahead
//! of a due, and an age above the tick's period and a flush; in a fast row a
//! frame that waited to rotate. The rotations are read from the product's own
//! count, as wiring and not as a verdict.

use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::rc::Rc;

use inf_foundation::hash64;
use inf_foundation::rng::{Entropy, SplitMix64};
use inf_foundation::time::{Clock, Nanos, VirtualClock};
use inf_log::fs::sim::{CallCursor, DiskCall, DiskFile, Layer, SimDisk, StallConfig};
use inf_log::fs::{SegmentFile, SegmentFs};
use inf_server::SegmentIoMode;
use inf_store::SlotRouter;

use crate::driver::{Fold, Violations};
use crate::durable::{
    DurableScenario, DurableWorkload, MiniClient, Node, TraceObserver, WakeLeg, boot, build_disk,
    encode,
};
use crate::net::{DeviceTimes, Plant};
use crate::resp::reply_len;

const MS: u64 = 1_000_000;
/// The tick's period, D1's `P`.
const PERIOD_NS: u64 = 1_000 * MS;
const EVERYSEC_NS: &[u8] = b"es";
const ALWAYS_NS: &[u8] = b"al";
/// A flush's length, and the scheduler step that goes with it: a flush is
/// ten steps at least.
const FLUSH_STEP_NS: [(u64, u64); 6] = [
    (4 * MS, MS / 5),
    (100 * MS, MS),
    (300 * MS, 2 * MS),
    (500 * MS, 4 * MS),
    (1_000 * MS, 4 * MS),
    (2_000 * MS, 4 * MS),
];
/// Steps an answer or a completion may lag the instant D1 counts from: a
/// command's arrival, its frame, the write, the flush and the answer, each a
/// step late, and the tick's own.
const LAG_STEPS: u64 = 12;
/// `always` writes a client sends ahead of their answers. An `everysec`
/// writer sends none: the answers of commands ahead of one that waits for
/// room in the ring are held with it, and the age is counted from the answer.
const ALWAYS_IN_FLIGHT_MAX: usize = 64;
/// The room a slow row's filler leaves in a segment for the write that
/// rotates it, which has to be larger than what is left.
const ROOM_BYTES: u64 = 40 << 10;
/// That write's largest value.
const ROTATOR_BYTES_MAX: u64 = 56 << 10;
/// The most a small write's record takes.
const SMALL_RECORD_BYTES: u64 = 128;
/// Steps the filler ends ahead of the rotation: the bytes of that write
/// arrive a receive buffer a step.
const PRIME_STEPS: u64 = 40;
/// Rounds of a slow row's quiet phase: the least, and the most it goes on to
/// until a write of its own has waited for a whole period and a flush.
const QUIET_ROUNDS: (u64, u64) = (3, 48);
/// How long the drain after the last write may take, over the bound.
const DRAIN_BOUNDS: u64 = 4;
/// What a value begins with, once in it; no key and no filler holds it.
const MARK: u8 = b'@';
const TOKEN_BYTES: usize = 14;

/// Whether a cell's segments fill slower than any wait to rotate lasts.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Fill {
    Slow,
    Fast,
}

/// What the disk does wrong once the boot has ended: nothing in a drawn row.
/// The others turn the run's verdicts red.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DiskFault {
    None,
    /// It ends each flush and has kept nothing.
    Lies,
    /// It ends no flush but a write's own.
    Holds,
}

/// One seed's row: the disk, the cells and the traffic.
#[derive(Clone, Debug)]
pub struct EverysecSlowDiskScenario {
    pub seed: u64,
    pub fill: Fill,
    pub cells: u16,
    pub io_mode: SegmentIoMode,
    /// An `always` namespace exists, which zero-fills `Direct` segments.
    pub always_ns: bool,
    /// One `always` write each 10 ms beside the `everysec` ones.
    pub always_writes: bool,
    pub frames_in_flight: u8,
    /// The mean time between two `everysec` writes of a cell.
    pub gap_ns: u64,
    pub flush_ns: u64,
    pub write_ns: u64,
    /// Three ops in ten take up to twice as long.
    pub tail: bool,
    /// A next segment waits for a recycled file, up to a quarter of a fill.
    pub next_late: bool,
    pub step_ns_max: u64,
    pub segment_bytes: u32,
    pub fault: DiskFault,
}

impl EverysecSlowDiskScenario {
    #[must_use]
    pub fn m2_everysec_slow_disk(seed: u64) -> EverysecSlowDiskScenario {
        let mut rng = SplitMix64::new(seed ^ 0xE5EC_510D);
        // Not the seed's parity: a sweep's shard takes seeds a stride apart.
        let slow = SplitMix64::new(seed ^ 0xE5EC_F119).next_below(2) == 0;
        let fill = if slow { Fill::Slow } else { Fill::Fast };
        let (flush_ns, step_ns_max) = FLUSH_STEP_NS[rng.next_below(6) as usize];
        let tail = flush_ns <= 1_000 * MS && rng.next_below(2) == 0;
        // The cells share the disk's one line, so more of them see a longer
        // flush each: a slow row's run stays under two minutes.
        let cells_max = match flush_ns * (1 + u64::from(tail)) / MS {
            0..=300 => 3,
            301..=1_000 => 2,
            _ => 1,
        };
        let cells = 1 + rng.next_below(cells_max) as u16;
        // Frames that land as slowly as a flush fill no segment ahead of one.
        let landings = [flush_ns / 40, flush_ns / 4, flush_ns / 2, flush_ns * 2];
        let write_ns = landings[match (fill, flush_ns <= 100 * MS) {
            (Fill::Fast, _) => rng.next_below(2),
            (Fill::Slow, true) => rng.next_below(4),
            (Fill::Slow, false) => rng.next_below(3),
        } as usize];
        let direct = rng.next_below(2) == 0;
        let always_ns = rng.next_below(2) == 0;
        let gap_ns = match (fill, flush_ns >= 500 * MS) {
            (Fill::Slow, true) => (20 + rng.next_below(21)) * MS,
            (Fill::Slow, false) => (5 + rng.next_below(36)) * MS,
            (Fill::Fast, _) => ((5 + rng.next_below(6)) * MS).min(flush_ns / 4),
        };
        let always_writes = always_ns && rng.next_below(2) == 0;
        // A frame that is its own flush lands as slowly as one, so a cell with
        // one such frame out has its next segment before it needs it.
        let frames_min = 1 + u8::from(fill == Fill::Fast && direct && always_writes);
        let mut scenario = EverysecSlowDiskScenario {
            seed,
            fill,
            cells,
            io_mode: if direct { SegmentIoMode::Direct } else { SegmentIoMode::Buffered },
            always_ns,
            always_writes,
            frames_in_flight: frames_min.max(1 + rng.next_below(3) as u8),
            gap_ns,
            flush_ns,
            write_ns,
            tail,
            // Nothing times a next segment that is made late, so in a slow row
            // its flush meets a tick by its length.
            next_late: direct
                && always_ns
                && (fill == Fill::Fast || flush_ns >= 300 * MS)
                && rng.next_below(2) == 0,
            step_ns_max,
            segment_bytes: (16 << 10) << rng.next_below(3),
            fault: DiskFault::None,
        };
        if fill == Fill::Slow {
            scenario.segment_bytes = scenario.slow_segment_bytes();
        }
        scenario
    }

    /// Whether the cell writes zeros over a next segment and flushes them.
    #[must_use]
    pub fn zero_fills(&self) -> bool {
        self.always_ns && self.io_mode == SegmentIoMode::Direct
    }

    /// The longest op the disk draws of a kind whose shortest is `base_ns`.
    fn longest(&self, base_ns: u64) -> u64 {
        if self.tail { 2 * base_ns } else { base_ns }
    }

    /// The longest a flush of a cell can take: the disk's longest, behind all
    /// that each other cell can have on the one line at once, which is a due's
    /// flush, a rotation's seal, and the next segment's directory and zeros.
    fn flush_ns_longest(&self) -> u64 {
        let each = 3 + u64::from(self.zero_fills());
        (1 + each * (u64::from(self.cells) - 1)) * self.longest(self.flush_ns)
    }

    /// The longest ops the row's disk can show a cell, whatever the cells
    /// send: no bound of a run is over the one these make.
    fn times_longest(&self) -> DeviceTimes {
        let lag = LAG_STEPS * self.step_ns_max;
        let mut times = DeviceTimes::default();
        (times.flush_ns_max, times.write_ns_max) =
            (self.flush_ns_longest() + lag, self.longest(self.write_ns) + lag);
        times
    }

    /// The least time a segment must take to fill for no frame to wait to
    /// rotate (D1's exceptions), the next segment's zeros written first.
    fn fill_ns_min(&self, flush_ns: u64, write_ns: u64) -> u64 {
        let free = 4 * flush_ns + 2 * write_ns + self.zeros_ns(write_ns);
        if self.next_late { free.max(8 * flush_ns) } else { free }
    }

    /// How long a next segment's zeros take to land, a slice at a time.
    fn zeros_ns(&self, write_ns: u64) -> u64 {
        let slices = self.segment_bytes.div_ceil(inf_log::ZERO_FILL_SLICE_BYTES);
        if self.zero_fills() { u64::from(slices) * write_ns } else { 0 }
    }

    /// How long a slow row's segment lasts before its rotation may be timed,
    /// the cell's longest flush so far `flush_ns` and its longest write
    /// `write_ns`.
    fn life_ns(&self, flush_ns: u64, write_ns: u64) -> u64 {
        let flush = flush_ns.max(self.flush_ns_longest());
        let least = self.fill_ns_min(flush, write_ns.max(self.longest(self.write_ns)));
        // Two ticks at least with no rotation between: the first write behind
        // one waits for the next.
        (least + least / 8).max(2 * PERIOD_NS) + LAG_STEPS * self.step_ns_max
    }

    /// The largest frame a cell seals, which is under half a segment.
    fn ring_bytes(&self) -> u64 {
        let segment = inf_server::SegmentConfig {
            segment_bytes: self.segment_bytes,
            io_mode: self.io_mode,
            recycle_slots: u8::from(self.next_late),
            ..Default::default()
        };
        u64::from(inf_log::max_staging_capacity_bytes(segment))
    }

    /// The frame a small write makes, on the segment.
    fn frame_bytes(&self) -> u64 {
        if self.io_mode == SegmentIoMode::Direct { 4_096 } else { 512 }
    }

    /// The most the row's small writes put in a segment in `ns`: a frame
    /// each, but for those that have to share the frames that can land.
    fn small_bytes(&self, ns: u64) -> u64 {
        let everysec = ns / (self.gap_ns * 3 / 4) + 1;
        let always = if self.always_writes { ns / (10 * MS) + 1 } else { 0 };
        let writes = everysec + always;
        let landings = u64::from(self.frames_in_flight) * (ns / self.write_ns + 1) + 1;
        writes.min(landings) * self.frame_bytes() + writes * SMALL_RECORD_BYTES
    }

    /// A slow row's segment: what its small writes put in one before its
    /// rotation is due and timed, and half as much again.
    fn slow_segment_bytes(&self) -> u32 {
        // Its zeros are a part of its life, and they grow with it.
        let mut sized = self.clone();
        for _ in 0..4 {
            let small = sized.small_bytes(sized.life_ns(0, 0) + 2 * PERIOD_NS);
            let bytes = (small * 3 / 2 + 4 * ROOM_BYTES).next_multiple_of(64 << 10);
            sized.segment_bytes = u32::try_from(bytes).expect("a slow row's segment is some MiB");
        }
        sized.segment_bytes
    }

    /// How long after its answer a write may be uncovered (ADR-0263 D1), at
    /// the longest flush and write of the cell's own device.
    fn allowance_ns(&self, times: DeviceTimes) -> u64 {
        let (flush, write) = (times.flush_ns_max, times.write_ns_max);
        let fills = u64::from(self.zero_fills());
        let row = PERIOD_NS.max(2 * flush) + 2 * write + (2 + fills) * flush;
        // Writes that land slower than half a flush.
        let slow_landing = (3 + fills) * (write + flush);
        let bound = match self.fill {
            Fill::Slow => row.max(slow_landing),
            // With the waits to rotate, which the zeros still to come lengthen.
            Fill::Fast => {
                let waits = (2 + fills) * flush;
                (row.max(slow_landing) + waits).max(2 * self.zeros_ns(write) + 3 * flush)
            }
        };
        bound + LAG_STEPS * self.step_ns_max
    }

    fn harness(&self) -> DurableScenario {
        DurableScenario {
            seed: self.seed,
            workload: DurableWorkload::KeyValue,
            cells: self.cells,
            always_writers: 0,
            esec_think_ns_max: 0,
            always_think_ns_max: 0,
            esec_writers: 0,
            mem_writers: 0,
            ops_per_writer: 0,
            keys_per_writer: 0,
            value_max: 0,
            value_pad_max: 0,
            step_ns_max: self.step_ns_max,
            double_cut: false,
            plant: Plant::None,
            segment_bytes: self.segment_bytes,
            // No checkpoint: D1's figures leave its flushes out.
            ckpt_interval_bytes: 0,
            ckpt_stream_bytes_per_sec: None,
            ckpt_section_bytes: None,
            ckpt_section_bound: None,
            stall: Some(StallConfig {
                base_ns: self.flush_ns,
                through_base_ns: self.flush_ns,
                write_base_ns: self.write_ns,
                tail_permille: if self.tail { 300 } else { 0 },
                tail_mult: 1,
                ..StallConfig::write_reorder()
            }),
            replay_canary: false,
            clean_stop: false,
            io_mode: self.io_mode,
            frames_in_flight: self.frames_in_flight,
            device: Default::default(),
            budget_oracle: false,
            ckpt_overrun: None,
            reorder_oracle: false,
            ckpt_direct_refused_after: None,
            fill: Default::default(),
            group: Default::default(),
            ack_wakes_per_turn: inf_server::limits::ACK_WAKES_PER_TURN,
            prelude: None,
            recycle_slots: u8::from(self.next_late),
            prealloc: inf_server::PreallocPolicy::DEFAULT,
            recycle_oracle: false,
            recycle_open_fault: false,
            lift_regime: false,
            staging_parks_allowed: false,
            spin_iters: DurableScenario::SPIN_ITERS,
            tier_budget: None,
            epoch_marks: None,
            ledger_wedge: None,
            stop_tick: false,
            fill_dense: false,
            wake: WakeLeg::OFF,
            mget_audits: None,
        }
    }
}

/// The row a seed drew: how its segments fill, and whether they are zeroed.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Row {
    pub fast: bool,
    pub zero_fills: bool,
    pub always_writes: bool,
}

/// What one run reached of what its row is for.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Engaged {
    /// Rotations while a due stood.
    pub rotations_under_due: u64,
    /// Flushes of a next segment that ended ahead of a standing due's.
    pub next_flushes_ahead: u64,
    /// Times a cell of a slow row owed nothing and had no flush out.
    pub rests: u64,
    /// Steps at which a cell's oldest write was over the period and a flush:
    /// in a slow row its quiet phase's alone, which is there to show one.
    pub ages_over: u64,
    /// Writes whose frame, the first of its segment, landed later than the
    /// frames ahead of it and its own take: it waited to rotate.
    pub frame_waits: u64,
}

#[derive(Default)]
pub struct EverysecSlowDiskReport {
    pub row: Row,
    pub engaged: Engaged,
    /// The greatest age, and the bound of the cell it was at.
    pub age_ns_max: u64,
    pub allowance_ns: u64,
    pub writes_covered: u64,
    pub always_answered: u64,
    pub rotations: u64,
    pub infos: u64,
    pub cuts: u64,
    pub scheduler_steps: u64,
    pub sim_seconds: f64,
    pub violations: Violations,
    pub trace: Vec<u8>,
    pub trace_hash: u64,
    pub state_hash: u64,
}

impl EverysecSlowDiskReport {
    #[must_use]
    pub fn ok(&self) -> bool {
        self.violations.is_empty()
    }

    /// An `INFO` answer: `floor_ns` is the least the harness's oldest write
    /// was old while it was under way. Both instants are cut to whole
    /// milliseconds.
    fn judge_info(&mut self, age_ms: u64, floor_ns: u64) {
        self.infos += 1;
        if (age_ms + 1) * MS < floor_ns {
            let what = format!("INFO's age is {age_ms} ms, a write {floor_ns} ns old is uncovered");
            self.violations.push_named("everysec-info-under", what);
        }
    }

    /// `INFO` of `cell` with every write covered: its age, its maximum, and
    /// the greatest age the harness saw, which the cell counted from up to
    /// `lag_ms` before.
    fn judge_rest(&mut self, cell: usize, ages_ms: (u64, u64), greatest_ms: u64, lag_ms: u64) {
        let (age_ms, max_ms) = ages_ms;
        if age_ms != 0 {
            let what = format!("cell {cell}: INFO's age is {age_ms} ms with every write covered");
            self.violations.push_named("everysec-age-at-rest", what);
        }
        if max_ms + 1 < greatest_ms || max_ms > greatest_ms + lag_ms {
            let what =
                format!("cell {cell}: INFO's maximum is {max_ms} ms, the run's {greatest_ms}");
            self.violations.push_named("everysec-info-max", what);
        }
    }

    /// What the node on a cut answers for `cell`'s newest write covered
    /// before it.
    fn judge_cut(&mut self, cell: usize, serial: u64, reply: &[u8]) {
        self.cuts += 1;
        if !tokens(reply).iter().any(|(read, _)| *read == serial) {
            let what = format!(
                "cell {cell}: write {serial} was covered before the cut, and the node on it \
                 answers {}",
                String::from_utf8_lossy(&reply[..reply.len().min(64)]).escape_debug()
            );
            self.violations.push_named("everysec-covered-lost", what);
        }
    }

    /// The greatest age of `cell` against the bound at the longest flush and
    /// write of its own device, and the least time a segment took to fill
    /// against what a slow row is.
    fn judge_cell(
        &mut self,
        scenario: &EverysecSlowDiskScenario,
        cell: usize,
        (age, fill_ns_min): (Age, u64),
        times: DeviceTimes,
    ) {
        let allowance_ns = scenario.allowance_ns(times);
        if age.ns >= self.age_ns_max {
            (self.age_ns_max, self.allowance_ns) = (age.ns, allowance_ns);
        }
        if age.ns > allowance_ns {
            let what = format!(
                "cell {cell}: write {} was answered and uncovered for {} ms at {} ms, over the {} \
                 ms of a flush of {} and a write of {} ({scenario:?})",
                age.serial,
                age.ns / MS,
                age.at.0 / MS,
                allowance_ns / MS,
                times.flush_ns_max / MS,
                times.write_ns_max / MS,
            );
            self.violations.push_named("everysec-age-over", what);
        }
        // The bound is as long as the ops it is made of, so they have a bound
        // of their own: a cell that floods the disk's line excuses no age.
        let longest = scenario.times_longest();
        if times.flush_ns_max > longest.flush_ns_max || times.write_ns_max > longest.write_ns_max {
            let what = format!(
                "cell {cell}: a flush of {} ms and a write of {}, where the row's disk and its \
                 cells allow {} and {}: the age's bound excuses too much ({scenario:?})",
                times.flush_ns_max / MS,
                times.write_ns_max / MS,
                longest.flush_ns_max / MS,
                longest.write_ns_max / MS,
            );
            self.violations.push_named("everysec-bound-wide", what);
        }
        let least = scenario.fill_ns_min(times.flush_ns_max, times.write_ns_max);
        if scenario.fill == Fill::Slow && fill_ns_min < least {
            let what = format!(
                "VACUOUS: cell {cell}: a segment filled in {} ms, under the {} ms of a slow row",
                fill_ns_min / MS,
                least / MS
            );
            self.violations.push_named("everysec-fill-short", what);
        }
    }

    /// Whether the run reached what its row is for.
    fn judge_reach(&mut self, scenario: &EverysecSlowDiskScenario) {
        let engaged = self.engaged;
        let reached = match scenario.fill {
            Fill::Slow => {
                engaged.rotations_under_due > 0
                    && engaged.next_flushes_ahead > 0
                    && engaged.ages_over > 0
            }
            Fill::Fast => engaged.frame_waits > 0,
        };
        if !reached || self.cuts == 0 || self.infos == 0 {
            let (cuts, infos) = (self.cuts, self.infos);
            let what = format!("VACUOUS: {engaged:?}, {cuts} cuts, {infos} INFOs ({scenario:?})");
            self.violations.push_named("everysec-not-engaged", what);
        }
    }
}

/// A sweep's rows, how near the bound they came, and what they reached.
#[derive(Debug, Default)]
pub struct EverysecSlowDiskFold {
    seeds: u64,
    /// Seeds by row: slow then fast, bare then zero-filled.
    rows: [u64; 4],
    always_writes: u64,
    /// The nearest a run's greatest age came to its bound, in thousandths,
    /// by the same rows.
    nearest: [u64; 4],
    engaged: Engaged,
    covered: u64,
    cuts: u64,
}

/// The shard's seeds from which each row must have been drawn.
const SHARD_ROWS_SEEDS: u64 = 64;

impl Fold for EverysecSlowDiskFold {
    type Report = EverysecSlowDiskReport;

    fn absorb(&mut self, report: &Self::Report) {
        let row = 2 * usize::from(report.row.fast) + usize::from(report.row.zero_fills);
        self.seeds += 1;
        self.rows[row] += 1;
        self.always_writes += u64::from(report.row.always_writes);
        let near = report.age_ns_max * 1_000 / report.allowance_ns.max(1);
        self.nearest[row] = self.nearest[row].max(near);
        let (sum, run) = (&mut self.engaged, report.engaged);
        sum.rotations_under_due += run.rotations_under_due;
        sum.next_flushes_ahead += run.next_flushes_ahead;
        sum.rests += run.rests;
        sum.ages_over += run.ages_over;
        sum.frame_waits += run.frame_waits;
        self.covered += report.writes_covered;
        self.cuts += report.cuts;
    }

    fn coverage(&self) -> String {
        let Self { rows: [slow, slow_zeros, fast, fast_zeros], nearest, engaged, .. } = self;
        format!(
            "{slow} slow rows, {slow_zeros} with a zero-fill, {fast} fast, {fast_zeros} with one, \
             {} beside `always` writes; the greatest age over its bound, in thousandths, by row: \
             {nearest:?}; {} rotations under a standing due, {} next-segment flushes ahead of one, \
             {} rests, {} steps at an age over the period and a flush, {} frames waited to \
             rotate; {} writes covered, {} read back from a cut",
            self.always_writes,
            engaged.rotations_under_due,
            engaged.next_flushes_ahead,
            engaged.rests,
            engaged.ages_over,
            engaged.frame_waits,
            self.covered,
            self.cuts,
        )
    }

    fn manifest_tail(&self) -> String {
        let Self { rows: [slow, slow_zeros, fast, fast_zeros], engaged, covered, cuts, .. } = self;
        let nearest = self.nearest.iter().max().expect("four rows");
        format!(
            "slow={slow} slow_zeros={slow_zeros} fast={fast} fast_zeros={fast_zeros} \
             nearest_permille={nearest} rotations_under_due={} next_flushes_ahead={} \
             frame_waits={} covered={covered} cuts={cuts}",
            engaged.rotations_under_due, engaged.next_flushes_ahead, engaged.frame_waits,
        )
    }

    /// Each run answers for its own row; the shard for every row drawn.
    fn shard_end_clauses(&self) -> Vec<String> {
        if self.seeds >= SHARD_ROWS_SEEDS && self.rows.contains(&0) {
            return vec![format!("VACUOUS everysec-rows: seeds by row {:?}", self.rows)];
        }
        Vec::new()
    }
}

/// One `everysec` write the harness sent and the disk has not yet covered or
/// the client not yet read the answer of.
struct Sent {
    serial: u64,
    key: Vec<u8>,
    bytes: u64,
    answered_at: Option<Nanos>,
    /// Its token's place on the disk, once its frame has landed.
    place: Option<(PathBuf, u64)>,
    covered: bool,
}

/// One cell as the harness sees it: its two clients, the writes under way
/// and what the disk's log says of its segments.
struct CellRun {
    cell: usize,
    log_dir: PathBuf,
    /// A hash tag whose keys the cell owns.
    tag: String,
    everysec: Client,
    always: Option<Client>,
    /// Sends the writes that rotate a slow row's segments, each but for its
    /// end ahead of the instant it is for.
    rotator: Client,
    /// The rotator's write whose end is still to be sent, by its key.
    primed: Option<(Vec<u8>, u64)>,
    sent: VecDeque<Sent>,
    serial: u64,
    /// The newest write the disk has under a barrier, and its key.
    covered: Option<(u64, Vec<u8>)>,
    /// When each `always` write under way was sent.
    always_sent: VecDeque<Nanos>,
    always_serial: u64,
    next_write: Nanos,
    next_always: Nanos,
    calls: CallCursor,
    /// The segment frames land in, and its last landed frame's end.
    active: u32,
    level: u64,
    rotations: u64,
    rotated_at: Nanos,
    /// Rotations sent ahead of a tick.
    led: u64,
    fill_ns_min: u64,
    /// The everysec timer's next deadline, and when it last fired. Read off
    /// the cell's timer set to time the traffic, never for a verdict.
    tick_due: Option<Nanos>,
    ticked_at: Nanos,
    /// The run's greatest age, and that of the cell's life before the run:
    /// `INFO`'s maximum is the life's.
    age: Age,
    booted_age_ns: u64,
    ages_over: u64,
    /// The longest a write of the last landed frame's kind took.
    landing_ns: u64,
    frame_waits: u64,
}

/// A write of the cell's that landed in a segment.
struct Landed<'a> {
    path: &'a Path,
    offset: u64,
    end: u64,
    /// Answered before it, a write waited for more than its frame and the
    /// one ahead of it to land.
    unhindered: Nanos,
}

/// The oldest a write of the cell was, and which.
#[derive(Clone, Copy, Debug, Default)]
struct Age {
    ns: u64,
    serial: u64,
    at: Nanos,
}

/// A client whose commands go ahead of their answers, each answered `+OK`.
struct Client {
    fd: std::os::fd::RawFd,
    cell: usize,
    rx: Vec<u8>,
}

impl Client {
    /// Connected to `cell`, in the namespace `ns`.
    fn connect(run: &mut Bench<'_>, cell: usize, ns: &[u8]) -> Result<Client, String> {
        let fd = run.node.nets[cell].borrow_mut().connect();
        let mut client = Client { fd, cell, rx: Vec::new() };
        client.send(run.node, &[b"INF.NS", b"USE", ns]);
        for _ in 0..STALL_STEPS {
            run.step()?;
            if client.answers(run.node)? == 1 {
                return Ok(client);
            }
        }
        Err(format!("cell {cell}: INF.NS USE has no answer"))
    }

    fn send(&self, node: &Node, argv: &[&[u8]]) {
        node.nets[self.cell].borrow_mut().client_send(self.fd, &encode(argv));
    }

    /// The `+OK`s that arrived; any other reply is an error.
    fn answers(&mut self, node: &Node) -> Result<usize, String> {
        self.rx.extend(node.nets[self.cell].borrow_mut().client_recv(self.fd));
        let mut answers = 0;
        while let Some(len) = reply_len(&self.rx) {
            let reply: Vec<u8> = self.rx.drain(..len).collect();
            if reply != b"+OK\r\n" {
                return Err(format!(
                    "cell {}: a write answered {}",
                    self.cell,
                    reply.escape_ascii()
                ));
            }
            answers += 1;
        }
        Ok(answers)
    }
}

fn token(serial: u64) -> String {
    format!("{}{serial:012x}{}", char::from(MARK), char::from(MARK))
}

/// The tokens in `bytes`, each with its offset.
fn tokens(bytes: &[u8]) -> Vec<(u64, u64)> {
    let mut found = Vec::new();
    let mut at = 0;
    while let Some(next) = bytes[at..].iter().position(|byte| *byte == MARK) {
        let begin = at + next;
        let whole = bytes.get(begin..begin + TOKEN_BYTES).filter(|text| text.ends_with(&[MARK]));
        let digits = whole.and_then(|text| std::str::from_utf8(&text[1..TOKEN_BYTES - 1]).ok());
        match digits.and_then(|digits| u64::from_str_radix(digits, 16).ok()) {
            Some(serial) => {
                found.push((serial, begin as u64));
                at = begin + TOKEN_BYTES;
            }
            None => at = begin + 1,
        }
    }
    found
}

/// The bytes `[offset, offset + len)` of `path` in `layer`, cut at its end.
fn bytes_of(disk: &SimDisk, layer: Layer, path: &Path, offset: u64, len: usize) -> Vec<u8> {
    disk.read_back(layer, |disk| {
        let mut bytes = vec![0; len];
        let read = disk.open_read(path).and_then(|file| file.read_at(offset, &mut bytes));
        bytes.truncate(read.unwrap_or(0));
        bytes
    })
}

fn segment_id(path: &Path) -> Option<u32> {
    path.file_name()?.to_str()?.strip_prefix("seg-")?.strip_suffix(".ilog")?.parse().ok()
}

/// The node under test, its clock and its disk.
struct Bench<'a> {
    scenario: &'a EverysecSlowDiskScenario,
    node: &'a mut Node,
    rng: &'a mut SplitMix64,
    clock: &'a Rc<VirtualClock>,
    disk: &'a SimDisk,
    steps: u64,
}

impl Bench<'_> {
    /// One scheduler step; answers the instant its iterations ran at.
    fn step(&mut self) -> Result<Nanos, String> {
        let ran_at = self.clock.now();
        self.steps += 1;
        let step_ns_max = self.scenario.step_ns_max;
        self.node
            .step(self.rng, self.clock, self.disk, step_ns_max)
            .map_err(|err| format!("step: {err}"))?;
        Ok(ran_at)
    }

    /// Steps until the disk has ended every flush of the boot and of the
    /// namespaces' making: D1's bound leaves a boot's out.
    fn settle(&mut self) -> Result<(), String> {
        let mut quiet = 0;
        for _ in 0..STALL_STEPS {
            self.step()?;
            let cells = 0..usize::from(self.scenario.cells);
            let held: usize = cells.clone().map(|cell| self.node.driver(cell).barriers_out()).sum();
            quiet = if held == 0 { quiet + 1 } else { 0 };
            if quiet == LAG_STEPS {
                cells.for_each(|cell| self.node.driver(cell).restart_times());
                return Ok(());
            }
        }
        Err("the boot's flushes never end".into())
    }
}

impl CellRun {
    fn new(run: &mut Bench<'_>, cell: usize) -> Result<CellRun, String> {
        let everysec = Client::connect(run, cell, EVERYSEC_NS)?;
        let always = if run.scenario.always_writes {
            Some(Client::connect(run, cell, ALWAYS_NS)?)
        } else {
            None
        };
        let rotator = Client::connect(run, cell, EVERYSEC_NS)?;
        let now = run.clock.now();
        Ok(CellRun {
            cell,
            tag: tag_of(run.scenario.cells, cell),
            log_dir: Path::new(DATA_DIR).join(format!("shard-{cell}")).join("log"),
            everysec,
            always,
            rotator,
            primed: None,
            sent: VecDeque::new(),
            serial: 0,
            covered: None,
            always_sent: VecDeque::new(),
            always_serial: 0,
            next_write: now,
            next_always: now,
            calls: run.disk.call_cursor(),
            active: 0,
            level: 0,
            rotations: rotations(run.node, cell),
            rotated_at: now,
            led: 0,
            fill_ns_min: u64::MAX,
            tick_due: None,
            ticked_at: Nanos::ZERO,
            age: Age::default(),
            booted_age_ns: 0,
            ages_over: 0,
            landing_ns: 0,
            frame_waits: 0,
        })
    }

    /// The run begins: what the boot's flushes did to an age is not its.
    fn begin(&mut self, now: Nanos) {
        (self.booted_age_ns, self.age) = (self.age.ns, Age::default());
        (self.fill_ns_min, self.ages_over, self.frame_waits) = (u64::MAX, 0, 0);
        (self.rotated_at, self.next_write, self.next_always) = (now, now, now);
    }

    /// Whether a due stands: a write answered before the last tick is not
    /// covered, or an `always` write waits for its flush.
    fn due_stands(&self, now: Nanos, step_ns: u64) -> bool {
        let answered = self.sent.iter().find(|sent| !sent.covered).and_then(|s| s.answered_at);
        let ticked = answered.is_some_and(|at| at < self.ticked_at);
        ticked || self.always_sent.front().is_some_and(|at| now.0 >= at.0 + 3 * step_ns)
    }

    /// The age of the oldest answered write a cut would take now.
    fn age_ns(&self, now: Nanos) -> Option<(u64, u64)> {
        let oldest = self.sent.iter().find(|sent| !sent.covered)?;
        Some((now.saturating_sub(oldest.answered_at?).0, oldest.serial))
    }

    fn write(&mut self, node: &Node, pad: usize) {
        self.serial += 1;
        let key = format!("{{{}}}:{}", self.tag, self.serial).into_bytes();
        let mut value = token(self.serial).into_bytes();
        value.resize(TOKEN_BYTES + pad, b'p');
        self.everysec.send(node, &[b"SET", &key, &value]);
        self.note_sent(key, value.len() as u64);
    }

    fn note_sent(&mut self, key: Vec<u8>, bytes: u64) {
        let serial = self.serial;
        self.sent.push_back(Sent {
            serial,
            key,
            bytes,
            answered_at: None,
            place: None,
            covered: false,
        });
    }

    /// Whether a write waits for its answer: the next is not sent, so the
    /// cell stages them in their order.
    fn waits(&self) -> bool {
        self.sent.back().is_some_and(|sent| sent.answered_at.is_none())
    }

    /// Reads what the step did: the disk's calls, the answers, the timer.
    fn read_step(
        &mut self,
        bench: &Bench<'_>,
        ran_at: Nanos,
        engaged: &mut Engaged,
    ) -> Result<(), String> {
        let step_ns = bench.scenario.step_ns_max;
        // Before the step's own flushes: the one that covers a write ends its
        // age at this instant.
        self.read_age(ran_at, bench.scenario.flush_ns);
        let stood = self.due_stands(ran_at, step_ns);
        let times = bench.node.driver(self.cell).device_times();
        let ahead = self.read_disk(bench, ran_at, times);
        let answers = self.everysec.answers(bench.node)? + self.rotator.answers(bench.node)?;
        for _ in 0..answers {
            let waiting = self.sent.iter_mut().find(|sent| sent.answered_at.is_none());
            waiting.ok_or("an answer to no write")?.answered_at = Some(ran_at);
        }
        if let Some(always) = &mut self.always {
            for _ in 0..always.answers(bench.node)? {
                self.always_sent.pop_front().ok_or("an answer to no `always` write")?;
            }
        }
        while self.sent.front().is_some_and(|sent| sent.covered && sent.answered_at.is_some()) {
            self.sent.pop_front();
        }
        let stands = self.due_stands(ran_at, step_ns);
        engaged.next_flushes_ahead += u64::from(stood && stands && ahead);
        let rotations = rotations(bench.node, self.cell);
        if rotations > self.rotations {
            engaged.rotations_under_due += u64::from(stands);
            self.fill_ns_min = self.fill_ns_min.min(ran_at.saturating_sub(self.rotated_at).0);
            (self.rotations, self.rotated_at) = (rotations, ran_at);
        }
        self.read_tick(bench.node, ran_at);
        Ok(())
    }

    /// Takes the disk's calls on the cell's log: the frames that landed, by
    /// the tokens they hold, and, where a barrier ended, which writes it
    /// covered. Answers whether a flush of a segment ahead of the one frames
    /// land in ended.
    fn read_disk(&mut self, bench: &Bench<'_>, ran_at: Nanos, times: DeviceTimes) -> bool {
        let (disk, lag) = (bench.disk, LAG_STEPS * bench.scenario.step_ns_max);
        let (mut barrier, mut ahead) = (false, false);
        for call in self.calls.take() {
            if !call.path.starts_with(&self.log_dir) {
                continue;
            }
            match call.call {
                DiskCall::Write { file: DiskFile::Segment, offset_bytes, end_bytes, through } => {
                    let took = if through { times.flush_ns_max } else { times.write_ns_max };
                    let slack = took + self.landing_ns + lag;
                    let landed = Landed {
                        path: &call.path,
                        offset: offset_bytes,
                        end: end_bytes,
                        unhindered: Nanos(ran_at.0.saturating_sub(slack)),
                    };
                    if self.read_landing(disk, &landed) {
                        self.landing_ns = took;
                    }
                    barrier |= through;
                }
                DiskCall::Sync { file: DiskFile::Segment, .. } => {
                    ahead |= segment_id(&call.path).is_some_and(|id| id > self.active);
                    barrier = true;
                }
                DiskCall::DirectorySync => (ahead, barrier) = (true, true),
                DiskCall::Write { .. }
                | DiskCall::Sync { .. }
                | DiskCall::CheckpointCreate { .. }
                | DiskCall::ManifestRename
                | DiskCall::FinalClose
                | DiskCall::UnlinkTier
                | DiskCall::CreateTier { .. }
                | DiskCall::RemoveTier
                | DiskCall::SegmentCreate { .. }
                | DiskCall::Rename
                | DiskCall::Remove { .. } => {}
            }
        }
        if barrier {
            self.read_covered(disk);
        }
        ahead
    }

    /// Whether what landed is a frame, and of which writes.
    fn read_landing(&mut self, disk: &SimDisk, landed: &Landed<'_>) -> bool {
        let len = usize::try_from(landed.end - landed.offset).expect("one write's bytes");
        let bytes = bytes_of(disk, Layer::Written, landed.path, landed.offset, len);
        // A zero-fill's write is no frame's.
        if bytes.iter().all(|byte| *byte == 0) {
            return false;
        }
        let Some(id) = segment_id(landed.path) else { return false };
        let first = id > self.active;
        if first {
            (self.active, self.level) = (id, 0);
        }
        if id == self.active {
            self.level = self.level.max(landed.end);
        }
        for (serial, at) in tokens(&bytes) {
            if let Some(sent) = self.sent.iter_mut().find(|sent| sent.serial == serial) {
                sent.place = Some((landed.path.to_path_buf(), landed.offset + at));
                let waited = sent.answered_at.is_some_and(|at| at < landed.unhindered);
                self.frame_waits += u64::from(first && waited);
            }
        }
        true
    }

    /// Writes are covered in their order: one is once its bytes are in the
    /// durable layer, under a durable name, and every write before it is.
    fn read_covered(&mut self, disk: &SimDisk) {
        for sent in self.sent.iter_mut().filter(|sent| !sent.covered) {
            let Some((path, at)) = &sent.place else { return };
            let durable = bytes_of(disk, Layer::Durable, path, *at, TOKEN_BYTES);
            if durable != token(sent.serial).as_bytes() || !disk.name_durable(path) {
                return;
            }
            sent.covered = true;
            self.covered = Some((sent.serial, sent.key.clone()));
        }
    }

    fn read_age(&mut self, now: Nanos, flush_ns: u64) {
        let Some((ns, serial)) = self.age_ns(now) else { return };
        if ns > self.age.ns {
            self.age = Age { ns, serial, at: now };
        }
        self.ages_over += u64::from(ns > PERIOD_NS + flush_ns);
    }

    /// The cell's everysec timer, off its timer set: the tick is the latest
    /// deadline there, a second out when it is armed and every other timer
    /// of these cells nearer.
    fn read_tick(&mut self, node: &Node, ran_at: Nanos) {
        if self.tick_due.is_some_and(|due| ran_at >= due) {
            self.tick_due = None;
            // A nearer timer taken for it fires within the second.
            if self.ticked_at == Nanos::ZERO || ran_at.0 >= self.ticked_at.0 + PERIOD_NS {
                self.ticked_at = ran_at;
            }
        }
        let deadline = node.cell_loop(self.cell).timer_set().next_deadline();
        self.tick_due = self.tick_due.max(deadline);
    }

    /// Sends the step's writes.
    fn traffic(&mut self, bench: &mut Bench<'_>, now: Nanos, engaged: &Engaged) {
        let scenario = bench.scenario;
        let (node, step_ns) = (&*bench.node, scenario.step_ns_max);
        if scenario.always_writes
            && now >= self.next_always
            && self.always_sent.len() < ALWAYS_IN_FLIGHT_MAX
        {
            self.next_always = now.saturating_add(Nanos(10 * MS));
            self.always_serial += 1;
            let key = format!("{{{}}}:a{}", self.tag, self.always_serial % 64);
            let client = self.always.as_ref().expect("an `always` client");
            client.send(node, &[b"SET", key.as_bytes(), b"v"]);
            self.always_sent.push_back(now);
        }
        if self.waits() {
            return;
        }
        let timed = (scenario.fill == Fill::Slow).then(|| self.rotation(bench, now, engaged));
        if let Some(rotation) = timed
            && self.rotate(bench, now, &rotation)
        {
            return;
        }
        // A write a step from the tick on for a few: the first that comes
        // behind it has the longest wait there is.
        let ticked = timed.is_some() && now.0 < self.ticked_at.0 + 3 * step_ns;
        if now < self.next_write && !ticked {
            return;
        }
        let gap = scenario.gap_ns * 3 / 4 + bench.rng.next_below(scenario.gap_ns / 2);
        self.next_write = now.saturating_add(Nanos(gap));
        let pad = match timed {
            None => scenario.ring_bytes() / 4 + bench.rng.next_below(scenario.ring_bytes() / 2),
            Some(rotation) => self.filler(scenario, now, &rotation),
        };
        self.write(node, pad as usize);
    }

    /// When a slow row's segment is rotated: its life over, at the first tick
    /// from there on, by turns behind it, while its due stands, and as long
    /// ahead of it as leaves the next segment's flush out when it comes.
    fn rotation(&self, bench: &Bench<'_>, now: Nanos, engaged: &Engaged) -> Rotation {
        let scenario = bench.scenario;
        let times = bench.node.driver(self.cell).device_times();
        let lived = self.rotated_at.0 + scenario.life_ns(times.flush_ns_max, times.write_ns_max);
        let ahead = engaged.rotations_under_due > engaged.next_flushes_ahead;
        // How long the write takes to land and rotate, beside a flush of a few
        // milliseconds, is not known here: a lead that missed is followed by a
        // longer one.
        let missed = self.led.saturating_sub(engaged.next_flushes_ahead);
        let lead = 3 * scenario.step_ns_max + scenario.flush_ns / 2 * (1 + missed % 4);
        let lead = if ahead { lead } else { 0 };
        let tick = self.tick_due.unwrap_or(now).0;
        let periods = (lived + lead).saturating_sub(tick).div_ceil(PERIOD_NS);
        Rotation { ahead, lived: Nanos(lived), at: Nanos(tick + periods * PERIOD_NS - lead) }
    }

    /// Makes ready the write that rotates the segment, all but its end, and
    /// sends that end at the instant; answers whether it did.
    fn rotate(&mut self, bench: &Bench<'_>, now: Nanos, rotation: &Rotation) -> bool {
        let scenario = bench.scenario;
        let room = u64::from(scenario.segment_bytes).saturating_sub(self.level);
        if self.primed.is_none() && room <= ROTATOR_BYTES_MAX - (2 << 10) {
            let key = format!("{{{}}}:r{}", self.tag, self.rotations).into_bytes();
            let bytes = room + (1 << 10);
            let mut value = vec![b'p'; bytes as usize];
            value.extend([b' '; TOKEN_BYTES]);
            let whole = encode(&[b"SET", &key, &value]);
            let sent = whole.len() - TOKEN_BYTES - 2;
            bench.node.nets[self.cell].borrow_mut().client_send(self.rotator.fd, &whole[..sent]);
            self.primed = Some((key, bytes));
        }
        // The segment the primed write was made for may be gone: it rotates
        // no other, and goes as any write does.
        let lived = now >= rotation.lived;
        let due = lived
            && if rotation.ahead {
                now >= rotation.at
            } else {
                self.due_stands(now, scenario.step_ns_max)
            };
        if !due {
            return false;
        }
        let Some((key, bytes)) = self.primed.take() else { return false };
        self.led += u64::from(rotation.ahead);
        self.serial += 1;
        let end = token(self.serial) + "\r\n";
        bench.node.nets[self.cell].borrow_mut().client_send(self.rotator.fd, end.as_bytes());
        self.note_sent(key, bytes);
        true
    }

    /// A slow row's filler: over the segment's life it brings the level to
    /// where the small writes still to come leave [`ROOM_BYTES`] free.
    fn filler(&self, scenario: &EverysecSlowDiskScenario, now: Nanos, rotation: &Rotation) -> u64 {
        let ends = rotation.at.0.saturating_sub(PRIME_STEPS * scenario.step_ns_max);
        let still = scenario.small_bytes(rotation.at.saturating_sub(now).0);
        let full = u64::from(scenario.segment_bytes).saturating_sub(ROOM_BYTES + still);
        let life = ends.saturating_sub(self.rotated_at.0).max(1);
        let ran = now.saturating_sub(self.rotated_at).0.min(life);
        let line = u128::from(full) * u128::from(ran) / u128::from(life);
        let under_way = self.sent.iter().filter(|sent| sent.place.is_none()).map(|sent| sent.bytes);
        let level = self.level + under_way.sum::<u64>();
        u64::try_from(line).expect("under a segment").saturating_sub(level).min(48 << 10)
    }
}

/// When a slow row's segment is to be rotated.
#[derive(Clone, Copy, Debug)]
struct Rotation {
    /// Ahead of a tick, not behind it.
    ahead: bool,
    /// The segment has lasted as long as a slow row's must.
    lived: Nanos,
    at: Nanos,
}

const DATA_DIR: &str = "node";
/// Steps a setup command or a rebooted node may take.
const STALL_STEPS: u64 = 50_000;

/// A hash tag whose keys `cell` owns.
fn tag_of(cells: u16, cell: usize) -> String {
    let router = SlotRouter::new_contiguous(cells);
    let owned =
        |tag: &String| router.cell_of(SlotRouter::slot_of(tag.as_bytes())).as_usize() == cell;
    (0..u32::MAX).map(|n| format!("t{n}")).find(owned).expect("each cell owns slots")
}

fn rotations(node: &Node, cell: usize) -> u64 {
    node.plane(cell).durable_stats().map_or(0, |stats| stats.segment_rotations)
}

/// `INFO persistence`'s age at one cell, asked over and over: what a reply
/// says is held against the least age the harness saw while it was under way.
struct InfoProbe {
    client: MiniClient,
    asked: bool,
    floor_ns: u64,
}

impl InfoProbe {
    fn ask(&mut self, node: &mut Node) {
        self.client.send(node, &[b"INFO", b"persistence"]);
        (self.asked, self.floor_ns) = (true, u64::MAX);
    }

    /// The two ages of a reply that arrived, in ms.
    fn answer(&mut self, node: &mut Node) -> Option<Result<(u64, u64), String>> {
        let reply = self.client.recv(node)?;
        self.asked = false;
        Some(ages_of(&reply))
    }
}

fn ages_of(reply: &[u8]) -> Result<(u64, u64), String> {
    let text = String::from_utf8_lossy(reply);
    let field = |name: &str| {
        let value = text.lines().find_map(|line| line.strip_prefix(name));
        value.and_then(|value| value.trim().parse().ok()).ok_or(format!("INFO has no {name}"))
    };
    Ok((field("everysec_uncovered_age_ms:")?, field("everysec_uncovered_age_ms_max:")?))
}

/// Runs one seed; every node is dropped before the observer seals, so each
/// cell's census verdict is in the report.
#[must_use]
pub fn run_everysec_slow_disk_scenario(
    scenario: &EverysecSlowDiskScenario,
) -> EverysecSlowDiskReport {
    let observer = TraceObserver::default();
    let row = Row {
        fast: scenario.fill == Fill::Fast,
        zero_fills: scenario.zero_fills(),
        always_writes: scenario.always_writes,
    };
    let mut report = EverysecSlowDiskReport { row, ..Default::default() };
    if let Err(what) = run_observed(scenario, &observer, &mut report) {
        report.violations.push_named("everysec-run-broken", what);
    }
    let sealed = observer.seal();
    report.state_hash = sealed.state_hash;
    report.violations.extend(sealed.census.violations);
    report.trace = observer.trace_bytes();
    report.trace_hash = hash64(&report.trace, 0xE57E);
    report
}

fn run_observed(
    scenario: &EverysecSlowDiskScenario,
    observer: &TraceObserver,
    report: &mut EverysecSlowDiskReport,
) -> Result<(), String> {
    let harness = scenario.harness();
    let clock = Rc::new(VirtualClock::new(Nanos(1)));
    let disk = build_disk(scenario.seed, harness.stall.as_ref());
    let mut rng = SplitMix64::new(scenario.seed ^ 0xE5EC_A6ED);
    let mut node = boot(&harness, PathBuf::from(DATA_DIR), &disk, &clock, observer)
        .map_err(|err| format!("boot: {err}"))?;
    for net in &node.nets {
        net.borrow_mut().deliver_whole();
    }
    create_namespaces(scenario, &mut node, &mut rng, &clock, &disk)?;
    let mut bench =
        Bench { scenario, node: &mut node, rng: &mut rng, clock: &clock, disk: &disk, steps: 0 };
    let mut cells = Vec::new();
    for cell in 0..usize::from(scenario.cells) {
        cells.push(CellRun::new(&mut bench, cell)?);
    }
    begin(&mut bench, &mut cells)?;
    match scenario.fault {
        DiskFault::None => {}
        DiskFault::Lies => {
            bench.node.nets.iter().for_each(|net| net.borrow_mut().arm(Plant::FsyncLies));
        }
        DiskFault::Holds => disk.hold_syncs(Some(|_| true)),
    }
    let driven = drive(&mut bench, &mut cells, report);
    report.scheduler_steps = bench.steps;
    report.sim_seconds = clock.now().0 as f64 / 1e9;
    judge(scenario, &node, &cells, report);
    driven
}

fn create_namespaces(
    scenario: &EverysecSlowDiskScenario,
    node: &mut Node,
    rng: &mut SplitMix64,
    clock: &Rc<VirtualClock>,
    disk: &SimDisk,
) -> Result<(), String> {
    let mut setup = MiniClient::connect(node, 0);
    let mut create = |name: &[u8], fsync: &[u8]| {
        let argv: [&[u8]; 7] = [b"INF.NS", b"CREATE", name, b"MODE", b"durable", b"FSYNC", fsync];
        match setup.call(node, rng, clock, disk, scenario.step_ns_max, &argv) {
            Ok(Some(reply)) if reply == b"+OK\r\n" => Ok(()),
            other => Err(format!("CREATE {}: {other:?}", name.escape_ascii())),
        }
    };
    create(EVERYSEC_NS, b"everysec")?;
    if scenario.always_ns {
        create(ALWAYS_NS, b"always")?;
    }
    Ok(())
}

/// The boot's own flushes end before the run begins, since D1's bound
/// leaves them out, and with them the rotation that takes a cell off the one
/// segment it booted on with no zeros under it (ADR-0086 D4).
fn begin(bench: &mut Bench<'_>, cells: &mut [CellRun]) -> Result<(), String> {
    let zero_fills = bench.scenario.zero_fills();
    let booted: Vec<u64> = cells.iter().map(|cell| cell.rotations).collect();
    let begun = |cell: &CellRun| !zero_fills || cell.rotations > booted[cell.cell];
    let mut steps = 0;
    while !cells.iter().all(|cell| begun(cell) && cell.sent.is_empty()) {
        steps += 1;
        if steps > STALL_STEPS {
            return Err("a cell stays on the segment it booted on".into());
        }
        for cell in cells.iter_mut() {
            if !begun(cell) && !cell.waits() {
                cell.write(bench.node, 0);
            }
        }
        let ran_at = bench.step()?;
        for cell in cells.iter_mut() {
            cell.read_step(bench, ran_at, &mut Engaged::default())?;
        }
    }
    bench.settle()?;
    let now = bench.clock.now();
    for cell in cells {
        cell.begin(now);
    }
    Ok(())
}

/// The run: traffic until the row has engaged and lasted, then the drain and
/// `INFO` at rest.
fn drive(
    bench: &mut Bench<'_>,
    cells: &mut [CellRun],
    report: &mut EverysecSlowDiskReport,
) -> Result<(), String> {
    let scenario = bench.scenario;
    let started = bench.clock.now();
    let life = scenario.life_ns(0, 0);
    let (least, most) = match scenario.fill {
        Fill::Slow => (5 * PERIOD_NS, 8 * (life + PERIOD_NS) + 10 * PERIOD_NS),
        // A cell whose frames are their own flushes may have its next segment
        // in time for a dozen rotations.
        Fill::Fast => (5 * PERIOD_NS + 2 * life, 4 * (5 * PERIOD_NS + 2 * life)),
    };
    let mut probe = InfoProbe {
        client: MiniClient::connect(bench.node, bench.rng.next_below(cells.len() as u64) as usize),
        asked: false,
        floor_ns: u64::MAX,
    };
    let mut cuts = [0; 2].map(|_: u64| started.0 + bench.rng.next_below(least)).to_vec();
    loop {
        let now = bench.clock.now();
        let ran = now.saturating_sub(started).0;
        let engaged = report.engaged;
        let done = match scenario.fill {
            Fill::Slow => engaged.rotations_under_due >= 2 && engaged.next_flushes_ahead >= 2,
            Fill::Fast => cells.iter().any(|cell| cell.frame_waits > 0),
        };
        if ran >= most || (ran >= least && done) {
            break;
        }
        for cell in cells.iter_mut() {
            cell.traffic(bench, now, &engaged);
        }
        step(bench, cells, &mut probe, report)?;
        // Drawn instants, the first no earlier than a covered write.
        let due = bench.clock.now().0;
        if cuts.iter().any(|at| due >= *at) && cells.iter().any(|cell| cell.covered.is_some()) {
            cuts.retain(|at| *at > due);
            cut(bench, cells, report)?;
        }
    }
    if scenario.fill == Fill::Slow {
        quiet(bench, cells, &mut probe, report)?;
    }
    drain(bench, cells, &mut probe, report)
}

/// Where a cell of the quiet phase stands.
#[derive(Clone, Copy)]
enum Quiet {
    /// Nothing is sent until the cell has owed nothing, with no flush out,
    /// for some steps.
    Resting { steps: u64 },
    /// One write is sent, for a tick to owe a flush.
    Lone,
    /// The tick's flush is out: the write behind it goes at this instant.
    Behind { at: Nanos },
}

/// A slow row's second phase. Under the first one's traffic every landing may
/// find a record staged behind it: a due then stands from one flush to the
/// next, and no write waits for a tick. Here each cell comes to rest, sends
/// one write, and another as the tick's flush over it goes out: that one
/// waits for the next tick and its flush.
fn quiet(
    bench: &mut Bench<'_>,
    cells: &mut [CellRun],
    probe: &mut InfoProbe,
    report: &mut EverysecSlowDiskReport,
) -> Result<(), String> {
    let step_ns = bench.scenario.step_ns_max;
    // What the first phase's writes reached is not this one's.
    cells.iter_mut().for_each(|cell| cell.ages_over = 0);
    let mut phases = vec![Quiet::Resting { steps: 0 }; cells.len()];
    let mut rounds = 0;
    let shown = |cells: &[CellRun]| cells.iter().any(|cell| cell.ages_over > 0);
    while rounds < QUIET_ROUNDS.0 || (rounds < QUIET_ROUNDS.1 && !shown(cells)) {
        let now = bench.clock.now();
        for (cell, phase) in cells.iter_mut().zip(&mut phases) {
            let flushes = bench.node.driver(cell.cell).barriers_out();
            *phase = match *phase {
                Quiet::Resting { .. } if flushes > 0 || !cell.sent.is_empty() => {
                    Quiet::Resting { steps: 0 }
                }
                Quiet::Resting { steps } if steps < LAG_STEPS => {
                    Quiet::Resting { steps: steps + 1 }
                }
                Quiet::Resting { .. } => {
                    report.engaged.rests += 1;
                    rounds += u64::from(cell.cell == 0);
                    cell.write(bench.node, 0);
                    Quiet::Lone
                }
                Quiet::Lone if flushes > 0 && !cell.waits() => {
                    // At once in two rounds of three, else up to a step on.
                    let steps = bench.rng.next_below(3).saturating_sub(1);
                    Quiet::Behind { at: now + Nanos(step_ns * steps) }
                }
                Quiet::Lone | Quiet::Behind { .. } => *phase,
            };
            if let Quiet::Behind { at } = *phase
                && now >= at
            {
                cell.write(bench.node, 0);
                *phase = Quiet::Resting { steps: 0 };
            }
        }
        step(bench, cells, probe, report)?;
    }
    Ok(())
}

/// One step, and everything read of it.
fn step(
    bench: &mut Bench<'_>,
    cells: &mut [CellRun],
    probe: &mut InfoProbe,
    report: &mut EverysecSlowDiskReport,
) -> Result<(), String> {
    let ran_at = bench.step()?;
    // Past the longest bound the row can have the age is red whatever comes,
    // and a disk that covers nothing keeps every write of it in memory.
    let hopeless_ns = bench.scenario.allowance_ns(bench.scenario.times_longest());
    for cell in cells.iter_mut() {
        cell.read_step(bench, ran_at, &mut report.engaged)?;
        if cell.age.ns > hopeless_ns {
            let (cell, serial) = (cell.cell, cell.age.serial);
            return Err(format!("cell {cell}: write {serial} is not covered in {hopeless_ns} ns"));
        }
    }
    if !probe.asked {
        probe.ask(bench.node);
        return Ok(());
    }
    let oldest = cells.iter().filter_map(|cell| cell.age_ns(ran_at)).map(|(ns, _)| ns).max();
    probe.floor_ns = probe.floor_ns.min(oldest.unwrap_or(0));
    if let Some(answer) = probe.answer(bench.node) {
        let (age_ms, _) = answer?;
        report.judge_info(age_ms, probe.floor_ns);
    }
    Ok(())
}

/// No more traffic: every write is answered and covered, and `INFO` is then 0
/// on every cell. A write that is not covered ages on and is the age's.
fn drain(
    bench: &mut Bench<'_>,
    cells: &mut [CellRun],
    probe: &mut InfoProbe,
    report: &mut EverysecSlowDiskReport,
) -> Result<(), String> {
    let stopped = bench.clock.now();
    let bound =
        |cell: &CellRun| bench.scenario.allowance_ns(bench.node.driver(cell.cell).device_times());
    let patience = DRAIN_BOUNDS * cells.iter().map(bound).max().unwrap_or(0);
    let under_way = |cell: &CellRun| !cell.sent.is_empty() || !cell.always_sent.is_empty();
    while cells.iter().any(under_way) || probe.asked {
        if bench.clock.now().0 > stopped.0 + patience {
            let left: Vec<usize> = cells.iter().map(|cell| cell.sent.len()).collect();
            return Err(format!("writes left uncovered or unanswered after the drain: {left:?}"));
        }
        step(bench, cells, probe, report)?;
    }
    // The barrier's completion is folded by the step that read it; an INFO
    // asked from here on finds every mark cleared.
    let greatest_ms = cells.iter().map(|cell| cell.age.ns.max(cell.booted_age_ns)).max();
    let greatest_ms = greatest_ms.unwrap_or(0) / MS;
    let lag_ms = LAG_STEPS * bench.scenario.step_ns_max / MS + 1;
    for cell in 0..cells.len() {
        let mut client = MiniClient::connect(bench.node, cell);
        let step_ns_max = bench.scenario.step_ns_max;
        let asked: [&[u8]; 2] = [b"INFO", b"persistence"];
        let reply = client
            .call(bench.node, bench.rng, bench.clock, bench.disk, step_ns_max, &asked)
            .map_err(|err| format!("INFO at rest: {err}"))?
            .ok_or("INFO at rest has no answer")?;
        report.judge_rest(cell, ages_of(&reply)?, greatest_ms, lag_ms);
    }
    Ok(())
}

/// Cuts a copy of the disk and boots a node on it: every cell's newest
/// covered write is served.
fn cut(
    bench: &mut Bench<'_>,
    cells: &[CellRun],
    report: &mut EverysecSlowDiskReport,
) -> Result<(), String> {
    let copy = bench.disk.cut_copy(bench.rng.next_u64());
    let clock = Rc::new(VirtualClock::new(bench.clock.now()));
    let mut rng = SplitMix64::new(bench.rng.next_u64());
    let observer = TraceObserver::default();
    let harness = bench.scenario.harness();
    let mut node = boot(&harness, PathBuf::from(DATA_DIR), &copy, &clock, &observer)
        .map_err(|err| format!("boot on the cut: {err}"))?;
    let step_ns_max = bench.scenario.step_ns_max;
    let mut booted = 0;
    while !node.ready() {
        booted += 1;
        if booted > STALL_STEPS {
            return Err("the cut's node does not come up".into());
        }
        node.step(&mut rng, &clock, &copy, step_ns_max).map_err(|err| format!("the cut: {err}"))?;
    }
    for cell in cells {
        let Some((serial, key)) = &cell.covered else { continue };
        let mut client = MiniClient::connect(&mut node, cell.cell);
        let mut call = |argv: &[&[u8]]| {
            let reply = client.call(&mut node, &mut rng, &clock, &copy, step_ns_max, argv);
            reply.map_err(|err| format!("the cut's node: {err}"))
        };
        call(&[b"INF.NS", b"USE", EVERYSEC_NS])?;
        let reply = call(&[b"GET", key])?.ok_or("the cut's node does not answer")?;
        report.judge_cut(cell.cell, *serial, &reply);
    }
    drop(node);
    report.violations.extend(observer.seal().census.violations);
    Ok(())
}

/// What each cell's run came to, and the verdicts read at its end.
fn judge(
    scenario: &EverysecSlowDiskScenario,
    node: &Node,
    cells: &[CellRun],
    report: &mut EverysecSlowDiskReport,
) {
    for cell in cells {
        report.engaged.ages_over += cell.ages_over;
        report.engaged.frame_waits += cell.frame_waits;
        report.writes_covered += cell.covered.as_ref().map_or(0, |(serial, _)| *serial);
        report.always_answered += cell.always_serial - cell.always_sent.len() as u64;
        report.rotations += cell.rotations;
        let times = node.driver(cell.cell).device_times();
        report.judge_cell(scenario, cell.cell, (cell.age, cell.fill_ns_min), times);
    }
    report.judge_reach(scenario);
}

#[cfg(test)]
mod tests {
    use super::*;

    /// D1's bound in time, worked by hand from its formulas at a period of a
    /// second: `F` and `W`, a cell with no zero-fill and one with it, then the
    /// same two with the waits to rotate. The last two rows' writes land slower
    /// than half a flush, and there the four slices of zeros outlast the rest.
    #[test]
    fn the_allowance_is_adr_0263_d1s_bound() {
        for (flush_ms, write_ms, slow, fast) in [
            (100, 100, (1_400, 1_500), (1_600, 1_800)),
            (500, 100, (2_200, 2_700), (3_200, 4_200)),
            (1_000, 3_000, (12_000, 16_000), (14_000, 27_000)),
            (4, 900, (2_808, 3_616), (2_816, 7_212)),
        ] {
            for (fill, (bare_ms, zeros_ms)) in [(Fill::Slow, slow), (Fill::Fast, fast)] {
                for (always_ns, bound_ms) in [(false, bare_ms), (true, zeros_ms)] {
                    let scenario = EverysecSlowDiskScenario {
                        fill,
                        always_ns,
                        io_mode: SegmentIoMode::Direct,
                        segment_bytes: 1 << 20,
                        ..EverysecSlowDiskScenario::m2_everysec_slow_disk(0)
                    };
                    let lag = LAG_STEPS * scenario.step_ns_max;
                    let bound = scenario.allowance_ns(times(flush_ms, write_ms));
                    let row = format!("F {flush_ms}, W {write_ms}, {fill:?}, zeros {always_ns}");
                    assert_eq!(bound, bound_ms * MS + lag, "{row}");
                }
            }
        }
    }

    /// The verdicts a run has given, by name.
    fn verdicts(judge: impl FnOnce(&mut EverysecSlowDiskReport)) -> Vec<String> {
        let mut report = EverysecSlowDiskReport { cuts: 1, infos: 1, ..Default::default() };
        judge(&mut report);
        names(&report)
    }

    fn names(report: &EverysecSlowDiskReport) -> Vec<String> {
        let name = |text: &str| text.split(':').next().unwrap_or_default().to_string();
        report.violations.iter().map(name).collect()
    }

    fn row(fill: Fill) -> EverysecSlowDiskScenario {
        let of = |seed| EverysecSlowDiskScenario::m2_everysec_slow_disk(seed);
        let is = |row: &EverysecSlowDiskScenario| row.fill == fill && row.flush_ns == 300 * MS;
        (0..64).map(of).find(is).expect("a row of each fill")
    }

    fn times(flush_ms: u64, write_ms: u64) -> DeviceTimes {
        let mut times = DeviceTimes::default();
        (times.flush_ns_max, times.write_ns_max) = (flush_ms * MS, write_ms * MS);
        times
    }

    #[test]
    fn an_age_a_nanosecond_over_the_bound_is_red_and_one_at_it_is_not() {
        for fill in [Fill::Slow, Fill::Fast] {
            let (row, times) = (row(fill), times(300, 0));
            let at = |ns| (Age { ns, ..Age::default() }, u64::MAX);
            let bound = row.allowance_ns(times);
            assert!(verdicts(|report| report.judge_cell(&row, 0, at(bound), times)).is_empty());
            let over = verdicts(|report| report.judge_cell(&row, 0, at(bound + 1), times));
            assert_eq!(over, ["everysec-age-over"], "{fill:?}");
        }
    }

    /// The bound is made of the run's own longest flush and write, so each has
    /// a ceiling the row's disk sets: one cell's flush is the disk's longest,
    /// and each other cell's three or four can stand ahead of it.
    #[test]
    fn a_flush_or_a_write_longer_than_the_rows_disk_allows_is_red() {
        for (cells, always_ns, flush_ms, write_ms) in
            [(1, false, 200, 20), (1, true, 200, 20), (3, false, 1_400, 20), (3, true, 1_800, 20)]
        {
            let row = EverysecSlowDiskScenario {
                cells,
                always_ns,
                io_mode: SegmentIoMode::Direct,
                flush_ns: 100 * MS,
                write_ns: 10 * MS,
                tail: true,
                step_ns_max: MS,
                ..row(Fill::Fast)
            };
            let judged = |flush_ms, write_ms| {
                let times = times(flush_ms, write_ms);
                verdicts(|report| report.judge_cell(&row, 0, (Age::default(), 0), times))
            };
            let (flush_ms, write_ms) = (flush_ms + LAG_STEPS, write_ms + LAG_STEPS);
            assert!(judged(flush_ms, write_ms).is_empty(), "{row:?}");
            assert_eq!(judged(flush_ms + 1, write_ms), ["everysec-bound-wide"], "{row:?}");
            assert_eq!(judged(flush_ms, write_ms + 1), ["everysec-bound-wide"], "{row:?}");
        }
    }

    /// A next segment made late takes eight flushes where that is more.
    #[test]
    fn a_slow_rows_segment_takes_d1s_time_to_fill() {
        for (next_late, flush_ms, write_ms, least_ms) in
            [(false, 100, 10, 460), (true, 100, 10, 800), (true, 100, 200, 1_600)]
        {
            let row = EverysecSlowDiskScenario {
                next_late,
                always_ns: true,
                io_mode: SegmentIoMode::Direct,
                segment_bytes: 1 << 20,
                ..row(Fill::Slow)
            };
            let least = row.fill_ns_min(flush_ms * MS, write_ms * MS);
            assert_eq!(least, least_ms * MS, "{next_late} {flush_ms} {write_ms}");
        }
    }

    #[test]
    fn a_slow_rows_segment_that_filled_fast_is_red() {
        let times = times(300, 0);
        let judged = |row: &EverysecSlowDiskScenario, filled_ns| {
            verdicts(|report| report.judge_cell(row, 0, (Age::default(), filled_ns), times))
        };
        let (slow, fast) = (row(Fill::Slow), row(Fill::Fast));
        let least = slow.fill_ns_min(times.flush_ns_max, times.write_ns_max);
        assert!(judged(&slow, least).is_empty());
        assert_eq!(judged(&slow, least - 1), ["everysec-fill-short"]);
        assert!(judged(&fast, 0).is_empty());
    }

    /// Each thing a row is for, left out by turns.
    #[test]
    fn a_run_that_reached_a_part_of_its_row_is_red() {
        let whole = Engaged {
            rotations_under_due: 1,
            next_flushes_ahead: 1,
            rests: 0,
            ages_over: 1,
            frame_waits: 0,
        };
        let waited = Engaged { frame_waits: 1, ..Engaged::default() };
        let reach = |fill, engaged, cuts, infos| {
            verdicts(|report| {
                (report.engaged, report.cuts, report.infos) = (engaged, cuts, infos);
                report.judge_reach(&row(fill));
            })
        };
        assert!(reach(Fill::Slow, whole, 1, 1).is_empty());
        assert!(reach(Fill::Fast, waited, 1, 1).is_empty());
        for (fill, engaged, cuts, infos) in [
            (Fill::Slow, Engaged { rotations_under_due: 0, ..whole }, 1, 1),
            (Fill::Slow, Engaged { next_flushes_ahead: 0, ..whole }, 1, 1),
            (Fill::Slow, Engaged { ages_over: 0, ..whole }, 1, 1),
            (Fill::Slow, whole, 0, 1),
            (Fill::Slow, whole, 1, 0),
            (Fill::Fast, whole, 1, 1),
        ] {
            let red = reach(fill, engaged, cuts, infos);
            assert_eq!(red, ["everysec-not-engaged"], "{fill:?} {engaged:?} {cuts} {infos}");
        }
    }

    #[test]
    fn an_info_answer_is_held_against_the_harnesss_own_ages() {
        let info = |age_ms, floor_ns| verdicts(|report| report.judge_info(age_ms, floor_ns));
        assert!(info(5, 6 * MS).is_empty(), "each instant is cut to its millisecond");
        assert_eq!(info(5, 6 * MS + 1), ["everysec-info-under"]);
        let rest = |ages_ms| verdicts(|report| report.judge_rest(0, ages_ms, 1_000, 13));
        for max_ms in [999, 1_013] {
            assert!(rest((0, max_ms)).is_empty(), "{max_ms}");
        }
        for max_ms in [998, 1_014] {
            assert_eq!(rest((0, max_ms)), ["everysec-info-max"], "{max_ms}");
        }
        assert_eq!(rest((1, 1_000)), ["everysec-age-at-rest"]);
    }

    #[test]
    fn a_cut_that_lost_a_covered_write_is_red() {
        let bulk = |serial| format!("$14\r\n{}\r\n", token(serial)).into_bytes();
        let cut = |reply: &[u8]| verdicts(|report| report.judge_cut(0, 7, reply));
        assert!(cut(&bulk(7)).is_empty());
        for lost in [b"$-1\r\n".to_vec(), bulk(6), b"-ERR\r\n".to_vec()] {
            assert_eq!(cut(&lost), ["everysec-covered-lost"], "{}", lost.escape_ascii());
        }
    }

    /// A node that does not come up is a verdict, and no green run.
    #[test]
    fn a_run_that_breaks_is_red() {
        let none = EverysecSlowDiskScenario { cells: 0, ..row(Fill::Fast) };
        let report = run_everysec_slow_disk_scenario(&none);
        assert_eq!(names(&report), ["everysec-run-broken"]);
    }

    /// The cell takes its writes for covered, and the harness, which reads the
    /// disk, does not: `INFO`'s age is under its own.
    #[test]
    fn a_disk_that_lies_is_red_by_infos_age() {
        for fill in [Fill::Slow, Fill::Fast] {
            let lies = EverysecSlowDiskScenario { fault: DiskFault::Lies, ..row(fill) };
            let named = names(&run_everysec_slow_disk_scenario(&lies));
            assert!(named.iter().any(|name| name == "everysec-info-under"), "{fill:?}: {named:?}");
        }
    }

    /// No write is covered again, and `INFO` says so: the age passes its bound
    /// and the run is broken off.
    #[test]
    fn a_disk_that_ends_no_flush_is_red_by_the_age_and_by_a_run_broken_off() {
        for fill in [Fill::Slow, Fill::Fast] {
            let holds = EverysecSlowDiskScenario { fault: DiskFault::Holds, ..row(fill) };
            let named = names(&run_everysec_slow_disk_scenario(&holds));
            for verdict in ["everysec-age-over", "everysec-run-broken"] {
                assert!(named.iter().any(|name| name == verdict), "{fill:?}: {named:?}");
            }
            assert!(!named.iter().any(|name| name == "everysec-info-under"), "{named:?}");
        }
    }

    /// What the row's reader takes for a write is that write alone.
    #[test]
    fn a_token_is_read_whole_or_not() {
        let mut bytes = b"p@pp".to_vec();
        bytes.extend(token(0x1F).bytes().chain(token(7).bytes()));
        assert_eq!(tokens(&bytes), [(0x1F, 4), (7, 4 + TOKEN_BYTES as u64)]);
        assert!(tokens(&bytes[..4 + TOKEN_BYTES - 1]).is_empty());
        assert!(tokens(b"$-1\r\n").is_empty());
    }

    /// A sweep's shards take seeds a stride apart, and each answers for every
    /// row: over any stride each fill, class and depth is drawn, within what
    /// the rows ask of it.
    #[test]
    fn every_stride_of_seeds_draws_every_row() {
        for stride in [1, 2, 8, 32] {
            let mut drawn = std::collections::BTreeSet::new();
            for seed in (0..512).map(|n| n * stride) {
                let row = EverysecSlowDiskScenario::m2_everysec_slow_disk(seed);
                let slow = row.fill == Fill::Slow;
                drawn.insert((slow, row.zero_fills(), row.always_writes, row.flush_ns));
                assert!(row.always_ns || !row.always_writes, "{row:?}");
                assert!(!row.next_late || row.zero_fills(), "{row:?}");
                let through = row.always_writes && row.io_mode == SegmentIoMode::Direct;
                assert!(slow || !through || row.frames_in_flight >= 2, "{row:?}");
                assert!(slow || row.write_ns <= row.flush_ns / 4, "{row:?}");
                let longest = row.longest(row.flush_ns);
                assert!(u64::from(row.cells - 1) * longest <= 1_000 * MS, "{row:?}");
                assert!(row.flush_ns >= 10 * row.step_ns_max, "{row:?}");
            }
            // By fill: no `always` namespace or one in `Buffered`, zeros, and
            // `always` writes beside either.
            assert_eq!(drawn.len(), 2 * 4 * FLUSH_STEP_NS.len(), "stride {stride}");
        }
    }

    /// A shard of rows enough that drew none of one is red, and its sums are
    /// its runs'.
    #[test]
    fn a_shard_answers_for_the_rows_it_drew() {
        let mut fold = EverysecSlowDiskFold::default();
        let run = |fast, zero_fills| EverysecSlowDiskReport {
            row: Row { fast, zero_fills, always_writes: zero_fills },
            engaged: Engaged { frame_waits: 2, rests: 3, ..Engaged::default() },
            age_ns_max: 500,
            allowance_ns: 1_000,
            writes_covered: 5,
            cuts: 1,
            ..Default::default()
        };
        for seed in 0..SHARD_ROWS_SEEDS {
            fold.absorb(&run(seed % 4 == 1, seed % 4 == 2));
        }
        assert_eq!(fold.rows, [32, 16, 16, 0]);
        assert_eq!(
            fold.shard_end_clauses(),
            ["VACUOUS everysec-rows: seeds by row [32, 16, 16, 0]"]
        );
        fold.absorb(&run(true, true));
        assert!(fold.shard_end_clauses().is_empty());
        assert_eq!((fold.nearest, fold.always_writes), ([500; 4], 17));
        assert_eq!((fold.engaged.frame_waits, fold.engaged.rests), (130, 195));
        assert_eq!((fold.covered, fold.cuts), (325, 65));
        let few = EverysecSlowDiskFold { seeds: SHARD_ROWS_SEEDS - 1, ..Default::default() };
        assert!(few.shard_end_clauses().is_empty());
    }
}
