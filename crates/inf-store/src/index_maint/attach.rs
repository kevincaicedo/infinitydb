//! The attach table: one entry per index of this store, its state one value
//! (ADR-0223 table 2, D1). The state, the *kept* bit, the program and the
//! tree are private here: a state moves only through the edges below, one
//! function an event, and an evaluation needs a program, which only a
//! [`Measured`] the plan yields gives out (ADR-0223 D15's order).

use core::num::NonZeroU64;
use std::rc::Rc;

use inf_doc::PathProgram;
use inf_foundation::CellId;

use super::imp::programs_disjoint;
use super::{IdxCounters, RebuildRequest};
use crate::index_key::IndexKeyType;
use crate::index_registry::{IndexId, IndexTree};
use crate::index_trim::{CellTrees, MarkedTree, StoreMarks};
use crate::instance::InstanceIssuer;

/// An index's state on this store (ADR-0223 table 2). `dropped` is absence
/// from the table; the serving veto is derived: [`AttachState::is_vetoed`].
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum AttachState {
    /// Declared here, its tree empty, waiting for its turn (ADR-0223 D16).
    Queued,
    /// Walked by the one walk of its store, that token's.
    Building(WalkToken),
    /// A boot's sidecar tree, a holder of the replay's tail (ADR-0223 D19).
    Loaded,
    /// Exact: a holder, its strict asserts armed.
    Converged,
    /// Stopped while building, or parked by a stop mark; its tree not read.
    Parked(ParkedBy),
    /// A converged or loaded tree a stop vetoed; its tree not read.
    Vetoed,
}

impl AttachState {
    /// The serving veto: what a parked or vetoed tree holds is not served.
    #[must_use]
    pub fn is_vetoed(self) -> bool {
        match self {
            AttachState::Parked(_) | AttachState::Vetoed => true,
            AttachState::Queued
            | AttachState::Building(_)
            | AttachState::Loaded
            | AttachState::Converged => false,
        }
    }
}

/// What parked an index: written on its edge into `Parked` and kept until
/// it leaves, but a stop mark replaces a loss (ADR-0223 A2 rule 1).
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum ParkedBy {
    Stop(StopCause),
    /// The lowest cell whose stop mark named the index's generation.
    Mark(CellId),
}

/// Why a stop stopped an index; none is a replay tail's (ADR-0223 D19).
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum StopCause {
    /// Its own meter, match cap or a cap's sum.
    OwnMeasure,
    /// Its own shortage of memory, ids or scratch.
    Shortage,
    /// An alias enumeration past its bound (ADR-0139 D9).
    Over,
    /// The participating set's sweep (ADR-0139 D12).
    Sweep,
    /// A lost bracket (ADR-0139 A1.1), which closes the index too.
    Loss,
}

/// How an index is queued again: only a `REBUILD` moves the generation
/// (ADR-0216 D5; ADR-0223 A2 rule 9).
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum Requeue {
    Rebuild(u64),
    Restart,
}

/// One walk's identity: minted by [`AttachTable::begin_walk`] alone, one a
/// walk, never reissued (a store's walks are counted in a `u64`, which one
/// walk a tick does not exhaust).
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct WalkToken(NonZeroU64);

/// The *kept* bit (ADR-0223 D18) and the walk that struck it.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
enum Kept {
    No,
    Yes,
    Struck(WalkToken),
}

/// What [`AttachTable::begin_walk`] answered.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub(crate) enum WalkBegin {
    Began(WalkToken),
    /// Another index of the store is building: a counted defect.
    OtherBuilding,
    /// The index is absent or not queued: a counted defect.
    NotQueued,
}

/// What [`AttachTable::walk_ends`] answered.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub(crate) enum WalkEnd {
    Converged,
    /// The walk parked, was requeued or dropped: nothing moves.
    TokenDead,
}

/// An index's place in its store's turn (ADR-0223 D16): the closed first,
/// then the kept, then the lowest id. Opaque: only the order is read.
#[derive(Copy, Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct TurnKey(bool, bool, u32);

