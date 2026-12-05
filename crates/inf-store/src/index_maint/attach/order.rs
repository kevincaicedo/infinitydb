//! The two orders a store's attach entries are read in: the plan, one pass
//! in ADR-0223 D15's order over the indexes a half measures, and the turn,
//! the order its queued indexes begin their walks (D16). A child of the
//! table's module, it reads the entries' private state; a program leaves
//! only through a [`Measured`].

use inf_doc::PathProgram;

use super::{AttachState, AttachTable, AttachedIndex, Kept, WalkToken};
use crate::index_key::IndexKeyType;
use crate::index_maint::IdxCounters;
use crate::index_maint::{PathMutation, programs_disjoint};
use crate::index_registry::IndexId;
use crate::index_trim::MarkedTree;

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
    /// The strict found/fresh asserts read a converged index alone: a loaded
    /// tree is cut after the images, so its tail may remove an entry it no
    /// longer holds or insert one it holds already (ADR-0223 D19).
    pub(crate) fn strict(&self) -> bool {
        // The plant: a loaded tree is read as converged.
        let loaded =
            cfg!(inf_canary_loaded_is_converged) && self.entry.state == AttachState::Loaded;
        self.entry.state == AttachState::Converged || loaded
    }
}

/// An index's place in its store's turn (ADR-0223 D16): the closed first,
/// then the kept, then the lowest id. Opaque: only the order is read.
#[derive(Copy, Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct TurnKey(bool, bool, u32);

impl AttachedIndex {
    /// A holder (a converged index, and in a replay a loaded one) or the
    /// store's one building index: what a plan measures.
    fn measured(&self) -> bool {
        match self.state {
            AttachState::Building(_) | AttachState::Loaded | AttachState::Converged => true,
            AttachState::Queued | AttachState::Parked(_) | AttachState::Vetoed => false,
        }
    }
}

impl AttachTable {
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

    /// The next index `plan` yields, in its order.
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
    /// (ADR-0223 D6); no program leaves the table.
    pub(crate) fn disjoint(&self, ord: usize, mutation: &PathMutation) -> bool {
        programs_disjoint(mutation, &self.entries[ord].program)
    }

    /// `id`'s place in its store's turn, while it is queued.
    pub(crate) fn turn_key(&self, id: IndexId) -> Option<TurnKey> {
        let entry = self.entry(id).filter(|e| e.state == AttachState::Queued)?;
        // The plant: the turn reads the id alone.
        let rank = !cfg!(inf_canary_build_turn_by_id);
        let kept = entry.kept != Kept::No;
        Some(TurnKey(rank && !entry.lost_rebuild, rank && !kept, id.0))
    }
}
