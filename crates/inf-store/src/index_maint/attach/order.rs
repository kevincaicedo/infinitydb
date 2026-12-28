//! The two orders a store's attach entries are read in: the plan, one pass
//! in ADR-0227 D15's order over the indexes a half measures, and the turn,
//! the order its queued indexes begin their walks (D16). A child of the
//! table's module, it reads the entries' private fields and their states,
//! which only the states' own setters write; a program leaves only through a
//! [`Measured`].

use inf_doc::ClassedPath;

use super::{AttachState, AttachTable, AttachedIndex, EntryStates, Kept, Ordinals, WalkToken};
use crate::index_key::IndexKeyType;
use crate::index_maint::IdxCounters;
use crate::index_maint::meter::PlanLen;
use crate::index_maint::verdict::Role;
use crate::index_maint::{PathMutation, programs_disjoint};
use crate::index_registry::IndexId;
use crate::index_trim::MarkedTree;

/// Which state a plan measures, and in which half (ADR-0227 D15).
#[derive(Copy, Clone)]
pub(crate) enum Half {
    /// A pre-image, unpruned: the holders, then the building one.
    Removal(u64),
    /// A post-image: the holders, the kept, then the building one, each
    /// pruned one owed a count; `.1` the noted, absent (ADR-0227 D15, D17).
    Insert(u64, u64),
    /// A death's hook over the holders and the building one: a noted one
    /// too, since the hook alone removes a dying document's entries.
    Hook(HookSet),
    /// A walked document: the holders and the kept, each owed a count, the
    /// walking index evaluated; a kept one this walk struck absent
    /// (ADR-0227 D15, D18).
    Walk(WalkToken),
    /// A moved document, counted for the bracket's first build: the holders,
    /// the kept that wait, then the building one, each owed a count; `.0` the
    /// noted, absent (ADR-0227 D15's move, rule 1).
    Move(u64),
}

/// Which indexes a death's hook measures (ADR-0227 D4).
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub(crate) enum HookSet {
    /// Every holder and the building index, the pruned and a noted one too:
    /// the variant holds no mask, so none is left out.
    All,
    /// A covered death that voids the prune: the pruned ones alone, since
    /// the bracket's diff removes the others' entries.
    Masked(u64),
}

/// One pass over the table in D15's order: the holders by ordinal, a kept
/// builder, the other kept by ordinal, then a builder that is not kept.
/// Five words on the stack; nothing allocated.
pub(crate) struct MeasurePlan {
    holders: Ordinals,
    /// The kept that neither hold nor build: counted (ADR-0227 D18).
    kept: Ordinals,
    building: Option<usize>,
    /// The building one is kept (ADR-0227 D18): a held role.
    building_kept: bool,
    /// The planned indexes whose entries the half does not push.
    counted: u64,
    /// The plant `inf_canary_move_count_ordinal`: a move's plan yields the
    /// holders and the kept in plain ordinal order.
    ordinal: bool,
}

impl MeasurePlan {
    /// The indexes still planned: T's `n` (ADR-0227 D15).
    pub(crate) fn len(&self) -> PlanLen {
        let counted = (self.holders.mask() | self.kept.mask()).count_ones() as usize;
        PlanLen(counted + usize::from(self.building.is_some()))
    }

    /// The building index, while the plan has yet to yield it: in a walk, the
    /// one a stop parks.
    pub(crate) fn building(&self) -> Option<usize> {
        self.building
    }

    /// The ordinals still planned, each one bit, in no order.
    pub(crate) fn mask(&self) -> u64 {
        self.holders.mask() | self.kept.mask() | self.building.map_or(0, |ord| 1 << ord)
    }

    /// Whether a planned index is owed its evaluation, not a count.
    pub(crate) fn evaluates(&self) -> bool {
        self.mask() & !self.counted != 0
    }
}

/// What a half owes a planned index (ADR-0227 D15).
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub(crate) enum Owed {
    /// Its entries: evaluated and pushed.
    Evaluate,
    /// Its charges, entries and key bytes alone, and only past T.
    Count,
}

