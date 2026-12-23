//! The boot-recovery board: each cell publishes what its recovery found and how
//! far it is; the ready lines and `INFO persistence` read it.

use std::sync::OnceLock;
use std::sync::atomic::{AtomicU8, AtomicU64, Ordering};

use super::boot;

/// Recycled-life residue recovery proved at boot (M4.5-S39b, ADR-0090
/// D2/D4 as amended): how many segments ended their data at a foreign-
/// segment frame and how many slacks the audit classified as recycled
/// residue. Zero on every log that never recycled.
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq)]
pub struct RecoveredResidue {
    pub segment_residue_stops: u64,
    pub recycled_residue_slacks: u64,
    /// Slacks the audit classified as a discarded life's residue by
    /// epoch (ADR-0031 D5 as amended) — each one lifted a residue stop,
    /// so the segments beyond it replayed as the live log. The DST's
    /// observable for the lift regime.
    pub stale_residue_slacks: u64,
}

/// Where a boot ended this cell's log, and what it discarded there.
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq)]
pub struct RecoveredTail {
    /// Where a torn tail was truncated; `None` when the log ended whole.
    pub torn_truncated_at: Option<inf_log::Lsn>,
    /// Whole frames behind that point that went with the tail: a hole or a
    /// gap ends the log, and no surviving frame says a barrier covered them
    /// (ADR-0031 D4, ADR-0243 D6).
    pub frames_discarded: u64,
}

/// One cell's boot-recovery slot on the [`RecoveryBoard`] (M2-S15).
/// Single writer (the owning cell, relaxed stores); readers are the
/// control thread's progress printer and any cell's `INFO persistence`
/// aggregation. Control-plane observability, not shared data-plane state
/// (the L1 carve-out class the park board documents).
#[derive(Debug, Default)]
pub struct CellRecoverySlot {
    /// 0 = recovering, 1 = ready (recovery complete, cell serving).
    state: AtomicU8,
    bytes_total: AtomicU64,
    bytes_done: AtomicU64,
    segments_total: AtomicU64,
    segments_done: AtomicU64,
    /// Records recovered (checkpoint + tail) — the ready log line.
    records: AtomicU64,
    /// Packed torn-truncation LSN + 1 (0 = no torn tail) for the boot line.
    torn_at: AtomicU64,
    /// Whole frames discarded behind the tail, for the boot line and `INFO
    /// persistence`'s `boot_frames_discarded`.
    frames_discarded: AtomicU64,
    /// M4.5-S39b (ADR-0090 D2 as amended): recycled-life residue the
    /// audit proved — replay ends at a foreign-segment frame, slacks
    /// classified as recycled residue. The boot line and `INFO
    /// persistence` (`recover_segment_residue_stops`,
    /// `recover_recycled_residue_slacks`) carry them.
    segment_residue_stops: AtomicU64,
    recycled_residue_slacks: AtomicU64,
    stale_residue_slacks: AtomicU64,
    /// ADR-0103 D4: tail records skipped for an id no drop tombstone
    /// explains — the C14 verifier (zero on every honest boot).
    skipped_unknown_ns: AtomicU64,
    /// ADR-0043 A1.5: this cell's boot replay of its document deltas, in
    /// [`DocReplayStats::FIELDS`](crate::recover::DocReplayStats::FIELDS)
    /// order, and what its boot line says of them with the first keys.
    doc_replay: [AtomicU64; crate::recover::DOC_REPLAY_FIELDS],
    doc_findings: OnceLock<inf_store::ReplayFindings>,
    /// M4.5-S39d: the boot's per-phase loop-clock time (ns, pipeline
    /// order: start, checkpoint, replay, audit, finish) and the bytes the
    /// checkpoint, replay and audit phases read — the boot line's
    /// decomposition.
    phase_ns: [AtomicU64; 5],
    phase_bytes: [AtomicU64; 3],
    /// ADR-0174 D6: this cell's boot replay of its tiered namespaces, in
    /// [`TierReplayStats::FIELDS`](crate::recover::TierReplayStats::FIELDS)
    /// order — `INFO persistence` renders the node fold.
    tier_replay: [AtomicU64; crate::recover::TIER_REPLAY_FIELDS],
    /// ADR-0174 A1.2: this cell's step facts — the largest work one step
    /// did and the liveness counters — in
    /// [`StepFacts::FIELDS`](crate::recover::StepFacts::FIELDS) order.
    step_facts: [AtomicU64; crate::recover::STEP_FACT_FIELDS],
    /// This cell's boot barriers, as `INFO persistence` shows them.
    pub(super) boot: boot::BootSlot,
    /// Recovery phase about to run (M2.5-S01): published *before* each
    /// step so a step stalled inside the kernel names itself — the
    /// ADR-0022 D7 wedge was invisible precisely because nothing was
    /// published around the blocking section. 0 = not started; codes per
    /// `Recovery::phase_code`.
    phase: AtomicU8,
}

