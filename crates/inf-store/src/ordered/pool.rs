//! The node pool of an ordered map: chunks behind one flat table, a bump
//! frontier and a free list through the freed nodes. A chunk is allocated
//! once and never regrown, so growth moves no node and a release makes no
//! allocator call.

use super::directory::{Refused, reserve};
use super::table::{POOL_NODES_MAX, Table, capacity, chunk_nodes, locate, next_id};
use super::{NONE, OrderedMapError};
use crate::limits::POOL_CHUNKS_MAX;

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
    chunks: Table<Vec<T>>,
    /// The ids the frontier issued since the last truncate, by count.
    bumped: u32,
    /// The id it issues next: past `bumped` by the holes before it.
    frontier: u32,
    free_head: u32,
    free_len: u32,
    /// Owned-only draws that found nothing owned.
    shorts: u64,
    /// The nodes a table's chunks hold, lowered by tests to reach `NodeLimit`.
    #[cfg(test)]
    id_limit: u32,
}

impl<T> Pool<T> {
    pub(super) fn new() -> Self {
        Pool {
            chunks: Table::new(),
            bumped: 0,
            frontier: 0,
            free_head: NONE,
            free_len: 0,
            shorts: 0,
            #[cfg(test)]
            id_limit: POOL_NODES_MAX,
        }
    }

    /// The ids a pool may issue, by count: what its table's chunks hold, or
    /// fewer in a test. The pool's growth and the admit's id test read it
    /// alike.
    pub(super) fn id_limit(&self) -> u32 {
        #[cfg(test)]
        {
            self.id_limit
        }
        #[cfg(not(test))]
        {
            POOL_NODES_MAX
        }
    }

    /// Lowers the id limit, so a test reaches `NodeLimit` without issuing
    /// 67 million ids.
    #[cfg(test)]
    pub(super) fn set_id_limit(&mut self, limit: u32) {
        self.id_limit = limit;
    }

    /// Slots of the first `chunks` chunks that an id can name.
    fn usable(&self, chunks: u32) -> u32 {
        let limit = self.id_limit();
        u32::try_from(capacity(chunks)).map_or(limit, |held| held.min(limit))
    }

    /// Slots a draw can take with no allocator call.
    pub(super) fn owned_free(&self) -> u32 {
        self.free_len + lowered(self.usable(self.chunks.chunks()), self.bumped)
    }

    /// Ids issued since the last truncate, released ones included.
    pub(super) fn issued(&self) -> u32 {
        self.bumped
    }

    /// Nodes a holder of the pool has.
    pub(super) fn live(&self) -> u32 {
        lowered(self.bumped, self.free_len)
    }

    /// The chunks past the held ones that bring the free slots to `need`:
    /// arithmetic alone, so a need past the limit is refused before the
    /// allocator is asked.
    fn chunks_short(&self, need: u32) -> Result<u32, OrderedMapError> {
        let held = self.chunks.chunks();
        let bumped = u64::from(self.bumped) + u64::from(need.saturating_sub(self.free_len));
        if bumped > u64::from(self.id_limit()) {
            return Err(OrderedMapError::NodeLimit);
        }
        // Ends at the table's limit, whose chunks hold every id there is.
        let mut chunks = held;
        while capacity(chunks) < bumped {
            chunks += 1;
        }
        debug_assert!(chunks <= POOL_CHUNKS_MAX, "a table past its limit");
        Ok(chunks - held)
    }

    /// Takes the next `count` chunks and, at most once, a larger table for
    /// them. A refusal leaves the pool as it was.
    fn grow(&mut self, count: u32) -> Result<(), OrderedMapError> {
        self.chunks
            .grow(count, |chunk| reserve(chunk_nodes(chunk) as usize))
            .map_err(|Refused| OrderedMapError::NoMemory)
    }

    pub(super) fn reserved_bytes(&self) -> u64 {
        #[cfg(not(inf_canary_pool_spare_uncounted))]
        let counted = self.chunks.chunks();
        #[cfg(inf_canary_pool_spare_uncounted)]
        let counted = self.entered_chunks();
        capacity(counted) * size_of::<T>() as u64 + self.chunks.bytes()
    }

    pub(super) fn slack_bytes(&self) -> u64 {
        let unissued = lowered(capacity(self.chunks.chunks()), u64::from(self.bumped));
        (unissued + u64::from(self.free_len)) * size_of::<T>() as u64
    }