/// One planned index: its program, key type, counters and tree, and the
/// table's states, read only.
pub(crate) struct Measured<'a> {
    entry: &'a mut AttachedIndex,
    states: &'a EntryStates,
    ord: usize,
    role: Role,
    owed: Owed,
}

impl Measured<'_> {
    pub(crate) fn ord(&self) -> usize {
        self.ord
    }
    pub(crate) fn role(&self) -> Role {
        self.role
    }
    pub(crate) fn owed(&self) -> Owed {
        self.owed
    }
    /// The classed path, its key type and counters, borrowed together.
    pub(crate) fn parts(&mut self) -> (&ClassedPath, IndexKeyType, &mut IdxCounters) {
        (&self.entry.program, self.entry.key_type, &mut self.entry.counters)
    }
    pub(crate) fn counters(&mut self) -> &mut IdxCounters {
        &mut self.entry.counters
    }
    pub(crate) fn tree_mut(&mut self) -> &mut MarkedTree {
        &mut self.entry.tree
    }
    /// The strict found/fresh asserts read a converged index alone: a loaded
    /// tree is cut after the images, so its tail may remove an entry it no
    /// longer holds or insert one it holds already (ADR-0227 D19).
    pub(crate) fn strict(&self) -> bool {
        // The plant: a loaded tree is read as converged.
        let state = self.states.state(self.ord);
        let loaded = cfg!(inf_canary_loaded_is_converged) && state == AttachState::Loaded;
        state == AttachState::Converged || loaded
    }
}

/// An index's place in its store's turn (ADR-0227 D16): the closed first,
/// then the kept, then the lowest id. Opaque: only the order is read.
#[derive(Copy, Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct TurnKey(bool, bool, u32);

/// A store's turn (ADR-0227 D16), its entries read once: its one walk, and
/// while none walks, the queued index whose walk begins next.
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct StoreTurn {
    walking: Option<(IndexId, WalkToken)>,
    next: Option<IndexId>,
}

impl StoreTurn {
    /// The token of the store's walk, where `id` is the index it walks.
    pub(crate) fn walk_of(self, id: IndexId) -> Option<WalkToken> {
        self.walking.filter(|&(walking, _)| walking == id).map(|(_, token)| token)
    }

    /// Whether `id`'s walk is the one the store begins next.
    pub(crate) fn begins(self, id: IndexId) -> bool {
        self.next == Some(id)
    }
}

impl AttachedIndex {
    /// Its place in its store's turn, while it is queued, *kept* as `kept`.
    fn turn_key(&self, kept: Kept) -> TurnKey {
        // The plant: the turn reads the id alone.
        let rank = !cfg!(inf_canary_build_turn_by_id);
        TurnKey(rank && !self.lost_rebuild, rank && kept == Kept::No, self.id.0)
    }
}

/// A building index that is kept: a served one rebuilt, or a boot's seed of
/// a `Ready` one (ADR-0227 D18). A builder is never struck, and a strike of a
/// dead walk reads as kept.
fn builds_kept(kept: Kept) -> bool {
    kept != Kept::No
}

/// A holder (a converged index, and in a replay a loaded one) or the store's
/// one building index: what a plan measures.
fn measured(state: AttachState) -> bool {
    match state {
        AttachState::Building(_) | AttachState::Loaded | AttachState::Converged => true,
        AttachState::Queued | AttachState::Parked(_) | AttachState::Vetoed(_) => false,
    }
}

/// A builder's role in a plan: a kept one is held (ADR-0227 D15, D18).
fn builder_role(kept: bool) -> Role {
    if kept { Role::KeptBuilding } else { Role::Building }
}

