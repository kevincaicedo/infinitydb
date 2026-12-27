//! A tree's share of a bracket's reservation (ADR-0227 D5): what the
//! diff can draw, owned before the publication, drawn from while it is held,
//! and given back at its close but for one chunk a pool the next write needs.

use core::num::NonZeroU32;

use inf_foundation::fault;

use super::{Internal, KeyScheme, Leaf, MAX_HEIGHT, OrderedMap, OrderedMapError};

/// What a diff of `ins` inserts can draw from one tree.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Need {
    pub leaves: u32,
    pub internals: u32,
    /// Largest blocks of the suffix heap (`VarKey`).
    pub blocks: u32,
}

/// How a reservation closes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Keep {
    /// Its stage was published: a pool keeps one chunk the reservation took,
    /// and only when it could not otherwise cover a one-entry need.
    Spare,
    /// Refused, discarded, or never published: everything it took goes back.
    Nothing,
}

/// The capacity a bracket made one tree own, from its first admit to its
/// close: the need of the bracket's inserts, the chunk counts before it, and
/// what the diff drew since. While it is held every draw is from what the
/// tree owns.
#[derive(Debug)]
pub(super) struct Reservation {
    need: Need,
    before: Chunks,
    /// The reservation took the heap's heads.
    heads: bool,
    drawn: Need,
    /// What the last admit found, so that its refusal can give back its own
    /// share alone; `None` when that admit made the reservation.
    last: Option<Last>,
    /// The tree's epoch at the making admit: nothing but the diff changes
    /// the tree before the commit half (I16).
    epoch: u64,
    /// What the making admit found, put back when it is refused.
    prior: Prior,
}

/// A tree's share of the open bracket (ADR-0227 D5): what its close gives
/// back and what a refused admit puts back.
#[derive(Debug)]
pub(super) enum Share {
    /// No admit of the open bracket staged an insert into the tree.
    Unshared,
    /// The skip: an admit found tier 1's need within what the tree owns
    /// free. It holds no need and no chunk, so its close gives nothing back;
    /// a draw under it is owned-only, a short counted where nothing is owned.
    Owned { epoch: u64 },
    /// A reservation: the need, what it took, what the diff drew.
    Held(Reservation),
}

/// The share a reservation's making admit found, restored when that admit is
/// refused. An `Owned` one comes back with the reservation's epoch: nothing
/// changes the tree between a bracket's admits (I16), so it is the epoch the
/// skip was made at, and the reservation stays one word smaller a tree.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Prior {
    Unshared,
    Owned,
}

impl Prior {
    fn share(self, epoch: u64) -> Share {
        match self {
            Prior::Unshared => Share::Unshared,
            Prior::Owned => Share::Owned { epoch },
        }
    }
}

/// What [`OrderedMap::reserve_stage`] did to the tree's share, so that a
/// refused admit puts back what it changed and leaves what it found.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Taken {
    /// The skip: an unshared tree's need fits what it owns; nothing taken.
    Skipped,
    /// An `Owned` share the admit found, the bracket's whole count still
    /// within what the tree owns: nothing changed.
    Kept,
    /// A reservation made or raised, and the chunks it took.
    Held { chunks: u32 },
}

/// What the skip's fit test reads, for the benches and tests that stage a
/// tier: the height, each pool's owned-free slots and issued ids, the heap's
/// owned largest blocks and whether its heads are held.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FitState {
    pub height: u16,
    pub leaves_free: u32,
    pub internals_free: u32,
    pub leaves_issued: u32,
    pub internals_issued: u32,
    pub blocks: u32,
    pub heads: bool,
}

/// One tree's stage at an admit: the bracket's inserts into the tree.
#[derive(Clone, Copy, Debug)]
pub struct TreeStage {
    pub ins: NonZeroU32,
}

/// A tree's chunk counts, a pool and the heap each.
#[derive(Clone, Copy, Debug)]
struct Chunks {
    leaves: u32,
    internals: u32,
    heap: u32,
}

/// The reservation as an admit found it, and whether that admit took the
/// heap's heads.
#[derive(Clone, Copy, Debug)]
struct Last {
    need: Need,
    before: Chunks,
    heads: bool,
}

impl Reservation {
    /// ADR-0227 D5's need column, as code, for `ins` inserts into a tree of
    /// height `height` (A1.2's heap row):
    /// - leaf nodes: `ins`, since an insert splits at most one leaf;
    /// - internal nodes: `ins × (min(h + ins − 1, MAX_HEIGHT − 1) + 1)`: an
    ///   insert takes one a consecutively full ancestor and a new root, and
    ///   the height rises by at most one an insert;
    /// - heap blocks (`VarKey`): `ins`, an insert's suffix. A separator owns
    ///   no bytes, so neither a split nor a removal's borrow draws one.
    ///
    /// A removal draws nothing, so the need has no removal term.
    pub fn need(ins: u32, height: u16, fixed: bool) -> Need {
        let rises = (u32::from(height) + ins).saturating_sub(1);
        let path = rises.min(MAX_HEIGHT as u32 - 1) + 1;
        #[cfg(inf_canary_reserve_uncharged)]
        let path = u32::from(height);
        let blocks = if fixed || cfg!(inf_canary_suffix_uncharged) { 0 } else { ins };
        // In range: `ins` is at most the bracket's entry cap.
        Need { leaves: ins, internals: ins.saturating_mul(path), blocks }
    }
}

