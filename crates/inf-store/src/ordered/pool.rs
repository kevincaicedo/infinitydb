//! The node pool of an ordered map: fixed chunks behind a directory, a bump
//! frontier and a free list through the freed nodes. A chunk is allocated
//! once and never regrown, so growth copies nothing and a release makes no
//! allocator call.

use inf_foundation::limits::chunk_slots_for;

use super::directory::{Directory, reserve};
use super::{NONE, OrderedMapError};
use crate::limits::POOL_FIRST_CHUNK_NODES;

/// A node a pool holds: while free it keeps the link to the next free id.
/// Only a debug build writes the free mark, so only it can tell a node that
/// is released twice.
pub(super) trait PoolNode {
    fn set_free(&mut self, next: u32);
    fn free_link(&self) -> u32;
    fn is_free(&self) -> bool;
}

/// An owned-only draw found nothing owned: the counted shortfall of
/// ADR-0227 D5, never the design.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Short;

/// `count` less what left it, checked: a count that passed below zero would
/// read near its type's maximum, and the admit reads these counts alone.
pub(super) fn lowered<C: Count>(count: C, by: C) -> C {
    count.less(by).expect("a pool and a heap count all that they hold")
}

pub(super) trait Count: Sized {
    fn less(self, by: Self) -> Option<Self>;
}

impl Count for u32 {
    #[inline]
    fn less(self, by: u32) -> Option<u32> {
        self.checked_sub(by)
    }
}

impl Count for u64 {
    #[inline]
    fn less(self, by: u64) -> Option<u64> {
        self.checked_sub(by)
    }
}

/// Typed node pool: `u32` ids, no native pointers. Each chunk is a `Vec`
/// whose capacity was reserved whole and whose length is its bump mark, so
/// a tail no node reached is never touched.
pub(super) struct Pool<T> {
    chunks: Directory<Vec<T>>,
    /// Ids below this were issued since the last truncate.
    bumped: u32,
    free_head: u32,
    free_len: u32,
    /// Owned-only draws that found nothing owned.
    shorts: u64,
    /// `NONE`, lowered by tests to reach `NodeLimit` through the refusal.
    #[cfg(test)]
    id_limit: u32,
}

impl<T> Pool<T> {
    const CHUNK_NODES: u32 = match chunk_slots_for(size_of::<T>()) {
        Some(slots) => slots as u32,
        None => 0,
    };
    const FIRST_CHUNK_NODES: u32 = if Self::CHUNK_NODES < POOL_FIRST_CHUNK_NODES {
        Self::CHUNK_NODES
    } else {
        POOL_FIRST_CHUNK_NODES
    };

    pub(super) fn new() -> Self {
        const { assert!(Self::CHUNK_NODES > 0, "a node no chunk holds") };
        Pool {
            chunks: Directory::new(),
            bumped: 0,
            free_head: NONE,
            free_len: 0,
            shorts: 0,
            #[cfg(test)]
            id_limit: NONE,
        }
    }

    /// The id past the last a pool may issue: `NONE`, lowered by tests. The
    /// pool's growth and the admit's id test read it alike.
    pub(super) fn id_limit(&self) -> u32 {
        #[cfg(test)]
        {
            self.id_limit
        }
        #[cfg(not(test))]
        {
            NONE
        }
    }

    /// Lowers the id limit, so a test reaches `NodeLimit` without issuing
    /// four billion ids.
    #[cfg(test)]
    pub(super) fn set_id_limit(&mut self, limit: u32) {
        self.id_limit = limit;
    }

    /// The chunk and the slot an id names.
    #[inline]
    fn locate(id: u32) -> (u32, usize) {
        match id.checked_sub(Self::FIRST_CHUNK_NODES) {
            None => (0, id as usize),
            Some(past) => (past / Self::CHUNK_NODES + 1, (past % Self::CHUNK_NODES) as usize),
        }
    }

    fn chunk_nodes(chunk: u32) -> u32 {
        if chunk == 0 { Self::FIRST_CHUNK_NODES } else { Self::CHUNK_NODES }
    }

    /// Slots `chunks` chunks hold, some past the id limit in the last one.
    fn capacity(chunks: u32) -> u64 {
        match chunks.checked_sub(1) {
            None => 0,
            Some(rest) => {
                u64::from(Self::FIRST_CHUNK_NODES) + u64::from(rest) * u64::from(Self::CHUNK_NODES)
            }
        }
    }

    /// Slots an id can name.
    fn usable(&self) -> u32 {
        let limit = self.id_limit();
        u32::try_from(Self::capacity(self.chunks.chunks())).map_or(limit, |held| held.min(limit))
    }

    /// Slots a draw can take with no allocator call.
    pub(super) fn owned_free(&self) -> u32 {
        self.free_len + lowered(self.usable(), self.bumped)
    }

    /// Ids issued since the last truncate, released ones included.
    pub(super) fn issued(&self) -> u32 {
        self.bumped
    }

    /// Nodes a holder of the pool has.
    pub(super) fn live(&self) -> u32 {
        lowered(self.bumped, self.free_len)
    }

    /// Takes the next chunk and the pages its path lacks.
    fn push_chunk(&mut self) -> Result<(), OrderedMapError> {
        let chunk = self.chunks.chunks();
        if Self::capacity(chunk) >= u64::from(self.id_limit()) {
            return Err(OrderedMapError::NodeLimit);
        }
        reserve(Self::chunk_nodes(chunk) as usize)
            .and_then(|nodes| self.chunks.push(nodes))
            .map_err(|_| OrderedMapError::NoMemory)
    }

