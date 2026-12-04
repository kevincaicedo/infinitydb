//! The tree's check of itself: what its nodes, its separators and its heap
//! must agree on. It reads the structure and no operation's code, so a fault
//! in one shows here and not only as a wrong answer later.

use core::cmp::Ordering;

use super::{KeyScheme, MAX_HEIGHT, NONE, OrderedMap, PREFIX_BYTES, Pair, read_sep, read_slot};

/// What [`OrderedMap::validate`] found wrong, and the node it read it in.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OrderedMapInvalid {
    /// The leaf chain is not the tree's leaves from left to right.
    Chain(u32),
    /// A node holds no entry, or too few for its place, or too many.
    Occupancy(u32),
    /// Two pairs of the leaf, or of it and the one before, are out of order.
    Order(u32),
    /// The separator on the leaf's left is not above the pairs before it, or
    /// is above the leaf's first.
    Fence(u32),
    /// That separator reads a block, and not the leaf's first entry's.
    View(u32),
    /// An entry's block is not a live block of its length.
    Block(u32),
    /// The tree's length, or a pool's live nodes, is not what the walk read.
    Count,
    /// The heap's blocks and bytes are not the entries', or its own walk of
    /// its tags and lists found a fault.
    Heap,
}

/// What a walk has read, and where it is.
struct Walk<S: KeyScheme> {
    path: [(u32, u16); MAX_HEIGHT],
    /// The last leaf read and its last pair.
    last: Option<(u32, Pair<S>)>,
    leaves: u32,
    internals: u32,
    entries: u64,
    blocks: u32,
    suffix_bytes: u64,
}

impl<S: KeyScheme, const F: usize> OrderedMap<S, F> {
    /// Reads every node from left to right: the leaf chain, the order of the
    /// pairs, each separator against the leaves beside it, and that one that
    /// reads a block reads the block of the first entry on its right; then
    /// the counts, and the heap's blocks against the entries'. O(entries and
    /// blocks), allocates nothing.
    ///
    /// # Errors
    /// The first fault it reads.
    pub fn validate(&self) -> Result<(), OrderedMapInvalid> {
        let mut walk = Walk {
            path: [(NONE, 0u16); MAX_HEIGHT],
            last: None,
            leaves: 0,
            internals: 0,
            entries: 0,
            blocks: 0,
            suffix_bytes: 0,
        };
        let mut under = (self.root != NONE).then_some((self.root, 0));
        while let Some((node, level)) = under {
            let leaf = self.walk_down(node, level, &mut walk)?;
            self.walk_leaf(leaf, &mut walk)?;
            under = self.walk_up(&mut walk);
        }
        if let Some((leaf, _)) = walk.last
            && self.leaves.get(leaf).next != NONE
        {
            return Err(OrderedMapInvalid::Chain(leaf));
        }
        let nodes = (self.leaves.live(), self.internals.live());
        if walk.entries != self.len || (walk.leaves, walk.internals) != nodes {
            return Err(OrderedMapInvalid::Count);
        }
        let accounted = self.heap.accounts_for(walk.blocks, walk.suffix_bytes);
        if !accounted || self.heap.walk().is_err() {
            return Err(OrderedMapInvalid::Heap);
        }
        Ok(())
    }

    /// The leftmost leaf under `node`, its path recorded from `level` down.
    fn walk_down(
        &self,
        mut node: u32,
        level: usize,
        walk: &mut Walk<S>,
    ) -> Result<u32, OrderedMapInvalid> {
        for at in level..self.height as usize {
            let internal = self.internals.get(node);
            let floor = if node == self.root { 1 } else { Self::SEP_MIN };
            if !(floor..=Self::SEP_MAX).contains(&(internal.count as usize)) {
                return Err(OrderedMapInvalid::Occupancy(node));
            }
            walk.internals += 1;
            walk.path[at] = (node, 0);
            node = internal.children[0];
        }
        Ok(node)
    }

