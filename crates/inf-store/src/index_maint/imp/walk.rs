//! A walked document's measure and a death's hook (ADR-0227 D15, D20;
//! ADR-0227 D2): the two evaluations of a stored document outside a
//! bracket, sequential on the cell, sharing the death scratch.

use core::num::NonZeroU32;

use inf_doc::MatchValue;
use inf_doc::path::EvalLimits;
use inf_foundation::fault;

use super::{
    AliasCtx, CellIndexes, DeathHook, MaintScratch, ORD_HELD, ScratchEntry, mark_held, push_entry,
    reserve_stop,
};
use crate::death::{DeathCharges, EntryCharges};
use crate::index_alias::{AliasView, AliasWalk, alias_view};
use crate::index_maint::attach::{
    AttachTable, Half, HookSet, Measured, Owed, StopCause, WalkToken,
};
use crate::index_maint::meter::{
    EvalStop, MaintLimits, PhaseSums, Skips, StateMeter, TapeBytes, count_keys, count_owed,
    eval_keys,
};
use crate::index_maint::verdict::{Role, Site, Verdict, verdict};
use crate::limits::IDX_ALIAS_GROUP_MAX;
use crate::ordered::{Keep, PkRef};

impl CellIndexes {
    /// One walked document under the walk `token` (ADR-0227 D15, D18): on
    /// one meter at the namespace's B, each holder counted past T, a kept
    /// walking index evaluated, the other kept counted, a walking index that
    /// is not kept evaluated last, the entries and key bytes of all of them
    /// summed against the bracket's caps. A stop is [`verdict`]'s: a kept
    /// one's strikes it from the walk, so the document is not passed and is
    /// walked again without it; any other parks the walking index with its
    /// cause. Whole, the walking index's keys go into its tree after every
    /// planned index is measured, so a strike inserts none: sorted and deduplicated,
    /// insert-if-absent (ADR-0216 D14); the tree is a set, so no alias group
    /// is enumerated (ADR-0227 D2).
    ///
    /// Runs only from MAINTAIN slices, never inside a bracket: the death
    /// scratch is shared with the death hook, sequential with the walk on
    /// the cell.
    pub(crate) fn walk_doc(
        &mut self,
        token: WalkToken,
        hash: u64,
        state: (MatchValue<'_>, usize),
        max_matches: u32,
    ) -> WalkedDoc {
        debug_assert!(!self.scratch.open, "backfill slices never run inside a bracket");
        let mut walked =
            WalkedDoc { charges: 0, entries: EntryCharges::default(), fresh: 0, struck: false };
        let mut end = self.walk_measure(token, hash, state, max_matches, &mut walked);
        // A strike ends the slice, the document not passed (ADR-0227 D18).
        // The plant: the slice goes on past it, measuring the document again.
        while end == WalkStep::Struck && cfg!(inf_canary_strike_goes_on) {
            end = self.walk_measure(token, hash, state, max_matches, &mut walked);
        }
        walked.struck = end == WalkStep::Struck;
        walked
    }

    /// One measure of a walked document by the plan of the walk `token`;
    /// its charges are added to `walked`.
    fn walk_measure(
        &mut self,
        token: WalkToken,
        hash: u64,
        (root, tape_bytes): (MatchValue<'_>, usize),
        max_matches: u32,
        walked: &mut WalkedDoc,
    ) -> WalkStep {
        let (limits, caps) = (EvalLimits { max_matches }, self.limits);
        let CellIndexes { table, scratch, .. } = self;
        let mut plan = table.plan(Half::Walk(token));
        let Some(walker) = plan.building() else { return WalkStep::Measured };
        let counts = count_owed(plan.len(), TapeBytes(tape_bytes), caps.count_threshold());
        let mut meter = StateMeter::insert(caps.insert_entries_max);
        let mut sums = PhaseSums::default();
        scratch.death_bytes.clear();
        scratch.death_entries.clear();
        let mut stopped = None;
        while let Some(mut index) = table.next(&mut plan) {
            let measured = match index.owed() {
                Owed::Count if !counts => continue,
                Owed::Count => {
                    walk_count(&mut index, &mut meter, root, (&limits, &caps), scratch, &mut sums)
                }
                Owed::Evaluate => {
                    let state = (hash, root);
                    walk_eval(&mut index, &mut meter, state, (&limits, &caps), scratch, &mut sums)
                }
            };
            if let Err(stop) = measured {
                stopped = Some((index.ord(), index.role(), stop));
                break;
            }
        }
        walked.charges += meter.charged();
        let end = match stopped {
            Some(stop) => Err(stop),
            None => walk_commit(table, walker, scratch, hash, walked),
        };
        // Every exit: a refused document's keys are scratch too.
        scratch.release_death();
        let Err((ord, role, stop)) = end else { return WalkStep::Measured };
        let cause = match verdict(Site::Walk, role, stop, 1) {
            Verdict::Strike => {
                table.strike(ord, token);
                return WalkStep::Struck;
            }
            Verdict::Park(cause) => cause,
            other @ (Verdict::Refuse(_)
            | Verdict::Decline
            | Verdict::Degrade(_)
            | Verdict::Note(_)
            | Verdict::DiscardLoaded
            | Verdict::Stand
            | Verdict::Skip) => {
                debug_assert!(false, "a walk's stop strikes or parks: {other:?}");
                stop.cause()
            }
        };
        table.stop(walker, cause);
        WalkStep::Measured
    }

    /// The record-death hook (ADR-0072 D6, ADR-0227 D4, D9, D15): evaluate
    /// the dying document's entries and remove each one no other member of
    /// its alias group holds. A removal half, the holders then the building
    /// index: the dying state on one meter at the ceiling, each member on one
    /// of its own. Infallible — what it cannot decide stops. `dying` is still
    /// slotted, and is excluded from the group by address. Returns what the
    /// hook spent: its meters' charges and the entries it offered.
    pub(crate) fn remove_doc_entries(
        &mut self,
        ctx: &AliasCtx<'_>,
        hash: u64,
        dying: inf_alloc::ArenaAddr,
        hook: DeathHook,
        max_matches: u32,
    ) -> DeathCharges {
        let set = match hook {
            DeathHook::Covered => return DeathCharges::default(),
            DeathHook::All => HookSet::All,
            // The plant: a void prune's hook runs for every index, and the
            // diff then removes entries the hook removed.
            DeathHook::Masked(_) if cfg!(inf_canary_void_hook_all) => HookSet::All,
            DeathHook::Masked(mask) => HookSet::Masked(mask),
        };
        let Some(root) = ctx.doc_root(dying) else { return DeathCharges::default() };
        // Before the group's walk, which may end `Over`: in the images no
        // tree is a holder, so that stop would stop nothing and the note be
        // lost. The plant: `run_death_hook` notes, which the wheel's reap
        // does not call.
        if !cfg!(inf_canary_reconcile_wheel_unnoted) {
            self.note_dead(hash);
        }
        // The plant: a death stops the trees it should take its rows from.
        if cfg!(inf_canary_death_stops_trees) {
            self.hook_over();
            return DeathCharges::default();
        }
        let (walk, tally) =
            alias_view(ctx.index, hash, |a| a == dying, |a| ctx.inspect(a, hash, |_| false));
        self.store_counters.note_walk(tally.groups);
        let AliasWalk::Complete(view) = walk else {
            self.store_counters.alias_walk_over += 1;
            self.hook_over();
            return DeathCharges::default();
        };
        if !view.is_empty() {
            self.store_counters.alias_groups += 1;
        }
        let spent = self.hook_measure(ctx, (hash, root), &view, set, max_matches);
        // Every path that filled the death buffers ends here; the returns
        // above precede the first fill.
        self.scratch.release_death();
        spent
    }

    /// A document of `hash` dies in a boot, its bracket not covering it: its
    /// ref is noted, whoever killed it (ADR-0250 D9).
    pub(crate) fn note_dead(&mut self, hash: u64) {
        if self.replay.notes() {
            self.cell.noted().borrow_mut().note(PkRef::from_key_hash(hash));
        }
    }

    /// A hook's `Over` (ADR-0227 D9): nothing can be decided on it, so every
    /// holder and the building index stop, a pruned or noted one too.
    fn hook_over(&mut self) {
        let mut over = self.plan_mask(Half::Hook(HookSet::All));
        // The plant: the noted index is spared, and keeps the dying entries.
        if cfg!(inf_canary_over_spares_noted) {
            over &= !self.scratch.noted_mask();
        }
        self.stop_mask(over, StopCause::Over);
        self.hook_parks_builder(over, StopCause::Over);
    }

    /// Where a hook stopped the open bracket's builder, kept or not, it
    /// leaves the bracket in the same call, its rows cut (ADR-0227 D17).
    fn hook_parks_builder(&mut self, stopped: u64, cause: StopCause) {
        let Some(build) = self.scratch.build else { return };
        if stopped & (1 << build.ord) == 0 {
            return;
        }
        // The plant: the share leaves uncut, its rows, bit and tree share kept.
        if cfg!(inf_canary_hook_park_keeps_share) {
            self.scratch.build = None;
            return;
        }
        self.build_leaves(cause);
    }

    /// The hook's plan over the dying state. A stop is [`verdict`]'s; a spent
    /// meter stops every index after the one it stopped too, swept, and a
    /// cap's stop is that index's alone (ADR-0227 D15).
    fn hook_measure(
        &mut self,
        ctx: &AliasCtx<'_>,
        (hash, root): (u64, MatchValue<'_>),
        view: &AliasView,
        set: HookSet,
        max_matches: u32,
    ) -> DeathCharges {
        let (limits, caps) = (EvalLimits { max_matches }, self.limits);
        let noted = self.scratch.noted_mask();
        let build = self.scratch.build.map(|b| usize::from(b.ord));
        let CellIndexes { table, scratch, store_counters, replay, .. } = self;
        let mut plan = table.plan(Half::Hook(set));
        let mut meters = HookMeters::new(&caps);
        let mut offered = EntryCharges::default();
        let mut spent = false;
        // The cause the hook stopped the open bracket's builder with.
        let mut builder = None;
        while let Some(mut index) = table.next(&mut plan) {
            let (ord, role) = (index.ord(), index.role());
            // The plant: the hook leaves a noted index out, as its bracket does.
            if cfg!(inf_canary_hook_skips_noted) && noted & (1 << ord) != 0 {
                continue;
            }
            if spent {
                table.stop(ord, StopCause::Sweep);
                if build == Some(ord) {
                    builder = Some(StopCause::Sweep);
                }
                continue;
            }
            let state = (root, &limits);
            let measured = scratch
                .collect_death_keys(&mut index, &mut meters.dying, hash, state)
                .and_then(|()| {
                    mark_held_by_members(ctx, view, &mut index, scratch, (&mut meters, &limits))
                });
            let Err(stop) = measured else {
                remove_unheld_death_entries(&mut index, scratch, view, &mut offered);
                continue;
            };
            let cause = match verdict(Site::Hook, role, stop, 1) {
                Verdict::Degrade(cause) | Verdict::Park(cause) => cause,
                other @ (Verdict::Refuse(_)
                | Verdict::Decline
                | Verdict::Note(_)
                | Verdict::Strike
                | Verdict::DiscardLoaded
                | Verdict::Stand
                | Verdict::Skip) => {
                    debug_assert!(false, "a hook's stop degrades or parks: {other:?}");
                    stop.cause()
                }
            };
            if stop == EvalStop::Meter {
                spent = true;
                if role == Role::Holder {
                    store_counters.note_removal_degraded(*replay);
                }
            }
            table.stop(ord, cause);
            if build == Some(ord) {
                builder = Some(cause);
            }
        }
        if let (Some(ord), Some(cause)) = (build, builder) {
            self.hook_parks_builder(1 << ord, cause);
        }
        DeathCharges { charges: meters.charged(), entries: offered }
    }
}

/// A hook's meters (ADR-0227 D9, D15): the dying state's, and one for each
/// member of its alias group, each across the hook's indexes.
struct HookMeters {
    dying: StateMeter,
    members: [StateMeter; IDX_ALIAS_GROUP_MAX],
}

impl HookMeters {
    fn new(caps: &MaintLimits) -> HookMeters {
        let members = core::array::from_fn(|_| StateMeter::removal(caps));
        HookMeters { dying: StateMeter::removal(caps), members }
    }

    /// The `at`th member's meter. A view holds at most
    /// `IDX_ALIAS_GROUP_MAX` members, past which it is `Over`. The plant: a
    /// member's walk is charged to the dying state's meter.
    /// The charges of the dying state's meter and its members' (ADR-0227 D15:
    /// a run of deaths reads them together).
    fn charged(&self) -> u64 {
        self.members.iter().fold(self.dying.charged(), |sum, m| sum + m.charged())
    }

    fn member(&mut self, at: usize) -> &mut StateMeter {
        debug_assert!(at < IDX_ALIAS_GROUP_MAX, "a complete view holds at most its cap");
        if at < IDX_ALIAS_GROUP_MAX && !cfg!(inf_canary_alias_members_share_walk) {
            &mut self.members[at]
        } else {
            &mut self.dying
        }
    }
}

/// What one walked document spent (ADR-0227 D20 rule 1): its evaluations'
/// charges, the counted ones' too, and the entries it offered the walking
/// index's tree. Its end is the walking index's state: parked, or walking on.
pub(crate) struct WalkedDoc {
    pub(crate) charges: u64,
    pub(crate) entries: EntryCharges,
    /// Fresh inserts.
    pub(crate) fresh: u32,
    /// A kept index stopped at it and was struck: the document is not
    /// passed (ADR-0227 D18).
    pub(crate) struck: bool,
}

/// How one measure of a walked document ended.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
enum WalkStep {
    /// Measured whole, or the walking index stopped.
    Measured,
    /// A kept index stopped and is struck.
    Struck,
}

/// A holder counted in a walk: its charges on the state's meter, its entries
/// and key bytes into the sums (ADR-0227 D15's count).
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

/// The walking index's evaluation, summed with what the plan counted before
/// it, into the death scratch. A pre-declaration document past its caps
/// cannot be indexed whole (or the planted trip): the walking index stops
/// (ADR-0227 table 2).
fn walk_eval(
    index: &mut Measured<'_>,
    meter: &mut StateMeter,
    (hash, root): (u64, MatchValue<'_>),
    (limits, caps): (&EvalLimits, &MaintLimits),
    scratch: &mut MaintScratch,
    sums: &mut PhaseSums,
) -> Result<(), EvalStop> {
    let MaintScratch { death_bytes, death_entries, key_buf, .. } = &mut *scratch;
    eval_keys(index, meter, root, limits, key_buf, Skips::Counted, |encoded| {
        push_entry((death_bytes, death_entries), (sums, caps), encoded, 0, hash)
    })?;
    if fault::fire(crate::fault::IDX_BACKFILL_TRIP) {
        return Err(EvalStop::MatchCap);
    }
    Ok(())
}

/// Once every planned index is measured, the walking index's sorted keys into its tree,
/// drawing a reservation as an admit does (ADR-0227 D5). A corpus past the
/// tree's limits cannot be indexed: the walking index stops.
fn walk_commit(
    table: &mut AttachTable,
    walker: usize,
    scratch: &mut MaintScratch,
    hash: u64,
    walked: &mut WalkedDoc,
) -> Result<(), (usize, Role, EvalStop)> {
    let Some(mut index) = table.measured_at(walker) else { return Ok(()) };
    let role = index.role();
    let bytes = &scratch.death_bytes;
    scratch.death_entries.sort_unstable_by(|a, b| a.key_in(bytes).cmp(b.key_in(bytes)));
    // In range: a document's entries are at most the bracket's entry cap.
    let Some(ins) = NonZeroU32::new(scratch.death_entries.len() as u32) else {
        return Ok(());
    };
    let stopped = |stop| (walker, role, stop);
    index.tree_mut().reserve(ins).map_err(|refused| stopped(reserve_stop(refused)))?;
    let inserted = insert_walked(&mut index, scratch, hash, &mut walked.entries);
    index.tree_mut().close(Keep::Spare);
    walked.fresh = inserted.map_err(stopped)?;
    Ok(())
}

/// The walked document's sorted keys into the tree, drawing what its
/// reservation owns; every one is offered and weighed, a duplicate too.
pub(super) fn insert_walked(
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
/// `entry`'s program, each member on its own meter (ADR-0227 D9). Allocates
/// nothing of its own: a member's keys stream through the one key buffer.
fn mark_held_by_members(
    ctx: &AliasCtx<'_>,
    view: &AliasView,
    index: &mut Measured<'_>,
    scratch: &mut MaintScratch,
    (meters, limits): (&mut HookMeters, &EvalLimits),
) -> Result<(), EvalStop> {
    let MaintScratch { death_bytes, death_entries, key_buf, .. } = scratch;
    for (at, member) in view.members().enumerate() {
        // A string record holds nothing; an expired-but-unreaped
        // document is physically present, so it holds.
        let Some(root) = ctx.doc_root(member) else { continue };
        let mut marks = 0u64;
        let meter = meters.member(at);
        let marked = eval_keys(index, meter, root, limits, key_buf, Skips::Silent, |encoded| {
            marks += mark_held(death_entries, death_bytes, 0, encoded);
            Ok(())
        });
        index.counters().alias_held_marks += marks;
        marked?;
    }
    Ok(())
}

/// The dying entries no member holds out of the tree. Every entry the
/// evaluation yielded is offered and weighed, found or not, held or a
/// duplicate (ADR-0227 D20 rule 1).
fn remove_unheld_death_entries(
    index: &mut Measured<'_>,
    scratch: &MaintScratch,
    view: &AliasView,
    offered: &mut EntryCharges,
) {
    let key_of = |e: &ScratchEntry| e.key_in(&scratch.death_bytes);
    let entries = &scratch.death_entries;
    // The plant: only an entry the tree held weighs.
    let weighed = !cfg!(inf_canary_reap_entry_found_only);
    for (i, e) in entries.iter().enumerate() {
        if weighed {
            offered.offer(key_of(e).len());
        }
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
        // The plant: a death keeps every second row it should take.
        let kept = cfg!(inf_canary_death_skips_delete) && index.counters().maint_removes % 2 == 1;
        let found = kept || index.tree_mut().remove(key_of(e), view);
        index.counters().maint_removes += 1;
        if found && !weighed {
            offered.offer(key_of(e).len());
        }
        if index.strict() {
            debug_assert!(found, "Strict: a converged death removal finds its entry");
        }
    }
}
