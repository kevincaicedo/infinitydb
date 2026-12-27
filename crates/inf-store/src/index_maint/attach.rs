//! The attach table: one entry per index of this store, its state one value
//! (ADR-0227 table 2, D1). The program and the tree are private here, the
//! states and *kept* bits in [`states`]: a state moves only through the edges
//! below, one function an event, and an evaluation needs a program, which
//! only a [`Measured`] the plan yields gives out (ADR-0227 D15's order).

use core::num::NonZeroU64;
use std::rc::Rc;

use inf_doc::{ClassedPath, PathProgram};
use inf_foundation::CellId;

use super::{IdxCounters, IdxMaintRefusal, RebuildRequest, RebuildUnapplied};
use crate::index_alias::AliasLimit;
use crate::index_key::IndexKeyType;
use crate::index_reconcile::Reconciled;
use crate::index_registry::{IndexId, IndexTree, ReplicaState};
use crate::index_trim::{CellTrees, MarkedTree, StoreMarks};
use crate::instance::InstanceIssuer;
use crate::limits::QL_ALIAS_LOG_INTERVAL_MS;

mod order;
mod states;
pub(crate) use order::{Half, HookSet, MeasurePlan, Measured, Owed, StoreTurn};
use states::{EntryStates, OrdinalMove};

/// An index's state on this store (ADR-0227 table 2). `dropped` is absence
/// from the table; the serving veto is derived: [`AttachState::is_vetoed`].
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum AttachState {
    /// Declared here, its tree empty, waiting for its turn (ADR-0227 D16).
    Queued,
    /// Walked by the one walk of its store, that token's.
    Building(WalkToken),
    /// A boot's sidecar tree, a holder of the replay's tail (ADR-0227 D19).
    Loaded,
    /// Exact: a holder, its strict asserts armed.
    Converged,
    /// Stopped while building, or parked by a stop mark; its tree not read.
    Parked(ParkedBy),
    /// A converged or loaded tree a stop vetoed, with that stop's cause,
    /// written on the edge in and kept until it leaves: the restart lowers a
    /// loss's own veto alone (ADR-0216 D5). Its tree not read.
    Vetoed(StopCause),
}

impl AttachState {
    /// The serving veto: what a parked or vetoed tree holds is not served.
    #[must_use]
    pub fn is_vetoed(self) -> bool {
        match self {
            AttachState::Parked(_) | AttachState::Vetoed(_) => true,
            AttachState::Queued
            | AttachState::Building(_)
            | AttachState::Loaded
            | AttachState::Converged => false,
        }
    }
}

/// What parked an index: written on its edge into `Parked` and kept until
/// it leaves, but a stop mark replaces a loss (ADR-0227 D21 rule 1).
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum ParkedBy {
    Stop(StopCause),
    /// The lowest cell whose stop mark named the index's generation.
    Mark(CellId),
}

/// Why a stop stopped an index; none is a replay tail's (ADR-0227 D19).
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum StopCause {
    /// Its own meter, match cap or a cap's sum.
    OwnMeasure,
    /// Its own shortage of memory, ids or scratch.
    Shortage,
    /// An alias enumeration past its bound (ADR-0227 D9).
    Over,
    /// The participating set's sweep (ADR-0227 D12).
    Sweep,
    /// A lost bracket (ADR-0227 D13), which closes the index too.
    Loss,
    /// The walk that reconciles a loaded tree with the documents could not
    /// end (ADR-0250 D9): the cause of a boot's discard alone.
    Unreconciled,
}

impl StopCause {
    /// Whether a stop for this cause leaves *kept*: only the index's own
    /// measure takes it; a shortage, an `Over`, the sweep and a loss leave
    /// it (ADR-0227 D18). The one predicate: `stop` reads it for the bit,
    /// and a kept builder that leaves its bracket keeps its participating
    /// bit by it, so step 4 still counts it (D17, D18).
    #[must_use]
    pub(crate) fn leaves_kept(self) -> bool {
        match self {
            StopCause::OwnMeasure => false,
            StopCause::Shortage
            | StopCause::Over
            | StopCause::Sweep
            | StopCause::Loss
            | StopCause::Unreconciled => true,
        }
    }
}

/// How an index is queued again: only a `REBUILD` moves the generation
/// (ADR-0216 D5; ADR-0227 D21 rule 9).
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

/// The *kept* bit (ADR-0227 D18) and the walk that struck it.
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

/// A serving index's parts, borrowed for one read (ADR-0215 D5).
pub(crate) struct ServingIndex<'t> {
    pub(crate) tree: &'t IndexTree,
    pub(crate) key_type: IndexKeyType,
    pub(crate) program: &'t PathProgram,
}

/// One attached index: the maintenance-facing copy of its registry entry
/// (ADR-0227 D1) and this store's tree for it. Its state and *kept* bit are
/// the table's [`EntryStates`], at its ordinal.
pub(crate) struct AttachedIndex {
    id: IndexId,
    /// Moved by a `REBUILD`'s requeue alone (ADR-0216 D5).
    generation: u64,
    key_type: IndexKeyType,
    /// Classed at the install, so no evaluation classes it again.
    program: ClassedPath,
    tree: MarkedTree,
    /// Closed by a lost bracket (ADR-0227 D13): cleared only where a walk
    /// begun after the loss ends, with the table's `lost` bit. Volatile.
    lost_rebuild: bool,
    /// The rebuild the loss asks for; the rebuild's apply clears it.
    rebuild: RebuildRequest,
    /// The cell's last staged durable seq when its walk ended; its word
    /// waits for the log's watermark to reach it (ADR-0227 D21 rule 5).
    walk_end: u64,
    counters: IdxCounters,
    /// When a read last logged each alias limit's crossing (groups,
    /// re-hashes, members), in the caller's clock ms (ADR-0215 D5). Volatile.
    alias_logged_ms: [Option<u64>; 3],
}

