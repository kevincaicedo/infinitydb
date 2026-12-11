//! Which index trees of a cell a trim can free something of, found without a
//! walk of the trees. A tree is marked while a trim step that keeps
//! `POOL_SPARE_CHUNKS_KEEP` spares a pool can free something of it; a store
//! keeps a mask of its marked trees by attach ordinal, and the cell a count
//! of the stores whose mask is not zero. Every mutation of an attached tree
//! passes through [`MarkedTree`], which keeps the mark, and whose drop counts
//! what it frees at once: no site can do either uncounted.

use core::num::NonZeroU32;
use core::ops::Deref;
use std::cell::Cell;
#[cfg(feature = "doc")]
use std::cell::RefCell;
use std::rc::Rc;

use crate::index_alias::AliasView;
use crate::index_key::IndexKeyType;
#[cfg(feature = "doc")]
use crate::index_maint::IndexReplay;
#[cfg(feature = "doc")]
use crate::index_reconcile::NotedRefs;
use crate::index_registry::{INDEXES_PER_NODE_MAX, IndexMemory, IndexTree};
use crate::instance::{InstanceIssuer, InstanceStamp};
use crate::limits::{IDX_RECLAIM_QUEUE_MAX, POOL_SPARE_CHUNKS_KEEP};
use crate::ordered::{AppendError, Keep, OrderedMapError, PkRef, Taken, TreeStage};

const _: () = assert!(INDEXES_PER_NODE_MAX <= u64::BITS as usize, "a mask bit an attach ordinal");

/// What a cell's attached trees add up to, and the cell's bracket guard;
/// the keyspace's, shared with its stores. Population: cell.
#[derive(Clone, Debug, Default)]
pub(crate) struct CellTrees(Rc<Counts>);

#[derive(Debug, Default)]
struct Counts {
    marked_stores: Cell<u32>,
    unsliced_drops: Cell<u64>,
    reserve_shorts: Cell<u64>,
    /// Set while a bracket's span is live on the cell: one bracket a cell at
    /// a time (ADR-0139 A1.1). Every store reads it beside its own open mark.
    bracket_guard: Cell<bool>,
    /// The refs of the documents that died in this boot (ADR-0250 D9).
    #[cfg(feature = "doc")]
    noted: RefCell<NotedRefs>,
    /// The bytes the boot's walk holds beside that filter: the table of the
    /// refs whose rows left one store's trees.
    #[cfg(feature = "doc")]
    taken_bytes: Cell<u64>,
    /// The phase of a store the boot has not met yet: its first record makes
    /// it, in the images or after them.
    #[cfg(feature = "doc")]
    unmet: Cell<IndexReplay>,
}

impl CellTrees {
    /// Whether a bracket's span holds the cell's guard.
    #[inline]
    pub(crate) fn guard_held(&self) -> bool {
        self.0.bracket_guard.get()
    }

    /// Takes or releases the cell's guard.
    #[inline]
    pub(crate) fn set_guard(&self, held: bool) {
        self.0.bracket_guard.set(held);
    }

    /// The cell's filter of dead refs; empty outside a boot.
    #[cfg(feature = "doc")]
    pub(crate) fn noted(&self) -> &RefCell<NotedRefs> {
        &self.0.noted
    }

    /// The bytes of the boot's walk beside the filter, set after each unit.
    #[cfg(feature = "doc")]
    pub(crate) fn taken_bytes(&self) -> &Cell<u64> {
        &self.0.taken_bytes
    }

    /// The phase a store made from here on begins in.
    #[cfg(feature = "doc")]
    pub(crate) fn unmet_replay(&self) -> &Cell<IndexReplay> {
        &self.0.unmet
    }

    /// Stores with a marked tree.
    #[inline]
    pub(crate) fn marked_stores(&self) -> u32 {
        self.0.marked_stores.get()
    }

    /// Chunks freed in the step that dropped their tree, and not a budget at
    /// a time.
    /// Chunks a retired tree still held when it left the reclaim queue.
    pub(crate) fn note_unsliced(&self, chunks: u64) {
        let counts = &self.0;
        counts.unsliced_drops.set(counts.unsliced_drops.get() + chunks);
    }

    pub(crate) fn unsliced_drops(&self) -> u64 {
        self.0.unsliced_drops.get()
    }

    /// Owned-only draws that found nothing owned, in trees that are gone.
    pub(crate) fn reserve_shorts(&self) -> u64 {
        self.0.reserve_shorts.get()
    }
}