/// One attached index: the maintenance-facing copy of its registry entry
/// (ADR-0139 D1) and this store's tree for it.
pub(crate) struct AttachedIndex {
    pub(crate) id: IndexId,
    pub(crate) generation: u64,
    key_type: IndexKeyType,
    program: PathProgram,
    tree: MarkedTree,
    state: AttachState,
    kept: Kept,
    /// Closed by a lost bracket (ADR-0139 A1.1): cleared only where a walk
    /// begun after the loss ends. Volatile.
    pub(crate) lost_rebuild: bool,
    /// The rebuild the loss asks for; the rebuild's apply clears it.
    pub(crate) rebuild: RebuildRequest,
    pub(crate) counters: IdxCounters,
}

impl AttachedIndex {
    pub(crate) fn state(&self) -> AttachState {
        self.state
    }

    pub(crate) fn key_type(&self) -> IndexKeyType {
        self.key_type
    }

    /// The one way a site empties an index's tree: in place, and nothing is
    /// freed here. What it held is the trim's.
    fn empty(&mut self, issuer: &mut InstanceIssuer) {
        let stamp = issuer.mint();
        #[cfg(not(inf_canary_tree_dropped_inline))]
        self.tree.truncate(stamp);
        #[cfg(inf_canary_tree_dropped_inline)]
        self.tree.replace(IndexTree::new(self.key_type, stamp));
    }

    /// A holder (a converged index, and in a replay a loaded one) or the
    /// store's one building index: what a plan measures.
    fn measured(&self) -> bool {
        match self.state {
            AttachState::Building(_) | AttachState::Loaded | AttachState::Converged => true,
            AttachState::Queued | AttachState::Parked(_) | AttachState::Vetoed => false,
        }
    }
}

/// Which state a plan measures, and in which half (ADR-0223 D15).
#[derive(Copy, Clone)]
pub(crate) enum Half {
    /// A pre-image, unpruned: the holders, then the building one.
    Removal(u64),
    /// A post-image, unpruned: the same order.
    Insert(u64),
    /// A death's hook over the holders and the building one, `m` alone.
    Hook(u64),
    /// A walked document: the walking index alone.
    Walk(WalkToken),
}

/// One pass over the table in D15's order: the holders by ordinal, then the
/// building one. Four words on the stack; nothing allocated.
pub(crate) struct MeasurePlan {
    holders: u64,
    building: Option<usize>,
}

/// One planned index: its program, key type, counters and tree.
pub(crate) struct Measured<'a> {
    entry: &'a mut AttachedIndex,
    ord: usize,
}

impl Measured<'_> {
    pub(crate) fn ord(&self) -> usize {
        self.ord
    }
    /// The program, its key type and counters, borrowed together.
    pub(crate) fn parts(&mut self) -> (&PathProgram, IndexKeyType, &mut IdxCounters) {
        (&self.entry.program, self.entry.key_type, &mut self.entry.counters)
    }
    pub(crate) fn counters(&mut self) -> &mut IdxCounters {
        &mut self.entry.counters
    }
    pub(crate) fn tree_mut(&mut self) -> &mut MarkedTree {
        &mut self.entry.tree
    }
    /// The strict found/fresh asserts read a converged index alone.
    pub(crate) fn strict(&self) -> bool {
        self.entry.state == AttachState::Converged
    }
}

/// This store's attach entries.
#[derive(Default)]
pub(crate) struct AttachTable {
    entries: Vec<AttachedIndex>,
    /// Which trees a trim can free something of; made with the first.
    marks: Option<Rc<StoreMarks>>,
    /// Bit `ord` set ⇔ `entries[ord].lost_rebuild`, derived.
    pub(crate) lost: u64,
    /// Walks parked here since the tick last took the count.
    parked: u32,
    /// The last walk token minted.
    walks: u64,
    /// Calls on a state their edge does not leave (release builds).
    pub(crate) defects: u64,
}

impl AttachTable {
    pub(crate) fn len(&self) -> usize {
        self.entries.len()
    }

    fn find(&self, id: IndexId) -> Option<usize> {
        self.entries.iter().position(|e| e.id == id)
    }

    fn defect(&mut self, what: &str) {
        debug_assert!(false, "{what}");
        self.defects += 1;
    }

    pub(crate) fn state(&self, id: IndexId) -> Option<AttachState> {
        self.find(id).map(|at| self.entries[at].state)
    }

    pub(crate) fn entry(&self, id: IndexId) -> Option<&AttachedIndex> {
        self.find(id).map(|at| &self.entries[at])
    }

    pub(crate) fn entry_mut(&mut self, id: IndexId) -> Option<&mut AttachedIndex> {
        self.entries.iter_mut().find(|e| e.id == id)
    }