impl<S: KeyScheme, const F: usize> OrderedMap<S, F> {
    /// The admit's share of the tree for one stage (ADR-0227 D5): it takes
    /// the stage's facts and picks the tier, so no caller picks one. The id
    /// limit first, at every tier; then, from `Unshared`, the skip where tier
    /// 1's need fits what the tree owns free, else tier 1 held. A later admit
    /// of the bracket takes tier 1 of the bracket's whole count: on an
    /// `Owned` share, kept where it still fits; on a held one, raised. A
    /// refusal leaves the share and every pool as they were.
    ///
    /// # Errors
    /// `NodeLimit` when the id space cannot hold the batch, `HeapFull` when no
    /// chunk is left to name, `NoMemory` when the allocator refuses.
    pub fn reserve_stage(&mut self, stage: TreeStage) -> Result<Taken, OrderedMapError> {
        let ins = stage.ins.get();
        self.ids_fit(ins)?;
        let need = Reservation::need(ins, self.height, S::FIXED);
        match &self.share {
            Share::Unshared if self.owns(need) => {
                self.share = Share::Owned { epoch: self.epoch };
                Ok(Taken::Skipped)
            }
            Share::Owned { .. } if self.owns(need) => Ok(Taken::Kept),
            Share::Unshared | Share::Owned { .. } | Share::Held(_) => {
                self.hold(need).map(|chunks| Taken::Held { chunks })
            }
        }
    }

    /// Owns, before the publication, what `ins` inserts can draw by tier 1's
    /// arithmetic (ADR-0227 D5), outside the admit's tier choice: the backfill
    /// walk's commit and the bench's close row. A later call raises the held
    /// need to the new count, and only a shortfall is taken. Answers the
    /// chunks it took; a refusal returns all of them.
    ///
    /// # Errors
    /// As [`reserve_stage`](Self::reserve_stage).
    pub fn reserve(&mut self, ins: NonZeroU32) -> Result<u32, OrderedMapError> {
        let ins = ins.get();
        self.ids_fit(ins)?;
        self.hold(Reservation::need(ins, self.height, S::FIXED))
    }

    /// The node-id limit (D5's limits row): the batch itself can raise the
    /// height, so each insert is charged its leaf and a full path at
    /// `MAX_HEIGHT`, whatever tier the need takes.
    fn ids_fit(&self, ins: u32) -> Result<(), OrderedMapError> {
        let ids = u64::from(ins) * (MAX_HEIGHT as u64 + 1);
        let fits = |issued: u32, limit: u32| u64::from(issued) + ids < u64::from(limit);
        let leaves = fits(self.leaves.issued(), self.leaves.id_limit());
        if leaves && fits(self.internals.issued(), self.internals.id_limit()) {
            Ok(())
        } else {
            Err(OrderedMapError::NodeLimit)
        }
    }

    /// The skip's fit test, O(1): `need` within what each pool owns free and,
    /// for a suffix need, the heap's heads held and its owned blocks. The
    /// chunk-ratio plant answers no, so its fresh chunk is reached; the
    /// uncovered-skip plant answers yes without reading.
    fn owns(&self, need: Need) -> bool {
        if cfg!(inf_canary_acquire_takes_fresh) {
            return false;
        }
        if cfg!(inf_canary_skip_uncovered) {
            return true;
        }
        let blocks =
            need.blocks == 0 || (self.heap.has_heads() && self.heap.owned_blocks() >= need.blocks);
        blocks
            && self.leaves.owned_free() >= need.leaves
            && self.internals.owned_free() >= need.internals
    }