impl CellRecoverySlot {
    /// Publishes one progress sample (owning cell only).
    pub fn publish(&self, bytes_done: u64, bytes_total: u64, segs_done: u64, segs_total: u64) {
        self.bytes_done.store(bytes_done, Ordering::Relaxed);
        self.bytes_total.store(bytes_total, Ordering::Relaxed);
        self.segments_done.store(segs_done, Ordering::Relaxed);
        self.segments_total.store(segs_total, Ordering::Relaxed);
    }

    /// Marks this cell recovered (owning cell only, once).
    pub fn mark_ready(
        &self,
        records: u64,
        tail: RecoveredTail,
        residue: RecoveredResidue,
        phases: crate::recover::RecoverPhases,
        skipped_unknown_ns: u64,
    ) {
        debug_assert_eq!(self.state.load(Ordering::Relaxed), 0, "mark_ready called twice");
        self.records.store(records, Ordering::Relaxed);
        self.skipped_unknown_ns.store(skipped_unknown_ns, Ordering::Relaxed);
        let torn_at = tail.torn_truncated_at.map_or(0, |lsn| lsn.to_u64() + 1);
        self.torn_at.store(torn_at, Ordering::Relaxed);
        self.frames_discarded.store(tail.frames_discarded, Ordering::Relaxed);
        self.segment_residue_stops.store(residue.segment_residue_stops, Ordering::Relaxed);
        self.recycled_residue_slacks.store(residue.recycled_residue_slacks, Ordering::Relaxed);
        self.stale_residue_slacks.store(residue.stale_residue_slacks, Ordering::Relaxed);
        for (slot, ns) in self.phase_ns.iter().zip(phases.phase_ns()) {
            slot.store(ns, Ordering::Relaxed);
        }
        for (slot, bytes) in self.phase_bytes.iter().zip([
            phases.ckpt_bytes,
            phases.replay_bytes,
            phases.audit_bytes,
        ]) {
            slot.store(bytes, Ordering::Relaxed);
        }
        self.state.store(1, Ordering::Release);
    }

    /// A fact stored behind the release store of `mark_ready` is one a reader
    /// that saw the cell ready may miss.
    fn assert_unpublished(&self) {
        debug_assert_eq!(self.state.load(Ordering::Relaxed), 0, "published behind mark_ready");
    }

    /// Publishes this cell's tiered boot replay facts (owning cell, once,
    /// before [`mark_ready`](Self::mark_ready), whose release store makes
    /// them visible to a reader that saw the cell ready).
    pub fn publish_tier_replay(&self, stats: crate::recover::TierReplayStats) {
        self.assert_unpublished();
        for (slot, value) in self.tier_replay.iter().zip(stats.to_array()) {
            slot.store(value, Ordering::Relaxed);
        }
    }

    /// Publishes this cell's step facts (owning cell, once, before
    /// [`mark_ready`](Self::mark_ready), as the tiered facts are).
    pub fn publish_step_facts(&self, facts: crate::recover::StepFacts) {
        self.assert_unpublished();
        for (slot, value) in self.step_facts.iter().zip(facts.to_array()) {
            slot.store(value, Ordering::Relaxed);
        }
    }

    /// Publishes this cell's document replay facts (owning cell, once,
    /// before [`mark_ready`](Self::mark_ready), as the tiered facts are).
    pub fn publish_doc_replay(
        &self,
        stats: crate::recover::DocReplayStats,
        findings: inf_store::ReplayFindings,
    ) {
        self.assert_unpublished();
        for (slot, value) in self.doc_replay.iter().zip(stats.to_array()) {
            slot.store(value, Ordering::Relaxed);
        }
        let first = self.doc_findings.set(findings).is_ok();
        debug_assert!(first, "a boot publishes its document replay once");
    }

    /// This cell's step facts, valid once ready.
    pub fn step_facts(&self) -> crate::recover::StepFacts {
        crate::recover::StepFacts::from_array(std::array::from_fn(|i| {
            self.step_facts[i].load(Ordering::Relaxed)
        }))
    }