    pub(super) fn reserved_bytes(&self) -> u64 {
        #[cfg(not(inf_canary_pool_spare_uncounted))]
        let counted = self.chunks.chunks();
        #[cfg(inf_canary_pool_spare_uncounted)]
        let counted = self.entered_chunks();
        Self::capacity(counted) * size_of::<T>() as u64 + self.chunks.page_bytes()
    }

    pub(super) fn slack_bytes(&self) -> u64 {
        let unissued = lowered(Self::capacity(self.chunks.chunks()), u64::from(self.bumped));
        (unissued + u64::from(self.free_len)) * size_of::<T>() as u64
    }

    /// A chunk that is not held reads as an empty one, so an id past the
    /// held chunks is an out-of-bounds index. A chunk the frontier has not
    /// re-entered since a truncate still holds its stale nodes: an id there
    /// reads one, and a debug build alone refuses it. The instance stamp
    /// (ADR-0213) keeps such an id from being held.
    #[inline]
    pub(super) fn get(&self, id: u32) -> &T {
        debug_assert!(id < self.bumped, "an id names an issued slot");
        let (chunk, slot) = Self::locate(id);
        let nodes: &[T] = match self.chunks.get(chunk) {
            Some(nodes) => nodes,
            None => &[],
        };
        &nodes[slot]
    }

    #[inline]
    fn nodes_mut(&mut self, chunk: u32) -> &mut [T] {
        match self.chunks.get_mut(chunk) {
            Some(nodes) => nodes,
            None => &mut [],
        }
    }

    #[inline]
    pub(super) fn get_mut(&mut self, id: u32) -> &mut T {
        debug_assert!(id < self.bumped, "an id names an issued slot");
        let (chunk, slot) = Self::locate(id);
        &mut self.nodes_mut(chunk)[slot]
    }

    /// Two distinct nodes mutably (the safe split-borrow pattern).
    pub(super) fn get2_mut(&mut self, a: u32, b: u32) -> (&mut T, &mut T) {
        assert!(a != b, "get2_mut requires distinct ids");
        debug_assert!(a.max(b) < self.bumped, "an id names an issued slot");
        let ((chunk_a, a), (chunk_b, b)) = (Self::locate(a), Self::locate(b));
        if chunk_a == chunk_b {
            let nodes = self.nodes_mut(chunk_a);
            return if a < b {
                let (low, high) = nodes.split_at_mut(b);
                (&mut low[a], &mut high[0])
            } else {
                let (low, high) = nodes.split_at_mut(a);
                (&mut high[0], &mut low[b])
            };
        }
        let [nodes_a, nodes_b] =
            self.chunks.pair_mut(chunk_a, chunk_b).expect("two live ids name two held chunks");
        (&mut nodes_a[a], &mut nodes_b[b])
    }
}

impl<T: PoolNode> Pool<T> {
    /// A slot for `node`, growing when nothing is owned free: for a path
    /// with no admit. A refusal leaves the pool as it was.
    pub(super) fn alloc(&mut self, node: T) -> Result<u32, OrderedMapError> {
        if self.owned_free() == 0 {
            self.push_chunk()?;
        }
        self.alloc_owned(node).map_err(|Short| OrderedMapError::NodeLimit)
    }

    /// A slot for `node` from what the pool owns: the last one released,
    /// else the frontier's. No allocator call.
    pub(super) fn alloc_owned(&mut self, node: T) -> Result<u32, Short> {
        if self.free_head != NONE {
            let id = self.free_head;
            let slot = self.get_mut(id);
            let next = slot.free_link();
            debug_assert!(slot.is_free(), "the free list holds free nodes alone");
            *slot = node;
            self.free_head = next;
            self.free_len = lowered(self.free_len, 1);
            return Ok(id);
        }
        if self.bumped >= self.usable() {
            self.shorts += 1;
            return Err(Short);
        }
        let id = self.bumped;
        let (chunk, slot) = Self::locate(id);
        let nodes = self.chunks.get_mut(chunk).expect("the frontier is in a held chunk");
        if slot == 0 {
            // What a truncate left behind.
            nodes.clear();
        }
        debug_assert_eq!(nodes.len(), slot, "a chunk's length is its bump mark");
        assert!(nodes.len() < nodes.capacity(), "a node chunk is never regrown");
        nodes.push(node);
        self.bumped += 1;
        Ok(id)
    }

    /// A slot for `node` while a share is open: from what the pool owns. A
    /// draw that finds nothing owned is the counted shortfall of ADR-0227 D5,
    /// and the pool then grows: the backstop's fallback, never the design.
    pub(super) fn alloc_reserved(&mut self, node: T) -> Result<u32, OrderedMapError> {
        if self.owned_free() == 0 {
            self.shorts += 1;
        }
        self.alloc(node)
    }

    /// Returns a live id. No allocator call: the link goes in the node.
    pub(super) fn release(&mut self, id: u32) {
        #[cfg(inf_canary_pool_release_allocs)]
        drop(core::hint::black_box(Vec::<u32>::with_capacity(1)));
        let next = self.free_head;
        #[cfg(not(inf_canary_pool_double_release))]
        {
            debug_assert!(id < self.bumped, "a released id was issued");
            debug_assert!(!self.get(id).is_free(), "a released id is live");
        }
        self.get_mut(id).set_free(next);
        self.free_head = id;
        self.free_len += 1;
    }
}

