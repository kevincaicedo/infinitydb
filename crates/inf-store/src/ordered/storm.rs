//! A whole tree against a set of its pairs and the allocator's own account,
//! while its three tables double, are refused, undone and cut: what no test
//! of one pool, or of a tree never refused, reads.

use core::num::NonZeroU32;
use std::collections::BTreeSet;

use inf_foundation::fault::{self, FaultSpec};

use super::pool::{Pool, PoolNode};
use super::reserve::Keep;
use super::table::capacity;
use super::tests::{ALLOC, pk, view};
use super::*;
use crate::instance::InstanceIssuer;

struct Rng(u64);

impl Rng {
    fn below(&mut self, bound: u64) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0 % bound
    }
}

/// What the storm reached; a count that reads zero is vacuous.
#[derive(Debug, Default)]
struct Reached {
    /// A table moved between two reads through one intact hint.
    hint_over_a_growth: u64,
    /// A table was cut between two reads through one intact hint.
    hint_over_a_cut: u64,
    refused_inserts: u64,
    refused_brackets: u64,
    undone: u64,
    emptied: u64,
    chunks: u32,
}

/// The tree, its pairs, what the allocator holds for it, and one cursor that
/// stands through all of it.
struct Pair<S: KeyScheme> {
    map: OrderedMap<S, 8>,
    pairs: BTreeSet<(Vec<u8>, u64)>,
    held_bytes: i64,
    issuer: InstanceIssuer,
    cursor: OrderedCursor,
    at: Option<(Vec<u8>, u64)>,
    reached: Reached,
}

/// Runs of one prefix, each length from none to 40 bytes past them, and the
/// empty and the longest key; `Fixed8` takes the id alone.
fn key_of<S: KeyScheme>(id: u64) -> Vec<u8> {
    if S::FIXED {
        return id.wrapping_mul(0x9E37_79B9_7F4A_7C15).to_be_bytes().to_vec();
    }
    match id {
        0 => Vec::new(),
        1 => vec![0xFF; ORDERED_KEY_MAX],
        2 => vec![0x00; ORDERED_KEY_MAX],
        _ => {
            let mut key = vec![0x5A; (id % 3 * 8) as usize];
            key.extend((id.wrapping_mul(0x9E37_79B9)).to_be_bytes());
            key.truncate(key.len() - (id % 5) as usize);
            key.extend(core::iter::repeat_n(0xA5, (id % 37) as usize));
            key
        }
    }
}

/// The slots of a pool's chunks that hold no live node, freed ones among them.
fn unused_bytes<T: PoolNode>(pool: &Pool<T>) -> u64 {
    (capacity(pool.chunks()) - u64::from(pool.live())) * size_of::<T>() as u64
}

impl<S: KeyScheme> Pair<S> {
    fn new() -> Self {
        let mut issuer = InstanceIssuer::new();
        Pair {
            map: OrderedMap::new(issuer.mint()),
            pairs: BTreeSet::new(),
            held_bytes: 0,
            issuer,
            cursor: OrderedCursor::from_start(),
            at: None,
            reached: Reached::default(),
        }
    }

    /// Runs `op` with the `fail_at`-th allocation refused; each byte it took
    /// or gave back is the tree's.
    fn on_map<R>(
        &mut self,
        fail_at: Option<u64>,
        op: impl FnOnce(&mut OrderedMap<S, 8>) -> R,
    ) -> R {
        if let Some(nth) = fail_at {
            fault::arm(crate::fault::IDX_BACKING_REFUSE, FaultSpec::Nth(nth));
        }
        let (bytes, freed) = (ALLOC.thread_bytes(), ALLOC.thread_freed_bytes());
        let answer = op(&mut self.map);
        self.held_bytes += (ALLOC.thread_bytes() - bytes) as i64;
        self.held_bytes -= (ALLOC.thread_freed_bytes() - freed) as i64;
        fault::disarm(crate::fault::IDX_BACKING_REFUSE);
        assert_eq!(self.map.memory().total_bytes() as i64, self.held_bytes, "the bytes it reports");
        self.reached.chunks = self.reached.chunks.max(self.map.leaves.chunks());
        answer
    }

    fn rooms(&self) -> [i64; 3] {
        let memory = self.map.memory();
        [memory.leaf_bytes, memory.internal_bytes, memory.heap_bytes].map(|bytes| bytes as i64)
    }