    /// The next subtree to the right, and the level it is under.
    fn walk_up(&self, walk: &mut Walk<S>) -> Option<(u32, usize)> {
        for level in (0..self.height as usize).rev() {
            let (node, child) = walk.path[level];
            let internal = self.internals.get(node);
            if child < internal.count {
                walk.path[level].1 += 1;
                return Some((internal.children[child as usize + 1], level + 1));
            }
        }
        None
    }

    fn walk_leaf(&self, id: u32, walk: &mut Walk<S>) -> Result<(), OrderedMapInvalid> {
        let leaf = self.leaves.get(id);
        if walk.last.is_some_and(|(before, _)| self.leaves.get(before).next != id) {
            return Err(OrderedMapInvalid::Chain(id));
        }
        // The rightmost split leaves the last leaf with as little as one.
        let floor = if self.height == 0 || leaf.next == NONE { 1 } else { Self::LEAF_MIN };
        if !(floor..=F).contains(&(leaf.count as usize)) {
            return Err(OrderedMapInvalid::Occupancy(id));
        }
        let before = walk.last.map(|(_, pair)| pair);
        let mut last = before;
        for slot in 0..leaf.count as usize {
            let pair = read_slot(leaf, slot);
            if let Some(addr) = Self::block(&pair.1) {
                let suffix_len = usize::from(S::meta_len(pair.1)) - PREFIX_BYTES;
                if !self.heap.holds(addr, suffix_len) {
                    return Err(OrderedMapInvalid::Block(id));
                }
                walk.blocks += 1;
                walk.suffix_bytes += suffix_len as u64;
            }
            if last.is_some_and(|last| self.order(&last, &pair) != Ordering::Less) {
                return Err(OrderedMapInvalid::Order(id));
            }
            last = Some(pair);
        }
        self.walk_sep(id, before, &read_slot(leaf, 0), walk)?;
        walk.entries += u64::from(leaf.count);
        walk.leaves += 1;
        walk.last = last.map(|pair| (id, pair));
        Ok(())
    }

    /// The separator on leaf `id`'s left: after `before`, the last pair of
    /// the leaf before, and not after `first`. Each is on one leaf's left,
    /// so the leaves read them all.
    fn walk_sep(
        &self,
        id: u32,
        before: Option<Pair<S>>,
        first: &Pair<S>,
        walk: &Walk<S>,
    ) -> Result<(), OrderedMapInvalid> {
        let sep = self.left_sep(&walk.path);
        let sep = sep.map(|(node, at)| read_sep(self.internals.get(node), at));
        let (Some(before), Some(sep)) = (before, sep) else {
            return match before.is_none() && sep.is_none() {
                true => Ok(()),
                false => Err(OrderedMapInvalid::Chain(id)),
            };
        };
        // Its bytes are there to compare only when its view is.
        let view = Self::block(&sep.1);
        if view.is_some() && view != Self::block(&first.1) {
            return Err(OrderedMapInvalid::View(id));
        }
        let parts = self.order(&before, &sep) == Ordering::Less
            && self.order(&sep, first) != Ordering::Greater;
        if parts { Ok(()) } else { Err(OrderedMapInvalid::Fence(id)) }
    }

    fn order(&self, a: &Pair<S>, b: &Pair<S>) -> Ordering {
        self.cmp_pair(a.0, &a.1, a.2, &self.probe_of(b), b.2)
    }
}

#[cfg(test)]
mod tests {
    use super::{OrderedMapInvalid, read_slot};
    use crate::instance::tests::stamp;
    use crate::ordered::tests::{ALLOC, VarMap8, leaf_counts, pk, view};
    use crate::ordered::{MAX_HEIGHT, NONE, OrderedMap, Pair, VarKey, make_probe};
    use std::collections::BTreeSet;

    type Entry = (Vec<u8>, u64);

    /// The two rules of a separator on byte strings, written apart from the
    /// tree's: the cut between two keys, and the re-point at a new first.
    fn model_cut(left: &Entry, right: &Entry) -> Entry {
        if left.0 == right.0 {
            return right.clone();
        }
        let shared = left.0.iter().zip(&right.0).take_while(|(a, b)| a == b).count();
        (right.0[..shared + 1].to_vec(), 0)
    }