impl<T> Pool<T> {
    /// Owns `need` free slots; `Ok` is the chunk count it started from. A
    /// refusal returns every chunk and page this call took.
    pub(super) fn acquire(&mut self, need: u32) -> Result<u32, OrderedMapError> {
        let snapshot = self.chunks.chunks();
        // The plant: a chunk taken before the owned-free check, a spare the
        // close then returns, so every reservation takes and frees one.
        if cfg!(inf_canary_acquire_takes_fresh)
            && let Err(refused) = self.push_chunk()
        {
            return Err(refused);
        }
        while self.owned_free() < need {
            if let Err(refused) = self.push_chunk() {
                while self.chunks.chunks() > snapshot {
                    self.chunks.pop();
                }
                return Err(refused);
            }
        }
        Ok(snapshot)
    }

    /// A bracket's close: of the chunks taken since `snapshot` that no id
    /// entered, all but `keep` go back.
    pub(super) fn settle(&mut self, snapshot: u32, keep: u32) {
        while self.taken_spares(snapshot) > keep {
            self.chunks.pop();
        }
    }

    /// The chunks taken since `snapshot` that no id entered: the last ones.
    pub(super) fn taken_spares(&self, snapshot: u32) -> u32 {
        self.spare_chunks().min(self.chunks.chunks().saturating_sub(snapshot))
    }

    /// A reservation's close (ADR-0227 D5's release): of the chunks taken
    /// since `snapshot` that no id entered, one stays when the pool could not
    /// otherwise own `want` free slots, the next one-entry need; the rest go
    /// back. `want` 0 keeps none.
    pub(super) fn close(&mut self, snapshot: u32, want: u32) {
        let taken = self.taken_spares(snapshot);
        let rest = Self::capacity(lowered(self.chunks.chunks(), taken));
        let limit = self.id_limit();
        let usable = u32::try_from(rest).map_or(limit, |held| held.min(limit));
        // Spares were never entered, so the ids issued all sit below them.
        let without = self.free_len + lowered(usable, self.bumped);
        let keep = u32::from(taken > 0 && without < want);
        #[cfg(inf_canary_reserve_kept)]
        let keep = taken;
        self.settle(snapshot, keep);
    }
}

impl<T> Pool<T> {
    /// Chunks the pool holds.
    pub(super) fn chunks(&self) -> u32 {
        self.chunks.chunks()
    }

    /// Owned-only draws that found nothing owned.
    pub(super) fn shorts(&self) -> u64 {
        self.shorts
    }

    /// Chunks the frontier has entered.
    fn entered_chunks(&self) -> u32 {
        self.bumped.checked_sub(1).map_or(0, |last| Self::locate(last).0 + 1)
    }

    /// Chunks no id of which was issued: always the last ones.
    fn spare_chunks(&self) -> u32 {
        lowered(self.chunks.chunks(), self.entered_chunks())
    }

    /// Whether a trim step can free something: a spare beyond `keep`.
    pub(super) fn trim_marked(&self, keep: u32) -> bool {
        self.spare_chunks() > keep
    }

    /// Empties the pool in O(1): every chunk is a spare, and a chunk's
    /// stale nodes go when the frontier re-enters it.
    pub(super) fn truncate(&mut self) {
        self.bumped = 0;
        self.free_head = NONE;
        self.free_len = 0;
    }

    /// Frees spare chunks from the end, down to `keep`, while `budget`
    /// covers a chunk and the pages it empties. Answers the allocations
    /// freed.
    pub(super) fn trim_step(&mut self, budget: u32, keep: u32) -> u32 {
        let mut freed = 0;
        while self.spare_chunks() > keep {
            let cost = 1 + self.chunks.pages_freed_by_pop();
            #[cfg(not(inf_canary_trim_unbounded))]
            if cost > budget - freed {
                break;
            }
            self.chunks.pop();
            freed += cost;
        }
        #[cfg(not(inf_canary_trim_unbounded))]
        debug_assert!(freed <= budget);
        #[cfg(inf_canary_trim_unbounded)]
        let _ = budget;
        freed
    }
}

#[cfg(test)]
mod tests {
    use std::collections::{BTreeMap, BTreeSet};

    use inf_foundation::fault::{self, FaultSpec};

    use super::*;
    use crate::limits::POOL_SPARE_CHUNKS_KEEP;
    use crate::ordered::tests::ALLOC;
    use crate::ordered::{Leaf, VarKey};

    /// A chunk the frontier left at a truncate and has not re-entered holds
    /// stale nodes: an id there names none of this instance's.
    #[cfg(debug_assertions)]
    #[test]
    fn an_id_of_before_a_truncate_names_no_slot() {
        let reads: [fn(&mut Pool<Leaf<VarKey, 32>>); 3] = [
            |pool| _ = core::hint::black_box(pool.get(17).count),
            |pool| pool.get_mut(17).count = 0,
            |pool| _ = core::hint::black_box(pool.get2_mut(0, 17).1.count),
        ];
        for read in reads {
            let mut pool = Pool::new();
            for _ in 0..40 {
                pool.alloc(Leaf::new()).expect("no refusal is armed");
            }
            pool.truncate();
            assert_eq!(pool.alloc(Leaf::new()), Ok(0));
            let stale = std::panic::AssertUnwindSafe(|| read(&mut pool));
            let caught = std::panic::catch_unwind(stale).expect_err("a stale slot was read");
            assert_eq!(caught.downcast_ref::<&str>(), Some(&"an id names an issued slot"));
        }
    }

