//! The attach table: one entry per index of this store, its state one value
//! (ADR-0223 table 2, D1). The state, the *kept* bit, the program and the
//! tree are private here: a state moves only through the edges below, one
//! function an event, and an evaluation needs a program, which only a
//! [`Measured`] the plan yields gives out (ADR-0223 D15's order).

use core::num::NonZeroU64;
use std::rc::Rc;

use inf_doc::PathProgram;
use inf_foundation::CellId;

use super::{IdxCounters, RebuildRequest};
use crate::index_key::IndexKeyType;
use crate::index_registry::{IndexId, IndexTree};
use crate::index_trim::{CellTrees, MarkedTree, StoreMarks};
use crate::instance::InstanceIssuer;

mod order;
pub(crate) use order::{Half, HookSet, Measured, Owed, StoreTurn};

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
    /// An alias enumeration past its bound (ADR-0223 D9).
    Over,
    /// The participating set's sweep (ADR-0223 D12).
    Sweep,
    /// A lost bracket (ADR-0223 D13), which closes the index too.
    Loss,
}

impl StopCause {
    /// Whether a stop for this cause leaves *kept*: only the index's own
    /// measure takes it; a shortage, an `Over`, the sweep and a loss leave
    /// it (ADR-0223 D18). The one predicate: `stop` reads it for the bit,
    /// and a kept builder that leaves its bracket keeps its participating
    /// bit by it, so step 4 still counts it (D17, D18).
    #[must_use]
    pub(crate) fn leaves_kept(self) -> bool {
        match self {
            StopCause::OwnMeasure => false,
            StopCause::Shortage | StopCause::Over | StopCause::Sweep | StopCause::Loss => true,
        }
    }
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

/// One attached index: the maintenance-facing copy of its registry entry
/// (ADR-0223 D1) and this store's tree for it.
pub(crate) struct AttachedIndex {
    id: IndexId,
    /// Moved by a `REBUILD`'s requeue alone (ADR-0216 D5).
    generation: u64,
    key_type: IndexKeyType,
    program: PathProgram,
    tree: MarkedTree,
    state: AttachState,
    kept: Kept,
    /// Closed by a lost bracket (ADR-0223 D13): cleared only where a walk
    /// begun after the loss ends, with the table's `lost` bit. Volatile.
    lost_rebuild: bool,
    /// The rebuild the loss asks for; the rebuild's apply clears it.
    rebuild: RebuildRequest,
    counters: IdxCounters,
}

impl AttachedIndex {
    pub(crate) fn id(&self) -> IndexId {
        self.id
    }

    pub(crate) fn state(&self) -> AttachState {
        self.state
    }

    /// Whether a lost bracket closed it and no walk since has ended.
    pub(crate) fn lost_rebuild(&self) -> bool {
        self.lost_rebuild
    }

    pub(crate) fn rebuild(&self) -> RebuildRequest {
        self.rebuild
    }

    pub(crate) fn counters(&self) -> &IdxCounters {
        &self.counters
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
}

/// Each state's and each *kept* value's ordinals, derived from the entries:
/// what a plan reads in place of a pass over them (ADR-0223 D15). Written
/// only by [`AttachTable::set_state`], [`AttachTable::set_kept`] and a
/// recount, and checked against a recount in debug builds at each of those
/// writes and at each plan, so the masks cannot drift from the entries.
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq)]
struct StateMasks {
    /// `Loaded` or `Converged`: the holders.
    holding: u64,
    /// `Building(_)`.
    building: u64,
    /// `Queued`.
    queued: u64,
    /// `Queued`, `Parked(_)` or `Vetoed`: those an insert half counts kept.
    waiting: u64,
    /// *kept*: `Yes` or `Struck(_)`.
    kept: u64,
    /// `Struck(_)`, by any walk.
    struck: u64,
}

impl StateMasks {
    /// The masks of `entries`, counted one entry at a time.
    fn count(entries: &[AttachedIndex]) -> StateMasks {
        let mut masks = StateMasks::default();
        for (ord, entry) in entries.iter().enumerate() {
            masks.place_state(ord, entry.state);
            masks.place_kept(ord, entry.kept);
        }
        masks
    }

    /// `ord`'s bit moved to the masks of `state`.
    fn place_state(&mut self, ord: usize, state: AttachState) {
        let bit = 1u64 << ord;
        for mask in [&mut self.holding, &mut self.building, &mut self.queued, &mut self.waiting] {
            *mask &= !bit;
        }
        match state {
            AttachState::Loaded | AttachState::Converged => self.holding |= bit,
            AttachState::Building(_) => self.building |= bit,
            AttachState::Queued => {
                self.queued |= bit;
                self.waiting |= bit;
            }
            AttachState::Parked(_) | AttachState::Vetoed => self.waiting |= bit,
        }
    }