    /// Every entry, for what reads no program or tree (counters, the lost
    /// mask, the turn's keys).
    pub(crate) fn entries(&self) -> impl Iterator<Item = &AttachedIndex> {
        self.entries.iter()
    }

    /// A `CREATE`'s apply or a boot's seed: a queued entry, kept where the
    /// catalog held it `Ready` (`was_ready`, ADR-0223 D18).
    pub(crate) fn install(
        &mut self,
        (id, generation, key_type): (IndexId, u64, IndexKeyType),
        program: PathProgram,
        kept: bool,
        issuer: &mut InstanceIssuer,
        trees: &CellTrees,
    ) {
        debug_assert!(self.find(id).is_none(), "attach install is once per id (ADR-0139 D1)");
        let marks = self.marks.get_or_insert_with(|| Rc::new(StoreMarks::new(trees)));
        let tree = IndexTree::new(key_type, issuer.mint());
        self.entries.push(AttachedIndex {
            id,
            generation,
            key_type,
            program,
            tree: MarkedTree::new(tree, self.entries.len(), marks),
            state: AttachState::Queued,
            kept: if kept { Kept::Yes } else { Kept::No },
            lost_rebuild: false,
            rebuild: RebuildRequest::None,
            counters: IdxCounters::default(),
        });
    }

    /// `DROP`: the entry goes; no token, mask or strike is keyed by ordinal.
    pub(crate) fn remove(&mut self, id: IndexId) {
        self.entries.retain(|e| e.id != id);
        for (ord, entry) in self.entries.iter_mut().enumerate() {
            entry.tree.move_to(ord);
        }
        self.refresh_lost();
    }

    /// Recomputes the window's mask from the entries' own facts.
    pub(crate) fn refresh_lost(&mut self) {
        let mut mask = 0u64;
        for (ord, entry) in self.entries.iter().enumerate() {
            mask |= u64::from(entry.lost_rebuild) << ord;
        }
        self.lost = mask;
    }

    /// A `REBUILD`'s apply (any state) or the cell's restart of a loss
    /// (`Parked(Stop(Loss))` or `Vetoed` alone): queued, its tree emptied in
    /// place, *kept* as it was, a walk's token dropped with its state.
    pub(crate) fn requeue(&mut self, id: IndexId, how: Requeue, issuer: &mut InstanceIssuer) {
        let Some(at) = self.find(id) else { return };
        let entry = &mut self.entries[at];
        match how {
            Requeue::Rebuild(generation) => {
                debug_assert!(generation > entry.generation, "a rebuild raises the generation");
                entry.generation = generation;
                entry.rebuild = RebuildRequest::None;
                // The plant: a closed index's rebuild keeps the tree the loss
                // left stale, so the walk's inserts land beside its entries.
                if !entry.lost_rebuild || !cfg!(inf_canary_rebuild_keeps_tree) {
                    entry.empty(issuer);
                }
            }
            Requeue::Restart => {
                let lossy = matches!(
                    entry.state,
                    AttachState::Parked(ParkedBy::Stop(StopCause::Loss)) | AttachState::Vetoed
                );
                if !lossy {
                    return self.defect("a restart requeues a loss's park or veto alone");
                }
                // The plant: the restart moves the generation, as a rebuild.
                if cfg!(inf_canary_restart_raises_generation) {
                    entry.generation += 1;
                }
                entry.empty(issuer);
            }
        }
        entry.state = AttachState::Queued;
    }

    /// The store's turn begins this index's walk: the one way into
    /// `Building`, at most one a store (ADR-0223 D16).
    pub(crate) fn begin_walk(&mut self, id: IndexId) -> WalkBegin {
        let building = self.entries.iter().any(|e| matches!(e.state, AttachState::Building(_)));
        let Some(at) = self.find(id).filter(|&at| self.entries[at].state == AttachState::Queued)
        else {
            self.defect("only a queued index begins a walk");
            return WalkBegin::NotQueued;
        };
        // The plant: a second walk of one store begins.
        if building && !cfg!(inf_canary_two_builds_a_store) {
            self.defect("one walk a store");
            return WalkBegin::OtherBuilding;
        }
        debug_assert!(self.entries[at].tree.is_empty(), "a queued tree is empty");
        self.walks += 1;
        let token = WalkToken(NonZeroU64::new(self.walks).expect("counted from one"));
        self.entries[at].state = AttachState::Building(token);
        WalkBegin::Began(token)
    }