/// One store's marks: bit `o` while the tree attached at ordinal `o` is
/// marked.
#[derive(Debug)]
pub(crate) struct StoreMarks {
    mask: Cell<u64>,
    cell: CellTrees,
}

impl StoreMarks {
    pub(crate) fn new(cell: &CellTrees) -> StoreMarks {
        StoreMarks { mask: Cell::new(0), cell: cell.clone() }
    }

    #[inline]
    pub(crate) fn mask(&self) -> u64 {
        self.mask.get()
    }

    fn set(&self, ord: u8, marked: bool) {
        let (was, bit) = (self.mask.get(), 1 << ord);
        let now = if marked { was | bit } else { was & !bit };
        self.mask.set(now);
        let stores = &self.cell.0.marked_stores;
        match (was == 0, now == 0) {
            (true, false) => stores.set(stores.get() + 1),
            (false, true) => {
                debug_assert!(stores.get() > 0, "the store was counted when it was first marked");
                stores.set(stores.get().saturating_sub(1));
            }
            (true, true) | (false, false) => {}
        }
    }
}

/// An attached tree and its mark. It lends the tree to read and changes it
/// itself, so a mutable tree never leaves it.
pub(crate) struct MarkedTree {
    tree: IndexTree,
    marked: bool,
    ord: u8,
    store: Rc<StoreMarks>,
}

impl Deref for MarkedTree {
    type Target = IndexTree;

    fn deref(&self) -> &IndexTree {
        &self.tree
    }
}

impl MarkedTree {
    /// `tree` at attach ordinal `ord` of the store `store` marks.
    pub(crate) fn new(tree: IndexTree, ord: usize, store: &Rc<StoreMarks>) -> MarkedTree {
        debug_assert!(ord < INDEXES_PER_NODE_MAX, "an attach ordinal has a bit");
        let mut tree = MarkedTree { tree, marked: false, ord: ord as u8, store: store.clone() };
        tree.refresh();
        tree
    }

    /// The store's attach ordinals moved: this tree's is `ord` now. Callers
    /// move them in ascending order, so no bit is set twice.
    pub(crate) fn move_to(&mut self, ord: usize) {
        debug_assert!(ord <= usize::from(self.ord), "an attach ordinal only comes down");
        if self.marked {
            self.store.set(self.ord, false);
            self.store.set(ord as u8, true);
        }
        self.ord = ord as u8;
    }

    #[inline]
    fn refresh(&mut self) {
        let marked = self.tree.trim_marked(POOL_SPARE_CHUNKS_KEEP);
        if marked != self.marked {
            self.marked = marked;
            self.store.set(self.ord, marked);
        }
    }

    /// After an op that draws, which clears a mark at most: it takes spares
    /// before it grows, and a refused one gives back no chunk but the one it
    /// grew by, which is kept.
    #[inline]
    fn refresh_drawn(&mut self) {
        if self.marked {
            self.refresh();
        }
        debug_assert_eq!(self.marked, self.tree.trim_marked(POOL_SPARE_CHUNKS_KEEP));
    }

    #[inline]
    pub(crate) fn insert(&mut self, key: &[u8], at: PkRef) -> Result<bool, OrderedMapError> {
        let inserted = self.tree.insert(key, at);
        self.refresh_drawn();
        inserted
    }

    #[inline]
    pub(crate) fn append(&mut self, key: &[u8], at: PkRef) -> Result<(), AppendError> {
        let appended = self.tree.append(key, at);
        self.refresh_drawn();
        appended
    }

    #[inline]
    pub(crate) fn remove(&mut self, key: &[u8], aliases: &AliasView<'_>) -> bool {
        let removed = self.tree.remove(key, aliases);
        self.refresh();
        removed
    }

    #[cfg(feature = "doc")]
    pub(crate) fn take(&mut self, key: &[u8], owed: &crate::index_reconcile::OwedRef) -> bool {
        let taken = self.tree.take(key, owed);
        self.refresh();
        taken
    }

    /// Owns what `ins` inserts can draw (ADR-0139 D5): its chunks are spares,
    /// which a trim would free, until the close.
    pub(crate) fn reserve(&mut self, ins: NonZeroU32) -> Result<u32, OrderedMapError> {
        let reserved = self.tree.reserve(ins);
        self.refresh();
        reserved
    }

    /// The admit's share for one stage; see [`IndexTree::reserve_stage`].
    pub(crate) fn reserve_stage(&mut self, stage: TreeStage) -> Result<Taken, OrderedMapError> {
        let taken = self.tree.reserve_stage(stage);
        self.refresh();
        taken
    }