    /// A count behind `owned_free` that would pass below zero ends the
    /// process, in every build: a list longer than its count, as a double
    /// release leaves one, and counts past the chunks.
    #[test]
    fn a_count_never_passes_below_zero() {
        type Fault = fn(&mut Pool<Leaf<VarKey, 32>>);
        let faults: [(&str, Fault); 5] = [
            ("a list past its count", |pool| {
                pool.release(3);
                pool.free_len = 0;
                _ = pool.alloc_owned(Leaf::new());
            }),
            ("a list past the frontier", |pool| {
                pool.free_len = 41;
                core::hint::black_box(pool.live());
            }),
            ("a frontier past the slots, read by the admit", |pool| {
                pool.bumped = 81;
                core::hint::black_box(pool.owned_free());
            }),
            ("a frontier past the slots, read by INFO", |pool| {
                pool.bumped = 81;
                core::hint::black_box(pool.slack_bytes());
            }),
            ("a frontier past the chunks", |pool| {
                pool.bumped = 81;
                core::hint::black_box(pool.trim_marked(1));
            }),
        ];
        for (what, fault) in faults {
            let mut pool = Pool::new();
            for _ in 0..40 {
                pool.alloc(Leaf::new()).expect("no refusal is armed");
            }
            let faulty = std::panic::AssertUnwindSafe(|| fault(&mut pool));
            let caught = std::panic::catch_unwind(faulty).expect_err(what);
            let said = caught.downcast_ref::<String>().map_or("", String::as_str);
            assert!(said.contains("count all that they hold"), "{what}: {said}");
        }
    }

    /// A node of `N` bytes that remembers what the test wrote in it.
    struct Slab<const N: usize> {
        link: u32,
        free: bool,
        tag: u64,
        _bytes: [u8; N],
    }

    impl<const N: usize> PoolNode for Slab<N> {
        fn set_free(&mut self, next: u32) {
            (self.link, self.free) = (next, true);
        }
        fn free_link(&self) -> u32 {
            self.link
        }
        fn is_free(&self) -> bool {
            self.free
        }
    }

    trait Tagged: PoolNode {
        fn tagged(tag: u64) -> Self;
        fn tag(&self) -> u64;
    }

    impl<const N: usize> Tagged for Slab<N> {
        fn tagged(tag: u64) -> Self {
            Slab { link: 0, free: false, tag, _bytes: [0; N] }
        }
        fn tag(&self) -> u64 {
            self.tag
        }
    }

    impl Tagged for Leaf<VarKey, 32> {
        fn tagged(tag: u64) -> Self {
            let mut leaf = Leaf::new();
            leaf.refs[31] = tag;
            leaf
        }
        fn tag(&self) -> u64 {
            self.refs[31]
        }
    }

    /// 64 nodes a chunk, 16 in the first: the shipped leaf.
    type Shipped = Leaf<VarKey, 32>;
    /// 2 nodes a chunk.
    type Wide = Slab<24_000>;
    /// 1 node a chunk, so a page edge is 256 nodes away.
    type Widest = Slab<40_000>;

    /// The oracle: the node pool's state machine, by counts and sets. It
    /// shares the limits with the pool and no code.
    mod model {
        use std::collections::BTreeSet;

        #[derive(Clone, PartialEq, Eq, Debug)]
        pub enum Slot {
            Unbumped,
            Live,
            Free(Option<u32>),
        }

        #[derive(Clone, PartialEq, Eq, Debug)]
        pub enum Refusal {
            NodeLimit,
            NoMemory,
            Short,
        }

        #[derive(Clone, PartialEq, Eq, Debug)]
        pub struct Pool {
            pub first: u32,
            pub chunk: u32,
            pub id_limit: u32,
            pub slot_bytes: u64,
            pub chunks: u32,
            pub bumped: u32,
            pub free_head: Option<u32>,
            pub free_len: u32,
            pub slots: Vec<Slot>,
        }

        /// The allocator as one operation sees it.
        pub struct Faults {
            pub calls: u64,
            pub fail_at: Option<u64>,
        }

        impl Faults {
            fn try_alloc(&mut self) -> bool {
                self.calls += 1;
                self.fail_at != Some(self.calls)
            }
        }

        impl Pool {
            pub fn capacity(&self, chunks: u32) -> u32 {
                if chunks == 0 { 0 } else { self.first + (chunks - 1) * self.chunk }
            }

            pub fn usable(&self) -> u32 {
                self.capacity(self.chunks).min(self.id_limit)
            }

            pub fn entered(&self) -> u32 {
                (0..self.chunks).filter(|&chunk| self.capacity(chunk) < self.bumped).count() as u32
            }

            pub fn spares(&self) -> u32 {
                self.chunks - self.entered()
            }

            pub fn owned_free(&self) -> u32 {
                let usable = self.usable() as usize;
                let held = self.slots.iter().take(usable);
                held.filter(|slot| **slot != Slot::Live).count() as u32
            }