    fn insert(&mut self, id: u64, fail_at: Option<u64>) {
        let key = key_of::<S>(id);
        let fresh = !self.pairs.contains(&(key.clone(), id));
        match self.on_map(fail_at, |map| map.insert(&key, pk(id))) {
            Ok(inserted) => {
                assert_eq!(inserted, fresh);
                self.pairs.insert((key, id));
            }
            Err(refused) => {
                assert!(fail_at.is_some() && fresh && refused == OrderedMapError::NoMemory);
                self.reached.refused_inserts += 1;
            }
        }
    }

    fn remove(&mut self, id: u64) {
        let key = key_of::<S>(id);
        let removed = self.on_map(None, |map| map.remove(&key, &view(id)));
        assert_eq!(removed, self.pairs.remove(&(key, id)));
    }

    /// A bracket of `ids`, refused at `fail_at` or undone, else published.
    fn bracket(&mut self, ids: &[u64], fail_at: Option<u64>, undone: bool) {
        let ins = NonZeroU32::new(ids.len() as u32).expect("a bracket of some");
        let chunks = self.map.chunks();
        let hinted = self.cursor.hint.is_some_and(|hint| self.map.issued(&hint));
        let rooms = self.rooms();
        match self.on_map(fail_at, |map| map.reserve(ins)) {
            Err(refused) => {
                assert_eq!(refused, OrderedMapError::NoMemory);
                assert_eq!(self.map.chunks(), chunks, "a refused bracket keeps no chunk");
                self.reached.refused_brackets += 1;
            }
            Ok(_) if undone => {
                self.on_map(None, OrderedMap::undo);
                assert_eq!(self.map.chunks(), chunks, "an undone bracket keeps no chunk");
                self.reached.undone += 1;
            }
            Ok(_) => {
                for &id in ids {
                    self.insert(id, None);
                }
                self.on_map(None, |map| map.close(Keep::Spare));
            }
        }
        // No pair moved, so the hint is intact: the room alone is another.
        if hinted && self.cursor.hint.is_some_and(|hint| self.map.issued(&hint)) {
            self.reached.hint_over_a_growth += u64::from(self.rooms() != rooms);
        }
        assert_eq!(self.map.reserve_shorts(), 0, "a draw found nothing owned");
    }

    fn trim(&mut self, budget: u32, keep: u32, refused: bool) {
        let (chunks, hinted) = (self.map.chunks(), self.cursor.hint);
        let nth = refused.then_some(1);
        let freed = self.on_map(nth, |map| map.trim_step(budget, keep));
        assert!(freed <= budget, "freed {freed} of {budget}");
        let popped = (chunks - self.map.chunks()) as u32;
        let intact = hinted.is_some_and(|hint| self.map.issued(&hint));
        self.reached.hint_over_a_cut += u64::from(intact && freed > popped);
    }

    fn truncate(&mut self) {
        let stamp = self.issuer.mint();
        self.on_map(None, |map| map.truncate(stamp));
        self.pairs.clear();
        self.reached.emptied += 1;
    }

    /// The standing cursor's next pair is the first past its last one.
    fn next(&mut self) {
        let want = match &self.at {
            None => self.pairs.first(),
            Some(at) => self.pairs.range(at.clone()..).find(|pair| *pair != at),
        };
        let got = self.cursor.next(&self.map).map(|(key, at)| (key.to_vec(), at.to_raw()));
        assert_eq!(got.as_ref(), want, "past {:?}", self.at);
        match got {
            Some(pair) => self.at = Some(pair),
            None => (self.cursor, self.at) = (OrderedCursor::from_start(), None),
        }
    }