    /// A held share no insert reaches any more; see [`IndexTree::relax`].
    pub(crate) fn relax(&mut self) -> bool {
        let relaxed = self.tree.relax();
        self.refresh();
        relaxed
    }

    /// A refused admit's share goes back: the reservation is as it found it.
    pub(crate) fn undo(&mut self) {
        self.tree.undo();
        self.refresh();
    }

    /// The reservation's close: what it took goes back but for a spare.
    pub(crate) fn close(&mut self, keep: Keep) {
        self.tree.close(keep);
        self.refresh();
    }

    /// Empties the tree in place: nothing is freed here.
    pub(crate) fn truncate(&mut self, stamp: InstanceStamp) {
        self.tree.truncate(stamp);
        self.refresh();
    }

    /// A `DROP`'s detach: the tree leaves its attach entry, emptied in
    /// place, for a reclaim slot. An empty tree that owns nothing takes its
    /// place for the entry's drop, so nothing is counted as dropped whole;
    /// the shortfalls the tree counted are kept.
    pub(crate) fn detach(mut self, issuer: &mut InstanceIssuer) -> IndexTree {
        let counts = &self.store.cell.0;
        counts.reserve_shorts.set(counts.reserve_shorts.get() + self.tree.reserve_shorts());
        let key_type = if self.tree.fixed8() { IndexKeyType::I64 } else { IndexKeyType::Utf8 };
        let mut tree = std::mem::replace(&mut self.tree, IndexTree::new(key_type, issuer.mint()));
        tree.truncate(issuer.mint());
        tree
    }

    /// One trim step of at most `budget` allocations; answers those freed.
    pub(crate) fn trim_step(&mut self, budget: u32) -> u32 {
        debug_assert!(self.marked, "a step is a marked tree's");
        let freed = self.tree.trim_step(budget, POOL_SPARE_CHUNKS_KEEP);
        self.refresh();
        freed
    }

    /// See [`IndexTree::plant_fault`].
    #[cfg(any(test, feature = "test-support"))]
    pub(crate) fn plant_fault(&mut self) {
        self.tree.plant_fault();
    }

    /// See [`IndexTree::plant_heap_full`].
    #[cfg(test)]
    pub(crate) fn plant_heap_full(&mut self) {
        self.tree.plant_heap_full();
    }

    /// Today's teardown, planted: a new tree in this one's place.
    #[cfg(inf_canary_tree_dropped_inline)]
    pub(crate) fn replace(&mut self, tree: IndexTree) {
        *self = MarkedTree::new(tree, usize::from(self.ord), &self.store.clone());
    }
}

impl Drop for MarkedTree {
    fn drop(&mut self) {
        if self.marked {
            self.store.set(self.ord, false);
        }
        let counts = &self.store.cell.0;
        counts.unsliced_drops.set(counts.unsliced_drops.get() + self.tree.chunks());
        counts.reserve_shorts.set(counts.reserve_shorts.get() + self.tree.reserve_shorts());
    }
}

/// A cell's retired trees (ADR-0216 D9): each tree a `DROP` detached is one
/// entry, which owns its chunks until the last is freed, a budget at a time.
/// A fixed array of [`IDX_RECLAIM_QUEUE_MAX`] slots with a count, never
/// grown (ADR-0163 D2). The MAINTAIN trim steps its head before any marked
/// tree.
pub(crate) struct ReclaimQueue {
    slots: [Option<IndexTree>; IDX_RECLAIM_QUEUE_MAX],
    head: usize,
    len: usize,
    /// Chunks the queue's steps freed: a counter of this boot.
    chunks_freed: u64,
}

/// The queue's resident bytes a cell (L5): its slot array sits inline in the
/// cell's keyspace from boot, whether or not an index exists. The idle bill
/// places it in its per-cell remainder.
pub const RECLAIM_QUEUE_RESIDENT_BYTES: usize = core::mem::size_of::<ReclaimQueue>();

impl Default for ReclaimQueue {
    fn default() -> ReclaimQueue {
        ReclaimQueue {
            slots: [const { None }; IDX_RECLAIM_QUEUE_MAX],
            head: 0,
            len: 0,
            chunks_freed: 0,
        }
    }
}

/// What one step of the queue's head came to.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub(crate) struct ReclaimStep {
    /// Allocations freed, within the step's budget.
    pub(crate) freed: u32,
    /// The head left the queue: nothing a trim frees remains of it.
    pub(crate) retired: bool,
    /// Chunks the leaving entry still held, which a trim cannot free.
    pub(crate) unsliced: u64,
}