            /// Pages by the set of page prefixes the held chunks name, a
            /// level at a time, until one page names them all.
            fn pages(chunks: u32) -> Vec<BTreeSet<u32>> {
                let mut levels = Vec::new();
                let mut below: BTreeSet<u32> = (0..chunks).collect();
                while below.len() > 1 {
                    below = below.iter().map(|at| at / 256).collect();
                    levels.push(below.clone());
                }
                levels
            }

            fn page_count(chunks: u32) -> u64 {
                Pool::pages(chunks).iter().map(|level| level.len() as u64).sum()
            }

            pub fn memory_bytes(&self) -> u64 {
                let pages: u64 = Pool::pages(self.chunks)
                    .iter()
                    .enumerate()
                    .map(|(level, held)| held.len() as u64 * if level == 0 { 6_144 } else { 2_048 })
                    .sum();
                u64::from(self.capacity(self.chunks)) * self.slot_bytes + pages
            }

            fn push_chunk(&mut self, faults: &mut Faults) -> Result<(), Refusal> {
                if self.capacity(self.chunks) >= self.id_limit {
                    return Err(Refusal::NodeLimit);
                }
                let calls = 1 + Pool::page_count(self.chunks + 1) - Pool::page_count(self.chunks);
                for _ in 0..calls {
                    if !faults.try_alloc() {
                        return Err(Refusal::NoMemory);
                    }
                }
                self.chunks += 1;
                self.slots.resize(self.capacity(self.chunks) as usize, Slot::Unbumped);
                Ok(())
            }

            fn pop_chunk(&mut self) -> u32 {
                let before = Pool::page_count(self.chunks);
                self.chunks -= 1;
                self.slots.truncate(self.capacity(self.chunks) as usize);
                (1 + before - Pool::page_count(self.chunks)) as u32
            }

            pub fn alloc(&mut self, growing: bool, faults: &mut Faults) -> Result<u32, Refusal> {
                if let Some(id) = self.free_head {
                    self.free_head = match self.slots[id as usize] {
                        Slot::Free(next) => next,
                        Slot::Unbumped | Slot::Live => panic!("the free list names {id}"),
                    };
                    self.free_len -= 1;
                    self.slots[id as usize] = Slot::Live;
                    return Ok(id);
                }
                if self.bumped >= self.usable() {
                    if !growing {
                        return Err(Refusal::Short);
                    }
                    self.push_chunk(faults)?;
                }
                let id = self.bumped;
                self.bumped += 1;
                self.slots[id as usize] = Slot::Live;
                Ok(id)
            }

            pub fn release(&mut self, id: u32) {
                assert_eq!(self.slots[id as usize], Slot::Live);
                self.slots[id as usize] = Slot::Free(self.free_head);
                self.free_head = Some(id);
                self.free_len += 1;
            }

            pub fn acquire(&mut self, need: u32, faults: &mut Faults) -> Result<u32, Refusal> {
                let before = self.clone();
                while self.owned_free() < need {
                    if let Err(refusal) = self.push_chunk(faults) {
                        *self = before;
                        return Err(refusal);
                    }
                }
                Ok(before.chunks)
            }

            pub fn settle(&mut self, snapshot: u32, keep: u32) {
                while self.spares().min(self.chunks.saturating_sub(snapshot)) > keep {
                    self.pop_chunk();
                }
            }

            pub fn truncate(&mut self) {
                self.bumped = 0;
                self.free_head = None;
                self.free_len = 0;
                self.slots.fill(Slot::Unbumped);
            }

            pub fn trim_step(&mut self, budget: u32, keep: u32) -> u32 {
                let mut freed = 0;
                while self.spares() > keep {
                    let before = self.clone();
                    let cost = self.pop_chunk();
                    if freed + cost > budget {
                        *self = before;
                        break;
                    }
                    freed += cost;
                }
                freed
            }
        }
    }

    use model::Refusal;

    fn refusal(error: OrderedMapError) -> Refusal {
        match error {
            OrderedMapError::NodeLimit => Refusal::NodeLimit,
            OrderedMapError::NoMemory => Refusal::NoMemory,
            OrderedMapError::HeapFull => panic!("a node pool has no heap"),
        }
    }

    #[derive(Clone, Copy, Debug)]
    enum Op {
        Alloc { fail_at: Option<u64> },
        Owned,
        Release(u32),
        Acquire { need: u32, fail_at: Option<u64> },
        End { keep: u32 },
        Truncate,
        Trim { budget: u32, keep: u32 },
    }

    /// What a walk reached; a property whose count reads zero is vacuous.
    #[derive(Default, Debug)]
    struct Reached {
        reuse: u64,
        refused: u64,
        node_limit: u64,
        owned: u64,
        settled: u64,
        trimmed: u64,
        cascades: u64,
        short_budget: u64,
        reentered: u64,
        two_levels: u64,
    }

    /// The pool beside the model, every answer compared, and the allocator's
    /// own account of what the pool holds.
    struct Pair<T> {
        pool: Pool<T>,
        model: model::Pool,
        live: BTreeMap<u32, u64>,
        tags: u64,
        held_bytes: i64,
        bracket: Option<(u32, u32)>,
        released: BTreeSet<u32>,
        truncated: bool,
        reached: Reached,
    }