impl AttachTable {
    /// The plan of one half over this table's states.
    pub(crate) fn plan(&self, half: Half) -> MeasurePlan {
        let mut plan = MeasurePlan {
            holders: Ordinals::default(),
            kept: Ordinals::default(),
            building: None,
            building_kept: false,
            counted: 0,
            ordinal: matches!(half, Half::Move(_)) && cfg!(inf_canary_move_count_ordinal),
        };
        // Only the insert halves read *kept* (ADR-0227 D18). The plant: step
        // 4 counts no kept index.
        let reads_kept = match half {
            Half::Insert(..) => !cfg!(inf_canary_kept_uncounted),
            Half::Walk(_) | Half::Move(_) => true,
            Half::Removal(_) | Half::Hook(_) => false,
        };
        let (unpruned, walking, absent) = match half {
            Half::Removal(pruned) => (!pruned, None, 0),
            // The pruned are planned too, for their count.
            Half::Insert(pruned, noted) => {
                plan.counted = pruned;
                (u64::MAX, None, noted)
            }
            // Every planned index is counted, none pushed: the target's rows
            // are the source's `old` ones.
            Half::Move(noted) => {
                plan.counted = u64::MAX;
                (u64::MAX, None, noted)
            }
            Half::Hook(HookSet::All) => (u64::MAX, None, 0),
            Half::Hook(HookSet::Masked(set)) => (set, None, 0),
            // The holders are counted, never pushed: the walking index is the
            // one evaluated. The plant: it is measured alone.
            Half::Walk(token) => {
                let holders = if cfg!(inf_canary_backfill_one_index) { 0 } else { u64::MAX };
                plan.counted = holders;
                (holders, Some(token), 0)
            }
        };
        let masks = self.states.masks();
        // A kept index that neither holds nor builds is counted (ADR-0227
        // D18): queued, parked or vetoed. In a walk one it struck is not; a
        // strike of a dead walk reads as kept.
        let kept = if reads_kept {
            let struck = walking.map_or(0, |token| self.struck_by(token));
            masks.waiting & masks.kept & !struck & !absent
        } else {
            0
        };
        let rest = !absent & !kept;
        // The building one: in a walk the walking index, pruned or not; else
        // a builder unpruned. Where two build (a defect), the higher stands.
        let building = match walking {
            Some(token) => self.walked_by(token),
            None => masks.building & unpruned,
        } & rest;
        if building != 0 {
            let ord = 63 - building.leading_zeros() as usize;
            plan.building = Some(ord);
            plan.building_kept = masks.kept & (1 << ord) != 0;
        }
        let mut holding = masks.holding;
        // The plant: a queued index is measured as a holder.
        if cfg!(inf_canary_queued_is_live) {
            holding |= masks.queued;
        }
        // The plant: a walk counts the neighbours that hold nothing.
        if walking.is_some() && cfg!(inf_canary_walk_counts_neighbours) {
            holding |= masks.waiting;
        }
        let holders = holding & unpruned & rest;
        // A walk's walking index is evaluated; an insert's pruned builder
        // counted; the kept are counted in either.
        let evaluated = if walking.is_some() { plan.building } else { None };
        plan.counted &= (holders | plan.building.map_or(0, |ord| 1 << ord))
            & !evaluated.map_or(0, |ord| 1 << ord);
        plan.counted |= kept;
        (plan.holders, plan.kept) = (self.ordinals(holders), self.ordinals(kept));
        plan
    }

    /// The entries the walk `token` struck: a struck bit's walk is read on
    /// its entry, and only a walk's own document plans by token.
    fn struck_by(&self, token: WalkToken) -> u64 {
        let mut struck = 0;
        for ord in self.ordinals(self.states.masks().struck) {
            struck |= u64::from(self.states.kept(ord) == Kept::Struck(token)) << ord;
        }
        struck
    }

    /// The entries the walk `token` walks: one, or none where it ended.
    fn walked_by(&self, token: WalkToken) -> u64 {
        let mut walked = 0;
        for ord in self.ordinals(self.states.masks().building) {
            let walks = self.states.state(ord) == AttachState::Building(token);
            walked |= u64::from(walks) << ord;
        }
        walked
    }

