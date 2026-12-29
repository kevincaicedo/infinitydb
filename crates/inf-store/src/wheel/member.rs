//! The wheel's membership table (ADR-0008 A1 rules 1 and 7): key hash →
//! the one node that schedules it. Keyed by hash, so a second live node
//! for one hash has no representation — placement is an upsert (I1).
//!
//! An entry is 4 bytes, `node:24 | fingerprint:8`, in
//! [`WHEEL_MEMBER_SHARDS`] open-addressed, linearly probed shards chosen
//! by the hash's top byte; a shard doubles at 7/8 load, so one growth
//! rehashes at most one shard (≈ 75 k entries at the node bound). The
//! full hash is not stored: the node holds it, so a fingerprint match is
//! confirmed with one pool read, and a growth or a backward-shift delete
//! reads the pool for each entry it moves. Deletion shifts entries back
//! instead of leaving tombstones, so a probe never walks a dead entry.

use super::{NIL, Node};
use crate::limits::WHEEL_MEMBER_SHARDS;

/// An empty entry: node `NIL` never names a pool node.
const EMPTY: u32 = u32::MAX;
/// A shard's first allocation, in entries.
const SHARD_SLOTS_MIN: usize = 8;
/// A shard doubles before an insert would pass `LOAD_NUM / LOAD_DEN` of
/// its slots (ADR-0008 A1 rule 7), so a probe always meets an `EMPTY`.
const LOAD_NUM: usize = 7;
const LOAD_DEN: usize = 8;
const NODE_MASK: u32 = NIL;

const _: () = assert!(WHEEL_MEMBER_SHARDS == 256, "the shard is the hash's top byte");
const _: () = assert!(EMPTY & NODE_MASK == NIL);
/// How many entries a batch's second pass reads for a hash. At a shard's
/// fullest over nine in ten of those scheduled stand within them; a hash that
/// has no entry, as a write without a deadline brings, runs three times as far.
const ASK_PROBE_MAX: usize = 8;

/// A shard growth the allocator refused: the placement that needed it is
/// `Refused` and the record is swept (ADR-0008 A1 rule 3).
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub(super) struct GrowthRefused;

pub(super) struct Membership {
    /// Empty until the first entry, then exactly `WHEEL_MEMBER_SHARDS`:
    /// a store that never schedules a deadline pays no shard table.
    shards: Vec<Shard>,
    /// Entries across every shard (= live wheel nodes).
    len: u64,
    /// Entry capacity across every shard, in bytes (the L5 attribution).
    slot_bytes: u64,
}

struct Shard {
    /// Capacity is 0 or a power of two ≥ `SHARD_SLOTS_MIN`; every slot is
    /// an entry or `EMPTY`.
    slots: Vec<u32>,
    len: u32,
}

#[inline]
fn shard_of(hash: u64) -> usize {
    (hash >> 56) as usize
}

#[inline]
fn fingerprint(hash: u64) -> u32 {
    ((hash >> 48) & 0xFF) as u32
}

#[inline]
fn home(hash: u64, mask: usize) -> usize {
    (hash as usize) & mask
}

#[inline]
fn entry(node: u32, hash: u64) -> u32 {
    debug_assert!(node < NIL, "a membership entry names a pool node");
    node | (fingerprint(hash) << 24)
}

#[inline]
fn node_of(entry: u32) -> u32 {
    entry & NODE_MASK
}

/// A read hint; the tests count what is asked for.
#[inline]
fn ask(line: *const u8) {
    #[cfg(test)]
    tests::ASKED.with_borrow_mut(|asked| asked.push(line));
    inf_simd::prefetch_read(line);
}

/// The lines asked for on this thread since the last call.
#[cfg(test)]
pub(crate) fn lines_asked() -> usize {
    tests::ASKED.take().len()
}

impl Membership {
    pub(super) fn new() -> Membership {
        Membership { shards: Vec::new(), len: 0, slot_bytes: 0 }
    }

    /// Live entries (one per scheduled key hash).
    #[cfg(test)]
    pub(super) fn len(&self) -> u64 {
        self.len
    }

    /// Entry capacity in bytes.
    #[inline]
    pub(super) fn slot_bytes(&self) -> u64 {
        self.slot_bytes
    }

    /// The shard table itself, allocated at the first entry.
    pub(super) fn fixed_bytes(&self) -> u64 {
        (self.shards.capacity() * size_of::<Shard>()) as u64
    }

    /// The node scheduling `hash`, if any.
    #[inline]
    pub(super) fn lookup(&self, hash: u64, pool: &[Node]) -> Option<u32> {
        let shard = self.shards.get(shard_of(hash))?;
        shard.position(hash, pool).map(|at| node_of(shard.slots[at]))
    }