    fn model_repoint(sep: &Entry, first: &Entry) -> Entry {
        let key = first.0[..sep.0.len().min(first.0.len())].to_vec();
        let kept_ref = if key == sep.0 { sep.1 } else { 0 };
        (key, kept_ref)
    }

    fn bytes_of(map: &VarMap8, pair: &Pair<VarKey>) -> Entry {
        let head = usize::from(pair.1.len).min(8);
        let mut key = pair.0.to_be_bytes()[..head].to_vec();
        key.extend_from_slice(map.suffix(&pair.1));
        (key, pair.2)
    }

    /// Keys of one run around the 8 bytes of a prefix word and the 12 a node
    /// holds, and a tail of up to two bytes that may be zero.
    fn keys() -> BTreeSet<Vec<u8>> {
        let mut tails = vec![Vec::new()];
        tails.extend((0..3u8).map(|a| vec![a]));
        tails.extend((0..9u8).map(|ab| vec![ab / 3, ab % 3]));
        let runs = [0usize, 1, 6, 7, 8, 10, 11, 12, 13];
        let keyed = |run| tails.iter().map(move |tail| [vec![1u8; run], tail.clone()].concat());
        runs.into_iter().flat_map(keyed).collect()
    }

    #[test]
    fn every_cut_and_repoint_parts_its_keys() {
        let mut map = VarMap8::new(stamp());
        let mut pairs: Vec<(Entry, Pair<VarKey>)> = Vec::new();
        for key in keys() {
            let probe = make_probe::<VarKey>(&key);
            for entry_ref in [0, 1] {
                let meta = map.store_meta(&probe).expect("a block");
                pairs.push(((key.clone(), entry_ref), (probe.prefix, meta, entry_ref)));
            }
        }
        let (mut viewed, mut dropped, mut inline) = (0u32, 0u32, 0u32);
        for (l, (left, left_pair)) in pairs.iter().enumerate() {
            for (o, (old, old_pair)) in pairs.iter().enumerate().skip(l + 1) {
                let sep_pair = map.sep_between(left_pair, old_pair);
                let sep = bytes_of(&map, &sep_pair);
                assert!(left < &sep && &sep <= old, "the cut {sep:?} of {left:?}, {old:?}");
                assert_eq!(sep, model_cut(left, old), "the shortest of {left:?}, {old:?}");
                let held = VarMap8::block(&sep_pair.1);
                assert!(held.is_none() || held == VarMap8::block(&old_pair.1), "{sep:?} views");
                viewed += u32::from(held.is_some());
                inline += u32::from((9..=12).contains(&sep.0.len()));
                for (n, (new, new_pair)) in pairs.iter().enumerate().skip(l + 1) {
                    // Removed: a later first. Inserted in front: one between.
                    if n == o || (n < o && new < &sep) {
                        continue;
                    }
                    let moved_pair = map.repointed(&sep_pair, new_pair);
                    let moved = bytes_of(&map, &moved_pair);
                    let parts = left < &moved && &moved <= new;
                    assert!(parts, "{sep:?} re-pointed at {new:?} is {moved:?}, after {left:?}");
                    assert_eq!(moved, model_repoint(&sep, new), "re-pointed at {new:?}");
                    assert!(n > o || moved == sep, "{new:?} in front of {old:?} moved {sep:?}");
                    let view = VarMap8::block(&moved_pair.1);
                    assert!(view.is_none() || view == VarMap8::block(&new_pair.1));
                    dropped += u32::from(held.is_some() && view.is_none());
                }
            }
        }
        assert!(viewed > 0 && dropped > 0 && inline > 0, "VACUOUS");
    }

    /// A tree, the pairs it must hold, and what its separators were.
    struct Shadow {
        map: VarMap8,
        pairs: BTreeSet<Entry>,
        viewed: u32,
        with_ref: u32,
        inline: u32,
        height_max: u16,
    }

    impl Shadow {
        fn new() -> Shadow {
            let (map, pairs) = (VarMap8::new(stamp()), BTreeSet::new());
            Shadow { map, pairs, viewed: 0, with_ref: 0, inline: 0, height_max: 0 }
        }

