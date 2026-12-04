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
use std::rc::Rc;

use crate::index_alias::AliasView;
#[cfg(any(test, feature = "test-support"))]
use crate::index_key::IndexKeyType;
use crate::index_registry::{INDEXES_PER_NODE_MAX, IndexTree};
use crate::instance::InstanceStamp;
use crate::limits::POOL_SPARE_CHUNKS_KEEP;
use crate::ordered::{AppendError, Keep, OrderedMapError, PkRef};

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

    /// Stores with a marked tree.
    #[inline]
    pub(crate) fn marked_stores(&self) -> u32 {
        self.0.marked_stores.get()
    }

    /// Chunks freed in the step that dropped their tree, and not a budget at
    /// a time.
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
    pub(crate) fn remove(&mut self, key: &[u8], at: PkRef, aliases: &AliasView) -> bool {
        let removed = self.tree.remove(key, at, aliases);
        self.refresh();
        removed
    }

    /// Owns what `ins` inserts can draw (ADR-0139 D5): its chunks are spares,
    /// which a trim would free, until the close.
    pub(crate) fn reserve(&mut self, ins: NonZeroU32) -> Result<u32, OrderedMapError> {
        let reserved = self.tree.reserve(ins);
        self.refresh();
        reserved
    }

    /// A held share no insert reaches any more; see [`IndexTree::relax`].
    pub(crate) fn relax(&mut self) {
        self.tree.relax();
        self.refresh();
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
    pub fn remove(&mut self, key: &[u8], at: PkRef, aliases: &AliasView) -> bool {
        self.tree.remove(key, at, aliases)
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
            assert!(tree.remove(&key(i), at(i), &AliasView::unaliased_for_tests(at(i))));
        }
        assert!(tree.is_marked(), "the emptied heap's last chunks are spares");
    }

    impl MarkedTree {
        /// The tree past its guard: the caller changes no mark.
        pub(crate) fn unguarded(&mut self) -> &mut IndexTree {
            &mut self.tree
        }
    }
}