    /// The next index `plan` yields, in its order: the holders, a kept
    /// builder before the other kept, a builder that is not kept after them
    /// (ADR-0227 D15, D18).
    pub(crate) fn next<'a>(&'a mut self, plan: &mut MeasurePlan) -> Option<Measured<'a>> {
        // The plant: the building index is measured before the holders.
        let building_first = cfg!(inf_canary_building_measured_first) && plan.building.is_some();
        // The plant: a kept builder is measured after the other kept.
        let kept_leads = plan.building_kept && !cfg!(inf_canary_kept_walker_last);
        // The plant: a kept index of a lower ordinal before a holder.
        let kept_first = cfg!(inf_canary_move_count_ordinal)
            && plan.ordinal
            && plan.kept.mask().trailing_zeros() < plan.holders.mask().trailing_zeros();
        let holder = if building_first || kept_first { None } else { plan.holders.next() };
        let (ord, role) = if let Some(ord) = holder {
            (ord, Role::Holder)
        } else if !(kept_leads && plan.building.is_some())
            && let Some(ord) = plan.kept.next()
        {
            (ord, Role::KeptCounted)
        } else {
            (plan.building.take()?, builder_role(plan.building_kept))
        };
        let owed = if plan.counted & (1 << ord) != 0 { Owed::Count } else { Owed::Evaluate };
        let (entry, states) = (&mut self.entries[ord], &self.states);
        Some(Measured { entry, states, ord, role, owed })
    }

    /// The store's builder, pruned or not, and its role in a plan: what a
    /// bracket's share for it is taken from (ADR-0227 D17, D18). Its role
    /// is the one a measure plan yields, so a builder is measured and cut
    /// by one reading.
    pub(crate) fn builder(&self) -> Option<(usize, Role)> {
        let building = self.states.masks().building;
        if building == 0 {
            return None;
        }
        let ord = building.trailing_zeros() as usize;
        Some((ord, builder_role(builds_kept(self.states.kept(ord)))))
    }

    /// The participating index at `ord`, while a holder or building: the
    /// commit's apply and the diff's alias evaluation. One a stop stopped
    /// meanwhile is `None`.
    pub(crate) fn measured_at(&mut self, ord: usize) -> Option<Measured<'_>> {
        // The plant: a queued index is measured as a holder.
        let planted = cfg!(inf_canary_queued_is_live);
        let entry = self.entries.get_mut(ord)?;
        let state = self.states.state(ord);
        if !(measured(state) || planted) {
            return None;
        }
        let role = match state {
            AttachState::Building(_) => builder_role(builds_kept(self.states.kept(ord))),
            AttachState::Queued
            | AttachState::Loaded
            | AttachState::Converged
            | AttachState::Parked(_)
            | AttachState::Vetoed(_) => Role::Holder,
        };
        Some(Measured { entry, states: &self.states, ord, role, owed: Owed::Evaluate })
    }

    /// Whether the path a mutation writes is disjoint from `ord`'s program
    /// (ADR-0227 D6); no program leaves the table.
    pub(crate) fn disjoint(&self, ord: usize, mutation: &PathMutation) -> bool {
        programs_disjoint(mutation, self.entries[ord].program.program())
    }

    /// This store's turn, its entries read once (ADR-0227 D16): the walking
    /// index, and while none walks, the least (not closed, not kept, id) of
    /// the queued ones with a job (`has_job`).
    pub(crate) fn turn(&self, has_job: impl Fn(IndexId) -> bool) -> StoreTurn {
        let mut turn = StoreTurn::default();
        let mut least: Option<TurnKey> = None;
        let mut parked = false;
        for (ord, entry) in self.entries.iter().enumerate() {
            match self.states.state(ord) {
                AttachState::Building(token) => turn.walking = Some((entry.id, token)),
                AttachState::Queued if has_job(entry.id) => {
                    let key = entry.turn_key(self.states.kept(ord));
                    if least.is_none_or(|least| key < least) {
                        least = Some(key);
                        turn.next = Some(entry.id);
                    }
                }
                // The plant: a parked build keeps its store's turn.
                AttachState::Parked(_) | AttachState::Vetoed(_)
                    if cfg!(inf_canary_parked_keeps_the_turn) =>
                {
                    parked |= has_job(entry.id);
                }
                AttachState::Queued
                | AttachState::Loaded
                | AttachState::Converged
                | AttachState::Parked(_)
                | AttachState::Vetoed(_) => {}
            }
        }
        // The plant: a second walk of the store begins beside the first.
        let walks = turn.walking.is_some() && !cfg!(inf_canary_two_builds_a_store);
        if walks || parked {
            turn.next = None;
        }
        turn
    }
}