        /// Leaves of eight and a last one of the rest: the rightmost split.
        fn filled(pairs: &[Entry]) -> Shadow {
            let mut shadow = Shadow::new();
            for (key, entry_ref) in pairs {
                shadow.map.append(key, pk(*entry_ref)).expect("ascending");
                shadow.pairs.insert((key.clone(), *entry_ref));
            }
            shadow.check();
            shadow
        }

        fn check(&self) {
            assert_eq!(self.map.validate(), Ok(()), "after {} pairs", self.pairs.len());
        }

        /// Every pair is where a descent looks for it, and no other is.
        fn check_found(&self) {
            for (key, entry_ref) in &self.pairs {
                assert!(self.map.contains(key, pk(*entry_ref)), "a descent missed {key:?}");
                assert!(!self.map.contains(key, pk(*entry_ref + 1_000_000)));
            }
        }

        fn insert(&mut self, key: &[u8], entry_ref: u64) {
            let inserted = self.map.insert(key, pk(entry_ref)).expect("a block");
            assert_eq!(inserted, self.pairs.insert((key.to_vec(), entry_ref)));
            self.check();
        }

        fn remove(&mut self, key: &[u8], entry_ref: u64) {
            let calls = ALLOC.thread_allocations();
            let removed = self.map.remove(key, &view(entry_ref));
            assert_eq!(ALLOC.thread_allocations(), calls, "a removal called the allocator");
            assert_eq!(removed, self.pairs.remove(&(key.to_vec(), entry_ref)));
            self.check();
        }

        fn seps(&self) -> Vec<Pair<VarKey>> {
            let (mut nodes, mut seps) = (vec![(self.map.root, self.map.height)], Vec::new());
            while let Some((id, height)) = nodes.pop() {
                if height > 0 {
                    let (node, count) =
                        (self.map.internals.get(id), self.map.internals.get(id).count);
                    seps.extend((0..count as usize).map(|at| super::read_sep(node, at)));
                    nodes.extend(
                        node.children[..=count as usize].iter().map(|id| (*id, height - 1)),
                    );
                }
            }
            seps
        }

        fn path_of(&self, first: &Entry) -> ([(u32, u16); MAX_HEIGHT], u32) {
            let mut path = [(NONE, 0); MAX_HEIGHT];
            let leaf = self.map.descend(&make_probe::<VarKey>(&first.0), first.1, &mut path);
            (path, leaf)
        }

        /// Whether the separator before `first` is three levels above it.
        fn is_parted_at_the_root(&self, first: &Entry) -> bool {
            let sep = self.map.left_sep(&self.path_of(first).0);
            self.map.height == 3 && sep.is_some_and(|(node, _)| node == self.map.root)
        }

        fn observe(&mut self) {
            self.height_max = self.height_max.max(self.map.height);
            for sep in self.seps() {
                self.viewed += u32::from(VarMap8::block(&sep.1).is_some());
                self.with_ref += u32::from(sep.2 != 0);
                self.inline += u32::from((9..=12).contains(&{ sep.1.len }));
            }
        }

        /// The first pair of each leaf but the leftmost, which the separator
        /// on its left reads.
        fn firsts(&self) -> Vec<Entry> {
            let (counts, mut at) = (leaf_counts(&self.map), 0);
            let pairs: Vec<&Entry> = self.pairs.iter().collect();
            let mut firsts = Vec::new();
            for count in counts {
                firsts.push(pairs[at].clone());
                at += count;
            }
            firsts.split_off(1)
        }
    }

    /// Ascending pairs whose separators differ: keys that part past what a
    /// node holds, one key under five documents, keys that start the next,
    /// and keys of 12 bytes and 20 in turn. A hole is left before each.
    fn corpora(n: u64) -> Vec<Vec<Entry>> {
        let run = [7u8; 10];
        let of = |i: u64, tail: &[u8]| [&run[..], &(i as u16 * 2 + 1).to_be_bytes(), tail].concat();
        let own = (0..n).map(|i| ([&run[..], &[9; 4], &of(i, &[9; 8])].concat(), i)).collect();
        let documents = (0..n).map(|i| (of(i / 5, &[9; 8]), 2 * i + 1)).collect();
        let starts = (0..n).map(|i| (of(i / 4, &vec![9; 2 * (i % 4) as usize]), i)).collect();
        let lengths = (0..n).map(|i| (of(i, &vec![9; 8 * (i % 2) as usize]), i)).collect();
        vec![own, documents, starts, lengths]
    }

