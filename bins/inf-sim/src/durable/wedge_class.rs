//! What held the frame behind `m2-reorder-window`'s wedged write.
//!
//! A plain write that lands 150 ms late stops the frames behind it at one of
//! two holds. With no barrier owed they land past it until the completion
//! ledger's frame queue is full (ADR-0087 D2). With a checkpoint footer's sync
//! owed (ADR-0221 D2) the next frame stops at its barrier: it would carry a
//! linked fdatasync, and one covers a frame only once every write below it has
//! landed (ADR-0087 D3). Either ends when the wedged write does, and no reply
//! waits for it: the frame held takes every `everysec` record meanwhile.
//!
//! So a seed is of the class its frames met, and a seed of neither proves
//! nothing. The queue's class may not go unread behind the footer's: a seed
//! whose run pushed no footer has no other way to engage, and a shard of
//! [`SHARD_SEEDS`] counts both.

use super::*;
use crate::driver::Clause;
use inf_server::DurableStats;

/// The shortest hold that reads as the wedged write's: eight times the longest
/// that a fill, a group or a write that is not wedged explains (3 ms).
const HELD_NS: u64 = 25_000_000;

/// A shard under this many seeds may miss a class by the draw: a third of the
/// aligned seeds are the footer's (12 of 32 at `0xD5EE0000`).
const SHARD_SEEDS: u64 = 64;

/// Counts, cell by cell, the frames held behind a wedged write with a footer's
/// sync owed: none seals plain there, so the frame queue cannot fill.
pub(super) struct FooterHolds {
    cells: Vec<CellHold>,
    held: u64,
}

#[derive(Clone, Copy, Default)]
struct CellHold {
    asked: u64,
    ends_ns: u64,
    /// A footer asked for its sync and its image's end is not durable yet.
    owed: bool,
    open: Option<OpenHold>,
}

/// A frame the LOG step holds over a write in flight, a footer's sync owed.
#[derive(Clone, Copy)]
struct OpenHold {
    since: Nanos,
    frames: u64,
    counted: bool,
}

impl FooterHolds {
    pub fn new(cells: u16) -> FooterHolds {
        FooterHolds { cells: vec![CellHold::default(); usize::from(cells)], held: 0 }
    }

    pub fn sample(&mut self, node: &Node, now: Nanos) {
        for (at, cell) in self.cells.iter_mut().enumerate() {
            if let Some(stats) = node.plane(at).durable_stats() {
                self.held += u64::from(cell.step(&stats, now));
            }
        }
    }

    pub fn held(&self) -> u64 {
        self.held
    }
}

impl CellHold {
    /// True once a hold reaches [`HELD_NS`]: no frame sealed and a write in
    /// flight all along, so it is one write's, whether or not the cut ends it.
    fn step(&mut self, stats: &DurableStats, now: Nanos) -> bool {
        if stats.ckpt_end_syncs > self.asked {
            (self.asked, self.owed) = (stats.ckpt_end_syncs, true);
        }
        if stats.ckpt_end_sync_ns_sum > self.ends_ns {
            (self.ends_ns, self.owed) = (stats.ckpt_end_sync_ns_sum, false);
        }
        let frames = stats.frames_queued;
        if !self.owed || stats.hold_open == 0 || stats.frames_in_flight_now == 0 {
            self.open = None;
            return false;
        }
        let fresh = OpenHold { since: now, frames, counted: false };
        let open = self.open.get_or_insert(fresh);
        if open.frames != frames {
            *open = fresh;
        }
        if open.counted || now.saturating_sub(open.since).0 < HELD_NS {
            return false;
        }
        open.counted = true;
        true
    }
}