    /// `ord`'s bit moved to the masks of `kept`.
    fn place_kept(&mut self, ord: usize, kept: Kept) {
        let bit = 1u64 << ord;
        self.kept &= !bit;
        self.struck &= !bit;
        match kept {
            Kept::No => {}
            Kept::Yes => self.kept |= bit,
            Kept::Struck(_) => {
                self.kept |= bit;
                self.struck |= bit;
            }
        }
    }
}

/// This store's attach entries.
#[derive(Default)]
pub(crate) struct AttachTable {
    entries: Vec<AttachedIndex>,
    /// The entries' states and *kept* bits by ordinal, derived.
    masks: StateMasks,
    /// Which trees a trim can free something of; made with the first.
    marks: Option<Rc<StoreMarks>>,
    /// Bit `ord` set ⇔ `entries[ord].lost_rebuild`, derived.
    lost: u64,
    /// Walks parked here since the tick last took the count.
    parked: u32,
    /// The last walk token minted: at most 64 walks begin a tick, so a
    /// `u64` is never exhausted; at its end it saturates, never reaching 0.
    walks: u64,
    /// Calls on a state their edge does not leave (release builds).
    defects: u64,
}

impl AttachTable {
    pub(crate) fn len(&self) -> usize {
        self.entries.len()
    }

    /// The closed indexes' ordinals: bit `ord` ⇔ a lost bracket closed it.
    pub(crate) fn lost(&self) -> u64 {
        self.lost
    }

    /// The calls on a state their edge does not leave (`idx_attach_defects`).
    pub(crate) fn defects(&self) -> u64 {
        self.defects
    }

    fn find(&self, id: IndexId) -> Option<usize> {
        self.entries.iter().position(|e| e.id == id)
    }

    fn defect(&mut self, what: &str) {
        debug_assert!(false, "{what}");
        self.defects += 1;
    }

    /// The one writer of an entry's state: its masks move with it.
    fn set_state(&mut self, ord: usize, state: AttachState) {
        self.entries[ord].state = state;
        self.masks.place_state(ord, state);
        self.debug_assert_masks();
    }

    /// The one writer of an entry's *kept* bit: its masks move with it.
    fn set_kept(&mut self, ord: usize, kept: Kept) {
        self.entries[ord].kept = kept;
        self.masks.place_kept(ord, kept);
        self.debug_assert_masks();
    }

    /// The masks counted again, where ordinals move (an install, a `DROP`).
    fn recount(&mut self) {
        self.masks = StateMasks::count(&self.entries);
    }

    /// The masks are the entries' (debug builds): a write that bypassed
    /// [`Self::set_state`] or [`Self::set_kept`] is caught at the next one
    /// or at the next plan.
    fn debug_assert_masks(&self) {
        if cfg!(debug_assertions) {
            let counted = StateMasks::count(&self.entries);
            debug_assert_eq!(self.masks, counted, "the state masks drifted from the entries");
        }
    }

    pub(crate) fn state(&self, id: IndexId) -> Option<AttachState> {
        self.find(id).map(|at| self.entries[at].state)
    }

    pub(crate) fn entry(&self, id: IndexId) -> Option<&AttachedIndex> {
        self.find(id).map(|at| &self.entries[at])
    }

    fn entry_mut(&mut self, id: IndexId) -> Option<&mut AttachedIndex> {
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
        debug_assert!(self.find(id).is_none(), "attach install is once per id (ADR-0223 D1)");
        // The plant, read in a release build alone: the install of index 1,
        // the first id a catalog issues, makes one call its edge does not
        // leave, so its cell's count and `INFO` line read 1 where every edge
        // was legal.
        if cfg!(inf_canary_attach_defect_once) && id == IndexId(1) {
            self.defect("the planted call at index 1's install");
        }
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
        self.recount();
    }