    /// This cell's tiered boot replay facts, valid once ready.
    pub fn tier_replay(&self) -> crate::recover::TierReplayStats {
        crate::recover::TierReplayStats::from_array(std::array::from_fn(|i| {
            self.tier_replay[i].load(Ordering::Relaxed)
        }))
    }

    /// The boot's phase decomposition (M4.5-S39d), valid once ready:
    /// `(phase_ns in pipeline order, [ckpt, replay, audit] bytes)`.
    pub fn phases(&self) -> ([u64; 5], [u64; 3]) {
        (
            std::array::from_fn(|i| self.phase_ns[i].load(Ordering::Relaxed)),
            std::array::from_fn(|i| self.phase_bytes[i].load(Ordering::Relaxed)),
        )
    }

    /// Tail records this boot skipped for a namespace id no tombstone
    /// explains (ADR-0103 D4), valid once ready.
    pub fn records_skipped_unknown_ns(&self) -> u64 {
        self.skipped_unknown_ns.load(Ordering::Relaxed)
    }

    /// This cell's document replay facts, valid once ready.
    pub fn doc_replay(&self) -> crate::recover::DocReplayStats {
        crate::recover::DocReplayStats::from_array(std::array::from_fn(|i| {
            self.doc_replay[i].load(Ordering::Relaxed)
        }))
    }

    /// What this cell's document replay met that no log of this build holds,
    /// once ready.
    pub fn doc_findings(&self) -> Option<&inf_store::ReplayFindings> {
        self.doc_findings.get()
    }

    /// The recycled-residue facts of this cell's boot (ADR-0090 D4).
    pub fn residue(&self) -> RecoveredResidue {
        RecoveredResidue {
            segment_residue_stops: self.segment_residue_stops.load(Ordering::Relaxed),
            recycled_residue_slacks: self.recycled_residue_slacks.load(Ordering::Relaxed),
            stale_residue_slacks: self.stale_residue_slacks.load(Ordering::Relaxed),
        }
    }

    /// Publishes the phase the next recovery step will run (owning cell).
    pub fn publish_phase(&self, code: u8) {
        self.phase.store(code, Ordering::Relaxed);
    }

    /// Last published phase code (0 = recovery never stepped).
    pub fn phase(&self) -> u8 {
        self.phase.load(Ordering::Relaxed)
    }

    /// Human name for a phase code — the stuck-cell narration. Codes
    /// 1–6 are `Recovery::phase_code`; 10+ are the assembly's setup
    /// steps, labels rather than boot order (published by `cell_main` so a
    /// pre-loop stall names itself — the 500-cycle storm caught that class).
    #[must_use]
    pub fn phase_name(code: u8) -> &'static str {
        match code {
            0 => "spawned",
            1 => "start",
            2 => "checkpoint",
            3 => "replay",
            4 => "audit",
            5 => "finish",
            6 => "complete",
            10 => "setup:listen",
            11 => "setup:pool",
            12 => "setup:driver",
            13 => "setup:register",
            14 => "setup:keyspace",
            15 => "setup:plane",
            16 => "setup:loop",
            17 => "setup:ring-barrier",
            _ => "unknown",
        }
    }

    pub fn ready(&self) -> bool {
        self.state.load(Ordering::Acquire) == 1
    }

    pub fn bytes(&self) -> (u64, u64) {
        (self.bytes_done.load(Ordering::Relaxed), self.bytes_total.load(Ordering::Relaxed))
    }

    pub fn segments(&self) -> (u64, u64) {
        (self.segments_done.load(Ordering::Relaxed), self.segments_total.load(Ordering::Relaxed))
    }

    /// Records recovered (checkpoint + tail), valid once [`ready`](Self::ready).
    pub fn records(&self) -> u64 {
        self.records.load(Ordering::Relaxed)
    }

    /// `Some(lsn)` when this cell truncated a torn final write (M2-S14).
    pub fn torn_truncated_at(&self) -> Option<inf_log::Lsn> {
        match self.torn_at.load(Ordering::Relaxed) {
            0 => None,
            packed => Some(inf_log::Lsn::from_u64(packed - 1)),
        }
    }

    /// Whole frames this cell discarded behind its tail, valid once ready.
    pub fn frames_discarded(&self) -> u64 {
        self.frames_discarded.load(Ordering::Relaxed)
    }
}

