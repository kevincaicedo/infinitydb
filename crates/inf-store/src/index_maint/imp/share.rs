//! The trees' share of an admit (ADR-0227 D5): the inserts a bracket's
//! stages can make, each tree's reservation while an admit takes it, and
//! the bracket's close.

use super::*;
use crate::ordered::{Taken, TreeStage};

/// One admit's reservation while its trees are taken (ADR-0227 D5, I3):
/// dropped unkept, every tree it reserved gives back this admit's share,
/// so a refusal returns what the admit took before its `Err` leaves.
struct Taking<'a> {
    table: &'a mut AttachTable,
    /// Trees whose share this admit changed: skipped, held, raised or
    /// relaxed. An `Owned` share it found and kept is not one of them.
    taken: u64,
    /// Chunks the trees' shares allocated, a refused one's included.
    chunks: u64,
    /// Trees this admit skipped, a refused one's included.
    skipped: u64,
}

impl Taking<'_> {
    /// `ins` inserts' share of the tree at `ord`, its tier the tree's choice
    /// (ADR-0227 D5). The fault point stands in for the allocator's refusal
    /// once the tree's share is made, so a planted refusal puts this tree's
    /// share back too.
    fn reserve(&mut self, ord: usize, ins: NonZeroU32) -> Result<(), EvalStop> {
        let tree = self.table.tree_at(ord);
        match tree.reserve_stage(TreeStage { ins }).map_err(reserve_stop)? {
            Taken::Skipped => {
                self.taken |= 1 << ord;
                self.skipped += 1;
            }
            Taken::Kept => {}
            Taken::Held { chunks } => {
                self.taken |= 1 << ord;
                self.chunks += u64::from(chunks);
            }
        }
        if fault::fire(crate::fault::IDX_RESERVE_REFUSE) {
            return Err(EvalStop::Capacity);
        }
        Ok(())
    }

    /// The share at `ord` this admit took, given back: a building index's
    /// whose shortage is its own stop.
    fn give_back(&mut self, ord: usize) {
        if self.taken & (1 << ord) != 0 {
            self.table.tree_at(ord).undo();
            self.taken &= !(1 << ord);
        }
    }

    /// A held share at `ord` that no insert reaches any more: its need
    /// falls to nothing, and a refusal later in this admit restores it.
    fn relax(&mut self, ord: usize) {
        if self.table.tree_at(ord).relax() {
            self.taken |= 1 << ord;
        }
    }

    /// The admit holds what it took: the mask of the trees it reserved.
    fn keep(mut self) -> u64 {
        core::mem::take(&mut self.taken)
    }
}

impl Drop for Taking<'_> {
    fn drop(&mut self) {
        for ord in self.table.ordinals(self.taken) {
            self.table.tree_at(ord).undo();
        }
    }
}

/// The inserts a bracket's stages can make, per attach ordinal, when a
/// participating tree gains at least one: only this asks a tree for
/// capacity, so a diff with no insert is never refused for it (I6). The
/// admit that reads it builds it in its own frame and lends it: it is 256
/// bytes, and a move would copy them. A slot is read at an ordinal a walk
/// over the participating set yields; it has no walk of its own.
pub(super) struct Inserts([u32; INDEXES_PER_NODE_MAX]);

impl Inserts {
    pub(super) fn new() -> Inserts {
        Inserts([0; INDEXES_PER_NODE_MAX])
    }

    /// One more insert the diff can make into the tree at `ord`.
    pub(super) fn add(&mut self, ord: usize) {
        self.0[ord] += 1;
    }

    /// The inserts the diff can make into the tree at `ord`.
    pub(super) fn at(&self, ord: usize) -> u32 {
        self.0[ord]
    }
}

/// Closes the reservation of every tree whose bit `reserved` sets.
fn close_trees(table: &mut AttachTable, reserved: u64, keep: Keep) {
    for ord in table.ordinals(reserved) {
        table.tree_at(ord).close(keep);
    }
}