    /// `DROP`: the entry goes; no token, mask or strike is keyed by ordinal.
    pub(crate) fn remove(&mut self, id: IndexId) {
        self.entries.retain(|e| e.id != id);
        for (ord, entry) in self.entries.iter_mut().enumerate() {
            entry.tree.move_to(ord);
        }
        self.refresh_lost();
        self.recount();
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
                // A `REBUILD` leaves *kept* (ADR-0223 D18). The plant: it
                // takes the bit.
                if cfg!(inf_canary_rebuild_forgets_kept) {
                    self.set_kept(at, Kept::No);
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
        self.set_state(at, AttachState::Queued);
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
        // Counted from one, so never zero; saturating, never wrapping to it.
        // The plant: every walk after the first takes the first's token.
        self.walks = if cfg!(inf_canary_strike_token_reused) {
            self.walks.max(1)
        } else {
            self.walks.saturating_add(1)
        };
        let token = WalkToken(NonZeroU64::MIN.saturating_add(self.walks - 1));
        self.set_state(at, AttachState::Building(token));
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
        for ord in 0..self.entries.len() {
            if self.entries[ord].kept == Kept::Struck(token) {
                self.set_kept(ord, Kept::No);
                self.entries[ord].counters.kept_struck += 1;
            }
        }
        self.set_state(at, AttachState::Converged);
        self.set_kept(at, Kept::Yes);
        self.entries[at].lost_rebuild = false;
        self.refresh_lost();
        WalkEnd::Converged
    }

    /// A kept index that stopped in the walk `token` is struck from it
    /// (ADR-0223 D18): that walk measures it no more, and it keeps its bit
    /// until that walk ends, and keeps it where that walk parks. Only a
    /// kept entry is struck.
    pub(crate) fn strike(&mut self, ord: usize, token: WalkToken) {
        if self.entries[ord].kept == Kept::No {
            return self.defect("only a kept index is struck");
        }
        // The plant: the strike takes the bit at once.
        let kept = if cfg!(inf_canary_strike_at_once) { Kept::No } else { Kept::Struck(token) };
        self.set_kept(ord, kept);
    }

    /// `finish_load`: a sidecar's complete stream is a holder of the tail.
    pub(crate) fn mark_loaded(&mut self, id: IndexId) {
        match self.find(id) {
            Some(at) if self.entries[at].state == AttachState::Queued => {
                self.set_state(at, AttachState::Loaded);
            }
            Some(_) | None => self.defect("only a queued tree loads"),
        }
    }

    /// `commit_ready`: a loaded tree the tail kept converges, kept.
    pub(crate) fn commit_loaded(&mut self, id: IndexId) {
        match self.find(id) {
            Some(at) if self.entries[at].state == AttachState::Loaded => {
                self.set_state(at, AttachState::Converged);
                self.set_kept(at, Kept::Yes);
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
        self.set_state(at, AttachState::Queued);
        true
    }

    /// A loaded tree's stop is every loaded tree's (ADR-0223 D19): the
    /// replay cannot refuse a record, so none of them is served.
    pub(crate) fn discard_loaded(&mut self) {
        for ord in 0..self.entries.len() {
            if self.entries[ord].state == AttachState::Loaded {
                self.set_state(ord, AttachState::Vetoed);
                // A discard leaves *kept* as the seed set it (ADR-0223 D18).
                // The plant: it takes the bit.
                if cfg!(inf_canary_tail_forgets_kept) {
                    self.set_kept(ord, Kept::No);
                }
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
                self.set_state(ord, AttachState::Parked(ParkedBy::Stop(cause)));
                self.parked += 1;
            }
            AttachState::Converged => self.set_state(ord, AttachState::Vetoed),
            // The plant: a loaded tree's stop leaves the loaded trees served.
            AttachState::Loaded if cfg!(inf_canary_loaded_stop_kept) => return,
            AttachState::Loaded => return self.discard_loaded(),
            // A second stop keeps the first cause and counts no trip. The
            // plant: it counts one.
            AttachState::Parked(_) | AttachState::Vetoed => {
                if cfg!(inf_canary_second_stop_counts) && cause != StopCause::Loss {
                    entry.counters.degraded_trips += 1;
                }
                return;
            }
            AttachState::Queued => return self.defect("a queued index is in no plan"),
        }
        // A loss is not a degrade: its own counter is the bracket's.
        if cause != StopCause::Loss {
            self.entries[ord].counters.degraded_trips += 1;
        }
        // Only its own measure takes *kept* (ADR-0223 D18). The plant: the
        // sweep and an `Over` take it too.
        let planted = cfg!(inf_canary_sweep_strikes_kept)
            && matches!(cause, StopCause::Sweep | StopCause::Over);
        if !cause.leaves_kept() || planted {
            self.set_kept(ord, Kept::No);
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
        // The plant: a strike outlives the mark's park, and its walk's end
        // counts a bit the mark took.
        if !(cfg!(inf_canary_mark_counts_strike) && matches!(entry.kept, Kept::Struck(_))) {
            self.set_kept(at, Kept::No);
        }
        self.set_state(at, AttachState::Parked(by));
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
        if let Some(at) = self.find(id) {
            self.set_state(at, AttachState::Converged);
            self.set_kept(at, Kept::Yes);
        }
    }

    /// Tests and benches: `id`'s tree, any state.
    #[cfg(any(test, feature = "test-support"))]
    pub(crate) fn tree_mut(&mut self, id: IndexId) -> Option<&mut MarkedTree> {
        self.entry_mut(id).map(|e| &mut e.tree)
    }
}