    /// Asks for the first line of `hash`'s probe sequence, where nearly every
    /// probe ends.
    #[inline]
    pub(super) fn prefetch(&self, hash: u64) {
        let Some(shard) = self.shards.get(shard_of(hash)) else { return };
        if let Some(mask) = shard.slots.len().checked_sub(1) {
            ask((&raw const shard.slots[home(hash, mask)]).cast());
        }
    }

    /// Asks for the node of the first entry with `hash`'s fingerprint, which no
    /// read confirms: another hash's (1 probed entry in 256) costs a line. It
    /// gives up after [`ASK_PROBE_MAX`] entries.
    #[inline]
    pub(super) fn prefetch_node(&self, hash: u64, pool: &[Node]) {
        let Some(shard) = self.shards.get(shard_of(hash)) else { return };
        if let Some(at) = shard.probe_in(hash, ASK_PROBE_MAX, |e| e >> 24 == fingerprint(hash)) {
            ask((&raw const pool[node_of(shard.slots[at]) as usize]).cast());
        }
    }

    /// Adds `hash → node`. Precondition: `hash` has no entry (placement
    /// looks it up first).
    ///
    /// # Errors
    /// The shard needed to grow and the allocator refused.
    pub(super) fn insert(
        &mut self,
        hash: u64,
        node: u32,
        pool: &[Node],
    ) -> Result<(), GrowthRefused> {
        debug_assert!(self.lookup(hash, pool).is_none(), "one entry per key hash (I1)");
        if self.shards.is_empty() {
            self.shards.try_reserve_exact(WHEEL_MEMBER_SHARDS).map_err(|_| GrowthRefused)?;
            self.shards.resize_with(WHEEL_MEMBER_SHARDS, || Shard { slots: Vec::new(), len: 0 });
        }
        let shard = &mut self.shards[shard_of(hash)];
        if (shard.len as usize + 1) * LOAD_DEN > shard.slots.len() * LOAD_NUM {
            let before = shard.slots.capacity();
            shard.grow(pool)?;
            self.slot_bytes += ((shard.slots.capacity() - before) * size_of::<u32>()) as u64;
        }
        shard.place(entry(node, hash), hash);
        shard.len += 1;
        self.len += 1;
        Ok(())
    }

    /// Removes `hash`'s entry, which names `node`.
    pub(super) fn remove(&mut self, hash: u64, node: u32, pool: &[Node]) {
        let Some(shard) = self.shards.get_mut(shard_of(hash)) else {
            debug_assert!(false, "remove from an empty membership table");
            return;
        };
        let Some(at) = shard.position(hash, pool) else {
            debug_assert!(false, "remove of an absent membership entry");
            return;
        };
        debug_assert_eq!(node_of(shard.slots[at]), node, "the entry names the removed node");
        shard.delete_at(at, pool);
        shard.len -= 1;
        self.len -= 1;
    }

    /// Points `hash`'s entry, which names `from`, at `to` — a successor
    /// copy moved the node's contents (rule 4).
    pub(super) fn retarget(&mut self, hash: u64, from: u32, to: u32, pool: &[Node]) {
        let Some(shard) = self.shards.get_mut(shard_of(hash)) else {
            debug_assert!(false, "retarget in an empty membership table");
            return;
        };
        let Some(at) = shard.position(hash, pool) else {
            debug_assert!(false, "retarget of an absent membership entry");
            return;
        };
        debug_assert_eq!(node_of(shard.slots[at]), from, "the entry names the moved node");
        shard.slots[at] = entry(to, hash);
    }

    /// Points `key`'s entry at `other`'s node and `other`'s at `key`'s, each
    /// `(hash, node)`. `other`'s hash may have no entry that names its node (a
    /// tombstone's): then `key`'s alone moves. Both are found before either is
    /// written, by the entry's own value, so no node is read.
    pub(super) fn trade(&mut self, key: (u64, u32), other: (u64, u32)) {
        let at_key = self.slot_naming(key);
        let at_other = self.slot_naming(other);
        debug_assert!(at_key.is_some(), "a traded key has its entry");
        for (at, (hash, _), (_, node)) in [(at_key, key, other), (at_other, other, key)] {
            if let Some(at) = at {
                self.shards[shard_of(hash)].slots[at] = entry(node, hash);
            }
        }
    }

    /// The slot of `hash`'s entry when that entry names `node`.
    fn slot_naming(&self, (hash, node): (u64, u32)) -> Option<usize> {
        let shard = self.shards.get(shard_of(hash))?;
        shard.probe(hash, |e| e == entry(node, hash))
    }