    /// Takes `need`'s shortfall, whole chunks, and holds it: a new
    /// reservation that remembers the share it found, or the held one raised,
    /// remembering what it was. Answers the chunks it took.
    fn hold(&mut self, need: Need) -> Result<u32, OrderedMapError> {
        // `idx_heap_full` stands for the heap's ceiling as `idx_backing_refuse`
        // stands for the allocator: a need that draws a block is refused before
        // anything is taken, as a heap that can name no chunk more refuses it.
        if need.blocks > 0 && fault::fire(crate::fault::IDX_HEAP_FULL) {
            return Err(OrderedMapError::HeapFull);
        }
        let before = self.chunk_counts();
        let had_heads = self.heap.has_heads();
        self.heap.acquire(need.blocks)?;
        let heads = !had_heads && self.heap.has_heads();
        if let Err(refused) = self.leaves.acquire(need.leaves) {
            self.give_back(before, heads);
            return Err(refused);
        }
        if let Err(refused) = self.internals.acquire(need.internals) {
            self.give_back(before, heads);
            return Err(refused);
        }
        let after = self.chunk_counts();
        let taken = (after.leaves - before.leaves)
            + (after.internals - before.internals)
            + (after.heap - before.heap);
        let prior = match &mut self.share {
            Share::Held(held) => {
                held.last = Some(Last { need: held.need, before, heads });
                held.need = need;
                held.heads |= heads;
                return Ok(taken);
            }
            Share::Unshared => Prior::Unshared,
            Share::Owned { epoch } => {
                debug_assert!(*epoch == self.epoch, "I16: a tree moved between a bracket's admits");
                Prior::Owned
            }
        };
        let (drawn, last, epoch) = (Need::default(), None, self.epoch);
        let held = Reservation { need, before, heads, drawn, last, epoch, prior };
        self.share = Share::Held(held);
        Ok(taken)
    }

    /// The bracket's inserts no longer reach this tree, since a later admit
    /// discarded the stage that had them: a held need falls to nothing.
    /// Nothing is acquired or given back, so nothing can refuse; an
    /// [`undo`](Self::undo) restores the need. `false`, and nothing done,
    /// where no reservation is held: an `Owned` share holds nothing to relax.
    pub fn relax(&mut self) -> bool {
        let before = self.chunk_counts();
        let Share::Held(held) = &mut self.share else { return false };
        held.last = Some(Last { need: held.need, before, heads: false });
        held.need = Need::default();
        true
    }

    /// The last admit's refusal: what it changed goes back, and the share is
    /// as that admit found it. A skip it made is `Unshared` again; a
    /// reservation it made gives back all it took and restores its prior; a
    /// raise or a relax restores the held need.
    pub fn undo(&mut self) {
        let restore = match &mut self.share {
            Share::Unshared => return,
            Share::Owned { epoch } => (Prior::Unshared, *epoch),
            Share::Held(held) => match held.last.take() {
                Some(last) => {
                    held.need = last.need;
                    held.heads &= !last.heads;
                    self.give_back(last.before, last.heads);
                    return;
                }
                None => (held.prior, held.epoch),
            },
        };
        self.close(Keep::Nothing);
        self.share = restore.0.share(restore.1);
    }

    /// The skip's reads, O(1); see [`FitState`].
    #[must_use]
    pub fn fit_state(&self) -> FitState {
        FitState {
            height: self.height,
            leaves_free: self.leaves.owned_free(),
            internals_free: self.internals.owned_free(),
            leaves_issued: self.leaves.issued(),
            internals_issued: self.internals.issued(),
            blocks: self.heap.owned_blocks(),
            heads: self.heap.has_heads(),
        }
    }

    /// Whether a bracket's share is open on the tree, skipped or held: what
    /// the bracket's close must reach. A skipped share holds no reservation.
    #[must_use]
    pub fn has_share(&self) -> bool {
        match self.share {
            Share::Unshared => false,
            Share::Owned { .. } | Share::Held(_) => true,
        }
    }

    /// Whether the tree is as its share's making admit found it, but for the
    /// diff (I16): its epoch unmoved. Read at the commit half's entry.
    #[must_use]
    pub fn share_current(&self) -> bool {
        match &self.share {
            Share::Unshared => true,
            Share::Owned { epoch } => *epoch == self.epoch,
            Share::Held(held) => held.epoch == self.epoch,
        }
    }

    /// The share's close (ADR-0227 D5's release). A skipped share is one
    /// store: it took nothing. A held one's chunks no draw entered go back,
    /// but for one a pool when `keep` is `Spare` and the pool could not
    /// otherwise cover a one-entry need. Work: the chunks it took. A tree
    /// with no share is left as it is.
    pub fn close(&mut self, keep: Keep) {
        let held = match core::mem::replace(&mut self.share, Share::Unshared) {
            Share::Unshared | Share::Owned { .. } => return,
            Share::Held(held) => held,
        };
        let Reservation { need, drawn, before, .. } = held;
        // I5: the need is an upper bound on what the diff drew.
        debug_assert!(drawn.leaves <= need.leaves, "leaves drawn {drawn:?} past {need:?}");
        debug_assert!(drawn.internals <= need.internals, "internals drawn {drawn:?} past {need:?}");
        debug_assert!(drawn.blocks <= need.blocks, "blocks drawn {drawn:?} past {need:?}");
        let one = Reservation::need(1, self.height, S::FIXED);
        let spare = keep == Keep::Spare;
        let want = |w: u32| if spare { w } else { 0 };
        self.leaves.close(before.leaves, want(one.leaves));
        self.internals.close(before.internals, want(one.internals));
        self.heap.close(before.heap, want(one.blocks), !spare && held.heads);
        // I3: what the reservation took and no draw entered is back.
        let kept = u32::from(spare);
        debug_assert!(self.leaves.taken_spares(before.leaves) <= kept, "leaf chunks kept");
        let internals = self.internals.taken_spares(before.internals);
        debug_assert!(internals <= kept, "internal chunks kept");
        debug_assert!(self.heap.taken_spares(before.heap) <= kept, "heap chunks kept");
    }