    impl<T: Tagged> Pair<T> {
        fn new(id_limit: u32) -> Self {
            let mut pool = Pool::new();
            pool.id_limit = id_limit;
            let model = model::Pool {
                first: Pool::<T>::FIRST_CHUNK_NODES,
                chunk: Pool::<T>::CHUNK_NODES,
                id_limit,
                slot_bytes: size_of::<T>() as u64,
                chunks: 0,
                bumped: 0,
                free_head: None,
                free_len: 0,
                slots: Vec::new(),
            };
            Pair {
                pool,
                model,
                live: BTreeMap::new(),
                tags: 0,
                held_bytes: 0,
                bracket: None,
                released: BTreeSet::new(),
                truncated: false,
                reached: Reached::default(),
            }
        }

        /// Runs `op` on the pool with the `fail_at`-th `try` refused.
        /// Answers with it how many allocator calls it made.
        fn on_pool<R>(
            &mut self,
            fail_at: Option<u64>,
            op: impl FnOnce(&mut Pool<T>) -> R,
        ) -> (R, u64) {
            if let Some(nth) = fail_at {
                fault::arm(crate::fault::IDX_BACKING_REFUSE, FaultSpec::Nth(nth));
            }
            let (calls, bytes, freed) =
                (ALLOC.thread_allocations(), ALLOC.thread_bytes(), ALLOC.thread_freed_bytes());
            let answer = op(&mut self.pool);
            let calls = ALLOC.thread_allocations() - calls;
            let took = (ALLOC.thread_bytes() - bytes) as i64;
            let gave = (ALLOC.thread_freed_bytes() - freed) as i64;
            self.held_bytes += took - gave;
            if fail_at.is_some() {
                fault::disarm(crate::fault::IDX_BACKING_REFUSE);
            }
            (answer, calls)
        }

        fn issued(&mut self, id: u32, tag: u64) {
            assert!(self.live.insert(id, tag).is_none(), "id {id} issued while live");
            self.reached.reuse += u64::from(self.released.remove(&id));
            self.reached.reentered += u64::from(self.truncated);
        }

        fn apply(&mut self, op: Op) {
            match op {
                Op::Alloc { fail_at } => {
                    self.tags += 1;
                    let tag = self.tags;
                    let before = self.pool.reserved_bytes();
                    let (got, _) = self.on_pool(fail_at, |pool| pool.alloc(T::tagged(tag)));
                    let mut faults = model::Faults { calls: 0, fail_at };
                    let want = self.model.alloc(true, &mut faults);
                    assert_eq!(got.map_err(refusal), want, "{op:?}");
                    match want {
                        Ok(id) => self.issued(id, tag),
                        Err(Refusal::NodeLimit) => self.reached.node_limit += 1,
                        Err(Refusal::NoMemory | Refusal::Short) => {
                            self.reached.refused += 1;
                            assert_eq!(self.pool.reserved_bytes(), before, "a refused growth");
                        }
                    }
                }
                Op::Owned => {
                    self.tags += 1;
                    let tag = self.tags;
                    let (got, calls) = self.on_pool(None, |pool| pool.alloc_owned(T::tagged(tag)));
                    let mut faults = model::Faults { calls: 0, fail_at: None };
                    let want = self.model.alloc(false, &mut faults);
                    assert_eq!(got.map_err(|Short| Refusal::Short), want, "{op:?}");
                    assert_eq!(calls, 0, "an owned draw called the allocator");
                    if let Some((_, owed)) = &mut self.bracket {
                        assert!(want.is_ok() || *owed == 0, "an owed slot was refused");
                        *owed = owed.saturating_sub(1);
                    }
                    if let Ok(id) = want {
                        self.reached.owned += 1;
                        self.issued(id, tag);
                    }
                }
                Op::Release(id) => {
                    let ((), calls) = self.on_pool(None, |pool| pool.release(id));
                    assert_eq!(calls, 0, "a release called the allocator");
                    self.model.release(id);
                    self.live.remove(&id);
                    self.released.insert(id);
                }
                Op::Acquire { need, fail_at } => {
                    let before = self.model.clone();
                    let (got, _) = self.on_pool(fail_at, |pool| pool.acquire(need));
                    let mut faults = model::Faults { calls: 0, fail_at };
                    let want = self.model.acquire(need, &mut faults);
                    assert_eq!(got.map_err(refusal), want, "{op:?}");
                    match want {
                        Ok(snapshot) => self.bracket = Some((snapshot, need)),
                        Err(_) => {
                            self.reached.refused += 1;
                            assert_eq!(self.model, before, "a refused acquire");
                        }
                    }
                }
                Op::End { keep } => {
                    if let Some((snapshot, _)) = self.bracket.take() {
                        let before = self.model.chunks;
                        let ((), _) = self.on_pool(None, |pool| pool.settle(snapshot, keep));
                        self.model.settle(snapshot, keep);
                        self.reached.settled += u64::from(self.model.chunks < before);
                    }
                }
                Op::Truncate => {
                    let ((), calls) = self.on_pool(None, Pool::truncate);
                    assert_eq!(calls, 0, "a truncate called the allocator");
                    self.model.truncate();
                    self.live.clear();
                    self.released.clear();
                    self.truncated = true;
                }
                Op::Trim { budget, keep } => {
                    let spares = self.model.spares();
                    let chunks = self.model.chunks;
                    let (freed, _) = self.on_pool(None, |pool| pool.trim_step(budget, keep));
                    assert!(freed <= budget, "freed {freed} on a budget of {budget}");
                    assert_eq!(freed, self.model.trim_step(budget, keep), "{op:?}");
                    let popped = chunks - self.model.chunks;
                    self.reached.trimmed += u64::from(popped > 0);
                    self.reached.cascades += u64::from(freed > popped);
                    self.reached.short_budget +=
                        u64::from(spares > keep && freed == 0 && budget > 0);
                }
            }
            self.check(op);
        }