    /// Every `(hash, node)` entry (test-support audits).
    #[cfg(any(test, feature = "test-support"))]
    pub(super) fn entries<'a>(&'a self, pool: &'a [Node]) -> impl Iterator<Item = (u64, u32)> + 'a {
        self.shards.iter().flat_map(|shard| shard.slots.iter()).filter(|e| **e != EMPTY).map(
            move |e| {
                let node = node_of(*e);
                (pool[node as usize].hash, node)
            },
        )
    }
}

#[cfg(test)]
impl Membership {
    /// Every entry's hash with its shard and slot.
    pub(super) fn places(&self, pool: &[Node]) -> Vec<(u64, usize, usize)> {
        let shards = self.shards.iter().enumerate();
        let entries = shards.flat_map(|(at, shard)| (0..).zip(&shard.slots).map(move |e| (at, e)));
        let held = entries.filter(|(_, (_, e))| **e != EMPTY);
        held.map(|(shard, (slot, e))| (pool[node_of(*e) as usize].hash, shard, slot)).collect()
    }
}

impl Shard {
    /// The slot holding `hash`'s entry.
    fn position(&self, hash: u64, pool: &[Node]) -> Option<usize> {
        self.probe(hash, |e| e >> 24 == fingerprint(hash) && pool[node_of(e) as usize].hash == hash)
    }

    /// The first slot of `hash`'s probe sequence whose entry `is` accepts.
    /// A probe ends at an `EMPTY`; the 7/8 load bound guarantees one within
    /// `slots.len()` steps.
    #[inline]
    fn probe(&self, hash: u64, is: impl Fn(u32) -> bool) -> Option<usize> {
        self.probe_in(hash, self.slots.len(), is)
    }

    /// [`probe`](Self::probe) over the sequence's first `steps` slots.
    #[inline]
    fn probe_in(&self, hash: u64, steps: usize, is: impl Fn(u32) -> bool) -> Option<usize> {
        if self.slots.is_empty() {
            return None;
        }
        let mask = self.slots.len() - 1;
        let mut at = home(hash, mask);
        for _ in 0..steps {
            let e = self.slots[at];
            if e == EMPTY {
                return None;
            }
            if is(e) {
                return Some(at);
            }
            at = (at + 1) & mask;
        }
        None
    }

    /// Writes `e` at the first free slot of `hash`'s probe sequence.
    fn place(&mut self, e: u32, hash: u64) {
        let mask = self.slots.len() - 1;
        let mut at = home(hash, mask);
        while self.slots[at] != EMPTY {
            at = (at + 1) & mask;
        }
        self.slots[at] = e;
    }

    /// Doubles the shard, re-placing every entry by its node's hash (one
    /// pool read each). The new table is reserved before the old one is
    /// touched, so a refusal leaves the shard unchanged.
    fn grow(&mut self, pool: &[Node]) -> Result<(), GrowthRefused> {
        let slots_new = (self.slots.len() * 2).max(SHARD_SLOTS_MIN);
        let mut next: Vec<u32> = Vec::new();
        next.try_reserve_exact(slots_new).map_err(|_| GrowthRefused)?;
        next.resize(slots_new, EMPTY);
        let old = core::mem::replace(&mut self.slots, next);
        for e in old.into_iter().filter(|e| *e != EMPTY) {
            self.place(e, pool[node_of(e) as usize].hash);
        }
        Ok(())
    }

    /// Backward-shift delete: every later entry of the run whose probe
    /// path crosses the hole moves into it, so no probe chain breaks and
    /// no tombstone is left.
    fn delete_at(&mut self, at: usize, pool: &[Node]) {
        let mask = self.slots.len() - 1;
        let mut hole = at;
        let mut next = at;
        loop {
            next = (next + 1) & mask;
            let e = self.slots[next];
            if e == EMPTY {
                break;
            }
            let from_home = next.wrapping_sub(home(pool[node_of(e) as usize].hash, mask)) & mask;
            if from_home >= next.wrapping_sub(hole) & mask {
                self.slots[hole] = e;
                hole = next;
            }
        }
        self.slots[hole] = EMPTY;
    }
}

#[cfg(test)]
mod tests {
    use core::cell::RefCell;

    use super::*;

    thread_local! {
        /// Every line [`ask`] asked for on this thread.
        pub(super) static ASKED: RefCell<Vec<*const u8>> = const { RefCell::new(Vec::new()) };
    }

