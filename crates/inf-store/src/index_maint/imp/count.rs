//! A `RENAME`'s count of the moved state for the bracket's first build
//! (ADR-0227 D15's move): before the stage, the holders, the kept that wait
//! and the build walked on one meter at the namespace's B and on the half's
//! sums, nothing pushed. A holder's stop ends the count, a waiting kept one's
//! is left out with the meter and the sums back, the build's is its note.

use inf_doc::MatchValue;
use inf_doc::path::EvalLimits;

use super::{CellIndexes, IdxMaintRefusal, Noted, insert_meter};
use crate::index_maint::attach::{Half, MeasurePlan, StopCause};
use crate::index_maint::meter::{TapeBytes, count_keys, count_owed};
use crate::index_maint::verdict::{Role, Site, Verdict, verdict};

/// What a move's count leaves (ADR-0227 D15's move).
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub(super) enum MoveCount {
    /// No count was owed: no first build in the bracket, or n × b ≤ T.
    Unowed,
    /// Every planned index counted, the skipped left out: the build holds
    /// the state beside the rest.
    Fits,
    /// A holder's stop ended the count: nothing refused and nothing noted.
    Stands,
    /// The build's stop, its note.
    Noted(Noted),
}

impl CellIndexes {
    /// Counts `state`, the moved document, for the bracket's first build
    /// (ADR-0227 D15's move, rules 1 to 4). Allocates nothing: the meter's
    /// mark and the sums are stack copies.
    ///
    /// # Errors
    /// None but a planted verdict's refusal: a count refuses nothing.
    pub(super) fn count_move(
        &mut self,
        (root, TapeBytes(tape_bytes)): (MatchValue<'_>, TapeBytes),
        max_matches: u32,
    ) -> Result<MoveCount, IdxMaintRefusal> {
        // The plant: the count returns at once, the tree as it stands.
        if cfg!(inf_canary_move_unmeasured) {
            return Ok(MoveCount::Unowed);
        }
        let Some((mut plan, apart)) = self.move_plan(tape_bytes) else {
            return Ok(MoveCount::Unowed);
        };
        let (limits, caps) = (EvalLimits { max_matches }, self.limits);
        let mut meter = insert_meter(Site::Move, &caps);
        let (begun, build_sum) = (self.scratch.new_sums, self.scratch.apart_sum());
        let (mut sums, mut left_out) = (begun, self.scratch.noted_mask());
        let (keys, mut start) = (self.scratch.write_keys.len(), meter.mark());
        let (mut holders, mut skips) = (None, 0u64);
        let CellIndexes { table, scratch, .. } = self;
        while let Some(mut index) = table.next(&mut plan) {
            let (ord, role) = (index.ord(), index.role());
            if role != Role::Holder {
                holders.get_or_insert(meter.charged());
            }
            // The build's rows go on its own sum, checked on the held ones.
            if role == Role::Building {
                sums = sums.plus(build_sum.unwrap_or_default().span());
            }
            let (mark, before) = (meter.mark(), sums);
            let key_buf = &mut scratch.key_buf;
            let counted =
                count_keys(&mut index, &mut meter, root, (&limits, &caps), key_buf, &mut sums);
            let Err(stop) = counted else { continue };
            match verdict(Site::Move, role, stop, keys) {
                Verdict::Skip => {
                    skips += 1;
                    // The plants: the skip leaves the meter as the stop left
                    // it, or the sums with the stopped index's partial yield.
                    if !cfg!(inf_canary_move_skip_spends) {
                        meter.skip(mark);
                    }
                    if !cfg!(inf_canary_move_skip_keeps_sums) {
                        sums = before;
                    }
                    // The plant: the skip takes the skipped index's bit.
                    #[cfg(inf_canary_move_skip_strikes)]
                    table.unkeep_for_canary(ord);
                    // The plant: the count begins again without it.
                    if cfg!(inf_canary_move_skip_recounts) {
                        (left_out, sums) = (left_out | 1 << ord, begun);
                        meter.skip(start);
                        (start, plan) = (meter.mark(), table.plan(Half::Move(left_out)));
                    }
                }
                Verdict::Stand => return Ok(MoveCount::Stands),
                Verdict::Note(cause) => return Ok(noted(apart, cause)),
                Verdict::Refuse(refusal) => return Err(refusal),
                other @ (Verdict::Decline
                | Verdict::Degrade(_)
                | Verdict::Park(_)
                | Verdict::Strike
                | Verdict::DiscardLoaded) => {
                    debug_assert!(false, "a move's count stands, skips or notes: {other:?}");
                    return Ok(MoveCount::Stands);
                }
            }
        }
        // The work bound: ≤ B, and B − h more a skip (ADR-0227 D15's move).
        let b = caps.insert_entries_max;
        let left_by_holders = b.saturating_sub(holders.unwrap_or(meter.charged()));
        debug_assert!(
            meter.charged() <= b + skips * left_by_holders,
            "a move's count charged {} past B {b} + {skips} × {left_by_holders}",
            meter.charged()
        );
        Ok(MoveCount::Fits)
    }

    /// A move's count's first steps: the bracket's never-kept builder, the
    /// plan over the holders, the kept that wait and it, and T's test. `None`
    /// where no count is owed.
    fn move_plan(&self, tape_bytes: usize) -> Option<(MeasurePlan, Option<usize>)> {
        let apart = self.scratch.apart_ord();
        // The plant: the count owed whatever n × b, and over a kept builder.
        let planted = cfg!(inf_canary_move_counts_under_t);
        if apart.is_none() && !planted {
            return None;
        }
        let plan = self.table.plan(Half::Move(self.scratch.noted_mask()));
        debug_assert!(planted || plan.building() == apart, "the count's builder is the bracket's");
        let threshold = self.limits.count_threshold();
        let owed = count_owed(plan.len(), TapeBytes(tape_bytes), threshold) || planted;
        owed.then_some((plan, apart))
    }
}

/// The note a count's stop takes: the measured builder's, whichever index
/// stopped. A note with no never-kept builder is a defect: it stands.
fn noted(apart: Option<usize>, cause: StopCause) -> MoveCount {
    let Some(ord) = apart else {
        debug_assert!(false, "a move's count notes no builder");
        return MoveCount::Stands;
    };
    // In range: an attach ordinal is below 64.
    MoveCount::Noted(Noted { ord: ord as u8, cause })
}