    /// The whole of it: the nodes, every pair, and a bound's edge from each
    /// side.
    fn check(&mut self, id: u64) {
        // It counts the live nodes and the heap's bytes by a walk, so the
        // slack below is what the walk did not read.
        assert_eq!(self.map.validate(), Ok(()));
        let memory = self.map.memory();
        let unused = unused_bytes(&self.map.leaves) + unused_bytes(&self.map.internals);
        let heap_slack = memory.slack_bytes - unused;
        // A suffix past four bytes has a block, two tags of two bytes beside
        // it. What is neither slack nor a block is the heads and the table.
        let suffixes = self.pairs.iter().map(|(key, _)| key.len().saturating_sub(8) as u64);
        let blocks: u64 = suffixes.filter(|len| !S::FIXED && *len > 4).map(|len| len + 4).sum();
        let heads = if self.map.heap.has_heads() { 1_024 } else { 0 };
        let room = memory.heap_bytes - heap_slack - blocks - heads;
        let headers = room / 40;
        assert_eq!(room % 40, 0, "{room} B of a table");
        assert!(headers == 0 || headers.is_power_of_two(), "a room of {headers} headers");
        assert!(headers >= u64::from(self.map.heap.chunks()), "a header a chunk");
        let mut cursor = OrderedCursor::from_start();
        for (key, at) in &self.pairs {
            let got = cursor.next(&self.map).map(|(key, at)| (key.to_vec(), at.to_raw()));
            assert_eq!(got.as_ref(), Some(&(key.clone(), *at)));
        }
        assert!(cursor.next(&self.map).is_none(), "a pair past the last one");
        let key = key_of::<S>(id);
        let from = self.pairs.range((key.clone(), 0)..).next();
        let past = self.pairs.range((key.clone(), u64::MAX)..).next();
        for (inclusive, want) in [(true, from), (false, past)] {
            let mut cursor = OrderedCursor::from_key(&key, inclusive);
            let got = cursor.next(&self.map).map(|(key, at)| (key.to_vec(), at.to_raw()));
            assert_eq!(got.as_ref(), want, "from {key:02x?}, inclusive {inclusive}");
        }
    }
}

fn storm<S: KeyScheme>(seed: u64, steps: u32, ids: u64) -> Reached {
    let mut rng = Rng(seed);
    let mut pair = Pair::<S>::new();
    for step in 0..steps {
        let fail_at = (rng.below(3) == 0).then(|| 1 + rng.below(6));
        let id = rng.below(ids);
        let growing = step % 400 < 300;
        match rng.below(16) {
            0..=5 => {
                let count = [1, 2, 7, 60, 400][rng.below(5) as usize];
                let fresh: BTreeSet<u64> = (0..count).map(|_| rng.below(ids)).collect();
                let fresh: Vec<u64> = fresh.into_iter().collect();
                let undone = !growing || rng.below(4) == 0;
                pair.bracket(&fresh, fail_at, undone);
            }
            // Outside a bracket each draw may grow a pool by itself.
            6..=8 => (id..id + rng.below(200)).for_each(|id| pair.insert(id, fail_at)),
            9..=11 => {
                for id in id..id + if growing { 4 } else { 300 } {
                    pair.remove(id);
                }
            }
            12 | 13 => {
                let budget = [0, 1, 2, 5, 16][rng.below(5) as usize];
                pair.trim(budget, rng.below(2) as u32, rng.below(4) == 0);
            }
            14 if rng.below(80) == 0 => pair.truncate(),
            _ => pair.next(),
        }
        pair.next();
        if step % 128 == 127 {
            pair.check(id);
        }
    }
    pair.check(3);
    // Emptied by removals, then by a trim to nothing.
    for (key, id) in std::mem::take(&mut pair.pairs) {
        assert!(pair.on_map(None, |map| map.remove(&key, &view(id))), "{id} was held");
    }
    pair.check(3);
    pair.truncate();
    while pair.map.trim_marked(0) {
        pair.trim(16, 0, false);
    }
    let left = pair.map.memory().total_bytes();
    assert_eq!(left, if S::FIXED { 0 } else { 1_024 }, "the heap's heads, and no table");
    pair.reached
}

#[test]
fn a_tree_answers_as_its_pairs_while_its_tables_move() {
    let mut total = Reached::default();
    for seed in 1..=4u64 {
        let seed = seed.wrapping_mul(0x9E37_79B9_7F4A_7C15);
        for reached in [storm::<Fixed8>(seed, 6_000, 40_000), storm::<VarKey>(seed, 6_000, 40_000)]
        {
            total.hint_over_a_growth += reached.hint_over_a_growth;
            total.hint_over_a_cut += reached.hint_over_a_cut;
            total.refused_inserts += reached.refused_inserts;
            total.refused_brackets += reached.refused_brackets;
            total.undone += reached.undone;
            total.emptied += reached.emptied;
            total.chunks = total.chunks.max(reached.chunks);
        }
    }
    eprintln!("{total:?}");
    assert!(total.hint_over_a_growth > 0, "VACUOUS: {total:?}");
    assert!(total.hint_over_a_cut > 0, "VACUOUS: {total:?}");
    assert!(total.refused_inserts > 20 && total.refused_brackets > 20, "VACUOUS: {total:?}");
    assert!(total.undone > 20 && total.emptied > 4, "VACUOUS: {total:?}");
    assert!(total.chunks > 24, "VACUOUS: {total:?}");
}