    /// A pair at or above the separator before `first` and below `first`.
    fn in_front(shadow: &Shadow, first: &Entry) -> Entry {
        let before = shadow.pairs.range(..first).next_back().expect("a pair before");
        let sep = model_cut(before, first);
        if sep == *first { (first.0.clone(), first.1 - 1) } else { sep }
    }

    // A separator up to three levels up, over every leaf: a new first entry
    // with room in the leaf, and in a full one, which splits (and at a full
    // parent splits that, so `path`'s separators move).
    #[test]
    fn an_insert_in_front_repoints_the_separator() {
        for corpus in corpora(580) {
            let leaves = Shadow::filled(&corpus).firsts();
            let mut root_seps = 0;
            for (leaf, first) in leaves.iter().enumerate() {
                for room in [false, true] {
                    let mut shadow = Shadow::filled(&corpus);
                    let front = in_front(&shadow, first);
                    root_seps += u32::from(shadow.is_parted_at_the_root(first));
                    if room && let Some(next) = leaves.get(leaf + 1) {
                        let last = shadow.pairs.range(..next).next_back().cloned().expect("a pair");
                        shadow.remove(&last.0, last.1);
                    }
                    shadow.insert(&front.0, front.1);
                    shadow.remove(&first.0, first.1);
                    shadow.remove(&front.0, front.1);
                    shadow.check_found();
                }
            }
            assert!(root_seps > 0, "VACUOUS");
        }
    }

    // The same where the leaf and its parent are both full: the split moves
    // separators of the path, after the re-point.
    #[test]
    fn an_insert_in_front_at_a_full_parent_repoints_first() {
        let corpus = &corpora(150)[0];
        for first in Shadow::filled(corpus).firsts() {
            let mut shadow = Shadow::filled(corpus);
            let mut step = 0u16;
            let (parent, height) = loop {
                let (path, leaf) = shadow.path_of(&first);
                let (parent, child) = path[shadow.map.height as usize - 1];
                let node = shadow.map.internals.get(parent);
                let full = (shadow.map.leaves.get(leaf).count, node.count);
                let sibling = node.children[(child as usize + 1) % (node.count as usize + 1)];
                let host = match full {
                    (8, 7) => break (parent, shadow.map.height),
                    (8, _) => sibling,
                    (_, _) => leaf,
                };
                let key = bytes_of(&shadow.map, &read_slot(shadow.map.leaves.get(host), 1)).0;
                shadow.insert(&[&key[..], &step.to_be_bytes()].concat(), 0);
                step += 1;
            };
            let front = in_front(&shadow, &first);
            shadow.insert(&front.0, front.1);
            let split = shadow.map.internals.get(parent).count < 7;
            assert!(split || shadow.map.height > height, "VACUOUS: no parent split");
            shadow.check_found();
        }
    }

    // The leaf's first entry again and again: each re-point, then the borrow
    // from the left and the merge that the leaf's minimum asks for.
    #[test]
    fn a_first_entry_removed_moves_its_separator() {
        for corpus in corpora(150) {
            let mut viewed = 0;
            for first in Shadow::filled(&corpus).firsts() {
                let mut shadow = Shadow::filled(&corpus);
                for _ in 0..14 {
                    let Some(next) = shadow.pairs.range(&first..).next().cloned() else { break };
                    shadow.remove(&next.0, next.1);
                    shadow.check_found();
                }
                shadow.observe();
                viewed += shadow.viewed;
            }
            assert!(viewed > 0 || corpus[0].0.len() == 12, "VACUOUS");
        }
    }