    /// The two passes ask for what a look-up reads: the slot its probe
    /// begins at, then the node its entry names.
    #[test]
    fn the_two_passes_ask_for_the_probes_slot_and_the_node() {
        let hashes: Vec<u64> = (0..300u64).map(|i| i.wrapping_mul(0x9E37_79B9_7F4A_7C15)).collect();
        let (pool, mut members) = (pool_of(&hashes), Membership::new());
        members.prefetch(hashes[0]);
        members.prefetch_node(hashes[0], &pool);
        assert!(ASKED.take().is_empty(), "no shard, nothing to ask for");
        for (node, hash) in hashes.iter().enumerate().skip(1) {
            members.insert(*hash, node as u32, &pool).expect("growth");
        }
        let mut others = 0;
        for (node, hash) in hashes.iter().enumerate().skip(1) {
            members.prefetch(*hash);
            let slots = &members.shards[shard_of(*hash)].slots;
            assert_eq!(ASKED.take(), [slots[home(*hash, slots.len() - 1)..].as_ptr().cast()]);
            members.prefetch_node(*hash, &pool);
            others += u32::from(ASKED.take() != [pool[node..].as_ptr().cast()]);
        }
        assert!(others <= 2, "{others} nodes of another hash");
        members.prefetch_node(hashes[0], &pool);
        assert!(ASKED.take().is_empty(), "a hash with no entry has no node");
    }

    /// The second pass gives a hash up where its entry stands past the
    /// [`ASK_PROBE_MAX`]th of its probe sequence.
    #[test]
    fn the_second_pass_reads_no_further_than_its_bound() {
        let hashes: Vec<u64> = (0..12u64).map(|i| i << 48).collect();
        let (pool, mut members) = (pool_of(&hashes), Membership::new());
        for (node, hash) in hashes.iter().enumerate() {
            members.insert(*hash, node as u32, &pool).expect("growth");
        }
        for (node, hash) in hashes.iter().enumerate() {
            members.prefetch_node(*hash, &pool);
            let near: Vec<*const u8> =
                (node < ASK_PROBE_MAX).then(|| pool[node..].as_ptr().cast()).into_iter().collect();
            assert_eq!(ASKED.take(), near, "the entry at step {node}");
        }
    }

    fn pool_of(hashes: &[u64]) -> Vec<Node> {
        hashes.iter().map(|h| Node::new(*h, 0, NIL)).collect()
    }

    /// Hashes that share one shard, one fingerprint and one home slot, so
    /// every insert and delete runs the longest probe the shard allows.
    fn clustered(n: u64) -> Vec<u64> {
        (0..n).map(|i| 0x2A00_0000_0000_0000 | (0x5A << 48) | (i << 16)).collect()
    }

    #[test]
    fn insert_lookup_remove_through_one_cluster() {
        let hashes = clustered(40);
        let pool = pool_of(&hashes);
        let mut members = Membership::new();
        for (node, hash) in hashes.iter().enumerate() {
            members.insert(*hash, node as u32, &pool).expect("growth");
        }
        assert_eq!(members.len(), 40);
        for (node, hash) in hashes.iter().enumerate() {
            assert_eq!(members.lookup(*hash, &pool), Some(node as u32));
        }
        // Remove every other entry; the survivors stay reachable (the
        // backward shift keeps each probe chain whole).
        for (node, hash) in hashes.iter().enumerate().step_by(2) {
            members.remove(*hash, node as u32, &pool);
        }
        for (node, hash) in hashes.iter().enumerate() {
            let want = (node % 2 == 1).then_some(node as u32);
            assert_eq!(members.lookup(*hash, &pool), want, "entry {node}");
        }
        assert_eq!(members.len(), 20);
    }

    #[test]
    fn a_shard_stays_under_seven_eighths_load() {
        let hashes = clustered(1_000);
        let pool = pool_of(&hashes);
        let mut members = Membership::new();
        for (node, hash) in hashes.iter().enumerate() {
            members.insert(*hash, node as u32, &pool).expect("growth");
            let shard = &members.shards[shard_of(*hash)];
            assert!(shard.len as usize * LOAD_DEN <= shard.slots.len() * LOAD_NUM);
        }
        assert_eq!(members.slot_bytes(), (2_048 * size_of::<u32>()) as u64);
    }

    #[test]
    fn retarget_moves_the_entry_to_the_successor_slot() {
        let hashes = [0x0100_0000_0000_0007u64, 0x0200_0000_0000_0009];
        let mut pool = pool_of(&hashes);
        let mut members = Membership::new();
        members.insert(hashes[0], 0, &pool).expect("growth");
        pool.push(Node::new(hashes[0], 0, NIL));
        members.retarget(hashes[0], 0, 2, &pool);
        assert_eq!(members.lookup(hashes[0], &pool), Some(2));
        assert_eq!(members.lookup(hashes[1], &pool), None);
    }
}