    /// The walk `token` passed every unit: its index converges and is kept,
    /// the window its loss opened closes, and each index it struck loses its
    /// bit (ADR-0223 D18).
    pub(crate) fn walk_ends(&mut self, id: IndexId, token: WalkToken) -> WalkEnd {
        let live =
            self.find(id).filter(|&at| self.entries[at].state == AttachState::Building(token));
        let Some(at) = live else {
            debug_assert!(false, "a walk ends while its token lives");
            return WalkEnd::TokenDead;
        };
        for entry in &mut self.entries {
            if entry.kept == Kept::Struck(token) {
                entry.kept = Kept::No;
                entry.counters.kept_struck += 1;
            }
        }
        let entry = &mut self.entries[at];
        entry.state = AttachState::Converged;
        entry.kept = Kept::Yes;
        entry.lost_rebuild = false;
        self.refresh_lost();
        WalkEnd::Converged
    }

    /// `finish_load`: a sidecar's complete stream is a holder of the tail.
    pub(crate) fn mark_loaded(&mut self, id: IndexId) {
        match self.find(id) {
            Some(at) if self.entries[at].state == AttachState::Queued => {
                self.entries[at].state = AttachState::Loaded;
            }
            Some(_) | None => self.defect("only a queued tree loads"),
        }
    }

    /// `commit_ready`: a loaded tree the tail kept converges, kept.
    pub(crate) fn commit_loaded(&mut self, id: IndexId) {
        match self.find(id) {
            Some(at) if self.entries[at].state == AttachState::Loaded => {
                self.entries[at].state = AttachState::Converged;
                self.entries[at].kept = Kept::Yes;
            }
            Some(_) | None => self.defect("only a loaded tree commits"),
        }
    }

    /// `commit_ready`: a tree the tail vetoed is queued again, emptied,
    /// *kept* as the seed set it. `true` iff it was vetoed.
    pub(crate) fn discharge(&mut self, id: IndexId, issuer: &mut InstanceIssuer) -> bool {
        let Some(at) = self.find(id) else { return false };
        let entry = &mut self.entries[at];
        if entry.state != AttachState::Vetoed {
            return false;
        }
        entry.empty(issuer);
        entry.state = AttachState::Queued;
        true
    }

    /// A loaded tree's stop is every loaded tree's (ADR-0223 D19): the
    /// replay cannot refuse a record, so none of them is served.
    pub(crate) fn discard_loaded(&mut self) {
        for entry in &mut self.entries {
            if entry.state == AttachState::Loaded {
                entry.state = AttachState::Vetoed;
            }
        }
    }

    /// A stop (ADR-0223 table 2's "its stop"): a building index parks with
    /// its cause, a converged one is vetoed, a loaded one discards every
    /// loaded tree. A loss closes the index whatever its state.
    pub(crate) fn stop(&mut self, ord: usize, cause: StopCause) {
        let entry = &mut self.entries[ord];
        let state = entry.state;
        if cause == StopCause::Loss {
            entry.lost_rebuild = true;
            entry.rebuild = RebuildRequest::Owed;
            self.lost |= 1 << ord;
        }
        let entry = &mut self.entries[ord];
        match state {
            AttachState::Building(_) => {
                // The plant: a walk the loss found keeps walking.
                if cause == StopCause::Loss && cfg!(inf_canary_parked_reopens) {
                    return;
                }
                entry.state = AttachState::Parked(ParkedBy::Stop(cause));
                self.parked += 1;
            }
            AttachState::Converged => entry.state = AttachState::Vetoed,
            AttachState::Loaded => return self.discard_loaded(),
            AttachState::Parked(_) | AttachState::Vetoed => return,
            AttachState::Queued => return self.defect("a queued index is in no plan"),
        }
        let entry = &mut self.entries[ord];
        // A loss is not a degrade: its own counter is the bracket's.
        if cause != StopCause::Loss {
            entry.counters.degraded_trips += 1;
        }
        if cause == StopCause::OwnMeasure {
            entry.kept = Kept::No;
        }
    }