    // A full leaf between two others, split by an entry before each of its
    // own: the right half's separator is made from the entry that will be
    // last on its left, which may be the new one.
    #[test]
    fn a_split_at_every_slot_parts_its_halves() {
        for corpus in corpora(200) {
            for entry in corpus[40..64].iter() {
                let mut shadow = Shadow::filled(&corpus);
                let leaves = shadow.firsts().len();
                let front = in_front(&shadow, entry);
                shadow.insert(&front.0, front.1);
                assert_eq!(shadow.firsts().len(), leaves + 1, "VACUOUS: no split");
                shadow.check_found();
                let removed = shadow.pairs.range(..entry).next_back().cloned().expect("a pair");
                shadow.remove(&removed.0, removed.1);
                shadow.check_found();
            }
        }
    }

    // Every order takes a tree of three levels to none: borrows and merges
    // on either side, of leaves and of internals, and each root's collapse.
    #[test]
    fn a_drain_keeps_every_view() {
        for (nth, corpus) in corpora(580).into_iter().enumerate() {
            let mut shuffled = corpus.clone();
            shuffle(&mut shuffled, 0x5E9A + nth as u64);
            let descending = corpus.iter().rev().cloned().collect();
            let inward = (0..corpus.len() / 2).flat_map(|i| [i, corpus.len() - 1 - i]);
            let inward = inward.map(|i| corpus[i].clone()).collect();
            for order in [corpus.clone(), descending, shuffled, inward] {
                let mut shadow = Shadow::filled(&corpus);
                let mut heights = BTreeSet::new();
                for (nth, (key, entry_ref)) in order.iter().enumerate() {
                    shadow.remove(key, *entry_ref);
                    heights.insert(shadow.map.height);
                    if nth % 16 == 0 {
                        shadow.check_found();
                    }
                }
                assert_eq!((heights.len(), shadow.map.len()), (4, 0), "VACUOUS: {heights:?}");
                shadow.insert(&corpus[0].0, 1);
            }
        }
    }

    // The rightmost split leaves the last leaf with one entry. Removing it
    // empties the leaf under its parent: one borrow from a left sibling
    // above its minimum, or a merge into one at it.
    #[test]
    fn the_leaf_a_removal_empties_borrows_or_merges() {
        for corpus in corpora(25) {
            let mut shadow = Shadow::filled(&corpus);
            assert_eq!(leaf_counts(&shadow.map), [8, 8, 8, 1]);
            for lent in 1..=4 {
                let last = shadow.pairs.last().cloned().expect("a pair");
                shadow.remove(&last.0, last.1);
                assert_eq!(leaf_counts(&shadow.map), [8, 8, 8 - lent, 1], "one borrow");
            }
            let last = shadow.pairs.last().cloned().expect("a pair");
            shadow.remove(&last.0, last.1);
            assert_eq!(leaf_counts(&shadow.map), [8, 8, 4], "a merge");
            shadow.check_found();
        }
    }

    // A leaf under a parent that is not the rightmost keeps its minimum:
    // removals from the first leaf take it to the minimum, then each one
    // borrows from the right sibling while that one is above it, then the
    // two merge. `Shadow::remove` reads the floor in `validate` every step.
    #[test]
    fn no_leaf_but_the_rightmost_is_left_below_its_minimum() {
        for corpus in corpora(25) {
            let mut shadow = Shadow::filled(&corpus);
            let remove_first = |shadow: &mut Shadow| {
                let first = shadow.pairs.first().cloned().expect("a pair");
                shadow.remove(&first.0, first.1);
                leaf_counts(&shadow.map)
            };
            for left in (4..8).rev() {
                assert_eq!(remove_first(&mut shadow), [left, 8, 8, 1], "at or above the minimum");
            }
            for lent in 1..=4 {
                assert_eq!(
                    remove_first(&mut shadow),
                    [4, 8 - lent, 8, 1],
                    "a borrow from the right"
                );
            }
            assert_eq!(remove_first(&mut shadow), [7, 8, 1], "a merge");
            shadow.check_found();
        }
    }

