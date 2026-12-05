//! A walked document's measure and a death's hook (ADR-0223 D15, A1;
//! ADR-0139 D2): the two evaluations of a stored document outside a
//! bracket, sequential on the cell, sharing the death scratch.

use core::num::NonZeroU32;

use inf_doc::MatchValue;
use inf_doc::path::EvalLimits;
use inf_foundation::fault;

use super::{AliasCtx, CellIndexes, MaintScratch, ORD_HELD, ScratchEntry, mark_held};
use crate::index_alias::{AliasView, AliasWalk, alias_view};
use crate::index_maint::attach::{Half, Measured, StopCause, WalkToken};
use crate::index_maint::meter::{EvalStop, Skips, StateMeter, eval_keys};
use crate::ordered::{Keep, PkRef};

impl CellIndexes {
    /// One walked document's inserts for the backfilling index `id`
    /// (M4.5-S05, ADR-0216 D14, D18): evaluate, encode, dedup per
    /// document, insert-if-absent — the walk half of the convergence
    /// argument (the always-on bracket is the other half). Returns
    /// the fresh-insert count; re-emitted documents are no-ops by
    /// idempotence. `Err` means the document cannot enter the index
    /// whole (eval overflow) or the tree has no headroom — the index
    /// is degraded and counted here, and the caller parks the build
    /// (a partial `ready` is unrepresentable). Inserts never
    /// enumerate an alias group: the tree is a set (ADR-0139 D2).
    ///
    /// Runs only from MAINTAIN slices — never inside a bracket (the
    /// death scratch is shared with the death hook, which is
    /// sequential with the walk on the single-threaded cell).
    ///
    /// # Errors
    /// `Err(())` once the walking index is stopped: parked here by its
    /// own stop (ADR-0216 D18), or no longer the walk `token`'s.
    pub(crate) fn backfill_insert_doc(
        &mut self,
        token: WalkToken,
        hash: u64,
        root: MatchValue<'_>,
        max_matches: u32,
    ) -> Result<u32, ()> {
        debug_assert!(!self.scratch.open, "backfill slices never run inside a bracket");
        let limits = EvalLimits { max_matches };
        let CellIndexes { table, scratch, .. } = self;
        let mut plan = table.plan(Half::Walk(token));
        let Some(mut index) = table.next(&mut plan) else { return Err(()) };
        let ord = index.ord();
        let inserted = backfill_insert_keys(&mut index, scratch, hash, root, &limits);
        // Every exit: a refused document's keys are scratch too.
        scratch.release_death();
        inserted.map_err(|cause| table.stop(ord, cause))
    }

    /// The record-death hook (ADR-0072 D6, ADR-0139 D2 rule 2):
    /// evaluate the dying document's entries and remove each one no
    /// other member of its alias group holds. Infallible — what it
    /// cannot decide degrades. `dying` is still slotted, and is
    /// excluded from the group by address. `mask` selects the
    /// indexes ([`DeathHook`]).
    pub(crate) fn remove_doc_entries(
        &mut self,
        ctx: &AliasCtx<'_>,
        hash: u64,
        dying: inf_alloc::ArenaAddr,
        mask: u64,
        max_matches: u32,
    ) {
        let Some(root) = ctx.doc_root(dying) else { return };
        let (walk, tally) =
            alias_view(ctx.index, hash, |a| a == dying, |a| ctx.inspect(a, hash, |_| false));
        self.store_counters.note_walk(tally.groups);
        let AliasWalk::Complete(view) = walk else {
            self.store_counters.alias_walk_over += 1;
            self.stop_plan(Half::Hook(mask), StopCause::Over);
            return;
        };
        if !view.is_empty() {
            self.store_counters.alias_groups += 1;
        }
        let limits = EvalLimits { max_matches };
        let CellIndexes { table, scratch, .. } = self;
        let mut plan = table.plan(Half::Hook(mask));
        let mut stopped = 0u64;
        while let Some(mut index) = table.next(&mut plan) {
            // A document whose evaluation exceeds the caps cannot
            // have been inserted whole; stop rather than leak.
            if scratch.collect_death_keys(&mut index, hash, root, &limits).is_err()
                || mark_held_by_members(ctx, &view, &mut index, scratch, &limits).is_err()
            {
                stopped |= 1 << index.ord();
                continue;
            }
            remove_unheld_death_entries(&mut index, scratch, &view);
        }
        self.stop_mask(stopped, StopCause::OwnMeasure);
        let scratch = &mut self.scratch;
        // Every path that filled the death buffers ends here; the
        // two returns above precede the first fill.
        scratch.release_death();
    }
}

