//! A tree's share of a bracket's reservation (ADR-0139 D5, A1.2): what the
//! diff can draw, owned before the publication, drawn from while it is held,
//! and given back at its close but for one chunk a pool the next write needs.

use core::num::NonZeroU32;

use inf_foundation::fault;

use super::{Internal, KeyScheme, Leaf, MAX_HEIGHT, NONE, OrderedMap, OrderedMapError};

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
    /// ADR-0139 D5's need column, as code, for `ins` inserts into a tree of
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
    /// Owns, before the publication, what the bracket's `ins` inserts can
    /// draw (ADR-0139 D5): the node-id limit first, then the heap's blocks and
    /// its heads, the leaves and the internals, whole chunks at a time. A
    /// later admit of the same bracket calls it again with the bracket's new
    /// count, and only a shortfall is taken. Answers the chunks it took. A
    /// refusal returns every chunk, page and head this call took, and the
    /// reservation is as it was. A diff with no insert never calls it, so it
    /// is never refused for capacity (I6): its arm is [`relax`](Self::relax).
    ///
    /// # Errors
    /// `NodeLimit` when the id space cannot hold the batch, `HeapFull` when no
    /// chunk is left to name, `NoMemory` when the allocator refuses.
    pub fn reserve(&mut self, ins: NonZeroU32) -> Result<u32, OrderedMapError> {
        let ins = ins.get();
        // The batch itself can raise the height, so the limit charges each
        // insert its leaf and a full path at `MAX_HEIGHT` (D5's limits row).
        let ids = u64::from(ins) * (MAX_HEIGHT as u64 + 1);
        let fits = |issued: u32| u64::from(issued) + ids < u64::from(NONE);
        if !fits(self.leaves.issued()) || !fits(self.internals.issued()) {
            return Err(OrderedMapError::NodeLimit);
        }
        let need = Reservation::need(ins, self.height, S::FIXED);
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
        match &mut self.reservation {
            None => {
                let drawn = Need::default();
                self.reservation = Some(Reservation { need, before, heads, drawn, last: None });
            }
            Some(held) => {
                held.last = Some(Last { need: held.need, before, heads });
                held.need = need;
                held.heads |= heads;
            }
        }
        Ok(taken)
    }

    /// The bracket's inserts no longer reach this tree, since a later admit
    /// discarded the stage that had them: the held need falls to nothing.
    /// Nothing is acquired or given back, so nothing can refuse; an
    /// [`undo`](Self::undo) restores the need. A tree that holds no share is
    /// left as it is.
    pub fn relax(&mut self) {
        let before = self.chunk_counts();
        let Some(held) = &mut self.reservation else { return };
        held.last = Some(Last { need: held.need, before, heads: false });
        held.need = Need::default();
    }

    /// The last admit's refusal: what its call to [`reserve`](Self::reserve)
    /// took goes back, and the reservation is as that admit found it; none,
    /// when that admit made it.
    pub fn undo(&mut self) {
        let Some(held) = &mut self.reservation else { return };
        let Some(last) = held.last.take() else {
            self.close(Keep::Nothing);
            return;
        };
        held.need = last.need;
        held.heads &= !last.heads;
        self.give_back(last.before, last.heads);
    }

    /// Whether a bracket's share is held: what its close gives back.
    #[must_use]
    pub fn holds_reservation(&self) -> bool {
        self.reservation.is_some()
    }

    /// The reservation's close (ADR-0139 D5's release): its chunks no draw
    /// entered go back, but for one a pool when `keep` is `Spare` and the
    /// pool could not otherwise cover a one-entry need. Work: the chunks it
    /// took. A tree with no reservation is left as it is.
    pub fn close(&mut self, keep: Keep) {
        let Some(held) = self.reservation.take() else { return };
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

    /// A leaf slot: from what is owned while a reservation is held.
    pub(super) fn draw_leaf(&mut self, leaf: Leaf<S, F>) -> Result<u32, OrderedMapError> {
        match &mut self.reservation {
            None => self.leaves.alloc(leaf),
            Some(held) => {
                held.drawn.leaves += 1;
                self.leaves.alloc_reserved(leaf)
            }
        }
    }

    /// An internal slot: from what is owned while a reservation is held.
    pub(super) fn draw_internal(&mut self) -> Result<u32, OrderedMapError> {
        match &mut self.reservation {
            None => self.internals.alloc(Internal::new()),
            Some(held) => {
                held.drawn.internals += 1;
                self.internals.alloc_reserved(Internal::new())
            }
        }
    }

    /// A block for a suffix past the node's bytes: from what is owned while a
    /// reservation is held.
    pub(super) fn draw_block(&mut self, suffix: &[u8]) -> Result<u32, OrderedMapError> {
        match &mut self.reservation {
            None => self.heap.alloc(suffix),
            Some(held) => {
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

    use super::super::tests::{pk, view};
    use super::*;
    use crate::instance::InstanceIssuer;
    use crate::ordered::{Fixed8, VarKey};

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
            if let Some(held) = &map.reservation {
                tight += u32::from(held.drawn.internals == held.need.internals && inserts == 1);
            }
            map.close(Keep::Spare);
            assert_eq!(map.reserve_shorts(), 0, "batch {batch}: an owned draw found nothing");
        }
        map.check_invariants();
        assert_eq!(map.len(), live.len() as u64);
        assert!(tight > 0, "VACUOUS: no one-insert batch drew its whole internal need");
    }

    /// I3 across admits: a later admit's share is given back alone, so the
    /// reservation is as that admit found it, and a close that keeps nothing
    /// leaves the tree with what it held before the bracket, heads included.
    #[test]
    fn a_refused_admit_gives_back_its_own_share_alone() {
        let mut issuer = InstanceIssuer::new();
        let mut map: OrderedMap<VarKey, 8> = OrderedMap::new(issuer.mint());
        let empty = map.memory();
        assert!(map.reserve(NonZeroU32::MIN).expect("granted") > 0, "an empty tree takes chunks");
        let first = map.memory();
        let second = NonZeroU32::new(400).expect("nonzero");
        assert!(map.reserve(second).expect("granted") > 0, "VACUOUS: the second share took none");
        map.undo();
        assert_eq!(map.memory(), first, "the second admit's share is back");
        let need = map.reservation.as_ref().map(|held| held.need);
        assert_eq!(need, Some(Reservation::need(1, 0, false)), "the first need stands");
        map.close(Keep::Nothing);
        assert_eq!(map.memory(), empty, "the bracket's chunks and heads are back");
        assert!(map.reservation.is_none());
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