    /// The model's directed rows: one key under twelve documents, keys one
    /// digit apart and far apart, in an order that puts new first entries
    /// into leaves; then every removal in a shuffled order.
    #[test]
    fn the_directed_rows_hold_after_every_step() {
        let digits = |key: u32| (0..16).rev().map(|at| (key >> (2 * at) & 3) as u8).collect();
        let mut script: Vec<(u32, u64)> = (0..12).map(|doc| (5, doc)).collect();
        script.extend((0..120u32).map(|step| ((step * 7) % 61, u64::from(step % 3))));
        script.extend([64, 65, 80, 256, 1024, 1025, 4096].map(|key| (key, 0)));
        let mut shadow = Shadow::new();
        for (key, doc) in script {
            let key: Vec<u8> = digits(key);
            shadow.insert(&key, doc);
            shadow.check_found();
            shadow.observe();
        }
        assert!(shadow.viewed > 0 && shadow.with_ref > 0 && shadow.height_max > 1, "VACUOUS");
        let mut held: Vec<Entry> = shadow.pairs.iter().cloned().collect();
        shuffle(&mut held, 0x5E9A_2A70);
        for (key, doc) in held {
            shadow.remove(&key, doc);
            shadow.check_found();
        }
    }

    #[test]
    fn a_storm_answers_as_its_shadow() {
        let keys: Vec<Vec<u8>> = keys().into_iter().collect();
        let mut shadow = Shadow::new();
        let mut seed = 0x0E1E_5EED;
        for step in 0..12_000u32 {
            let key = &keys[below(&mut seed, keys.len() as u64) as usize];
            let entry_ref = below(&mut seed, 6);
            // Waves, so the tree fills and empties.
            if below(&mut seed, 10) < if step / 1_500 % 2 == 0 { 7 } else { 3 } {
                shadow.insert(key, entry_ref);
            } else {
                shadow.remove(key, entry_ref);
            }
            if step % 64 == 0 {
                shadow.check_found();
                shadow.observe();
            }
        }
        assert!(shadow.viewed > 0 && shadow.with_ref > 0, "VACUOUS");
        assert!(shadow.inline > 0 && shadow.height_max > 1, "VACUOUS");
    }

    /// Bytes a heap holds past an entry's suffix that 40 B of overhead leave
    /// it, over the 26.54 B of nodes the measured row has.
    const HEAP_BYTES_PER_ENTRY_MAX: f64 = 13.46;

    // One length a fill is a heap's worst case: no smaller key uses what a
    // block leaves. A separator's block would be one more a leaf.
    #[test]
    fn one_length_holds_its_blocks_alone() {
        let rows = [13, 16, 21, 24, 29, 48, 56, 73, 137, 416, 521, 925, 957, 1017]
            .map(|len| (len, 0, 1))
            .into_iter()
            .chain([(137, 64, 1), (957, 256, 1), (1017, 1000, 1), (73, 0, 64), (1017, 0, 64)]);
        // The longest first: there a separator's block passes the bound.
        for (len, run, documents) in rows.rev() {
            let suffix_len = len - 8;
            let n = ((24 << 20) / suffix_len).min(40_000) as u64;
            let mut map: OrderedMap<VarKey> = OrderedMap::new(stamp());
            let (mut seed, mut key) = (len as u64, vec![b'r'; len]);
            for i in 0..n {
                let value = mix(i / documents).to_be_bytes();
                key[run..][..5].copy_from_slice(&value[..5]);
                map.insert(&key, pk(below(&mut seed, u64::MAX))).expect("a block");
            }
            // What further keys of this length could still be served from is
            // not held.
            let reserved = map.memory().heap_bytes;
            let draws = std::iter::from_fn(|| map.heap.alloc_owned(&vec![0; suffix_len]).ok());
            let draws: Vec<u32> = draws.collect();
            let block = (suffix_len + 4).next_multiple_of(8).max(16);
            let held = (reserved - (draws.len() * block) as u64) as f64 / map.len() as f64;
            let past = held - suffix_len as f64;
            assert!(
                past <= HEAP_BYTES_PER_ENTRY_MAX,
                "{past:.2} B an entry past its suffix: {len}-byte keys, {run} shared"
            );
            for addr in draws {
                assert_eq!(map.heap.release(addr, suffix_len), Ok(()));
            }
            assert_eq!(map.validate(), Ok(()), "{len}-byte keys");
        }
    }