impl AttachedIndex {
    pub(crate) fn id(&self) -> IndexId {
        self.id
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

/// A set of a store's attach ordinals, bit `ord` for the index at `ord` (an
/// attach block holds at most 64): the one walk over a bracket's indexes.
/// It yields the set's ordinals ascending and visits no other, so a loop over
/// a bracket's indexes costs the indexes it names, never the block's slots.
/// Outside this module only [`AttachTable::ordinals`] makes one, so no walk
/// names an ordinal its table does not hold.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Ordinals(u64);

impl Ordinals {
    /// The ordinals whose bit `mask` sets.
    #[inline]
    fn of(mask: u64) -> Ordinals {
        // The plant: the walk visits every slot up to the set's highest.
        if cfg!(inf_canary_ordinals_every_slot) && mask != 0 {
            return Ordinals(u64::MAX >> mask.leading_zeros());
        }
        Ordinals(mask)
    }

    /// The ordinals not yet visited, one bit each.
    pub(crate) fn mask(&self) -> u64 {
        self.0
    }
}

impl Iterator for Ordinals {
    type Item = usize;

    #[inline]
    fn next(&mut self) -> Option<usize> {
        if self.0 == 0 {
            return None;
        }
        let ord = self.0.trailing_zeros() as usize;
        self.0 &= self.0 - 1;
        Some(ord)
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        let left = self.0.count_ones() as usize;
        (left, Some(left))
    }
}

impl ExactSizeIterator for Ordinals {}

impl core::iter::FusedIterator for Ordinals {}

/// This store's attach entries.
#[derive(Default)]
pub(crate) struct AttachTable {
    entries: Vec<AttachedIndex>,
    /// The entries' states and *kept* bits by ordinal, and their masks.
    states: EntryStates,
    /// Which trees a trim can free something of; made with the first.
    marks: Option<Rc<StoreMarks>>,
    /// Bit `ord` set ⇔ `entries[ord].lost_rebuild`, derived.
    lost: u64,
    /// Bit `ord` set ⇔ `entries[ord].rebuild` reads `Asked`, derived: the
    /// cell's step (2) reads it, one load a store (ADR-0216 D6).
    asked: u64,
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

    /// Room for one more entry, fallibly (ADR-0160): a `CREATE`'s validate
    /// leg reserves it, so its apply's install cannot fail
    /// (ADR-0216 D3).
    pub(crate) fn try_reserve_one(&mut self) -> Result<(), std::collections::TryReserveError> {
        self.entries.try_reserve(1)
    }

    /// The walk over the indexes whose bit `mask` sets: every walk over a
    /// bracket's indexes is made here. Each mask names held ordinals alone;
    /// one past the block would read `entries[ord]` out of bounds, or be
    /// skipped silently where the entry is fetched with `get_mut`.
    #[inline]
    pub(crate) fn ordinals(&self, mask: u64) -> Ordinals {
        // The plant: the walk takes any mask.
        let held = if cfg!(inf_canary_walk_takes_any_mask) { u64::MAX } else { self.held() };
        debug_assert_eq!(mask & !held, 0, "a walk names held ordinals alone");
        Ordinals::of(mask)
    }

    /// Bit `ord` set for each entry the table holds.
    fn held(&self) -> u64 {
        match self.entries.len() {
            len @ 0..64 => (1 << len) - 1,
            _ => u64::MAX,
        }
    }

    /// The closed indexes' ordinals: bit `ord` ⇔ a lost bracket closed it.
    pub(crate) fn lost(&self) -> u64 {
        self.lost
    }

    /// The asked requests' ordinals: bit `ord` ⇔ its rebuild is asked and no
    /// program runs it.
    pub(crate) fn asked(&self) -> u64 {
        self.asked
    }

    /// The one write of a request: the asked mask moves with it. Every
    /// write of `rebuild` is this call, so the pair never drifts.
    fn set_request(&mut self, at: usize, request: RebuildRequest) {
        self.entries[at].rebuild = request;
        let bit = 1u64 << at;
        if request == RebuildRequest::Asked {
            self.asked |= bit;
        } else {
            self.asked &= !bit;
        }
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

    pub(crate) fn state(&self, id: IndexId) -> Option<AttachState> {
        self.find(id).map(|at| self.states.state(at))
    }

    /// Whether a bracket that meets the closed index at `ord` waits on a
    /// rebuild that runs by itself (ADR-0227 D14's fifth and sixth rows):
    /// queued or walking, its restart owed, or its rebuild asked or in
    /// flight, which the cell's own program runs. Stopped otherwise: parked
    /// by a degrade or a mark, or its request stuck on a spent counter.
    pub(crate) fn window_refusal(&self, ord: usize) -> IdxMaintRefusal {
        // The plants: a restart owed, or an asked rebuild, answers as a
        // stopped walk; a stuck one as a rebuild that returns by itself.
        let runs = match self.entries[ord].rebuild {
            RebuildRequest::Restart => !cfg!(inf_canary_ddl_restart_answers_limit),
            RebuildRequest::Asked | RebuildRequest::InFlight => {
                !cfg!(inf_canary_ddl_asked_answers_limit)
            }
            RebuildRequest::Stuck => cfg!(inf_canary_ddl_stuck_answers_busy),
            RebuildRequest::None | RebuildRequest::Owed => false,
        };
        if self.states.state(ord).is_vetoed() && !runs {
            IdxMaintRefusal::RebuildWindowStopped
        } else {
            IdxMaintRefusal::RebuildWindowWalking
        }
    }

    /// A read's gate on this store (ADR-0215 D5): the index serves where
    /// it is converged, or loaded by a boot's sidecar, and no loss closed
    /// it. Every other state answers the bracket window's reply: what a
    /// closed index tells a client is decided once, by
    /// [`window_refusal`](Self::window_refusal). `None` when undeclared.
    pub(crate) fn read_gate(
        &self,
        id: IndexId,
    ) -> Option<Result<ServingIndex<'_>, IdxMaintRefusal>> {
        let ord = self.find(id)?;
        if !self.serves(ord) {
            return Some(Err(self.window_refusal(ord)));
        }
        let entry = &self.entries[ord];
        Some(Ok(ServingIndex {
            tree: &entry.tree,
            key_type: entry.key_type,
            program: entry.program.program(),
        }))
    }

    fn serves(&self, ord: usize) -> bool {
        // The plants: the gate reads no state, so a closed index serves.
        if cfg!(any(inf_canary_page_closed_serves, inf_canary_ql_serves_unready)) {
            return true;
        }
        let open = self.lost & (1u64 << ord) == 0;
        match self.states.state(ord) {
            AttachState::Converged | AttachState::Loaded => open,
            AttachState::Queued
            | AttachState::Building(_)
            | AttachState::Parked(_)
            | AttachState::Vetoed(_) => false,
        }
    }

    /// A read met an entry of `id` with no member (ADR-0215 D5): the lost
    /// path for this one index on this store, counted apart from a lost
    /// bracket's. The caller settles the request and reads the reply.
    pub(crate) fn read_found_stale(&mut self, id: IndexId) {
        let Some(ord) = self.find(id) else { return };
        self.entries[ord].counters.stale_reads += 1;
        self.stop(ord, StopCause::Loss);
    }

    /// A read's alias walk of `id` passed `limit` (ADR-0215 D5): counted on
    /// the entry; nothing closes. Whether this read's log line is due: the
    /// first, or one `QL_ALIAS_LOG_INTERVAL_MS` after the last for the same
    /// limit.
    pub(crate) fn read_found_over(&mut self, id: IndexId, limit: AliasLimit, now_ms: u64) -> bool {
        let Some(ord) = self.find(id) else { return false };
        let entry = &mut self.entries[ord];
        let (count, slot) = match limit {
            AliasLimit::Groups => (&mut entry.counters.alias_over_reads_groups, 0),
            AliasLimit::Rehashes => (&mut entry.counters.alias_over_reads_rehashes, 1),
            AliasLimit::Members => (&mut entry.counters.alias_over_reads_members, 2),
        };
        *count += 1;
        let due = entry.alias_logged_ms[slot]
            .is_none_or(|at| now_ms.saturating_sub(at) >= QL_ALIAS_LOG_INTERVAL_MS);
        if due {
            entry.alias_logged_ms[slot] = Some(now_ms);
        }
        due
    }

    /// The key type of the entry at `ord`.
    pub(crate) fn key_type_at(&self, ord: usize) -> IndexKeyType {
        self.entries[ord].key_type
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
    /// catalog held it `Ready` (`was_ready`, ADR-0227 D18).
    pub(crate) fn install(
        &mut self,
        (id, generation, key_type): (IndexId, u64, IndexKeyType),
        program: PathProgram,
        kept: bool,
        issuer: &mut InstanceIssuer,
        trees: &CellTrees,
    ) {
        debug_assert!(self.find(id).is_none(), "attach install is once per id (ADR-0227 D1)");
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
            program: ClassedPath::new(program),
            tree: MarkedTree::new(tree, self.entries.len(), marks),
            lost_rebuild: false,
            rebuild: RebuildRequest::None,
            walk_end: 0,
            counters: IdxCounters::default(),
            alias_logged_ms: [None; 3],
        });
        self.states.recount(OrdinalMove::Install(if kept { Kept::Yes } else { Kept::No }));
    }

    /// Tests' inline drop: the entry goes; no token, mask or strike is keyed
    /// by ordinal.
    #[cfg(any(test, feature = "test-support"))]
    pub(crate) fn remove(&mut self, id: IndexId) {
        let Some(at) = self.find(id) else { return };
        self.entries.remove(at);
        self.states.recount(OrdinalMove::Remove(at));
        for (ord, entry) in self.entries.iter_mut().enumerate() {
            entry.tree.move_to(ord);
        }
        self.refresh_lost();
    }

    /// `DROP`'s detach (ADR-0216 D9): the entry goes, its walk with it, and
    /// its tree, emptied in place, is the caller's. The tree leaves its mark
    /// before the others move down, so no moved tree's bit is cleared.
    pub(crate) fn detach(&mut self, id: IndexId, issuer: &mut InstanceIssuer) -> Option<IndexTree> {
        let at = self.find(id)?;
        let entry = self.entries.remove(at);
        let tree = entry.tree.detach(issuer);
        self.states.recount(OrdinalMove::Remove(at));
        for (ord, entry) in self.entries.iter_mut().enumerate() {
            entry.tree.move_to(ord);
        }
        self.refresh_lost();
        Some(tree)
    }

    /// Recomputes the window's and the asked masks from the entries' own
    /// facts, as an entry leaves and its successors move down.
    pub(crate) fn refresh_lost(&mut self) {
        let (mut lost, mut asked) = (0u64, 0u64);
        for (ord, entry) in self.entries.iter().enumerate() {
            lost |= u64::from(entry.lost_rebuild) << ord;
            asked |= u64::from(entry.rebuild == RebuildRequest::Asked) << ord;
        }
        self.lost = lost;
        self.asked = asked;
    }

    /// A `REBUILD`'s apply (any state) or the cell's restart of a loss
    /// (`Parked(Stop(Loss))` or `Vetoed` alone): queued, its tree emptied in
    /// place, *kept* as it was, a walk's token dropped with its state.
    /// Answers whether the copy was queued: `false` where `id` is not here,
    /// or a restart finds no loss's park or veto (a defect, counted).
    pub(crate) fn requeue(
        &mut self,
        id: IndexId,
        how: Requeue,
        issuer: &mut InstanceIssuer,
    ) -> bool {
        let Some(at) = self.find(id) else { return false };
        match how {
            Requeue::Rebuild(generation) => {
                let entry = &mut self.entries[at];
                debug_assert!(generation > entry.generation, "a rebuild raises the generation");
                entry.generation = generation;
                // The request goes with the old generation, on every cell
                // (ADR-0216 D6); the window stays until the walk ends. The
                // plants: the apply keeps an asked request, so one loss runs
                // a second rebuild; the apply opens the window.
                if !cfg!(inf_canary_ddl_apply_keeps_asked)
                    && !cfg!(inf_canary_ddl_apply_keeps_asked_with_veto)
                {
                    self.set_request(at, RebuildRequest::None);
                }
                let entry = &mut self.entries[at];
                // The plant: the apply keeps the request and its veto, so the
                // request stands at the new generation, never walked.
                if cfg!(inf_canary_ddl_apply_keeps_asked_with_veto)
                    && entry.rebuild == RebuildRequest::Asked
                {
                    entry.empty(issuer);
                    return true;
                }
                if cfg!(inf_canary_ddl_apply_clears_window) {
                    entry.lost_rebuild = false;
                }
                // The plant: a closed index's rebuild keeps the tree the loss
                // left stale, so the walk's inserts land beside its entries.
                if !entry.lost_rebuild || !cfg!(inf_canary_rebuild_keeps_tree) {
                    entry.empty(issuer);
                }
                // A `REBUILD` leaves *kept* (ADR-0227 D18). The plant: it
                // takes the bit.
                if cfg!(inf_canary_rebuild_forgets_kept) {
                    self.states.set_kept(at, Kept::No);
                }
            }
            Requeue::Restart => {
                let lossy = matches!(
                    self.states.state(at),
                    AttachState::Parked(ParkedBy::Stop(StopCause::Loss))
                        | AttachState::Vetoed(StopCause::Loss)
                );
                if !lossy {
                    self.defect("a restart requeues a loss's park or veto alone");
                    return false;
                }
                // The plant: the restart moves the generation, as a rebuild.
                if cfg!(inf_canary_restart_raises_generation) {
                    self.entries[at].generation += 1;
                }
                self.set_request(at, RebuildRequest::None);
                self.entries[at].empty(issuer);
                // The plant: the restart keeps the loss's veto, so no walk
                // begins and the copy stays closed.
                if cfg!(inf_canary_ddl_restart_keeps_veto) {
                    return true;
                }
            }
        }
        self.refresh_lost();
        self.states.set_state(at, AttachState::Queued);
        true
    }

    /// The store's turn begins this index's walk: the one way into
    /// `Building`, at most one a store (ADR-0227 D16).
    pub(crate) fn begin_walk(&mut self, id: IndexId) -> WalkBegin {
        let building = self.states.masks().building != 0;
        let Some(at) = self.find(id).filter(|&at| self.states.state(at) == AttachState::Queued)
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
        self.states.set_state(at, AttachState::Building(token));
        WalkBegin::Began(token)
    }

    /// The walk `token` passed every unit: its index converges and is kept,
    /// the window its loss opened closes, and each index it struck loses its
    /// bit (ADR-0227 D18).
    pub(crate) fn walk_ends(&mut self, id: IndexId, token: WalkToken, staged: u64) -> WalkEnd {
        let live =
            self.find(id).filter(|&at| self.states.state(at) == AttachState::Building(token));
        let Some(at) = live else {
            debug_assert!(false, "a walk ends while its token lives");
            return WalkEnd::TokenDead;
        };
        for ord in 0..self.entries.len() {
            if self.states.kept(ord) == Kept::Struck(token) {
                self.states.set_kept(ord, Kept::No);
                self.entries[ord].counters.kept_struck += 1;
            }
        }
        self.states.set_state(at, AttachState::Converged);
        self.states.set_kept(at, Kept::Yes);
        self.entries[at].lost_rebuild = false;
        self.entries[at].walk_end = staged;
        self.refresh_lost();
        WalkEnd::Converged
    }

    /// A kept index that stopped in the walk `token` is struck from it
    /// (ADR-0227 D18): that walk measures it no more, and it keeps its bit
    /// until that walk ends, and keeps it where that walk parks. Only a
    /// kept entry is struck.
    pub(crate) fn strike(&mut self, ord: usize, token: WalkToken) {
        if self.states.kept(ord) == Kept::No {
            return self.defect("only a kept index is struck");
        }
        // The plant: the strike takes the bit at once.
        let kept = if cfg!(inf_canary_strike_at_once) { Kept::No } else { Kept::Struck(token) };
        self.states.set_kept(ord, kept);
    }

    /// The plant `inf_canary_move_skip_strikes`: a move's skip takes the
    /// skipped index's *kept*, the strike ADR-0227 D15's move rejects.
    #[cfg(inf_canary_move_skip_strikes)]
    pub(crate) fn unkeep_for_canary(&mut self, ord: usize) {
        self.states.set_kept(ord, Kept::No);
    }

    /// `finish_load`: a sidecar's complete stream is a holder of the tail.
    pub(crate) fn mark_loaded(&mut self, id: IndexId) {
        match self.find(id) {
            Some(at) if self.states.state(at) == AttachState::Queued => {
                self.states.set_state(at, AttachState::Loaded);
            }
            Some(_) | None => self.defect("only a queued tree loads"),
        }
    }

    /// `commit_ready`: a loaded tree the tail kept converges, kept. No loaded
    /// tree converges but on the walk's proof (ADR-0250 D6).
    pub(crate) fn commit_loaded(&mut self, id: IndexId, _: &Reconciled) {
        match self.find(id) {
            Some(at) if self.states.state(at) == AttachState::Loaded => {
                self.states.set_state(at, AttachState::Converged);
                self.states.set_kept(at, Kept::Yes);
            }
            Some(_) | None => self.defect("only a loaded tree commits"),
        }
    }

    /// `commit_ready`: a tree the tail vetoed is queued again, emptied,
    /// *kept* as the seed set it. Answers the veto's cause, if it had one.
    pub(crate) fn discharge(
        &mut self,
        id: IndexId,
        issuer: &mut InstanceIssuer,
    ) -> Option<StopCause> {
        let at = self.find(id)?;
        let AttachState::Vetoed(cause) = self.states.state(at) else { return None };
        self.entries[at].empty(issuer);
        self.states.set_state(at, AttachState::Queued);
        Some(cause)
    }

    /// The loaded trees, by ordinal.
    pub(crate) fn loaded_mask(&self) -> u64 {
        self.states
            .states()
            .enumerate()
            .fold(0, |mask, (ord, state)| mask | (u64::from(state == AttachState::Loaded) << ord))
    }

    /// A loaded tree's stop is every loaded tree's (ADR-0227 D19): the
    /// replay cannot refuse a record, so none of them is served. Each is
    /// vetoed with the cause of the stop that discards them, never a loss:
    /// a bracket is lost only at a `begin` that finds one open, and a
    /// replay's bracket begins and ends within its record's step.
    pub(crate) fn discard_loaded(&mut self, cause: StopCause) {
        debug_assert_ne!(cause, StopCause::Loss, "a replay's bracket is never lost");
        for ord in 0..self.entries.len() {
            if self.states.state(ord) == AttachState::Loaded {
                self.states.set_state(ord, AttachState::Vetoed(cause));
                // A discard leaves *kept* as the seed set it (ADR-0227 D18).
                // The plant: it takes the bit.
                if cfg!(inf_canary_tail_forgets_kept) {
                    self.states.set_kept(ord, Kept::No);
                }
            }
        }
    }

    /// A stop (ADR-0227 table 2's "its stop"): a building index parks with
    /// its cause, a converged one is vetoed, a loaded one discards every
    /// loaded tree. A loss closes the index whatever its state.
    pub(crate) fn stop(&mut self, ord: usize, cause: StopCause) {
        let state = self.states.state(ord);
        if cause == StopCause::Loss {
            self.entries[ord].lost_rebuild = true;
            // One request an index: a request standing (a degrade's, a
            // restart owed) answers this loss too.
            if self.entries[ord].rebuild == RebuildRequest::None {
                self.set_request(ord, RebuildRequest::Owed);
            }
            self.lost |= 1 << ord;
        }
        let entry = &mut self.entries[ord];
        match state {
            AttachState::Building(_) => {
                // The plant: a walk the loss found keeps walking.
                if cause == StopCause::Loss && cfg!(inf_canary_parked_reopens) {
                    return;
                }
                self.states.set_state(ord, AttachState::Parked(ParkedBy::Stop(cause)));
                self.parked += 1;
            }
            // The plant: a loss marks the window and leaves the converged
            // tree served, though a write it noted never reached it.
            AttachState::Converged
                if cause == StopCause::Loss && cfg!(inf_canary_ddl_loss_keeps_serving) =>
            {
                return;
            }
            AttachState::Converged => {
                self.states.set_state(ord, AttachState::Vetoed(cause));
                // A degrade after the walk ended asks the rebuild a loss on a
                // `Ready` replica asks (ADR-0216 D6). The plant: it asks
                // nothing, and the vetoed copy waits for an operator.
                let asks = cause != StopCause::Loss
                    && entry.rebuild == RebuildRequest::None
                    && !cfg!(inf_canary_ddl_degrade_asks_nothing);
                if asks {
                    entry.counters.rebuild_requests += 1;
                    self.set_request(ord, RebuildRequest::Asked);
                }
            }
            // The plant: a loaded tree's stop leaves the loaded trees served.
            AttachState::Loaded if cfg!(inf_canary_loaded_stop_kept) => return,
            AttachState::Loaded => return self.discard_loaded(cause),
            // A second stop keeps the first cause and counts no trip. The
            // plant: it counts one.
            AttachState::Parked(_) | AttachState::Vetoed(_) => {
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
        // Only its own measure takes *kept* (ADR-0227 D18). The plant: the
        // sweep and an `Over` take it too.
        let planted = cfg!(inf_canary_sweep_strikes_kept)
            && matches!(cause, StopCause::Sweep | StopCause::Over);
        if !cause.leaves_kept() || planted {
            self.states.set_kept(ord, Kept::No);
        }
    }

    /// The cell's tick reads a stop mark that names `(id, generation)`
    /// (ADR-0227 D21 rule 1): this copy parks by the mark, its tree emptied,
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
        if self.entries[at].generation != generation {
            return false;
        }
        let state = self.states.state(at);
        let by = match state {
            AttachState::Loaded => {
                self.defect("a boot's loaded tree is parked at its commit, not before");
                return false;
            }
            // The plant: a loss's park keeps its cause, so `LIST` reads a
            // degrade where an operator's `REBUILD` is owed to a mark.
            AttachState::Parked(ParkedBy::Stop(StopCause::Loss))
                if !cfg!(inf_canary_ddl_mark_keeps_loss) =>
            {
                ParkedBy::Mark(marker)
            }
            // The plant: a mark overwrites any cause.
            AttachState::Parked(cause) if !cfg!(inf_canary_mark_overwrites_cause) => cause,
            AttachState::Building(_) => {
                self.parked += 1;
                ParkedBy::Mark(marker)
            }
            AttachState::Parked(_)
            | AttachState::Queued
            | AttachState::Converged
            | AttachState::Vetoed(_) => ParkedBy::Mark(marker),
        };
        // The plant: the walking copy's park waits for its walk's end.
        if matches!(state, AttachState::Building(_)) && cfg!(inf_canary_mark_spares_walking) {
            return true;
        }
        self.entries[at].empty(issuer);
        // The plant: a strike outlives the mark's park, and its walk's end
        // counts a bit the mark took.
        let struck = matches!(self.states.kept(at), Kept::Struck(_));
        // The plant: the park leaves *kept*, so the parked copy's holders
        // refuse what it can no longer measure (ADR-0227 D18).
        let keeps =
            cfg!(inf_canary_ddl_fan_keeps_kept) || (cfg!(inf_canary_mark_counts_strike) && struck);
        if !keeps {
            self.states.set_kept(at, Kept::No);
        }
        self.states.set_state(at, AttachState::Parked(by));
        // Every request is dropped: a restart owed or an asked rebuild would
        // walk into the same stop (ADR-0227 D21 rule 3). The window stays.
        // The plants: the park keeps an asked rebuild, or a restart owed.
        // A stuck request stays: its spent counter is the node's, and the
        // park leaves `LimitReached(Index)` answering either way.
        let kept = match self.entries[at].rebuild {
            RebuildRequest::Asked => cfg!(inf_canary_ddl_fan_keeps_asked),
            RebuildRequest::Restart => cfg!(inf_canary_ddl_fan_keeps_restart),
            RebuildRequest::Stuck => true,
            RebuildRequest::None | RebuildRequest::Owed | RebuildRequest::InFlight => false,
        };
        if !kept {
            self.set_request(at, RebuildRequest::None);
        }
        true
    }

    /// The tick's read of a mark naming `(id, generation)` for a copy whose
    /// bit is clear (ADR-0227 D21 rules 1, 2; the keyspace reads the bit
    /// first): it is parked by `by`, but a boot's loaded tree, which waits
    /// for its commit, and a copy parked already, but by a loss.
    pub(crate) fn read_mark(
        &mut self,
        (id, generation): (IndexId, u64),
        by: CellId,
        issuer: &mut InstanceIssuer,
    ) {
        let Some(at) = self.find(id).filter(|&at| self.entries[at].generation == generation) else {
            return;
        };
        let parked = match self.states.state(at) {
            AttachState::Loaded | AttachState::Parked(ParkedBy::Mark(_)) => true,
            AttachState::Parked(ParkedBy::Stop(cause)) => cause != StopCause::Loss,
            AttachState::Queued
            | AttachState::Building(_)
            | AttachState::Converged
            | AttachState::Vetoed(_) => false,
        };
        if !parked && self.park_by_mark(id, generation, by, issuer) {
            self.entries[at].counters.stop_parked += 1;
        }
    }

    /// The word's facts for `id` (ADR-0227 D21 rule 5): converged with its
    /// window open, and the walk's end its log must reach; and whether the
    /// copy is *kept* (D18), a struck copy keeping its bit until the
    /// striking walk ends: `LIST`'s cell.
    pub(crate) fn word(&self, id: IndexId) -> Option<(bool, u64, bool)> {
        let at = self.find(id)?;
        // The plant: a vetoed tree keeps its word.
        let state = self.states.state(at);
        let converged = state == AttachState::Converged
            || (cfg!(inf_canary_ddl_word_kept_on_veto) && matches!(state, AttachState::Vetoed(_)));
        let open = converged && !self.entries[at].lost_rebuild;
        Some((open, self.entries[at].walk_end, self.states.kept(at) != Kept::No))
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
    /// it was (ADR-0250 D6).
    pub(crate) fn empty_queued(&mut self, id: IndexId, issuer: &mut InstanceIssuer) {
        if let Some(at) = self.find(id) {
            let state = self.states.state(at);
            debug_assert_eq!(state, AttachState::Queued, "a sidecar loads a queued tree");
            self.entries[at].empty(issuer);
        }
    }

    /// Each request a loss left owed, settled by this cell's replica, the
    /// catalog scope's state as it holds it (ADR-0216 D1, D7): a replica
    /// `Ready` asks the node-wide rebuild; elsewhere a copy the loss itself
    /// parked or vetoed is restarted by this cell (ADR-0216 D5), a walk's or
    /// a copy converged here before the flip alike; a copy an earlier stop
    /// parked or vetoed waits for a `REBUILD` (ADR-0227 D13 step 3).
    pub(crate) fn settle_requests(&mut self, replica: impl Fn(IndexId) -> Option<ReplicaState>) {
        for at in 0..self.entries.len() {
            if self.entries[at].rebuild != RebuildRequest::Owed {
                continue;
            }
            let loss_own = matches!(
                self.states.state(at),
                AttachState::Parked(ParkedBy::Stop(StopCause::Loss))
                    | AttachState::Vetoed(StopCause::Loss)
            );
            let entry = &mut self.entries[at];
            let ready = replica(entry.id).is_some_and(ReplicaState::is_ready);
            // The plant: a loss on a `Ready` replica asks nothing.
            let request = if ready && !cfg!(inf_canary_ddl_loss_asks_nothing) {
                entry.counters.rebuild_requests += 1;
                RebuildRequest::Asked
            } else if loss_own && !ready {
                RebuildRequest::Restart
            } else {
                RebuildRequest::None
            };
            self.set_request(at, request);
        }
    }

    /// Step (2)'s write, its slot's permit granted: `id`'s asked request
    /// moves `InFlight`, its program counted. Answers the generation the
    /// program is started for; `None` where it is not asked.
    pub(crate) fn rebuild_begin(&mut self, id: IndexId) -> Option<u64> {
        let at = self.find(id)?;
        if self.entries[at].rebuild != RebuildRequest::Asked {
            return None;
        }
        self.entries[at].counters.rebuild_attempts += 1;
        self.set_request(at, RebuildRequest::InFlight);
        Some(self.entries[at].generation)
    }

    /// Whether `id`'s request still reads `InFlight` at `generation`: the
    /// program's recheck, under the ticket and at the send.
    pub(crate) fn rebuild_in_flight(&self, id: IndexId, generation: u64) -> bool {
        self.find(id).is_some_and(|at| {
            let entry = &self.entries[at];
            entry.generation == generation && entry.rebuild == RebuildRequest::InFlight
        })
    }

    /// A cell's own program's end (ADR-0216 D6): `Refused` asks again,
    /// `Spent` sticks, each only where the request reads `InFlight` at
    /// `generation`; otherwise, and for `Overtaken`, it is counted overtaken
    /// and nothing is written. `false` where the entry is gone.
    pub(crate) fn rebuild_end(
        &mut self,
        id: IndexId,
        generation: u64,
        end: RebuildUnapplied,
    ) -> bool {
        let Some(at) = self.find(id) else { return false };
        let in_flight = self.rebuild_in_flight(id, generation);
        let next = match end {
            RebuildUnapplied::Refused if in_flight => RebuildRequest::Asked,
            // The plant: a spent counter asks again, so attempts follow it.
            RebuildUnapplied::Spent if in_flight && cfg!(inf_canary_ddl_spent_counter_retries) => {
                RebuildRequest::Asked
            }
            RebuildUnapplied::Spent if in_flight => RebuildRequest::Stuck,
            RebuildUnapplied::Refused | RebuildUnapplied::Spent | RebuildUnapplied::Overtaken => {
                self.entries[at].counters.rebuild_request_overtaken += 1;
                return true;
            }
        };
        if end == RebuildUnapplied::Refused {
            self.entries[at].counters.rebuild_request_refused += 1;
        }
        self.set_request(at, next);
        true
    }

    /// The requests `Stuck` and `Asked` here: `INFO`'s two gauges, a fold
    /// over the entries (no stored count beside the state it counts).
    pub(crate) fn rebuild_gauges(&self) -> (u64, u64) {
        let stuck = self.entries.iter().filter(|e| e.rebuild == RebuildRequest::Stuck).count();
        (stuck as u64, u64::from(self.asked.count_ones()))
    }

    /// The tick's restart (ADR-0216 D5; ADR-0227 D21 rule 9): each index
    /// whose request reads `Restart` is queued at its generation, its tree
    /// emptied in place, the loss's veto lowered; the window stays until a
    /// walk begun now ends. Answers the restarts.
    pub(crate) fn restart_owed(
        &mut self,
        issuer: &mut InstanceIssuer,
        on_restart: &mut impl FnMut(IndexId),
    ) -> u32 {
        // The plant: the restart never runs, so the parked copy stays closed.
        if self.lost == 0 || cfg!(inf_canary_ddl_restart_never_starts) {
            return 0;
        }
        let mut restarts = 0;
        for at in 0..self.entries.len() {
            if self.entries[at].rebuild != RebuildRequest::Restart {
                continue;
            }
            let id = self.entries[at].id;
            // A restart that queues nothing (a defect, counted) clears its
            // request and counts no restart, so no tick repeats it.
            if !self.requeue(id, Requeue::Restart, issuer) {
                self.set_request(at, RebuildRequest::None);
                continue;
            }
            on_restart(id);
            self.entries[at].counters.cell_restarts += 1;
            restarts += 1;
        }
        restarts
    }

    /// Whether the walk `token` still walks its index.
    pub(crate) fn walking(&self, token: WalkToken) -> bool {
        self.states.states().any(|state| state == AttachState::Building(token))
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
        let at = self.find(id)?;
        let state = self.states.state(at);
        debug_assert_eq!(state, AttachState::Queued, "a sidecar loads a queued tree");
        Some(&mut self.entries[at].tree)
    }

    /// A converged tree to the sidecar's cut: `(id, generation, fixed8, len)`.
    pub(crate) fn converged_trees(&self) -> impl Iterator<Item = (IndexId, u64, bool, u64)> {
        let states = self.states.states();
        let converged =
            self.entries.iter().zip(states).filter(|(_, state)| *state == AttachState::Converged);
        converged.map(|(e, _)| (e.id, e.generation, e.tree.fixed8(), e.tree.len()))
    }

    /// Tests and benches: `id` converges at once, kept, its walk skipped.
    #[cfg(any(test, feature = "test-support"))]
    pub(crate) fn set_converged(&mut self, id: IndexId) {
        if let Some(at) = self.find(id) {
            self.states.set_state(at, AttachState::Converged);
            self.states.set_kept(at, Kept::Yes);
        }
    }

    /// Tests and benches: `id`'s tree, any state.
    #[cfg(any(test, feature = "test-support"))]
    pub(crate) fn tree_mut(&mut self, id: IndexId) -> Option<&mut MarkedTree> {
        self.entry_mut(id).map(|e| &mut e.tree)
    }
}

#[cfg(test)]
mod tests {
    use super::Ordinals;

    /// The walk over a bracket's indexes visits exactly its set's ordinals,
    /// ascending: the oracle reads each of the 64 bits apart. The masks hold
    /// a gap below a set bit, where a walk of every slot visits an index the
    /// set does not name; the empty set, the edges and the full set besides.
    #[test]
    fn the_ordinals_walk_visits_exactly_the_sets_bits_in_ascending_order() {
        let mut masks = vec![0, 1, 1 << 63, u64::MAX, 0b1010, 0b100_0000, 0x8000_0000_0000_0001];
        let mut state = 0x9e37_79b9_7f4a_7c15u64;
        for _ in 0..256 {
            // A fixed xorshift sequence: sparse and dense sets alike.
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            masks.push(state & (state >> 3));
        }
        for mask in masks {
            let named: Vec<usize> = (0..64).filter(|&ord| (mask >> ord) & 1 == 1).collect();
            let walk = Ordinals::of(mask);
            let len = walk.len();
            let walked: Vec<usize> = walk.collect();
            assert_eq!(walked, named, "the walk visits exactly the ordinals of its set, ascending");
            assert_eq!(len, named.len(), "the length of the walk is the size of its set");
        }
    }

    /// A walk names the ordinals its table holds, and no other: on a table of
    /// two, the held masks walk as given; a mask past the block, the death
    /// hook's every-index `u64::MAX` among them, is caught where the walk is
    /// made, before any entry is read. The red: a walk that takes any mask.
    #[cfg(debug_assertions)]
    #[test]
    fn a_walk_past_the_held_ordinals_is_caught_where_it_is_made() {
        use super::AttachTable;
        use crate::index_key::IndexKeyType;
        use crate::index_registry::IndexId;
        use crate::index_trim::CellTrees;
        use crate::instance::InstanceIssuer;
        use inf_doc::path::compile;

        let (mut table, mut issuer) = (AttachTable::default(), InstanceIssuer::new());
        for id in [1, 2] {
            let program = compile(b"$.n").expect("valid path");
            let key = (IndexId(id), 1, IndexKeyType::I64);
            table.install(key, program, false, &mut issuer, &CellTrees::default());
        }
        assert_eq!(table.ordinals(0b11).collect::<Vec<_>>(), [0, 1], "the held set walks");
        assert_eq!(table.ordinals(0).count(), 0, "the empty set walks nothing");
        for mask in [0b100, u64::MAX] {
            let made = std::panic::catch_unwind(core::panic::AssertUnwindSafe(|| {
                table.ordinals(mask);
            }));
            assert!(made.is_err(), "a walk past the held ordinals is caught ({mask:#x})");
        }
    }
}