impl CellIndexes {
    /// The trees' share of the admit (ADR-0227 D5): each participating
    /// tree the bracket's inserts reach owns their need before the record
    /// changes, the stages of earlier admits counted with this one's. A
    /// tree no insert reaches asks the allocator nothing and refuses
    /// nothing (I6): a share it holds, from a stage since discarded,
    /// relaxes. Refused, every tree is as this admit found it (I3).
    pub(super) fn reserve_trees(
        &mut self,
        ins: &Inserts,
        site: Site,
    ) -> Result<(), IdxMaintRefusal> {
        // The plant: an admit that reserves nothing, so the commit-half's
        // draws grow their pools after the publication.
        if cfg!(inf_canary_admit_reserves_nothing) {
            return Ok(());
        }
        let (mask, held) = (self.scratch.participating, self.scratch.reserved);
        // The builder is the bracket's share, never the live plan's: a kept
        // one's tree is held, and a replay has none (ADR-0227 D17, D18).
        let building = self.scratch.apart_ord().filter(|_| site != Site::Replay);
        let keys = self.scratch.write_keys.len();
        let walk = self.table.ordinals(mask);
        let mut taking = Taking { table: &mut self.table, taken: 0, chunks: 0, skipped: 0 };
        let (mut refused, mut short) = (None, None);
        for ord in walk {
            let Some(ins) = NonZeroU32::new(ins.at(ord)) else {
                if held & (1 << ord) != 0 {
                    taking.relax(ord);
                }
                continue;
            };
            let Err(stop) = taking.reserve(ord, ins) else { continue };
            // The building index's shortage is its own stop (ADR-0227 D5,
            // D17): noted, its share given back, and the admit goes on.
            if Some(ord) == building
                && let Verdict::Note(cause) = verdict(site, Role::Building, stop, keys)
            {
                taking.give_back(ord);
                // In range: an attach ordinal is below 64.
                short = Some(Noted { ord: ord as u8, cause });
                continue;
            }
            refused = Some(stop.refusal());
            break;
        }
        self.store_counters.reserve_chunks += taking.chunks;
        self.store_counters.reserve_skipped += taking.skipped;
        match refused {
            None => {
                self.scratch.reserved |= taking.keep();
                if let Some(noted) = short {
                    self.build_leaves(noted.cause);
                }
                Ok(())
            }
            Some(refusal) => {
                drop(taking);
                self.store_counters.reserve_refused += 1;
                Err(refusal)
            }
        }
    }

    /// Adds to `ins` the inserts the commit-half's diff can make, per attach
    /// ordinal, over the write set: an image stage's entries its key's
    /// pre-image lacks, one a participating `Fixed8` tree for an in-place
    /// stage, and none for a key that re-evaluates to `new ⊆ old`. `false`
    /// when no participating tree gains an entry: the `ins = 0` arm.
    pub(super) fn stage_inserts(&mut self, ins: &mut Inserts) -> bool {
        for slot in 0..self.scratch.write_keys.len() {
            match self.scratch.write_keys[slot].admit {
                AdmitState::Staged(Stage::Image) | AdmitState::Published(Stage::Image) => {
                    self.scratch.image_inserts(slot, ins);
                }
                AdmitState::Staged(Stage::InPlace) | AdmitState::Published(Stage::InPlace) => {
                    for ord in self.table.ordinals(self.scratch.participating) {
                        if self.table.key_type_at(ord).fixed8() {
                            ins.add(ord);
                        }
                    }
                }
                AdmitState::Unadmitted => {}
            }
        }
        self.table.ordinals(self.scratch.participating).any(|ord| ins.at(ord) > 0)
    }

    /// The `ins = 0` arm's trees (I6): every held share relaxes, and
    /// nothing is asked of the allocator. An `Owned` share holds nothing to
    /// relax and stays to the close.
    pub(super) fn relax_trees(&mut self) {
        for ord in self.table.ordinals(self.scratch.reserved) {
            let _relaxed = self.table.tree_at(ord).relax();
        }
    }

    /// The open bracket's reservation, closed on every tree that holds it.
    pub(super) fn close_reservation(&mut self, keep: Keep) {
        close_trees(&mut self.table, self.scratch.reserved, keep);
        self.scratch.reserved = 0;
        // I3: the mask names every tree an admit reserved, so no share
        // outlives its bracket into the next one.
        debug_assert!(
            self.table.trees().all(|(_, tree)| !tree.holds_reservation()),
            "a tree holds a share its bracket's mask does not name"
        );
    }
}