impl ReclaimQueue {
    /// Whether a `DROP`'s validate leg finds a slot. Under the DDL ticket
    /// no other push comes before that program's apply, and a step only
    /// frees one, so the slot it found stands until then.
    pub(crate) fn has_room(&self) -> bool {
        self.len < IDX_RECLAIM_QUEUE_MAX
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// The entries, and the chunks they still hold.
    pub(crate) fn backlog(&self) -> (u64, u64) {
        let chunks = self.slots.iter().flatten().map(IndexTree::chunks).sum();
        (self.len as u64, chunks)
    }

    pub(crate) fn chunks_freed(&self) -> u64 {
        self.chunks_freed
    }

    /// The retired trees' bytes: the cell's until freed (ADR-0216 D12).
    pub(crate) fn memory(&self) -> IndexMemory {
        let mut total = IndexMemory::default();
        for tree in self.slots.iter().flatten() {
            total.absorb(tree.memory());
        }
        total
    }

    /// A `DROP`'s apply: the detached tree, emptied in place, takes the slot
    /// its validate leg found free. `false` where none is: the caller's
    /// defect, and the tree is dropped whole.
    pub(crate) fn push(&mut self, tree: IndexTree) -> bool {
        if !self.has_room() {
            return false;
        }
        let at = (self.head + self.len) % IDX_RECLAIM_QUEUE_MAX;
        debug_assert!(self.slots[at].is_none(), "a free slot holds no tree");
        self.slots[at] = Some(tree);
        self.len += 1;
        true
    }

    /// One step of the head entry: at most `budget` allocations freed, no
    /// spare kept. The entry leaves once a trim can free nothing more of it.
    pub(crate) fn step(&mut self, budget: u32) -> ReclaimStep {
        let none = ReclaimStep { freed: 0, retired: false, unsliced: 0 };
        // The plant: the step frees nothing and keeps its entry.
        if cfg!(inf_canary_ddl_reclaim_never_steps) {
            return none;
        }
        let Some(tree) = self.slots[self.head].as_mut() else { return none };
        let before = tree.chunks();
        let freed = tree.trim_step(budget, 0);
        self.chunks_freed += before.saturating_sub(tree.chunks());
        if tree.trim_marked(0) {
            return ReclaimStep { freed, ..none };
        }
        let unsliced = tree.chunks();
        self.slots[self.head] = None;
        self.head = (self.head + 1) % IDX_RECLAIM_QUEUE_MAX;
        self.len -= 1;
        ReclaimStep { freed, retired: true, unsliced }
    }
}

/// One attached tree with no keyspace around it, and its store's marks: a
/// bench prices the mark's upkeep by driving it beside a bare [`IndexTree`].
#[cfg(any(test, feature = "test-support"))]
pub struct AttachedTree {
    tree: MarkedTree,
    marks: Rc<StoreMarks>,
}

#[cfg(any(test, feature = "test-support"))]
impl AttachedTree {
    #[must_use]
    pub fn new(key_type: IndexKeyType, stamp: InstanceStamp) -> AttachedTree {
        let marks = Rc::new(StoreMarks::new(&CellTrees::default()));
        let tree = MarkedTree::new(AttachedTree::bare(key_type, stamp), 0, &marks);
        AttachedTree { tree, marks }
    }

    /// The tree alone, with no mark to keep.
    #[must_use]
    pub fn bare(key_type: IndexKeyType, stamp: InstanceStamp) -> IndexTree {
        IndexTree::new(key_type, stamp)
    }

    /// Whether the store's mask names the tree.
    #[must_use]
    pub fn is_marked(&self) -> bool {
        self.marks.mask() != 0
    }

    /// # Errors
    /// The tree's own refusals.
    #[inline]
    pub fn insert(&mut self, key: &[u8], at: PkRef) -> Result<bool, OrderedMapError> {
        self.tree.insert(key, at)
    }

    #[inline]
    pub fn remove(&mut self, key: &[u8], aliases: &AliasView<'_>) -> bool {
        self.tree.remove(key, aliases)
    }

    pub fn truncate(&mut self, stamp: InstanceStamp) {
        self.tree.truncate(stamp);
    }

    /// The read each removal makes, alone.
    #[inline]
    #[must_use]
    pub fn reads_marked(&self) -> bool {
        self.tree.trim_marked(POOL_SPARE_CHUNKS_KEEP)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(feature = "doc")]
    use crate::index_reconcile::OwedRef;
    use crate::instance::InstanceIssuer;