    /// The cell's tick reads a stop mark that names `(id, generation)`
    /// (ADR-0223 A2 rule 1): this copy parks by the mark, its tree emptied,
    /// *kept* cleared, a walk's token dropped. A copy parked already keeps its
    /// cause, but a loss's, which the mark replaces. `false` where the
    /// generation is not the mark's: nothing moves.
    pub(crate) fn park_by_mark(
        &mut self,
        id: IndexId,
        generation: u64,
        marker: CellId,
        issuer: &mut InstanceIssuer,
    ) -> bool {
        let Some(at) = self.find(id) else { return false };
        let entry = &mut self.entries[at];
        if entry.generation != generation {
            return false;
        }
        let by = match entry.state {
            AttachState::Loaded => {
                self.defect("a boot's loaded tree is parked at its commit, not before");
                return false;
            }
            // The plant: a mark overwrites any cause.
            AttachState::Parked(ParkedBy::Stop(StopCause::Loss)) => ParkedBy::Mark(marker),
            AttachState::Parked(cause) if !cfg!(inf_canary_mark_overwrites_cause) => cause,
            AttachState::Building(_) => {
                self.parked += 1;
                ParkedBy::Mark(marker)
            }
            AttachState::Parked(_)
            | AttachState::Queued
            | AttachState::Converged
            | AttachState::Vetoed => ParkedBy::Mark(marker),
        };
        let entry = &mut self.entries[at];
        // The plant: the walking copy's park waits for its walk's end.
        if matches!(entry.state, AttachState::Building(_)) && cfg!(inf_canary_mark_spares_walking) {
            return true;
        }
        entry.empty(issuer);
        entry.kept = Kept::No;
        entry.state = AttachState::Parked(by);
        true
    }

    /// `FLUSH*`: every tree emptied, every state as it was.
    pub(crate) fn truncate_all(&mut self, issuer: &mut InstanceIssuer) {
        for entry in &mut self.entries {
            entry.empty(issuer);
        }
    }

    /// The walks parked since the last take (the tick's `stats.parked`).
    pub(crate) fn take_parked(&mut self) -> u32 {
        core::mem::take(&mut self.parked)
    }

    /// `id`'s place in its store's turn, while it is queued.
    pub(crate) fn turn_key(&self, id: IndexId) -> Option<TurnKey> {
        let entry = self.entry(id).filter(|e| e.state == AttachState::Queued)?;
        // The plant: the turn reads the id alone.
        let rank = !cfg!(inf_canary_build_turn_by_id);
        let kept = entry.kept != Kept::No;
        Some(TurnKey(rank && !entry.lost_rebuild, rank && !kept, id.0))
    }

    /// The marked trees' ordinals.
    pub(crate) fn marks_mask(&self) -> u64 {
        self.marks.as_ref().map_or(0, |marks| marks.mask())
    }

    /// One trim step of `id`'s tree; answers the allocations freed.
    pub(crate) fn trim_step(&mut self, id: IndexId, budget: u32) -> u32 {
        self.entry_mut(id).map_or(0, |entry| entry.tree.trim_step(budget))
    }

    /// Every tree, any state.
    pub(crate) fn trees(&self) -> impl Iterator<Item = (IndexId, &IndexTree)> {
        self.entries.iter().map(|entry| (entry.id, &*entry.tree))
    }

    /// The sidecar's body-class discard: a queued tree emptied, its state as
    /// it was (ADR-0078 D6).
    pub(crate) fn empty_queued(&mut self, id: IndexId, issuer: &mut InstanceIssuer) {
        if let Some(entry) = self.entry_mut(id) {
            debug_assert_eq!(entry.state, AttachState::Queued, "a sidecar loads a queued tree");
            entry.empty(issuer);
        }
    }

    /// Each request a loss left owed, settled by the catalog's state.
    pub(crate) fn settle_requests(&mut self, catalog_ready: impl Fn(IndexId) -> bool) {
        for entry in &mut self.entries {
            if entry.rebuild == RebuildRequest::Owed {
                entry.rebuild = if catalog_ready(entry.id) {
                    RebuildRequest::Asked
                } else {
                    RebuildRequest::None
                };
            }
        }
    }

    /// Whether the walk `token` still walks its index.
    pub(crate) fn walking(&self, token: WalkToken) -> bool {
        self.entries.iter().any(|e| e.state == AttachState::Building(token))
    }

    /// Whether an index of this store is building.
    pub(crate) fn building(&self) -> bool {
        self.entries.iter().any(|e| matches!(e.state, AttachState::Building(_)))
    }