        fn check(&mut self, op: Op) {
            let (pool, model) = (&self.pool, &self.model);
            assert_eq!(pool.chunks.chunks(), model.chunks, "chunks after {op:?}");
            assert_eq!(pool.spare_chunks(), model.spares(), "spares after {op:?}");
            assert_eq!(pool.owned_free(), model.owned_free(), "owned free after {op:?}");
            assert_eq!(pool.free_len, model.free_len, "free list after {op:?}");
            assert_eq!(pool.reserved_bytes(), model.memory_bytes(), "memory after {op:?}");
            let held = i64::try_from(pool.reserved_bytes()).expect("test sizes");
            assert_eq!(held, self.held_bytes, "the allocator's account after {op:?}");
            self.reached.two_levels += u64::from(model.chunks > 256);
        }

        fn check_nodes(&mut self) {
            for (&id, &tag) in &self.live {
                assert_eq!(self.pool.get(id).tag(), tag, "live id {id} lost its node");
            }
            let ids: Vec<u32> = self.live.keys().copied().collect();
            for pair in ids.windows(2) {
                for (a, b) in [(pair[0], pair[1]), (pair[1], pair[0]), (ids[0], pair[1])] {
                    if a != b {
                        let (node_a, node_b) = self.pool.get2_mut(a, b);
                        assert_eq!((node_a.tag(), node_b.tag()), (self.live[&a], self.live[&b]));
                    }
                }
            }
        }
    }

    struct Rng(u64);