    // The bench's pair differs by the mark alone: the mark follows what the
    // tree holds through the wrapper.
    #[test]
    fn an_attached_tree_keeps_its_mark() {
        let mut issuer = InstanceIssuer::new();
        let mut tree = AttachedTree::new(IndexKeyType::Utf8, issuer.mint());
        let at = |i: u64| PkRef::from_key_hash(i);
        let key = |i: u64| [[7u8; 40].as_slice(), &i.to_be_bytes()].concat();
        for i in 0..20_000 {
            assert_eq!(tree.insert(&key(i), at(i)), Ok(true));
        }
        assert!(!tree.is_marked() && !tree.reads_marked(), "a fill leaves no spare");
        tree.truncate(issuer.mint());
        assert!(tree.is_marked() && tree.reads_marked(), "every chunk is a spare");
        for i in 0..20_000 {
            assert_eq!(tree.insert(&key(i), at(i)), Ok(true));
        }
        assert!(!tree.is_marked(), "the fill took them back");
        for i in 0..20_000 {
            assert!(tree.remove(&key(i), &AliasView::unaliased_for_tests(at(i))));
        }
        assert!(tree.is_marked(), "the emptied heap's last chunks are spares");
        #[cfg(feature = "doc")]
        {
            for i in 0..20_000 {
                assert_eq!(tree.insert(&key(i), at(i)), Ok(true));
            }
            assert!(!tree.is_marked());
            for i in 0..20_000 {
                assert!(tree.tree.take(&key(i), &OwedRef::for_tests(at(i))));
            }
            assert!(tree.is_marked(), "taken by the reconciliation, as removed");
        }
    }

    /// A retired tree leaves the queue a budget at a time: each step frees at
    /// most its budget, the queue keeps its entry until nothing is left, and
    /// every chunk the tree held is freed by a step, none dropped whole.
    #[test]
    fn a_retired_tree_is_freed_a_budget_at_a_time() {
        let mut issuer = InstanceIssuer::new();
        let at = |i: u64| PkRef::from_key_hash(i);
        let key = |i: u64| [[7u8; 40].as_slice(), &i.to_be_bytes()].concat();
        let mut queue = ReclaimQueue::default();
        let mut tree = IndexTree::new(IndexKeyType::Utf8, issuer.mint());
        for i in 0..20_000 {
            assert_eq!(tree.insert(&key(i), at(i)), Ok(true));
        }
        tree.truncate(issuer.mint());
        let chunks = tree.chunks();
        assert!(chunks > 8, "the fill took many chunks: {chunks}");
        assert!(queue.push(tree));
        assert_eq!(queue.backlog(), (1, chunks));
        let mut steps = 0;
        loop {
            let step = queue.step(crate::limits::IDX_TRIM_ALLOCATIONS_PER_TICK_MAX);
            assert!(step.freed <= crate::limits::IDX_TRIM_ALLOCATIONS_PER_TICK_MAX);
            assert_eq!(step.unsliced, 0, "a truncated tree's chunks are all spares");
            steps += 1;
            assert!(steps < 100_000, "the queue frees its tree");
            if step.retired {
                break;
            }
            assert!(step.freed > 0, "a step that keeps its entry frees something");
        }
        assert!(steps > 1, "more than one step: the budget binds");
        assert_eq!((queue.backlog(), queue.chunks_freed()), ((0, 0), chunks));
        assert!(queue.is_empty() && queue.memory().idx_tree_bytes == 0);
    }

    /// The queue is a fixed array: the 65th tree finds no slot.
    #[test]
    fn the_queue_gives_back_a_tree_past_its_bound() {
        let mut issuer = InstanceIssuer::new();
        let mut queue = ReclaimQueue::default();
        for _ in 0..IDX_RECLAIM_QUEUE_MAX {
            assert!(queue.has_room());
            assert!(queue.push(IndexTree::new(IndexKeyType::I64, issuer.mint())));
        }
        assert!(!queue.has_room());
        assert!(!queue.push(IndexTree::new(IndexKeyType::I64, issuer.mint())));
        assert_eq!(queue.backlog(), (IDX_RECLAIM_QUEUE_MAX as u64, 0));
        let step = queue.step(0);
        assert!(step.retired && step.freed == 0, "an empty tree leaves at once: {step:?}");
    }

    impl MarkedTree {
        /// The tree past its guard: the caller changes no mark.
        pub(crate) fn unguarded(&mut self) -> &mut IndexTree {
            &mut self.tree
        }
    }
}