    /// Whether the frontier issued `id` since the last truncate: it did not
    /// issue one past itself, nor one in the hole past a smaller chunk.
    fn has_issued(&self, id: u32) -> bool {
        let (chunk, slot) = locate(id);
        id < self.frontier && slot < chunk_nodes(chunk) as usize
    }

    /// A chunk that is not held reads as an empty one, so an id past the
    /// held chunks is an out-of-bounds index, and one in a hole is past its
    /// chunk's end. A chunk the frontier has not re-entered since a truncate
    /// still holds its stale nodes: an id there reads one, and a debug build
    /// alone refuses it. The instance stamp (ADR-0213) keeps such an id from
    /// being held.
    #[inline]
    pub(super) fn get(&self, id: u32) -> &T {
        debug_assert!(self.has_issued(id), "an id names an issued slot");
        let (chunk, slot) = locate(id);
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
        debug_assert!(self.has_issued(id), "an id names an issued slot");
        let (chunk, slot) = locate(id);
        &mut self.nodes_mut(chunk)[slot]
    }

    /// Two distinct nodes mutably (the safe split-borrow pattern).
    pub(super) fn get2_mut(&mut self, a: u32, b: u32) -> (&mut T, &mut T) {
        assert!(a != b, "get2_mut requires distinct ids");
        debug_assert!(self.has_issued(a), "an id names an issued slot");
        debug_assert!(self.has_issued(b), "an id names an issued slot");
        let ((chunk_a, a), (chunk_b, b)) = (locate(a), locate(b));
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
            self.grow(self.chunks_short(1)?)?;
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
        if self.bumped >= self.usable(self.chunks.chunks()) {
            self.shorts += 1;
            return Err(Short);
        }
        let id = self.frontier;
        let (chunk, slot) = locate(id);
        debug_assert_eq!(
            capacity(chunk) + slot as u64,
            u64::from(self.bumped),
            "the frontier is where the count puts it"
        );
        let nodes = self.chunks.get_mut(chunk).expect("the frontier is in a held chunk");
        if slot == 0 {
            // What a truncate left behind.
            nodes.clear();
        }
        debug_assert_eq!(nodes.len(), slot, "a chunk's length is its bump mark");
        assert!(nodes.len() < nodes.capacity(), "a node chunk is never regrown");
        nodes.push(node);
        self.bumped += 1;
        self.frontier = next_id(id);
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
            debug_assert!(self.has_issued(id), "a released id was issued");
            debug_assert!(!self.get(id).is_free(), "a released id is live");
        }
        self.get_mut(id).set_free(next);
        self.free_head = id;
        self.free_len += 1;
    }
}

impl<T> Pool<T> {
    /// Owns `need` free slots; `Ok` is the chunk count it started from. A
    /// refusal leaves the pool as it was, its table included.
    pub(super) fn acquire(&mut self, need: u32) -> Result<u32, OrderedMapError> {
        let snapshot = self.chunks.chunks();
        let short = self.chunks_short(need)?;
        // The plant: a chunk taken though none is short, a spare the close
        // then returns, so every reservation takes and frees one.
        self.grow(short.max(u32::from(cfg!(inf_canary_acquire_takes_fresh))))?;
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
        let rest = self.usable(lowered(self.chunks.chunks(), taken));
        // Spares were never entered, so the ids issued all sit below them.
        let without = self.free_len + lowered(rest, self.bumped);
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
        let (chunk, slot) = locate(self.frontier);
        chunk + u32::from(slot > 0)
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
        self.frontier = 0;
        self.free_head = NONE;
        self.free_len = 0;
    }