    fn chunk_counts(&self) -> Chunks {
        Chunks {
            leaves: self.leaves.chunks(),
            internals: self.internals.chunks(),
            heap: self.heap.chunks(),
        }
    }

    /// Every chunk taken since `before` goes back, and the heads when `heads`:
    /// nothing drew between, so all of them are spares.
    fn give_back(&mut self, before: Chunks, heads: bool) {
        self.leaves.close(before.leaves, 0);
        self.internals.close(before.internals, 0);
        self.heap.close(before.heap, 0, heads);
    }

    /// A leaf slot: from what is owned while a share is open, counted against
    /// a held need.
    pub(super) fn draw_leaf(&mut self, leaf: Leaf<S, F>) -> Result<u32, OrderedMapError> {
        match &mut self.share {
            Share::Unshared => self.leaves.alloc(leaf),
            Share::Owned { .. } => self.leaves.alloc_reserved(leaf),
            Share::Held(held) => {
                held.drawn.leaves += 1;
                self.leaves.alloc_reserved(leaf)
            }
        }
    }

    /// An internal slot: from what is owned while a share is open, counted
    /// against a held need.
    pub(super) fn draw_internal(&mut self) -> Result<u32, OrderedMapError> {
        match &mut self.share {
            Share::Unshared => self.internals.alloc(Internal::new()),
            Share::Owned { .. } => self.internals.alloc_reserved(Internal::new()),
            Share::Held(held) => {
                held.drawn.internals += 1;
                self.internals.alloc_reserved(Internal::new())
            }
        }
    }

