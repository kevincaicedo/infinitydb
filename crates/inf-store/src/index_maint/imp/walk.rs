//! A walked document's measure and a death's hook (ADR-0223 D15, A1;
//! ADR-0139 D2): the two evaluations of a stored document outside a
//! bracket, sequential on the cell, sharing the death scratch.

use core::num::NonZeroU32;

use inf_doc::MatchValue;
use inf_doc::path::EvalLimits;
use inf_foundation::fault;

use super::{
    AliasCtx, CellIndexes, MaintScratch, ORD_HELD, ScratchEntry, mark_held, push_entry,
    reserve_stop,
};
use crate::index_alias::{AliasView, AliasWalk, alias_view};
use crate::index_maint::attach::{Half, Measured, Owed, StopCause, WalkToken};
use crate::index_maint::meter::{
    EntryCharges, EvalStop, MaintLimits, PhaseSums, Skips, StateMeter, TapeBytes, count_keys,
    count_owed, eval_keys,
};
use crate::index_maint::verdict::{Site, Verdict, verdict};
use crate::ordered::{Keep, PkRef};

impl CellIndexes {
    /// One walked document under the walk `token` (ADR-0223 D15): on one
    /// meter at the namespace's B, each holder counted past T, then the
    /// walking index evaluated on what they left, the entries and key bytes
    /// of all of them summed against the bracket's caps. A stop is
    /// [`verdict`]'s: the walking index parks with its cause, whoever
    /// stopped. Whole, its keys go into its tree, sorted and deduplicated,
    /// insert-if-absent (ADR-0216 D14); the tree is a set, so no alias group
    /// is enumerated (ADR-0139 D2).
    ///
    /// Runs only from MAINTAIN slices, never inside a bracket: the death
    /// scratch is shared with the death hook, sequential with the walk on
    /// the cell.
    pub(crate) fn walk_doc(
        &mut self,
        token: WalkToken,
        hash: u64,
        (root, tape_bytes): (MatchValue<'_>, usize),
        max_matches: u32,
    ) -> WalkedDoc {
        debug_assert!(!self.scratch.open, "backfill slices never run inside a bracket");
        let (limits, caps) = (EvalLimits { max_matches }, self.limits);
        let CellIndexes { table, scratch, .. } = self;
        let mut walked = WalkedDoc { charges: 0, entries: EntryCharges::default(), fresh: 0 };
        let mut plan = table.plan(Half::Walk(token));
        let Some(walker) = plan.building() else { return walked };
        let counts = count_owed(plan.len(), TapeBytes(tape_bytes), caps.count_threshold());
        let mut meter = StateMeter::insert(caps.insert_entries_max);
        let mut sums = PhaseSums::default();
        let mut stopped = None;
        while let Some(mut index) = table.next(&mut plan) {
            let measured = match index.owed() {
                Owed::Count if !counts => continue,
                Owed::Count => {
                    walk_count(&mut index, &mut meter, root, (&limits, &caps), scratch, &mut sums)
                }
                Owed::Evaluate => {
                    let state = (hash, root);
                    walk_insert(
                        &mut index,
                        &mut meter,
                        state,
                        (&limits, &caps),
                        scratch,
                        &mut sums,
                        &mut walked,
                    )
                }
            };
            if let Err(stop) = measured {
                stopped = Some((index.role(), stop));
                break;
            }
        }
        walked.charges = meter.charged();
        // Every exit: a refused document's keys are scratch too.
        scratch.release_death();
        if let Some((role, stop)) = stopped {
            let cause = match verdict(Site::Walk, role, stop, 1) {
                Verdict::Park(cause) => cause,
                // A walk's plan holds no kept index while *kept* is unread, so
                // only a holder's stop or the walking index's own reaches here
                // (ADR-0223 D18).
                other @ (Verdict::Refuse(_)
                | Verdict::Decline
                | Verdict::Degrade(_)
                | Verdict::Note(_)
                | Verdict::Strike
                | Verdict::DiscardLoaded) => {
                    debug_assert!(false, "a walk's stop parks its walking index: {other:?}");
                    stop.cause()
                }
            };
            table.stop(walker, cause);
        }
        walked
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

/// What one walked document spent (ADR-0223 A1 rule 1): its evaluations'
/// charges, the counted ones' too, and the entries it offered the walking
/// index's tree. Its end is the walking index's state: parked, or walking on.
pub(crate) struct WalkedDoc {
    pub(crate) charges: u64,
    pub(crate) entries: EntryCharges,
    /// Fresh inserts.
    pub(crate) fresh: u32,
}

/// A holder counted in a walk: its charges on the state's meter, its entries
/// and key bytes into the sums (ADR-0223 D15's count).
fn walk_count(
    index: &mut Measured<'_>,
    meter: &mut StateMeter,
    root: MatchValue<'_>,
    limits: (&EvalLimits, &MaintLimits),
    scratch: &mut MaintScratch,
    sums: &mut PhaseSums,
) -> Result<(), EvalStop> {
    let key_bytes = sums.key_bytes;
    let counted = count_keys(index, meter, root, limits, &mut scratch.key_buf, sums);
    // The plant: a counted index's key bytes leave a walk's sum.
    if cfg!(inf_canary_walk_key_bytes_unsummed) {
        sums.key_bytes = key_bytes;
    }
    counted
}

/// The walking index's evaluation, summed with what the holders counted,
/// then its sorted keys into its tree, drawing a reservation as an admit does
/// (ADR-0139 D5). A pre-declaration document past its caps cannot be indexed
/// whole, and a corpus past the tree's limits (or the planted trip) not at
/// all: the walking index stops (ADR-0223 table 2).
fn walk_insert(
    index: &mut Measured<'_>,
    meter: &mut StateMeter,
    (hash, root): (u64, MatchValue<'_>),
    (limits, caps): (&EvalLimits, &MaintLimits),
    scratch: &mut MaintScratch,
    sums: &mut PhaseSums,
    walked: &mut WalkedDoc,
) -> Result<(), EvalStop> {
    scratch.death_bytes.clear();
    scratch.death_entries.clear();
    let MaintScratch { death_bytes, death_entries, key_buf, .. } = &mut *scratch;
    eval_keys(index, meter, root, limits, key_buf, Skips::Counted, |encoded| {
        push_entry((death_bytes, death_entries), (sums, caps), encoded, 0, hash)
    })?;
    if fault::fire(crate::fault::IDX_BACKFILL_TRIP) {
        return Err(EvalStop::MatchCap);
    }
    let bytes = &scratch.death_bytes;
    scratch.death_entries.sort_unstable_by(|a, b| a.key_in(bytes).cmp(b.key_in(bytes)));
    // In range: a document's entries are at most the bracket's entry cap.
    let Some(ins) = NonZeroU32::new(scratch.death_entries.len() as u32) else {
        return Ok(());
    };
    index.tree_mut().reserve(ins).map_err(reserve_stop)?;
    let inserted = insert_walked(index, scratch, hash, &mut walked.entries);
    index.tree_mut().close(Keep::Spare);
    walked.fresh = inserted?;
    Ok(())
}

/// The walked document's sorted keys into the tree, drawing what its
/// reservation owns; every one is offered and weighed, a duplicate too.
fn insert_walked(
    index: &mut Measured<'_>,
    scratch: &MaintScratch,
    hash: u64,
    offered: &mut EntryCharges,
) -> Result<u32, EvalStop> {
    let key_of = |e: &ScratchEntry| e.key_in(&scratch.death_bytes);
    let pk_ref = PkRef::from_key_hash(hash);
    let mut fresh = 0u32;
    let mut previous: Option<&ScratchEntry> = None;
    for e in &scratch.death_entries {
        let weighed = !cfg!(inf_canary_walk_entry_fresh_only);
        if weighed {
            offered.offer(key_of(e).len());
        }
        // One ref for the whole document: dedup is byte equality on the
        // sorted run (the death-hook pattern).
        if previous.is_some_and(|p| key_of(p) == key_of(e)) {
            continue;
        }
        previous = Some(e);
        // Past the reservation, only a defect or a plant: the walking index
        // stops, a shortage.
        if index.tree_mut().insert(key_of(e), pk_ref).map_err(reserve_stop)? {
            fresh += 1;
            // The plant: only a fresh insert weighs.
            if !weighed {
                offered.offer(key_of(e).len());
            }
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
