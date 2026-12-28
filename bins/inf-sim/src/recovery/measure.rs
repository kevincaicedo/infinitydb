//! The measure in the recovery scenario (ADR-0058 A1.4): a boot leaves files
//! whose dead bytes are a lower bound, and the node reads each once, a chunk a
//! turn, between the writes, deletes, copies and walks of the life that follows.
//! What the count then is, is the oracle's to say, from the bytes on the disk
//! ([`live_entries`](super::live_entries)). The legs draw from a stream of their
//! own, so the scenario's draws are what they were.

use inf_foundation::rng::{Entropy, SplitMix64};
use inf_store::{CompactionWork, LogicalAddr};

use super::{Clause, Life, PAGE, Run, live_entries};

/// A chunk read before a walk began, to come back under it.
struct Held {
    file_id: u32,
    addr: LogicalAddr,
    bytes: Vec<u8>,
}

pub(super) struct Legs {
    rng: SplitMix64,
    held: Option<Held>,
    /// The turns before the next walk are all another's, so the walk finds files
    /// that nobody counted: where tickets settle under it, the bytes they give
    /// up are of those.
    late: bool,
}

impl Legs {
    pub(super) fn new(seed: u64) -> Legs {
        Legs { rng: SplitMix64::new(seed ^ 0x3EA5_0058), held: None, late: true }
    }
}

impl Run {
    /// What the turn between two operations does: often a chunk, at times the
    /// oracle over every file.
    pub(super) fn measure_leg(&mut self, life: &mut Life, when: &str) {
        match self.measures.rng.next_u64() % 64 {
            0..16 if !self.measures.late => {
                self.measure_a_chunk(life, when);
            }
            16 => self.audit_counts(life, when),
            _ => {}
        }
    }

    /// The measure's next read, if a file is owed one: its first of two asks may
    /// be compaction's turn, which passes as one that found no slot.
    fn ask_measure(life: &mut Life, budget: u64) -> Option<(u32, LogicalAddr, u64)> {
        (0..2).find_map(|_| match life.table.compaction_work(&life.flush, false, budget) {
            CompactionWork::Measure { file_id, addr, len } => Some((file_id, addr, len)),
            CompactionWork::Read { .. } | CompactionWork::Idle => None,
        })
    }

    /// One chunk of the file under measure, read whole where a record is longer;
    /// one in sixteen comes back bad and counts nothing. Whether one was asked for.
    fn measure_a_chunk(&mut self, life: &mut Life, when: &str) -> bool {
        let mut budget = PAGE / 2;
        for asked in [false, true] {
            let Some((file_id, addr, len)) = Run::ask_measure(life, budget) else { return asked };
            if self.measures.rng.next_u64().is_multiple_of(16) {
                life.table.measure_read_bad(file_id, addr);
                return true;
            }
            let Some(bytes) = self.read_scan_chunk(&life.flush, file_id, addr.to_raw(), len) else {
                let failed = format!("{when}: a measure's read failed (file {file_id})");
                self.report.violations.push(Clause::here(), failed);
                return true;
            };
            let applied = life.table.measure_apply(file_id, addr, &bytes);
            self.report.files_measured += u64::from(applied.file_scanned);
            if applied.need == 0 {
                return true;
            }
            budget = applied.need;
        }
        true
    }

    /// The chunk that is out as a walk begins.
    pub(super) fn hold_a_chunk(&mut self, life: &mut Life, when: &str) {
        self.audit_counts(life, when);
        self.measures.held = Run::ask_measure(life, 4 * PAGE).and_then(|(file_id, addr, len)| {
            let bytes = self.read_scan_chunk(&life.flush, file_id, addr.to_raw(), len)?;
            Some(Held { file_id, addr, bytes })
        });
        self.measures.late = self.measures.rng.next_u64().is_multiple_of(2);
    }

    /// At some step of the walk the chunk comes back, and the measure asks again
    /// as it would with no walk out: for as long as it is answered, so that one
    /// which a walk did not stand still would end a scan under it.
    pub(super) fn return_held_chunk(&mut self, life: &mut Life, when: &str) {
        if !self.measures.rng.next_u64().is_multiple_of(3) {
            return;
        }
        if let Some(held) = self.measures.held.take() {
            let applied = life.table.measure_apply(held.file_id, held.addr, &held.bytes);
            self.report.chunks_under_walk += u64::from(applied.walk_out);
        }
        let _ = (0..1 << 16).all(|_| self.measure_a_chunk(life, when));
    }

    /// The counts of every file against the records its slots name, with no
    /// ticket's bytes held back: no walk is out.
    pub(super) fn audit_counts(&mut self, life: &mut Life, when: &str) {
        let stats = life.table.live_set().measure_stats();
        if stats.disagreed > 0 {
            let of = format!("{when}: MEASURE-DISAGREED: {} scans", stats.disagreed);
            self.report.violations.push(Clause::here(), of);
        }
        live_entries::audit_counts(life, &self.disk, when, &mut self.report);
    }
}

#[cfg(test)]
mod tests {
    use crate::{RecoveryScenario, run_recovery_scenario};

    /// The draws the oracle needs: within a few seeds a file is measured whole, a
    /// chunk of one comes back under a walk, and a later boot takes an exact count
    /// of a file that still holds live records. No rule breaks.
    #[test]
    fn the_legs_measure_whole_files_across_walks_and_boots() {
        let (mut measured, mut under_walk, mut exact) = (0, 0, 0);
        for seed in 0..24 {
            let report = run_recovery_scenario(&RecoveryScenario::m4_recovery(seed));
            assert!(report.ok(), "seed {seed}: {:?}", report.violations);
            measured += report.files_measured;
            under_walk += report.chunks_under_walk;
            exact += report.exact_files_restored;
            if measured > 0 && under_walk > 0 && exact > 0 {
                return;
            }
        }
        panic!("VACUOUS: {measured} files, {under_walk} chunks, {exact} counts restored");
    }
}