    /// A block for a suffix past the node's bytes: from what is owned while a
    /// share is open, counted against a held need.
    pub(super) fn draw_block(&mut self, suffix: &[u8]) -> Result<u32, OrderedMapError> {
        match &mut self.share {
            Share::Unshared => self.heap.alloc(suffix),
            Share::Owned { .. } => self.heap.alloc_reserved(suffix),
            Share::Held(held) => {
                held.drawn.blocks += 1;
                self.heap.alloc_reserved(suffix)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::disallowed_types, reason = "test-only: a std set models the tree's pairs")]

    use std::collections::BTreeSet;

    use super::super::table::capacity;
    use super::super::table::tests::model::Table;
    use super::super::tests::{pk, view};
    use super::*;
    use crate::instance::InstanceIssuer;
    use crate::ordered::{Fixed8, OrderedMapMemory, VarKey};

    /// splitmix64: a seeded stream, so a red names its batch.
    struct Mix(u64);

    impl Mix {
        fn next(&mut self) -> u64 {
            self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
            let mut z = self.0;
            z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
            z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
            z ^ (z >> 31)
        }

        fn below(&mut self, bound: u64) -> u64 {
            self.next() % bound
        }
    }

    /// The key of id `id`: its big-endian bytes, so ids order as keys, and for
    /// `VarKey` a tail of 0 to 32 bytes past them, half of them read in a block.
    fn key_of<S: KeyScheme>(id: u64) -> Vec<u8> {
        let mut key = id.to_be_bytes().to_vec();
        if !S::FIXED {
            key.extend(core::iter::repeat_n(0xA5, (id % 33) as usize));
        }
        key
    }

    /// Whether every node on the tree's right edge is full, so the next key
    /// past the maximum splits each of them and grows a root.
    fn right_edge_full<S: KeyScheme>(map: &OrderedMap<S, 8>) -> bool {
        let mut node = map.root;
        for _ in 0..map.height {
            let internal = map.internals.get(node);
            if usize::from(internal.count) != OrderedMap::<S, 8>::SEP_MAX {
                return false;
            }
            node = internal.children[usize::from(internal.count)];
        }
        usize::from(map.leaves.get(node).count) == 8
    }

    /// I5: on a tree filled in ascending order, batches
    /// of inserts and removals in key order, as the commit-half's diff runs
    /// them, draw no more than the need of their inserts (the close's
    /// assertion) and never find nothing owned. Every 300th batch first fills
    /// the right edge, then inserts one key past the maximum, which splits
    /// every node on the edge and grows a root: the need's internal term is
    /// drawn whole, the witness that the bound is reached.
    fn the_need_covers<S: KeyScheme>(seed: u64, batches: u32) {
        let mut issuer = InstanceIssuer::new();
        let mut map: OrderedMap<S, 8> = OrderedMap::new(issuer.mint());
        let mut live = BTreeSet::new();
        for id in (0..4_000u64).step_by(2) {
            map.append(&key_of::<S>(id), pk(id)).expect("an ascending fill");
            live.insert(id);
        }
        let (mut rng, mut next, mut tight) = (Mix(seed), 4_000u64, 0u32);
        for batch in 0..batches {
            let mut ops: Vec<(u64, bool)> = Vec::new();
            let edge = batch % 300 == 299;
            if edge {
                while !right_edge_full(&map) {
                    map.append(&key_of::<S>(next), pk(next)).expect("an ascending fill");
                    live.insert(next);
                    next += 2;
                }
                ops.push((next, true));
                next += 2;
            }
            let ins = if edge { 0 } else { rng.below(9) as u32 };
            for at in 0..ins {
                // Past the maximum, or into a gap: odd ids are never filled.
                let id = if at % 2 == 0 { next } else { rng.below(next / 2) * 2 + 1 };
                next += 2;
                if !live.contains(&id) && ops.iter().all(|(other, _)| *other != id) {
                    ops.push((id, true));
                }
            }
            for _ in 0..if edge { 0 } else { rng.below(9) } {
                let id = rng.below(next);
                if live.contains(&id) && ops.iter().all(|(other, _)| *other != id) {
                    ops.push((id, false));
                }
            }
            ops.sort_unstable();
            let inserts = ops.iter().filter(|(_, insert)| *insert).count() as u32;
            if let Some(inserts) = NonZeroU32::new(inserts) {
                map.reserve(inserts).expect("the allocator grants every need here");
            }
            for &(id, insert) in &ops {
                if insert {
                    assert_eq!(map.insert(&key_of::<S>(id), pk(id)), Ok(true), "batch {batch}");
                    live.insert(id);
                } else {
                    assert!(map.remove(&key_of::<S>(id), &view(id)), "batch {batch}");
                    live.remove(&id);
                }
            }
            if let Share::Held(held) = &map.share {
                tight += u32::from(held.drawn.internals == held.need.internals && inserts == 1);
            }
            map.close(Keep::Spare);
            assert_eq!(map.reserve_shorts(), 0, "batch {batch}: an owned draw found nothing");
        }
        map.check_invariants();
        assert_eq!(map.len(), live.len() as u64);
        assert!(tight > 0, "VACUOUS: no one-insert batch drew its whole internal need");
    }

    /// What a tree holds, its tables of chunks apart: their chunks and rooms,
    /// in the order a bracket grows them, the heap's, the leaves', the
    /// internals'.
    fn held<S: KeyScheme>(map: &OrderedMap<S, 8>) -> (OrderedMapMemory, [Table; 3]) {
        let (mut memory, chunks) = (map.memory(), map.chunk_counts());
        let heap: u64 = (0..chunks.heap).map(|chunk| 4_096 << (chunk / 8).min(8)).sum();
        let heap = heap + if map.heap.has_heads() { 1_024 } else { 0 };
        let leaves = capacity(chunks.leaves) * size_of::<Leaf<S, 8>>() as u64;
        let internals = capacity(chunks.internals) * size_of::<Internal<S, 8>>() as u64;
        let table = |chunks, bytes: u64, header: u64| {
            assert_eq!(bytes % header, 0, "a table holds whole headers");
            Table { chunks, room: (bytes / header) as u32 }
        };
        let tables = [
            table(chunks.heap, memory.heap_bytes - heap, 40),
            table(chunks.leaves, memory.leaf_bytes - leaves, 24),
            table(chunks.internals, memory.internal_bytes - internals, 24),
        ];
        (memory.heap_bytes, memory.leaf_bytes, memory.internal_bytes) = (heap, leaves, internals);
        (memory, tables)
    }

    /// What an undone bracket leaves of a tree that held `before` and `grown`
    /// while it stood: all as it was, but that a table it made larger keeps
    /// the room of that one growth.
    fn undone(
        before: (OrderedMapMemory, [Table; 3]),
        grown: (OrderedMapMemory, [Table; 3]),
    ) -> (OrderedMapMemory, [Table; 3]) {
        let mut tables = before.1;
        for (table, grown) in tables.iter_mut().zip(grown.1) {
            let chunks = table.chunks;
            table.grow(grown.chunks - chunks, None).expect("none is refused");
            assert_eq!(*table, grown, "one growth for the need");
            table.chunks = chunks;
        }
        (before.0, tables)
    }

    /// I3 across admits: a later admit's share is given back alone, so the
    /// reservation is as that admit found it, and a close that keeps nothing
    /// leaves the tree with what it held before the bracket, heads included
    /// and one growth's room of each table beside.
    #[test]
    fn a_refused_admit_gives_back_its_own_share_alone() {
        let mut issuer = InstanceIssuer::new();
        let mut map: OrderedMap<VarKey, 8> = OrderedMap::new(issuer.mint());
        let empty = held(&map);
        assert!(map.reserve(NonZeroU32::MIN).expect("granted") > 0, "an empty tree takes chunks");
        let first = held(&map);
        let second = NonZeroU32::new(400).expect("nonzero");
        assert!(map.reserve(second).expect("granted") > 0, "VACUOUS: the second share took none");
        let both = held(&map);
        map.undo();
        let left = undone(first, both);
        let grew = left.1.iter().zip(first.1).filter(|(left, first)| left.room > first.room);
        assert_eq!(grew.count(), 3, "VACUOUS: a table did not grow");
        assert_eq!(held(&map), left, "the second admit's share is back");
        let need = match &map.share {
            Share::Held(held) => Some(held.need),
            Share::Unshared | Share::Owned { .. } => None,
        };
        assert_eq!(need, Some(Reservation::need(1, 0, false)), "the first need stands");
        map.close(Keep::Nothing);
        let rooms = left.1.map(|table| Table { chunks: 0, ..table });
        assert_eq!(held(&map), (empty.0, rooms), "the bracket's chunks and heads are back");
        assert!(!map.has_share());
    }

    /// The same bracket refused a hundred times, by its last pool: the pools
    /// before it make one table each, at the first, and hold no more after.
    #[test]
    fn a_refused_bracket_grows_a_table_once() {
        refused_a_hundred_times::<Fixed8>();
        refused_a_hundred_times::<VarKey>();
    }

    fn refused_a_hundred_times<S: KeyScheme>() {
        let mut issuer = InstanceIssuer::new();
        let mut map: OrderedMap<S, 8> = OrderedMap::new(issuer.mint());
        let many = NonZeroU32::new(400).expect("nonzero");
        // The heap takes its heads, a table and its chunks, the leaves a table
        // and theirs; the internals' table is refused.
        let table_and = |chunks| Table::default().grow(chunks, None).expect("none is refused");
        let leaves = (1..).find(|chunks| capacity(*chunks) >= 400).expect("enough");
        let blocks = |chunks: u32| (0..chunks).map(|chunk| 4 << (chunk / 8)).sum::<u32>();
        let heap = (1..).find(|chunks| blocks(*chunks) >= 400).expect("enough");
        let before = if S::FIXED { 0 } else { 1 + table_and(heap) };
        let calls = before + table_and(leaves);
        let tables_made = 1 + u64::from(!S::FIXED);
        let mut left = None;
        for attempt in 0..100u64 {
            // The rooms are there from the second attempt on: a call a table
            // fewer.
            let nth = calls + 1 - if attempt > 0 { tables_made } else { 0 };
            fault::arm(crate::fault::IDX_BACKING_REFUSE, fault::FaultSpec::Nth(nth));
            assert_eq!(map.reserve(many), Err(OrderedMapError::NoMemory), "attempt {attempt}");
            fault::disarm(crate::fault::IDX_BACKING_REFUSE);
            assert!(!map.has_share());
            let (memory, tables) = held(&map);
            assert_eq!((memory.total_bytes(), memory.slack_bytes), (0, 0), "a chunk is kept");
            assert_eq!(tables[0].room > 0, !S::FIXED, "VACUOUS: the heap's table never grew");
            assert!(tables[1].room > 0, "VACUOUS: the leaves' table never grew");
            assert_eq!(tables[2], Table::default(), "the pool that refused is as it was");
            assert_eq!(*left.get_or_insert(tables), tables, "attempt {attempt} grew a table");
        }
        assert!(map.reserve(many).expect("the next one is granted") > 0);
    }

    /// The skip and what a refusal puts back (ADR-0227 D5, I15, I18): an
    /// unshared tree whose need it owns is `Owned` and takes nothing; a
    /// refusal of the admit that made it leaves it `Unshared`; a later admit
    /// past what it owns holds tier 1 from `Owned`, and that admit's refusal
    /// gives back what it took and restores `Owned` with its epoch; the
    /// close of an `Owned` share gives nothing back.
    #[test]
    fn a_skipped_share_takes_nothing_and_a_refusal_puts_it_back() {
        let mut issuer = InstanceIssuer::new();
        let mut map: OrderedMap<Fixed8, 8> = OrderedMap::new(issuer.mint());
        let one = TreeStage { ins: NonZeroU32::MIN };
        assert!(matches!(map.reserve_stage(one), Ok(Taken::Held { chunks }) if chunks > 0));
        map.close(Keep::Spare);
        let standing = held(&map);
        assert_eq!(map.reserve_stage(one), Ok(Taken::Skipped), "a standing chunk owns one");
        assert!(matches!(map.share, Share::Owned { epoch: 0 }), "{:?}", map.share);
        assert_eq!(held(&map), standing, "the skip takes nothing");
        map.undo();
        assert!(matches!(map.share, Share::Unshared), "a refused skip is unshared");
        assert_eq!(map.reserve_stage(one), Ok(Taken::Skipped));
        assert_eq!(map.reserve_stage(one), Ok(Taken::Kept), "one insert still fits");
        let many = TreeStage { ins: NonZeroU32::new(400).expect("nonzero") };
        assert!(matches!(map.reserve_stage(many), Ok(Taken::Held { chunks }) if chunks > 0));
        assert!(map.share_current(), "nothing changed the tree");
        let taken = held(&map);
        map.undo();
        assert!(matches!(map.share, Share::Owned { epoch: 0 }), "{:?}", map.share);
        assert_eq!(held(&map), undone(standing, taken), "the refused hold gave back what it took");
        assert_eq!(map.insert(&key_of::<Fixed8>(7), pk(7)), Ok(true), "owned");
        assert!(!map.share_current(), "an insert moves the epoch past the share's");
        map.close(Keep::Spare);
        assert!(!map.has_share(), "the close leaves the tree unshared");
        assert_eq!(map.reserve_shorts(), 0, "the draw under the skip found its slot owned");
    }

    /// The id test precedes the tier (ADR-0227 D5's limits row): a tree whose
    /// standing chunk owns a one-entry need, one pool's limit under the 17 ids
    /// a path charges, answers `NodeLimit` and stays unshared, by either call;
    /// at one id more it skips.
    #[test]
    fn the_id_test_refuses_before_the_skip() {
        let mut issuer = InstanceIssuer::new();
        let mut map: OrderedMap<Fixed8, 8> = OrderedMap::new(issuer.mint());
        let one = TreeStage { ins: NonZeroU32::MIN };
        assert!(matches!(map.reserve_stage(one), Ok(Taken::Held { .. })));
        map.close(Keep::Spare);
        assert_eq!(map.reserve_stage(one), Ok(Taken::Skipped), "VACUOUS: no standing chunk");
        map.undo();
        let path = MAX_HEIGHT as u32 + 1;
        let (leaves, internals) = (map.leaves.issued() + path, map.internals.issued() + path);
        for (leaf_ids, internal_ids) in [(leaves, internals + 1), (leaves + 1, internals)] {
            map.leaves.set_id_limit(leaf_ids);
            map.internals.set_id_limit(internal_ids);
            assert_eq!(map.reserve_stage(one), Err(OrderedMapError::NodeLimit), "the id test");
            assert_eq!(map.reserve(one.ins), Err(OrderedMapError::NodeLimit), "the walk's call");
            assert!(matches!(map.share, Share::Unshared), "{:?}", map.share);
        }
        map.leaves.set_id_limit(leaves + 1);
        map.internals.set_id_limit(internals + 1);
        assert_eq!(map.reserve_stage(one), Ok(Taken::Skipped), "the path's ids fit both pools");
    }

    /// The relax (I6): a held share's need falls to nothing and a refusal
    /// restores it, so the draws that follow stay under it (I5, at the close);
    /// a skipped share holds nothing to relax and stands. A held share whose
    /// tree changed is no more current than a skipped one (I16).
    #[test]
    fn a_relaxed_need_comes_back_with_the_refusal() {
        let mut issuer = InstanceIssuer::new();
        let mut map: OrderedMap<Fixed8, 8> = OrderedMap::new(issuer.mint());
        assert!(!map.relax(), "no share");
        let one = TreeStage { ins: NonZeroU32::MIN };
        assert!(matches!(map.reserve_stage(one), Ok(Taken::Held { .. })));
        let held = map.memory();
        assert!(map.relax(), "a held share relaxes");
        map.undo();
        assert_eq!(map.memory(), held, "a relax takes and gives nothing");
        assert!(map.has_share() && map.share_current(), "{:?}", map.share);
        assert_eq!(map.insert(&key_of::<Fixed8>(7), pk(7)), Ok(true), "owned");
        assert!(!map.share_current(), "an insert moves the epoch past the share's");
        map.close(Keep::Spare);
        assert_eq!(map.reserve_stage(one), Ok(Taken::Skipped), "VACUOUS: no standing chunk");
        assert!(!map.relax(), "a skipped share is not the admit's to undo");
        assert!(map.has_share(), "{:?}", map.share);
        map.close(Keep::Spare);
        assert_eq!(map.reserve_shorts(), 0, "a draw found nothing owned");
    }

    /// One admit on both trees: a skip exactly where the hold takes no chunk,
    /// and it changes nothing. Answers what the tree took, and which pools the
    /// twin's hold grew.
    fn admit_both<S: KeyScheme>(
        map: &mut OrderedMap<S, 8>,
        twin: &mut OrderedMap<S, 8>,
        ins: NonZeroU32,
        batch: u32,
    ) -> (Taken, [bool; 3]) {
        let (before, was) = (twin.chunk_counts(), map.memory());
        let shared = matches!(map.share, Share::Held(_));
        let taken = map.reserve_stage(TreeStage { ins }).expect("granted");
        let chunks = twin.reserve(ins).expect("granted");
        if let Taken::Held { chunks: own } = taken {
            assert_eq!(own, chunks, "batch {batch}: the same shortfall");
            assert!(shared || own > 0, "batch {batch}: held for nothing");
        } else {
            assert_eq!(chunks, 0, "batch {batch}: a skip of a need not owned");
            assert_eq!(map.memory(), was, "batch {batch}: a skip takes nothing");
        }
        let after = twin.chunk_counts();
        let grew = [
            after.leaves > before.leaves,
            after.internals > before.internals,
            after.heap > before.heap,
        ];
        (taken, grew)
    }

    /// The skip is a hold that takes nothing, and no other (I12, I15): two
    /// trees of one history, one at the admit's tier choice, one always held.
    /// Each batch, its second admit refused one time in four, skips on the
    /// first exactly where the second takes no chunk; both then own the same
    /// memory, before and after the close, and no draw finds nothing owned.
    /// The witness: each pool alone made some batch hold.
    fn the_skip_is_a_hold_that_takes_nothing<S: KeyScheme>(seed: u64, batches: u32) {
        let mut issuer = InstanceIssuer::new();
        let mut map: OrderedMap<S, 8> = OrderedMap::new(issuer.mint());
        let mut twin: OrderedMap<S, 8> = OrderedMap::new(issuer.mint());
        let (mut rng, mut live) = (Mix(seed), BTreeSet::new());
        let (mut skipped, mut kept, mut alone) = (0u32, 0u32, [0u32; 3]);
        for batch in 0..batches {
            let whole = 1 + rng.below(4) as u32;
            let fresh: BTreeSet<u64> = (0..whole).map(|_| rng.next() >> 40).collect();
            let fresh: Vec<u64> = fresh.into_iter().filter(|id| !live.contains(id)).collect();
            let Some(ins) = NonZeroU32::new(fresh.len() as u32) else { continue };
            for admit in [NonZeroU32::MIN, ins] {
                let (taken, grew) = admit_both(&mut map, &mut twin, admit, batch);
                skipped += u32::from(taken == Taken::Skipped);
                kept += u32::from(taken == Taken::Kept);
                if let [true, false, false] | [false, true, false] | [false, false, true] = grew {
                    alone.iter_mut().zip(grew).for_each(|(n, grew)| *n += u32::from(grew));
                }
                if rng.below(4) == 0 {
                    // Refused past the trees' share, and admitted again.
                    if taken != Taken::Kept {
                        map.undo();
                    }
                    twin.undo();
                    assert_eq!(map.memory(), twin.memory(), "batch {batch}: a refusal");
                    admit_both(&mut map, &mut twin, admit, batch);
                }
                assert_eq!(map.memory(), twin.memory(), "batch {batch}: an admit");
                assert!(map.has_share(), "batch {batch}: the close must reach it");
            }
            for id in fresh {
                for tree in [&mut map, &mut twin] {
                    assert_eq!(tree.insert(&key_of::<S>(id), pk(id)), Ok(true), "batch {batch}");
                }
                live.insert(id);
            }
            if rng.below(3) == 0
                && let Some(id) = live.range(rng.next() >> 40..).next().copied()
            {
                for tree in [&mut map, &mut twin] {
                    assert!(tree.remove(&key_of::<S>(id), &view(id)), "batch {batch}");
                }
                live.remove(&id);
            }
            for tree in [&mut map, &mut twin] {
                tree.close(Keep::Spare);
                assert_eq!(tree.reserve_shorts(), 0, "batch {batch}: a draw found nothing owned");
                assert!(!tree.has_share(), "batch {batch}: a share outlived its bracket");
                if batch % 7 == 0 {
                    tree.trim_step(u32::MAX, 0);
                }
            }
            assert_eq!(map.memory(), twin.memory(), "batch {batch}: the close");
        }
        map.check_invariants();
        assert!(skipped > 0 && kept > 0, "VACUOUS: skipped {skipped}, kept {kept}");
        let pools = if S::FIXED { 2 } else { 3 };
        assert!(alone[..pools].iter().all(|held| *held > 0), "VACUOUS: alone short {alone:?}");
    }

    #[test]
    fn the_skip_is_exact_over_every_pool() {
        for seed in 1..=2 {
            the_skip_is_a_hold_that_takes_nothing::<Fixed8>(seed, 4_000);
            the_skip_is_a_hold_that_takes_nothing::<VarKey>(seed, 4_000);
        }
    }

    #[test]
    fn the_need_covers_every_batch_on_a_full_right_edge() {
        for seed in 1..=2 {
            the_need_covers::<Fixed8>(seed, 1_200);
            the_need_covers::<VarKey>(seed, 1_200);
        }
    }

    /// The same at the scale the bound is claimed for: 10⁶ diffs, 417 seeds
    /// past the default's two, 1,200 batches each, both schemes. A seed's
    /// tree is fresh: the edge fill grows a tree by a level each time, so one
    /// long run would measure the fill, not the diffs.
    #[test]
    #[ignore = "10⁶ diffs, minutes in a debug build: run once a slice, by name"]
    fn the_need_covers_a_million_batches() {
        for seed in 3..=419 {
            the_need_covers::<Fixed8>(seed, 1_200);
            the_need_covers::<VarKey>(seed, 1_200);
        }
    }
}