    #[test]
    fn a_key_its_node_holds_takes_no_block() {
        let mut map: OrderedMap<VarKey> = OrderedMap::new(stamp());
        for i in 0..5_000u64 {
            let key = [&[1; 4][..], &mix(i).to_be_bytes()].concat();
            map.insert(&key[..9 + (i % 4) as usize], pk(i)).expect("no block");
        }
        assert_eq!((map.memory().heap_bytes, map.validate()), (0, Ok(())));
        map.insert(&[1; 13], pk(0)).expect("a block");
        assert!(map.memory().heap_bytes > 0, "VACUOUS");
    }

    // Each fault `validate` names, put in by hand: the check can go red.
    #[test]
    fn a_planted_fault_is_named() {
        let own = &corpora(40)[0];
        let planted = |plant: &dyn Fn(&mut VarMap8)| {
            let mut shadow = Shadow::filled(own);
            plant(&mut shadow.map);
            shadow.map.validate().expect_err("a planted fault")
        };
        let leaf = |map: &VarMap8, nth| map.internals.get(map.root).children[nth];
        let (first, second) = {
            let map = Shadow::filled(own).map;
            (leaf(&map, 0), leaf(&map, 1))
        };
        let root = Shadow::filled(own).map.root;
        let chain = planted(&|map| map.leaves.get_mut(first).next = first);
        assert_eq!(chain, OrderedMapInvalid::Chain(second));
        let short = planted(&|map| map.leaves.get_mut(second).count = 3);
        assert_eq!(short, OrderedMapInvalid::Occupancy(second));
        // Two levels: an internal node under the root has a floor of its own.
        let mut deep = Shadow::filled(&corpora(400)[0]).map;
        let under = deep.internals.get(deep.root).children[0];
        assert!(deep.height > 1, "VACUOUS: no internal node under the root");
        deep.internals.get_mut(under).count = VarMap8::SEP_MIN as u16 - 1;
        assert_eq!(deep.validate(), Err(OrderedMapInvalid::Occupancy(under)));
        let order = planted(&|map| map.leaves.get_mut(second).metas.swap(1, 2));
        assert_eq!(order, OrderedMapInvalid::Order(second));
        let view = planted(&|map| {
            let block = map.leaves.get(second).metas[1].word;
            map.internals.get_mut(root).metas[0].word = block;
        });
        assert_eq!(view, OrderedMapInvalid::View(second));
        let fence = planted(&|map| map.internals.get_mut(root).prefixes[0] += 1);
        assert_eq!(fence, OrderedMapInvalid::Fence(second));
        let len = planted(&|map| map.len += 1);
        assert_eq!(len, OrderedMapInvalid::Count);
        let leaked = planted(&|map| assert!(map.heap.alloc(&[0; 9]).is_ok()));
        assert_eq!(leaked, OrderedMapInvalid::Heap);
        let lost = planted(&|map| assert!(map.leaves.alloc(super::super::Leaf::new()).is_ok()));
        assert_eq!(lost, OrderedMapInvalid::Count);
        let freed = planted(&|map| {
            let meta = map.leaves.get(second).metas[2];
            map.free_meta(meta);
        });
        assert_eq!(freed, OrderedMapInvalid::Block(second));
    }

    fn mix(i: u64) -> u64 {
        (i + 1).wrapping_mul(0x9E37_79B9_7F4A_7C15)
    }

    fn below(seed: &mut u64, n: u64) -> u64 {
        *seed ^= *seed << 13;
        *seed ^= *seed >> 7;
        *seed ^= *seed << 17;
        *seed % n
    }

    fn shuffle<T>(items: &mut [T], mut seed: u64) {
        for i in (1..items.len()).rev() {
            items.swap(i, below(&mut seed, i as u64 + 1) as usize);
        }
    }
}