/// The insert half of [`CellIndexes::backfill_insert_doc`]; `Err` ⇒
/// the walking index parks by that cause. A pre-declaration document
/// whose matches exceed the cap cannot be indexed whole, and a corpus
/// that outgrew the tree's structural limits (or the planted trip)
/// cannot be indexed at all: park rather than serve a partial
/// projection (ADR-0223 table 2).
fn backfill_insert_keys(
    index: &mut Measured<'_>,
    scratch: &mut MaintScratch,
    hash: u64,
    root: MatchValue<'_>,
    limits: &EvalLimits,
) -> Result<u32, StopCause> {
    let collected = scratch.collect_death_keys(index, hash, root, limits).is_ok();
    if !collected || fault::fire(crate::fault::IDX_BACKFILL_TRIP) {
        return Err(StopCause::OwnMeasure);
    }
    // In range: a document's entries are at most the bracket's entry cap.
    let Some(ins) = NonZeroU32::new(scratch.death_entries.len() as u32) else {
        return Ok(0);
    };
    // The walk's batch owns its need as an admit does (ADR-0139 D5); a
    // refusal parks the build (ADR-0077 D7).
    index.tree_mut().reserve(ins).map_err(|_| StopCause::Shortage)?;
    let inserted = insert_walked(index, scratch, hash);
    index.tree_mut().close(Keep::Spare);
    inserted.map_err(|()| StopCause::Shortage)
}

/// The walked document's sorted, deduplicated keys into the tree, drawing
/// what its reservation owns.
fn insert_walked(index: &mut Measured<'_>, scratch: &MaintScratch, hash: u64) -> Result<u32, ()> {
    let key_of = |e: &ScratchEntry| e.key_in(&scratch.death_bytes);
    let pk_ref = PkRef::from_key_hash(hash);
    let mut fresh = 0u32;
    let mut previous: Option<&ScratchEntry> = None;
    for e in &scratch.death_entries {
        // One ref for the whole document ⇒ dedup is byte equality on
        // the sorted run (the death-hook pattern).
        if previous.is_some_and(|p| key_of(p) == key_of(e)) {
            continue;
        }
        previous = Some(e);
        // Past the reservation, only a defect or a plant: the fallback's
        // refusal parks the walking index, a shortage.
        if index.tree_mut().insert(key_of(e), pk_ref).map_err(|_| ())? {
            fresh += 1;
        }
    }
    Ok(fresh)
}

/// Marks *held* every death entry some alias member also yields for
/// `entry`'s program. Allocates nothing of its own: a member's keys
/// stream through the one key buffer (ADR-0139 D9).
fn mark_held_by_members(
    ctx: &AliasCtx<'_>,
    view: &AliasView,
    index: &mut Measured<'_>,
    scratch: &mut MaintScratch,
    limits: &EvalLimits,
) -> Result<(), EvalStop> {
    let MaintScratch { death_bytes, death_entries, key_buf, .. } = scratch;
    for member in view.members() {
        // A string record holds nothing; an expired-but-unreaped
        // document is physically present, so it holds.
        let Some(root) = ctx.doc_root(member) else { continue };
        let mut marks = 0u64;
        let meter = &mut StateMeter::counting();
        let marked = eval_keys(index, meter, root, limits, key_buf, Skips::Silent, |encoded| {
            marks += mark_held(death_entries, death_bytes, 0, encoded);
            Ok(())
        });
        index.counters().alias_held_marks += marks;
        marked?;
    }
    Ok(())
}

fn remove_unheld_death_entries(index: &mut Measured<'_>, scratch: &MaintScratch, view: &AliasView) {
    let key_of = |e: &ScratchEntry| e.key_in(&scratch.death_bytes);
    let entries = &scratch.death_entries;
    for (i, e) in entries.iter().enumerate() {
        // The ref is one hash for the whole document, so dedup is
        // byte equality on the sorted run: keep a run's last, as the
        // bracket's diff does.
        if entries.get(i + 1).is_some_and(|next| key_of(next) == key_of(e)) {
            continue;
        }
        if e.ord & ORD_HELD != 0 {
            index.counters().alias_kept += 1;
            continue;
        }
        let found = index.tree_mut().remove(key_of(e), view);
        index.counters().maint_removes += 1;
        if index.strict() {
            debug_assert!(found, "Strict: a converged death removal finds its entry");
        }
    }
}