    impl Rng {
        fn below(&mut self, n: u64) -> u64 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            self.0 % n
        }
    }

    /// The operations the model's walks offer in a state, one drawn. A
    /// bracket is open between an acquire and its end.
    fn draw<T: Tagged>(pair: &Pair<T>, rng: &mut Rng) -> Op {
        let fail_at = [None, None, Some(1), Some(2), Some(3)][rng.below(5) as usize];
        let chunk = u64::from(Pool::<T>::CHUNK_NODES);
        if let Some(id) = pair.live.keys().nth(rng.below(pair.live.len() as u64 + 1) as usize)
            && rng.below(5) < 2
        {
            return Op::Release(*id);
        }
        if let Some((_, owed)) = pair.bracket {
            return match rng.below(4) {
                0 if owed == 0 => Op::End { keep: rng.below(2) as u32 },
                0 => Op::End { keep: POOL_SPARE_CHUNKS_KEEP },
                1..=3 if owed > 0 => Op::Owned,
                _ => Op::End { keep: 0 },
            };
        }
        match rng.below(16) {
            0..=8 => Op::Alloc { fail_at },
            9..=11 => {
                let need = [1, chunk + 1, 2 * chunk + 1][rng.below(3) as usize];
                Op::Acquire { need: need as u32, fail_at }
            }
            12 => Op::Owned,
            13 if rng.below(8) == 0 => Op::Truncate,
            _ => Op::Trim {
                budget: [0, 1, 2, 5, 16][rng.below(5) as usize],
                keep: rng.below(2) as u32,
            },
        }
    }

    fn walks<T: Tagged>(id_limit: u32, walks: u64, steps: u32, base: u32) -> Reached {
        let mut total = Reached::default();
        for walk in 1..=walks {
            let mut rng = Rng(0x9E37_79B9_7F4A_7C15 ^ walk.wrapping_mul(0xD1B5_4A32_D192_ED03));
            let mut pair = Pair::<T>::new(id_limit);
            if base > 0 {
                // Chunks under the walk, so it crosses a page's edge. Their
                // first node is kept live: the frontier stays above them.
                pair.apply(Op::Acquire { need: base, fail_at: None });
                for _ in 0..base {
                    pair.apply(Op::Owned);
                }
                pair.apply(Op::End { keep: 0 });
                pair.live.clear();
            }
            for step in 0..steps {
                let op = draw(&pair, &mut rng);
                pair.apply(op);
                if step % 64 == 63 {
                    pair.check_nodes();
                }
            }
            pair.check_nodes();
            let reached = pair.reached;
            total.reuse += reached.reuse;
            total.refused += reached.refused;
            total.node_limit += reached.node_limit;
            total.owned += reached.owned;
            total.settled += reached.settled;
            total.trimmed += reached.trimmed;
            total.cascades += reached.cascades;
            total.short_budget += reached.short_budget;
            total.reentered += reached.reentered;
            total.two_levels += reached.two_levels;
        }
        total
    }

    /// Reached by every geometry's walks, whatever its chunk.
    fn assert_reached(reached: &Reached) {
        assert!(reached.reuse > 0, "VACUOUS: no id was reused");
        assert!(reached.refused > 0, "VACUOUS: nothing was refused");
        assert!(reached.owned > 0, "VACUOUS: no owned draw");
        assert!(reached.settled > 0, "VACUOUS: no close returned a chunk");
        assert!(reached.trimmed > 0, "VACUOUS: no trim freed a chunk");
        assert!(reached.reentered > 0, "VACUOUS: nothing was issued after a truncate");
    }

    #[test]
    fn the_shipped_chunks_answer_as_the_model() {
        assert_eq!((Pool::<Shipped>::FIRST_CHUNK_NODES, Pool::<Shipped>::CHUNK_NODES), (16, 64));
        let reached = walks::<Shipped>(NONE, 64, 1024, 0);
        assert_reached(&reached);
    }

    #[test]
    fn two_slot_chunks_answer_as_the_model_up_to_the_id_limit() {
        assert_eq!((Pool::<Wide>::FIRST_CHUNK_NODES, Pool::<Wide>::CHUNK_NODES), (2, 2));
        let reached = walks::<Wide>(11, 128, 256, 0);
        assert_reached(&reached);
        assert!(reached.node_limit > 0, "VACUOUS: the id limit was not met");
        assert!(reached.cascades > 0, "VACUOUS: no trim emptied a page");
        assert!(reached.short_budget > 0, "VACUOUS: no budget was short");
    }

    #[test]
    fn a_page_edge_answers_as_the_model() {
        assert_eq!((Pool::<Widest>::FIRST_CHUNK_NODES, Pool::<Widest>::CHUNK_NODES), (1, 1));
        // The edge that adds the second level, then one inside it, where an
        // emptied leaf page has a level that outlives it.
        for base in [254, 510] {
            let reached = walks::<Widest>(NONE, 8, 192, base);
            assert!(reached.two_levels > 0, "VACUOUS: the second level of pages was not met");
            assert!(reached.cascades > 0, "VACUOUS: no trim emptied a page");
        }
    }

    #[test]
    fn ids_at_chunk_edges_name_their_slots() {
        let mut pair = Pair::<Shipped>::new(NONE);
        for _ in 0..=145 {
            pair.apply(Op::Alloc { fail_at: None });
        }
        let edges = [0u32, 15, 16, 17, 79, 80, 81, 143, 144, 145];
        for a in edges {
            for b in edges {
                if a != b {
                    let (node_a, node_b) = pair.pool.get2_mut(a, b);
                    assert_eq!((node_a.tag(), node_b.tag()), (pair.live[&a], pair.live[&b]));
                }
            }
        }
        pair.check_nodes();
    }

    /// Every `try` of an acquire refused in turn, across a page edge: the
    /// pool is what it was, and the plant engaged each time.
    #[test]
    fn a_refused_acquire_returns_every_chunk_and_page() {
        let mut pair = Pair::<Widest>::new(NONE);
        pair.apply(Op::Acquire { need: 255, fail_at: None });
        for _ in 0..255 {
            pair.apply(Op::Owned);
        }
        pair.apply(Op::End { keep: 0 });
        // Chunks 255, 256 and 257: three chunks, a leaf page and its root.
        for nth in 1..=5 {
            let before = pair.held_bytes;
            pair.apply(Op::Acquire { need: 3, fail_at: Some(nth) });
            assert!(pair.bracket.is_none(), "the {nth}th try was not refused");
            assert_eq!(pair.held_bytes, before, "the {nth}th refusal kept something");
            assert_eq!(pair.model.chunks, 255);
        }
        assert_eq!(pair.reached.refused, 5, "VACUOUS: the plant did not engage");
        pair.apply(Op::Acquire { need: 3, fail_at: Some(6) });
        assert!(pair.bracket.is_some(), "an acquire of three chunks makes five allocations");
    }

    /// The last released id again. The free mark is a debug build's; a
    /// release build writes none and cannot tell.
    #[cfg(debug_assertions)]
    #[test]
    fn a_second_release_of_an_id_is_caught() {
        let mut pool = Pool::<Shipped>::new();
        let id = pool.alloc(Leaf::new()).expect("no refusal is armed");
        pool.release(id);
        let again = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| pool.release(id)));
        assert!(again.is_err(), "a free id was released again");
    }

    #[test]
    fn a_release_makes_no_allocator_call() {
        let mut pair = Pair::<Shipped>::new(NONE);
        pair.apply(Op::Alloc { fail_at: None });
        pair.apply(Op::Release(0));
    }

    #[test]
    fn a_spare_chunk_is_counted() {
        let mut pair = Pair::<Shipped>::new(NONE);
        pair.apply(Op::Acquire { need: 1, fail_at: None });
        assert_eq!(pair.pool.spare_chunks(), 1, "VACUOUS: the chunk is not a spare");
    }

    #[test]
    fn a_trim_step_keeps_to_its_budget() {
        let mut pair = Pair::<Shipped>::new(NONE);
        pair.apply(Op::Alloc { fail_at: None });
        pair.apply(Op::Acquire { need: 17, fail_at: None });
        pair.apply(Op::End { keep: 1 });
        // The spare chunk and the leaf page it alone needs: two allocations.
        pair.apply(Op::Trim { budget: 1, keep: 0 });
        assert_eq!(pair.model.chunks, 2, "one allocation does not cover a chunk and its page");
        pair.apply(Op::Trim { budget: 2, keep: 0 });
        assert_eq!(pair.model.chunks, 1);
    }
}