    /// Frees spare chunks from the end, down to `keep`, while `budget`
    /// covers a chunk and the table it leaves too large. Answers the
    /// allocations freed.
    pub(super) fn trim_step(&mut self, budget: u32, keep: u32) -> u32 {
        let mut freed = 0;
        while self.spare_chunks() > keep {
            #[cfg(not(inf_canary_trim_unbounded))]
            if 1 + u32::from(self.chunks.cuts_at_pop()) > budget - freed {
                break;
            }
            self.chunks.pop();
            freed += 1 + self.chunks.cut();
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
        type Read = fn(&mut Pool<Leaf<VarKey, 32>>, u32);
        let reads: [Read; 3] = [
            |pool, id| _ = core::hint::black_box(pool.get(id).count),
            |pool, id| pool.get_mut(id).count = 0,
            |pool, id| _ = core::hint::black_box(pool.get2_mut(0, id).1.count),
        ];
        for read in reads {
            // The frontier's own id, the next one issued, and a later chunk's.
            for id in [1, 1_025] {
                let mut pool = Pool::new();
                for _ in 0..40 {
                    pool.alloc(Leaf::new()).expect("no refusal is armed");
                }
                pool.truncate();
                assert_eq!(pool.alloc(Leaf::new()), Ok(0));
                let stale = std::panic::AssertUnwindSafe(|| read(&mut pool, id));
                let caught = std::panic::catch_unwind(stale).expect_err("a stale slot was read");
                let said = caught.downcast_ref::<&str>();
                assert_eq!(said, Some(&"an id names an issued slot"), "{id}");
            }
        }
    }

    /// The ids past a chunk under 1,024 nodes are issued to nobody: a read of
    /// one ends the process, in every build, and a debug build names it.
    #[test]
    fn an_id_in_a_hole_names_no_slot() {
        type Read = fn(&mut Pool<Leaf<VarKey, 32>>, u32);
        let reads: [Read; 4] = [
            |pool, id| _ = core::hint::black_box(pool.get(id).count),
            |pool, id| pool.get_mut(id).count = 0,
            |pool, id| _ = core::hint::black_box(pool.get2_mut(0, id).1.count),
            |pool, id| _ = core::hint::black_box(pool.get2_mut(id, 1_024).0.count),
        ];
        for read in reads {
            // Past the first chunk's 16 nodes and before the second's first id.
            for hole in [16, 63, 64, 1_023] {
                let mut pool = Pool::new();
                for _ in 0..40 {
                    pool.alloc(Leaf::new()).expect("no refusal is armed");
                }
                assert_eq!(pool.get(1_024 + 23).count, 0, "the last id issued");
                let faulty = std::panic::AssertUnwindSafe(|| read(&mut pool, hole));
                let caught = std::panic::catch_unwind(faulty).expect_err("a hole was read");
                if cfg!(debug_assertions) {
                    let said = caught.downcast_ref::<&str>();
                    assert_eq!(said, Some(&"an id names an issued slot"), "{hole}");
                }
            }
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
                pool.frontier = 2 * 1_024 + 1;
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

    /// The shipped leaf, and a node small enough to fill chunks of every size.
    type Shipped = Leaf<VarKey, 32>;
    type Small = Slab<8>;

    /// The oracle: the node pool's state machine, by counts and sets over a
    /// list of the chunks' sizes. Its table is the table's own oracle. It
    /// shares no code with the pool.
    mod model {
        use super::table_model::Table;

        /// The nodes of a pool's chunks, in order.
        fn size(chunk: u32) -> u32 {
            match chunk {
                0 => 16,
                1..=8 => 64,
                9..=16 => 128,
                17..=24 => 256,
                25..=32 => 512,
                _ => 1_024,
            }
        }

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
            pub id_limit: u32,
            pub slot_bytes: u64,
            pub table: Table,
            pub bumped: u32,
            pub free_head: Option<u32>,
            pub free_len: u32,
            /// By the order of issue, holes left out.
            pub slots: Vec<Slot>,
        }

        /// The id of the `nth` slot, and the slot an id names.
        pub fn id_of(nth: u32) -> u32 {
            let (mut chunk, mut slot) = (0, nth);
            while slot >= size(chunk) {
                slot -= size(chunk);
                chunk += 1;
            }
            chunk * 1_024 + slot
        }

        pub fn nth_of(id: u32) -> usize {
            assert!(id % 1_024 < size(id / 1_024), "{id} is in a hole");
            (capacity(id / 1_024) + id % 1_024) as usize
        }

        pub fn capacity(chunks: u32) -> u32 {
            (0..chunks).map(size).sum()
        }

        impl Pool {
            pub fn usable(&self) -> u32 {
                capacity(self.table.chunks).min(self.id_limit)
            }

            pub fn entered(&self) -> u32 {
                (0..self.table.chunks).filter(|&chunk| capacity(chunk) < self.bumped).count() as u32
            }

            pub fn spares(&self) -> u32 {
                self.table.chunks - self.entered()
            }

            pub fn owned_free(&self) -> u32 {
                let usable = self.usable() as usize;
                let held = self.slots.iter().take(usable);
                held.filter(|slot| **slot != Slot::Live).count() as u32
            }

            pub fn memory_bytes(&self) -> u64 {
                let nodes = u64::from(capacity(self.table.chunks)) * self.slot_bytes;
                nodes + 24 * u64::from(self.table.room)
            }

            fn resized(&mut self) {
                self.slots.resize(capacity(self.table.chunks) as usize, Slot::Unbumped);
            }

            /// Every chunk `need` lacks, or none: the limit first, then the
            /// allocator, `fail_at` counting its calls.
            fn grow(&mut self, need: u32, fail_at: Option<u64>) -> Result<(), Refusal> {
                let held = self.owned_free();
                let usable = self.usable();
                if need > held && self.id_limit - usable < need - held {
                    return Err(Refusal::NodeLimit);
                }
                let mut count = 0;
                while self.owned_free() + capacity(self.table.chunks + count).min(self.id_limit)
                    - usable
                    < need
                {
                    count += 1;
                }
                self.table.grow(count, fail_at).map_err(|_| Refusal::NoMemory)?;
                self.resized();
                Ok(())
            }

            pub fn alloc(&mut self, growing: bool, fail_at: Option<u64>) -> Result<u32, Refusal> {
                if let Some(id) = self.free_head {
                    self.free_head = match self.slots[nth_of(id)] {
                        Slot::Free(next) => next,
                        Slot::Unbumped | Slot::Live => panic!("the free list names {id}"),
                    };
                    self.free_len -= 1;
                    self.slots[nth_of(id)] = Slot::Live;
                    return Ok(id);
                }
                if self.bumped >= self.usable() {
                    if !growing {
                        return Err(Refusal::Short);
                    }
                    self.grow(1, fail_at)?;
                }
                let id = id_of(self.bumped);
                self.slots[self.bumped as usize] = Slot::Live;
                self.bumped += 1;
                Ok(id)
            }

            pub fn release(&mut self, id: u32) {
                assert_eq!(self.slots[nth_of(id)], Slot::Live);
                self.slots[nth_of(id)] = Slot::Free(self.free_head);
                self.free_head = Some(id);
                self.free_len += 1;
            }

            pub fn acquire(&mut self, need: u32, fail_at: Option<u64>) -> Result<u32, Refusal> {
                let before = self.table.chunks;
                self.grow(need, fail_at).map(|()| before)
            }

            /// Chunks go and the table's room stays.
            pub fn settle(&mut self, snapshot: u32, keep: u32) {
                let taken = self.spares().min(self.table.chunks.saturating_sub(snapshot));
                self.table.chunks -= taken.saturating_sub(keep);
                self.resized();
            }

            pub fn truncate(&mut self) {
                self.bumped = 0;
                self.free_head = None;
                self.free_len = 0;
                self.slots.fill(Slot::Unbumped);
            }

            /// `refused`: no smaller table is had.
            pub fn trim_step(&mut self, budget: u32, keep: u32, refused: bool) -> u32 {
                let mut freed = 0;
                while self.spares() > keep
                    && let Some(cost) = self.table.trim(budget - freed, refused)
                {
                    freed += cost;
                }
                self.resized();
                freed
            }
        }
    }

    use crate::ordered::table::tests::model as table_model;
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
        Trim { budget: u32, keep: u32, refused: bool },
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
        cut: u64,
        cut_refused: u64,
        short_budget: u64,
        reentered: u64,
        moved: u64,
        room_kept: u64,
        chunks: u32,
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
            pool.set_id_limit(id_limit);
            let model = model::Pool {
                id_limit,
                slot_bytes: size_of::<T>() as u64,
                table: table_model::Table::default(),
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
            self.step(op);
            self.check(op);
        }

        /// `count` nodes under a walk, compared once.
        fn fill(&mut self, count: u32) {
            let op = Op::Alloc { fail_at: None };
            (0..count).for_each(|_| self.step(op));
            self.check(op);
            self.reached = Reached::default();
        }

        /// `op` on both, their answers compared.
        fn step(&mut self, op: Op) {
            let table = self.model.table;
            match op {
                Op::Alloc { fail_at } => {
                    self.tags += 1;
                    let tag = self.tags;
                    let before = self.pool.reserved_bytes();
                    let (got, _) = self.on_pool(fail_at, |pool| pool.alloc(T::tagged(tag)));
                    let want = self.model.alloc(true, fail_at);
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
                    let want = self.model.alloc(false, None);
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
                    let want = self.model.acquire(need, fail_at);
                    assert_eq!(got.map_err(refusal), want, "{op:?}");
                    match want {
                        Ok(snapshot) => self.bracket = Some((snapshot, need)),
                        Err(refusal) => {
                            self.reached.refused += u64::from(refusal == Refusal::NoMemory);
                            self.reached.node_limit += u64::from(refusal == Refusal::NodeLimit);
                            assert_eq!(self.model, before, "a refused acquire");
                        }
                    }
                }
                Op::End { keep } => {
                    if let Some((snapshot, _)) = self.bracket.take() {
                        let ((), _) = self.on_pool(None, |pool| pool.settle(snapshot, keep));
                        self.model.settle(snapshot, keep);
                        let left = self.model.table;
                        self.reached.settled += u64::from(left.chunks < table.chunks);
                        self.reached.room_kept += u64::from(left.room > 2 * left.chunks.max(4));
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
                Op::Trim { budget, keep, refused } => {
                    let spares = self.model.spares();
                    let step = |pool: &mut Pool<T>| pool.trim_step(budget, keep);
                    // Every smaller table refused, or none.
                    let (freed, _) = if refused {
                        fault::arm(crate::fault::IDX_BACKING_REFUSE, FaultSpec::Always);
                        let answer = self.on_pool(None, step);
                        fault::disarm(crate::fault::IDX_BACKING_REFUSE);
                        answer
                    } else {
                        self.on_pool(None, step)
                    };
                    assert!(freed <= budget, "freed {freed} on a budget of {budget}");
                    assert_eq!(freed, self.model.trim_step(budget, keep, refused), "{op:?}");
                    let left = self.model.table;
                    let popped = table.chunks - left.chunks;
                    self.reached.trimmed += u64::from(popped > 0);
                    self.reached.cut += u64::from(freed > popped);
                    let over = left.chunks > 0 && left.room > 4 * left.chunks.max(1);
                    self.reached.cut_refused += u64::from(refused && popped > 0 && over);
                    self.reached.short_budget +=
                        u64::from(spares > keep && freed == 0 && budget > 0);
                }
            }
            self.reached.moved += u64::from(table.chunks > 0 && self.model.table.room > table.room);
            self.reached.chunks = self.reached.chunks.max(self.model.table.chunks);
        }

        fn check(&mut self, op: Op) {
            let (pool, model) = (&self.pool, &self.model);
            assert_eq!(pool.chunks.chunks(), model.table.chunks, "chunks after {op:?}");
            assert_eq!(pool.spare_chunks(), model.spares(), "spares after {op:?}");
            assert_eq!(pool.owned_free(), model.owned_free(), "owned free after {op:?}");
            assert_eq!(pool.free_len, model.free_len, "free list after {op:?}");
            assert_eq!(pool.issued(), model.bumped, "ids issued after {op:?}");
            assert_eq!(pool.reserved_bytes(), model.memory_bytes(), "memory after {op:?}");
            let held = i64::try_from(pool.reserved_bytes()).expect("test sizes");
            assert_eq!(held, self.held_bytes, "the allocator's account after {op:?}");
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
    /// bracket is open between an acquire and its end. `keep` bounds the
    /// trims from below, so a walk above it stays at its doubling.
    fn draw<T: Tagged>(pair: &Pair<T>, rng: &mut Rng) -> Op {
        let fail_at = [None, None, Some(1), Some(2), Some(3)][rng.below(5) as usize];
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
            9..=11 => Op::Acquire { need: [1, 65, 129, 700][rng.below(4) as usize], fail_at },
            12 => Op::Owned,
            13 if rng.below(8) == 0 => Op::Truncate,
            _ => Op::Trim {
                budget: [0, 1, 2, 5, 16][rng.below(5) as usize],
                keep: rng.below(2) as u32,
                refused: rng.below(4) == 0,
            },
        }
    }

    /// `base` chunks under each walk, their nodes live, so that it crosses
    /// the edge above them; 0 for a walk from an empty pool.
    fn walks<T: Tagged>(id_limit: u32, walks: u64, steps: u32, base: u32) -> Reached {
        let mut total = Reached::default();
        for walk in 1..=walks {
            let mut rng = Rng(0x9E37_79B9_7F4A_7C15 ^ walk.wrapping_mul(0xD1B5_4A32_D192_ED03));
            let mut pair = Pair::<T>::new(id_limit);
            pair.fill(model::capacity(base));
            // The walk releases none of them, so the frontier stays above
            // them until it truncates.
            let under = std::mem::take(&mut pair.live);
            for step in 0..steps {
                let op = draw(&pair, &mut rng);
                pair.apply(op);
                if step % 64 == 63 {
                    pair.check_nodes();
                }
            }
            if !pair.truncated {
                pair.live.extend(under);
            }
            pair.check_nodes();
            let reached = pair.reached;
            total.reuse += reached.reuse;
            total.refused += reached.refused;
            total.node_limit += reached.node_limit;
            total.owned += reached.owned;
            total.settled += reached.settled;
            total.trimmed += reached.trimmed;
            total.cut += reached.cut;
            total.cut_refused += reached.cut_refused;
            total.short_budget += reached.short_budget;
            total.reentered += reached.reentered;
            total.moved += reached.moved;
            total.room_kept += reached.room_kept;
            total.chunks = total.chunks.max(reached.chunks);
        }
        total
    }

    /// Reached by every geometry's walks, whatever the node and the base.
    fn assert_reached(reached: &Reached) {
        for (what, times) in [
            ("an id reused", reached.reuse),
            ("a refusal of the allocator", reached.refused),
            ("an owned draw", reached.owned),
            ("a chunk returned by a close", reached.settled),
            ("a chunk freed by a trim", reached.trimmed),
            ("an id issued after a truncate", reached.reentered),
        ] {
            assert!(times > 0, "VACUOUS: {what}: {reached:?}");
        }
    }

    #[test]
    fn the_shipped_leaf_answers_as_the_model() {
        let reached = walks::<Shipped>(POOL_NODES_MAX, 64, 1024, 0);
        assert_reached(&reached);
        assert!(reached.cut > 0, "VACUOUS: no trim cut a table");
        assert!(reached.cut_refused > 0, "VACUOUS: no smaller table was refused");
        assert!(reached.short_budget > 0, "VACUOUS: no budget was short");
    }

    /// Three chunks and no fourth, as the shipped limit would have it past
    /// 65,536: the refusal is typed and nothing is asked of the allocator. A
    /// limit inside a chunk, which a test of the admit sets, holds as well.
    #[test]
    fn a_pool_ends_at_its_limit() {
        for limit in [model::capacity(3), model::capacity(3) - 7] {
            ends_at(limit);
        }
    }

    fn ends_at(limit: u32) {
        let reached = walks::<Small>(limit, 128, 512, 0);
        assert_reached(&reached);
        assert!(reached.node_limit > 0, "VACUOUS: the limit was not met");
        assert_eq!(reached.chunks, 3, "a pool of three chunks at most");

        let mut pair = Pair::<Small>::new(limit);
        for (need, granted) in [(limit + 1, false), (u32::MAX, false), (limit, true)] {
            let ((), calls) = pair.on_pool(None, |pool| {
                let got = pool.acquire(need);
                assert_eq!(got, if granted { Ok(0) } else { Err(OrderedMapError::NodeLimit) });
            });
            assert_eq!(calls, if granted { 4 } else { 0 }, "allocator calls for {need}");
        }
        for _ in 0..limit {
            pair.pool.alloc_owned(Slab::tagged(0)).expect("an owned slot");
        }
        assert_eq!(pair.pool.alloc(Slab::tagged(0)), Err(OrderedMapError::NodeLimit));
        assert_eq!(pair.pool.chunks(), 3);
    }

    /// Each edge a walk can cross: a table's doublings, and the first chunk
    /// of every size.
    #[test]
    fn a_doubling_and_a_new_size_answer_as_the_model() {
        for base in [3, 4, 8, 15, 16, 24, 32] {
            let reached = walks::<Small>(POOL_NODES_MAX, 12, 384, base);
            assert_reached(&reached);
            assert!(reached.chunks > base, "VACUOUS: no chunk past {base}");
            assert!(reached.moved > 0 || base == 24, "VACUOUS: no table moved at {base}");
            assert!(reached.cut > 0, "VACUOUS: no trim cut a table of {base}");
            assert!(reached.room_kept > 0 || base > 4, "VACUOUS: no close kept a table's room");
        }
    }

    /// The first and the last slot of every size of chunk, two at once in
    /// one chunk and across two.
    #[test]
    fn ids_at_chunk_edges_name_their_slots() {
        let mut pair = Pair::<Small>::new(POOL_NODES_MAX);
        pair.fill(model::capacity(34) + 2);
        let mut edges = Vec::new();
        for chunk in [0, 1, 2, 8, 9, 16, 17, 24, 25, 32, 33, 34] {
            let first = model::capacity(chunk);
            edges.extend([first.saturating_sub(1), first, first + 1].map(model::id_of));
        }
        edges.dedup();
        for &a in &edges {
            for &b in &edges {
                if a != b {
                    let (node_a, node_b) = pair.pool.get2_mut(a, b);
                    assert_eq!((node_a.tag(), node_b.tag()), (pair.live[&a], pair.live[&b]));
                }
            }
        }
        pair.check_nodes();
    }

    /// Every `try` of an acquire refused in turn, in a table's room and at
    /// its doubling: the pool is what it was, and the plant engaged each time.
    #[test]
    fn a_refused_acquire_returns_every_chunk_and_its_table() {
        // Chunks 2 to 4 are three chunks and a table; 5 to 7 three chunks.
        for (held, tries) in [(2, 4), (5, 3)] {
            let mut pair = Pair::<Small>::new(POOL_NODES_MAX);
            pair.fill(model::capacity(held));
            let need = model::capacity(held + 3) - model::capacity(held);
            for nth in 1..=tries {
                let before = (pair.held_bytes, pair.pool.chunks.bytes());
                pair.apply(Op::Acquire { need, fail_at: Some(nth) });
                assert!(pair.bracket.is_none(), "the {nth}th try was not refused");
                let after = (pair.held_bytes, pair.pool.chunks.bytes());
                assert_eq!(after, before, "the {nth}th refusal kept something");
                assert_eq!(pair.model.table.chunks, held);
            }
            assert_eq!(pair.reached.refused, tries, "VACUOUS: the plant did not engage");
            pair.apply(Op::Acquire { need, fail_at: Some(tries + 1) });
            assert!(pair.bracket.is_some(), "{tries} allocations make three chunks from {held}");
        }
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
        let mut pair = Pair::<Shipped>::new(POOL_NODES_MAX);
        pair.apply(Op::Alloc { fail_at: None });
        pair.apply(Op::Release(0));
    }

    #[test]
    fn a_spare_chunk_is_counted() {
        let mut pair = Pair::<Shipped>::new(POOL_NODES_MAX);
        pair.apply(Op::Acquire { need: 1, fail_at: None });
        assert_eq!(pair.pool.spare_chunks(), 1, "VACUOUS: the chunk is not a spare");
    }

    #[test]
    fn a_trim_step_keeps_to_its_budget() {
        let trim = |budget| Op::Trim { budget, keep: 0, refused: false };
        let mut pair = Pair::<Shipped>::new(POOL_NODES_MAX);
        pair.apply(Op::Alloc { fail_at: None });
        // Five chunks and room for eight; one is left in room for four.
        pair.apply(Op::Acquire { need: model::capacity(5) - 1, fail_at: None });
        pair.apply(Op::End { keep: POOL_CHUNKS_MAX });
        for (budget, chunks, room) in
            [(1, 4, 8), (0, 4, 8), (2, 2, 8), (1, 2, 8), (2, 1, 4), (2, 1, 4)]
        {
            pair.apply(trim(budget));
            let left = pair.model.table;
            assert_eq!((left.chunks, left.room), (chunks, room), "a budget of {budget}");
        }
        pair.apply(Op::Truncate);
        pair.apply(trim(1));
        assert_eq!(pair.model.table.chunks, 1, "the last chunk takes its table with it");
        pair.apply(trim(2));
        assert_eq!(pair.pool.reserved_bytes(), 0, "an emptied pool holds nothing");
    }
}