/// Node-wide boot-recovery progress (M2-S15): one slot per cell, created
/// before any cell thread spawns. `-LOADING` gates on [`all_ready`]
/// (Redis semantics: the node loads until *every* cell is live); `INFO
/// persistence` and the control thread's progress lines aggregate it.
///
/// [`all_ready`]: RecoveryBoard::all_ready
#[derive(Debug)]
pub struct RecoveryBoard {
    pub(super) cells: Vec<CellRecoverySlot>,
    /// Unix ms at board creation (boot start) — `loading_start_time`/ETA.
    start_unix_ms: u64,
}

impl RecoveryBoard {
    #[must_use]
    pub fn new(cells: u16, start_unix_ms: u64) -> RecoveryBoard {
        RecoveryBoard {
            cells: (0..cells).map(|_| CellRecoverySlot::default()).collect(),
            start_unix_ms,
        }
    }

    /// This cell's slot (single writer: the owning cell).
    ///
    /// # Panics
    /// Out-of-range cell id (assembly bug).
    #[must_use]
    pub fn slot(&self, cell: u16) -> &CellRecoverySlot {
        &self.cells[usize::from(cell)]
    }

    /// True once every cell finished recovery — the `-LOADING` gate drops.
    #[must_use]
    pub fn all_ready(&self) -> bool {
        self.cells.iter().all(CellRecoverySlot::ready)
    }

    #[must_use]
    pub fn ready_cells(&self) -> u64 {
        self.cells.iter().filter(|slot| slot.ready()).count() as u64
    }

    #[must_use]
    pub fn cell_count(&self) -> u64 {
        self.cells.len() as u64
    }

    /// The node fold of the cells' tiered boot replay facts (ADR-0174
    /// D6): counters summed, the step-charge gauge the largest — valid
    /// once [`all_ready`](Self::all_ready). Bound: one pass over the cells.
    #[must_use]
    pub fn tier_replay_totals(&self) -> crate::recover::TierReplayStats {
        self.cells.iter().fold(crate::recover::TierReplayStats::default(), |total, slot| {
            total.fold(slot.tier_replay())
        })
    }

    /// The node's sum of the frames its cells discarded behind their tails —
    /// valid once [`all_ready`](Self::all_ready). Bound: one pass over the
    /// cells.
    #[must_use]
    pub fn frames_discarded(&self) -> u64 {
        self.cells.iter().map(CellRecoverySlot::frames_discarded).sum()
    }

    /// The node fold of the cells' step facts (ADR-0174 A1.2): the work
    /// gauge the largest, the counters summed — valid once
    /// [`all_ready`](Self::all_ready). Bound: one pass over the cells.
    #[must_use]
    pub fn step_facts_totals(&self) -> crate::recover::StepFacts {
        self.cells
            .iter()
            .fold(crate::recover::StepFacts::default(), |total, slot| total.fold(slot.step_facts()))
    }

    /// The node fold of the cells' document replay facts (ADR-0043 A1.5) —
    /// valid once [`all_ready`](Self::all_ready). Bound: one pass over the
    /// cells.
    #[must_use]
    pub fn doc_replay_totals(&self) -> crate::recover::DocReplayStats {
        self.cells.iter().fold(crate::recover::DocReplayStats::default(), |total, slot| {
            total.fold(slot.doc_replay())
        })
    }

    /// Aggregate (done, total) bytes across cells.
    #[must_use]
    pub fn bytes(&self) -> (u64, u64) {
        self.cells.iter().fold((0, 0), |(d, t), slot| {
            let (done, total) = slot.bytes();
            (d + done, t + total)
        })
    }

    #[must_use]
    pub fn start_unix_ms(&self) -> u64 {
        self.start_unix_ms
    }
}

#[cfg(test)]
mod tests {
    use inf_log::{Lsn, SegmentId};

    use super::*;
    use crate::recover::{DocReplayStats, RecoverPhases, StepFacts, TierReplayStats};