    /// The plan of one half over this table's states.
    pub(crate) fn plan(&self, half: Half) -> MeasurePlan {
        let mut plan = MeasurePlan { holders: 0, building: None };
        let (unpruned, walking) = match half {
            Half::Removal(pruned) | Half::Insert(pruned) => (!pruned, None),
            Half::Hook(set) => (set, None),
            Half::Walk(token) => (0, Some(token)),
        };
        for (ord, entry) in self.entries.iter().enumerate() {
            let bit = 1u64 << ord;
            match entry.state {
                AttachState::Building(token) if walking.is_none_or(|t| t == token) => {
                    if walking.is_some() || unpruned & bit != 0 {
                        plan.building = Some(ord);
                    }
                }
                // The plant: a queued index is measured as a holder.
                AttachState::Queued if cfg!(inf_canary_queued_is_live) && unpruned & bit != 0 => {
                    plan.holders |= bit;
                }
                AttachState::Loaded | AttachState::Converged if unpruned & bit != 0 => {
                    plan.holders |= bit;
                }
                AttachState::Building(_)
                | AttachState::Queued
                | AttachState::Loaded
                | AttachState::Converged
                | AttachState::Parked(_)
                | AttachState::Vetoed => {}
            }
        }
        plan
    }

    /// The plan's next index, in its order.
    pub(crate) fn next<'a>(&'a mut self, plan: &mut MeasurePlan) -> Option<Measured<'a>> {
        let ord = if plan.holders != 0 {
            let ord = plan.holders.trailing_zeros() as usize;
            plan.holders &= plan.holders - 1;
            ord
        } else {
            plan.building.take()?
        };
        Some(Measured { entry: &mut self.entries[ord], ord })
    }

    /// The participating index at `ord`, while a holder or building: the
    /// commit's apply and the diff's alias evaluation. One a stop stopped
    /// meanwhile is `None`.
    pub(crate) fn measured_at(&mut self, ord: usize) -> Option<Measured<'_>> {
        // The plant: a queued index is measured as a holder.
        let planted = cfg!(inf_canary_queued_is_live);
        let entry = self.entries.get_mut(ord).filter(|e| e.measured() || planted)?;
        Some(Measured { entry, ord })
    }

    /// Whether the path a mutation writes is disjoint from `ord`'s program
    /// (ADR-0139 D6); no program leaves the table.
    pub(crate) fn disjoint(&self, ord: usize, mutation: &PathProgram) -> bool {
        programs_disjoint(mutation, &self.entries[ord].program)
    }

    /// The tree at `ord` for custody alone (a reservation, its close or
    /// undo, a trim): no program comes with it.
    pub(crate) fn tree_at(&mut self, ord: usize) -> &mut MarkedTree {
        &mut self.entries[ord].tree
    }

    /// `id`'s tree, any state: reads for tests, benches and the simulator,
    /// the sidecar's cut; serving reads the cell state and the veto first.
    pub(crate) fn tree(&self, id: IndexId) -> Option<&IndexTree> {
        self.entry(id).map(|e| &*e.tree)
    }

    /// `id`'s tree while queued in a boot: the sidecar's stream loads it.
    pub(crate) fn load_tree(&mut self, id: IndexId) -> Option<&mut MarkedTree> {
        let entry = self.entry_mut(id)?;
        debug_assert_eq!(entry.state, AttachState::Queued, "a sidecar loads a queued tree");
        Some(&mut entry.tree)
    }

    /// A converged tree to the sidecar's cut: `(id, generation, fixed8, len)`.
    pub(crate) fn converged_trees(&self) -> impl Iterator<Item = (IndexId, u64, bool, u64)> {
        let converged = self.entries.iter().filter(|e| e.state == AttachState::Converged);
        converged.map(|e| (e.id, e.generation, e.tree.fixed8(), e.tree.len()))
    }

    /// Tests and benches: `id` converges at once, kept, its walk skipped.
    #[cfg(any(test, feature = "test-support"))]
    pub(crate) fn set_converged(&mut self, id: IndexId) {
        if let Some(entry) = self.entry_mut(id) {
            entry.state = AttachState::Converged;
            entry.kept = Kept::Yes;
        }
    }

    /// Tests and benches: `id`'s tree, any state.
    #[cfg(any(test, feature = "test-support"))]
    pub(crate) fn tree_mut(&mut self, id: IndexId) -> Option<&mut MarkedTree> {
        self.entry_mut(id).map(|e| &mut e.tree)
    }
}