/// One seed's verdict: a seed of neither class is `VACUOUS`.
pub(super) fn judge(scenario: &DurableScenario, report: &mut DurableReport) {
    if !scenario.reorder_oracle {
        return;
    }
    report.wedge_class = match (report.frame_waits_reorder, report.footer_wedge_holds) {
        (0, 0) => {
            let depth = report.frames_in_flight_max;
            report.violations.push(Clause::here(), format!(
                "VACUOUS seed {:#x}: frame-queue-unengaged — the wedged device never filled the \
                 completion ledger's frame queue, and no frame waited for a footer's sync behind \
                 it (frames_in_flight_max {depth}): the scenario proves nothing about the bound",
                scenario.seed
            ));
            None
        }
        (0, _) => Some(WedgeClass::Footer),
        (_, _) if scenario.io_mode == SegmentIoMode::Direct => Some(WedgeClass::QueueAligned),
        (_, _) => Some(WedgeClass::QueuePacked),
    };
}

/// What held the frames behind a seed's wedged writes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WedgeClass {
    /// The frame queue filled, on packed frames: no checkpoint runs there.
    QueuePacked,
    /// The frame queue filled, on aligned frames, beside running checkpoints.
    QueueAligned,
    /// It never filled: each wedge met a footer's sync first.
    Footer,
}

/// A shard's seeds by class.
#[derive(Clone, Copy, Debug, Default)]
pub struct WedgeClassFold {
    seeds: u64,
    queue_packed: u64,
    queue_aligned: u64,
    footer: u64,
}

impl WedgeClassFold {
    pub fn absorb(&mut self, class: Option<WedgeClass>) {
        let Some(class) = class else { return };
        self.seeds += 1;
        match class {
            WedgeClass::QueuePacked => self.queue_packed += 1,
            WedgeClass::QueueAligned => self.queue_aligned += 1,
            WedgeClass::Footer => self.footer += 1,
        }
    }

    /// The shard's coverage, empty when no seed wedged a write.
    pub fn coverage(&self) -> String {
        if self.seeds == 0 {
            return String::new();
        }
        let WedgeClassFold { queue_packed, queue_aligned, footer, .. } = self;
        format!(
            ", wedge classes [queue_packed:{queue_packed} queue_aligned:{queue_aligned} \
             footer:{footer}]"
        )
    }

    /// A shard wide enough to draw every class and short of one is red.
    pub fn shard_end_clauses(&self) -> Vec<String> {
        if self.seeds < SHARD_SEEDS {
            return Vec::new();
        }
        let classes = [
            ("queue_packed", self.queue_packed),
            ("queue_aligned", self.queue_aligned),
            ("footer", self.footer),
        ];
        classes
            .into_iter()
            .filter(|(_, seeds)| *seeds == 0)
            .map(|(class, _)| {
                format!(
                    "VACUOUS wedge-classes: none of the shard's {} seeds is {class}",
                    self.seeds
                )
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn class_of(seed: u64) -> Option<WedgeClass> {
        let report = run_durable_scenario(&DurableScenario::m2_reorder_window(seed));
        assert!(report.violations.is_empty(), "{:#?}", report.violations);
        report.wedge_class
    }

    /// Each class on a seed of its own: the queue's on both frame layouts,
    /// and the footer's, which the aligned layout alone meets.
    #[test]
    fn a_wedged_write_meets_the_frame_queue_or_a_footers_sync() {
        assert_eq!(class_of(0xD5EE_0000), Some(WedgeClass::QueuePacked));
        assert_eq!(class_of(0xD5EE_0003), Some(WedgeClass::QueueAligned));
        assert_eq!(class_of(0xD5EE_0001), Some(WedgeClass::Footer));
    }

    #[test]
    fn a_wide_shard_short_of_a_class_is_vacuous() {
        let mut shard = WedgeClassFold::default();
        for seed in 0..SHARD_SEEDS {
            assert!(shard.shard_end_clauses().is_empty(), "narrow at {seed}");
            let packed = seed % 2 == 0;
            let class = if packed { WedgeClass::QueuePacked } else { WedgeClass::QueueAligned };
            shard.absorb(Some(class));
        }
        let fired = shard.shard_end_clauses();
        assert_eq!(fired, ["VACUOUS wedge-classes: none of the shard's 64 seeds is footer"]);
        shard.absorb(Some(WedgeClass::Footer));
        assert!(shard.shard_end_clauses().is_empty());
    }
}
