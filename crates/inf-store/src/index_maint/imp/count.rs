//! A `RENAME`'s count of the moved state for the bracket's first build
//! (ADR-0227 D15's move): before the stage, the holders, the kept that wait
//! and the build walked on one meter at the namespace's B and on the half's
//! sums, nothing pushed. A holder's stop ends the count, a waiting kept one's
//! is left out with the meter and the sums back, the build's is its note.

use inf_doc::MatchValue;
use inf_doc::path::EvalLimits;

use super::{CellIndexes, IdxMaintRefusal, Noted, insert_meter};
use crate::index_maint::attach::Half;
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
        let Some(apart) = self.scratch.apart_ord() else { return Ok(MoveCount::Unowed) };
        let mut plan = self.table.plan(Half::Move(self.scratch.noted_mask()));
        debug_assert_eq!(plan.building(), Some(apart), "the plan's builder is the bracket's");
        let (limits, caps) = (EvalLimits { max_matches }, self.limits);
        if !count_owed(plan.len(), TapeBytes(tape_bytes), caps.count_threshold()) {
            return Ok(MoveCount::Unowed);
        }
        let mut meter = insert_meter(Site::Move, &caps);
        let mut sums = self.scratch.new_sums;
        let build_sum = self.scratch.apart_sum().unwrap_or_default();
        let keys = self.scratch.write_keys.len();
        let (mut holders, mut skips) = (None, 0u64);
        let CellIndexes { table, scratch, .. } = self;
        while let Some(mut index) = table.next(&mut plan) {
            let role = index.role();
            if role != Role::Holder {
                holders.get_or_insert(meter.charged());
            }
            // The build's rows go on its own sum, checked on the held ones.
            if role == Role::Building {
                sums = sums.plus(build_sum.span());
            }
            let (mark, before) = (meter.mark(), sums);
            let key_buf = &mut scratch.key_buf;
            let counted =
                count_keys(&mut index, &mut meter, root, (&limits, &caps), key_buf, &mut sums);
            let Err(stop) = counted else { continue };
            match verdict(Site::Move, role, stop, keys) {
                Verdict::Skip => {
                    meter.skip(mark);
                    sums = before;
                    skips += 1;
                }
                Verdict::Stand => return Ok(MoveCount::Stands),
                // The note is the plan's builder's, whichever index stopped.
                // In range: an attach ordinal is below 64.
                Verdict::Note(cause) => {
                    return Ok(MoveCount::Noted(Noted { ord: apart as u8, cause }));
                }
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
}