    /// Each field is read back as it was published: every value is its own,
    /// so a field left out, or stored in another's place, shows by name.
    #[test]
    fn every_published_field_is_read_back_by_name() {
        let slot = CellRecoverySlot::default();
        slot.publish(1, 2, 3, 4);
        slot.publish_phase(5);
        assert_eq!((slot.bytes(), slot.segments(), slot.phase()), ((1, 2), (3, 4), 5));

        let tiered = TierReplayStats::from_array(std::array::from_fn(|field| 100 + field as u64));
        slot.publish_tier_replay(tiered);
        assert_eq!(slot.tier_replay(), tiered);
        let steps = StepFacts::from_array(std::array::from_fn(|field| 200 + field as u64));
        slot.publish_step_facts(steps);
        assert_eq!(slot.step_facts(), steps);
        let documents = DocReplayStats::from_array(std::array::from_fn(|at| 300 + at as u64));
        assert_eq!(slot.doc_findings(), None);
        let findings = inf_store::ReplayFindings { rebased_docs: 22, ..Default::default() };
        slot.publish_doc_replay(documents, findings.clone());
        assert_eq!(slot.doc_replay(), documents);
        assert_eq!(slot.doc_findings(), Some(&findings));

        let torn_at = Lsn::new(SegmentId(6), 7);
        let tail = RecoveredTail { torn_truncated_at: Some(torn_at), frames_discarded: 8 };
        let residue = RecoveredResidue {
            segment_residue_stops: 9,
            recycled_residue_slacks: 10,
            stale_residue_slacks: 11,
        };
        let phases = RecoverPhases {
            start_ns: 12,
            ckpt_ns: 13,
            replay_ns: 14,
            audit_ns: 15,
            finish_ns: 16,
            ckpt_bytes: 17,
            replay_bytes: 18,
            audit_bytes: 19,
            ..RecoverPhases::default()
        };
        assert!(!slot.ready());
        slot.mark_ready(20, tail, residue, phases, 21);
        assert!(slot.ready());
        assert_eq!(slot.records(), 20);
        assert_eq!(slot.records_skipped_unknown_ns(), 21);
        assert_eq!(slot.torn_truncated_at(), Some(torn_at));
        assert_eq!(slot.frames_discarded(), 8);
        assert_eq!(slot.residue(), residue);
        assert_eq!(slot.phases(), ([12, 13, 14, 15, 16], [17, 18, 19]));
    }

    /// A log torn at its first byte is no whole one.
    #[test]
    fn a_tail_torn_at_the_logs_first_byte_is_told_from_none() {
        for torn_truncated_at in [None, Some(Lsn::new(SegmentId(0), 0))] {
            let slot = CellRecoverySlot::default();
            let tail = RecoveredTail { torn_truncated_at, frames_discarded: 0 };
            slot.mark_ready(0, tail, RecoveredResidue::default(), RecoverPhases::default(), 0);
            assert_eq!(slot.torn_truncated_at(), torn_truncated_at);
        }
    }

    /// The node's fold is each cell's counts summed, each in its own place.
    #[test]
    fn the_nodes_document_replay_is_its_cells_summed() {
        let board = RecoveryBoard::new(2, 0);
        for (cell, counts) in [(0, [1, 2, 3, 4, 5, 6]), (1, [10, 20, 30, 40, 50, 60])] {
            let slot = board.slot(cell);
            let findings = inf_store::ReplayFindings {
                dropped_keys: vec![vec![cell as u8]],
                ..Default::default()
            };
            slot.publish_doc_replay(DocReplayStats::from_array(counts), findings.clone());
            assert_eq!(slot.doc_replay().to_array(), counts);
            assert_eq!(slot.doc_findings(), Some(&findings));
        }
        assert_eq!(board.doc_replay_totals().to_array(), [11, 22, 33, 44, 55, 66]);
    }

    /// Each count is said under its own name.
    #[test]
    fn a_boots_document_counts_stand_under_their_names() {
        let stats = crate::recover::RecoverStats {
            doc_deltas_skipped_stale: 1,
            doc_deltas_skipped_missing: 2,
            ..Default::default()
        };
        let findings = inf_store::ReplayFindings {
            rebased_docs: 3,
            merged_docs: 4,
            unfit_deltas: 5,
            dropped_deltas: 6,
            ..Default::default()
        };
        let counts = DocReplayStats::new(&stats, &findings).to_array();
        let said: Vec<_> = DocReplayStats::FIELDS.into_iter().zip(counts).collect();
        let wanted = [
            ("doc_deltas_skipped_stale", 1),
            ("doc_deltas_skipped_missing", 2),
            ("doc_replay_rebased_docs", 3),
            ("doc_replay_merged_docs", 4),
            ("doc_replay_unfit_deltas", 5),
            ("doc_deltas_dropped", 6),
        ];
        assert_eq!(said, wanted);
    }
}
