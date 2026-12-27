//! Per-cell ordered key-range projection — the M4.5-S01 B+-tree
//! (`docs/milestones/m4.5-indexes-query.md` §3.2 freeze row; ADR-0072 D2).
//!
//! One tree holds the entries of one secondary index: `(typed key bytes,
//! entry_ref)` pairs in memcmp order, `entry_ref` as the final tie-break —
//! duplicate keys (many documents sharing one indexed value) are ordinary,
//! and remove/lower-bound address the exact pair (ADR-0072 D5's idempotent
//! entry ops need pair identity). Single-threaded per cell (L1): no `Sync`
//! bounds, no atomics, no native pointers — nodes live in typed pools
//! addressed by `u32` ids, in safe Rust.
//!
//! Two monomorphized key schemes, chosen per tree by the registry's key
//! type (the napkin in the S01 ledger entry killed the one-layout
//! alternative at ~37 B/entry on numeric corpora):
//!
//! - [`Fixed8`] — numeric keys, exactly 8 bytes; the big-endian `u64`
//!   prefix *is* the key. 16 B/entry SoA arrays, no heap.
//! - [`VarKey`] — arbitrary keys ≤ [`ORDERED_KEY_MAX`]; a zero-padded
//!   `u64` prefix plus the suffix (bytes past 8): up to four bytes in the
//!   entry itself, a longer one in a boundary-tag heap. Order is
//!   `(prefix, suffix, len)`, which equals memcmp order: equal zero-padded
//!   prefixes mean the byte-8 tails decide, and when both tails are empty
//!   the shorter key is a strict prefix of the longer (proptested against
//!   `Vec<u8>` order).
//!
//! Leaf/branch search is [`inf_simd::lower_bound_u64`] over the node's
//! contiguous prefix array (branchless count-less-than); equal-prefix runs
//! resolve scalar, bounded by the fanout. Cursors **re-seek, never pin**
//! (the §3.2 freeze): a cursor owns its resume pair and a cached
//! (leaf, slot, instance, epoch) hint — `next()` is an in-leaf advance in
//! the instance that issued the hint (ADR-0213 D3) while its epoch is
//! unchanged, else one re-seek to the first pair past the resume point,
//! which is what makes the M1-SCAN-shaped property (every
//! pair present throughout a scan is returned at least once) hold by
//! construction under interleaved mutation.
//!
//! Mutations are plan-then-commit at this layer too (the ADR-0072 D7
//! property S04's reservation stands on): every allocation an operation
//! needs — the entry's block, split nodes — happens before any structure
//! moves, so a capacity `Err` always leaves the tree exactly as it was. A
//! removal allocates nothing.
//!
//! A separator is cut to what parts its two keys and owns no bytes: past the
//! 12 its node holds, it reads the block of the first entry of the leaf on
//! its right (its view). `sep_between` and `repoint` alone write one, and
//! every change of a leaf's first entry passes through them.

use core::cmp::Ordering;
use core::marker::PhantomData;

use inf_simd::lower_bound_u64;

use crate::index_alias::AliasView;
use crate::instance::{InstanceId, InstanceStamp};

mod heap;
mod pool;
mod reserve;
mod table;
mod validate;

pub use reserve::{FitState, Keep, Need, Taken, TreeStage};
pub use validate::OrderedMapInvalid;

use heap::KeyHeap;
use pool::{Pool, PoolNode};
use reserve::Share;

/// Structural cap on a tree key (u16-safe; the DynamoDB key-cap
/// precedent). S02's encoding ADR owns the semantic cap and the
/// too-long ⇒ no-entry (counted) rule — the tree only refuses.
pub const ORDERED_KEY_MAX: usize = 1024;

/// Tree height bound for the iterative descent path (fanout ≥ 8 makes
/// 16 levels astronomically sufficient; violated ⇒ corrupt tree).
const MAX_HEIGHT: usize = 16;

/// Bytes of a key in its node's prefix word, the suffix bytes its meta keeps
/// beside them, and both: a key longer than that reads its suffix in a block
/// of the heap.
const PREFIX_BYTES: usize = size_of::<u64>();
const INLINE_BYTES: usize = size_of::<u32>();
const KEY_NODE_BYTES: usize = PREFIX_BYTES + INLINE_BYTES;

/// Null node id (a pool issues ids below it: `NodeLimit`).
const NONE: u32 = u32::MAX;

/// An index entry's primary-key reference: the store's keyed hash of the
/// document's full key (ADR-0139 D2). **Hash evidence, not identity** —
/// two keys can share one, so no record, removal or resume position is
/// derived from a ref except through the alias enumeration
/// (`index_alias`), and no client-visible token carries one (a keyed-hash
/// output, ADR-0232). The raw value crosses only the sidecar's
/// serialization boundary.
#[derive(Copy, Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct PkRef(u64);

impl PkRef {
    /// The ref of the document whose full key hashes to `hash`.
    #[must_use]
    pub const fn from_key_hash(hash: u64) -> PkRef {
        PkRef(hash)
    }

    /// The serialized form (index sidecar entries, ADR-0250 D2).
    #[must_use]
    pub const fn to_raw(self) -> u64 {
        self.0
    }

    /// The inverse of [`to_raw`](Self::to_raw): a sidecar entry read
    /// back under the same data directory's hash key (ADR-0232).
    #[must_use]
    pub const fn from_raw(raw: u64) -> PkRef {
        PkRef(raw)
    }
}

/// Capacity failures are operating conditions, not invariants: the caller
/// (S04's plan-then-commit reservation) turns them into typed refusals.
/// On `Err` the tree is unchanged.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OrderedMapError {
    /// Every chunk the suffix heap's addresses name is owned and none has
    /// room.
    HeapFull,
    /// A node pool would hold more chunks than its table has room for, 67
    /// million nodes.
    NodeLimit,
    /// The allocator refused the next chunk of a node pool or of the suffix
    /// heap, a larger table of its chunks, or the heap's list heads.
    NoMemory,
}

/// Why [`OrderedMap::append`] refused (M4.5-S06, ADR-0250 D5). The
/// input is disk bytes at the one call site (the sidecar loader), so
/// out-of-order is an operating condition — never a panic.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AppendError {
    /// The pair is not strictly greater than the tree's maximum.
    OutOfOrder,
    /// A capacity refusal from the underlying structures.
    Map(OrderedMapError),
}

/// Per-tree memory attribution (L5) — every byte the tree holds, split
/// into reserved and slack so the S03 `idx_tree_bytes`/`idx_slack_bytes`
/// domains can be assembled without probing internals.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct OrderedMapMemory {
    /// Bytes reserved by the leaf pool: its chunks, spares included, and
    /// their table.
    pub leaf_bytes: u64,
    /// Bytes reserved by the internal-node pool.
    pub internal_bytes: u64,
    /// Bytes reserved by the suffix heap: its chunks, spares included, their
    /// table and the list heads (zero for `Fixed8`).
    pub heap_bytes: u64,
    /// The slack inside the above: free-listed and never-issued nodes of
    /// the pools' chunks, and of the heap's chunks every byte that is not a
    /// live suffix or its tags.
    pub slack_bytes: u64,
    /// Live entry count (equals `OrderedMap::len`).
    pub entries: u64,
}

impl OrderedMapMemory {
    /// Total reserved bytes.
    pub fn total_bytes(&self) -> u64 {
        self.leaf_bytes + self.internal_bytes + self.heap_bytes
    }
}

/// The parts of a tree's backing that [`OrderedMapMemory`] does not split.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct OrderedMapBacking {
    /// Bytes of the suffix heap's free blocks and spare chunks.
    pub heap_free_bytes: u64,
    /// Bytes of its spare chunks under a live one: the next draws take them,
    /// and no trim does.
    pub heap_pinned_bytes: u64,
    /// Owned-only draws that found nothing owned; a counter of the tree.
    pub reserve_shorts: u64,
}

mod sealed {
    pub trait Sealed {}
    impl Sealed for super::Fixed8 {}
    impl Sealed for super::VarKey {}
}

/// A key scheme fixes the per-entry layout at compile time (sealed —
/// the two schemes below are the vocabulary the registry chooses from).
/// The meta accessors monomorphize to nothing for [`Fixed8`].
pub trait KeyScheme: sealed::Sealed + 'static {
    /// Per-entry sideband beyond the u64 prefix (nothing for `Fixed8`).
    #[doc(hidden)]
    type Meta: Copy + Default + core::fmt::Debug;
    /// True when the prefix is the whole key.
    #[doc(hidden)]
    const FIXED: bool;
    /// `word` is a key's suffix, zero-padded, while it fits; else its block's
    /// address, little-endian.
    #[doc(hidden)]
    fn meta_new(word: [u8; 4], len: u16) -> Self::Meta;
    #[doc(hidden)]
    fn meta_word(meta: &Self::Meta) -> &[u8; 4];
    #[doc(hidden)]
    fn meta_len(meta: Self::Meta) -> u16;
}

/// Exactly-8-byte keys (S02 numeric encodings): the prefix is the key.
#[derive(Debug)]
pub struct Fixed8;

/// Arbitrary keys up to [`ORDERED_KEY_MAX`] bytes.
#[derive(Debug)]
pub struct VarKey;

/// `VarKey` sideband: the suffix or its heap address, and the key's length,
/// which says which of the two. Packed: the meta array is 6 B/entry, not 8.
#[doc(hidden)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[repr(C, packed)]
pub struct VarMeta {
    word: [u8; 4],
    len: u16,
}

impl KeyScheme for Fixed8 {
    type Meta = ();
    const FIXED: bool = true;

    fn meta_new(_word: [u8; 4], _len: u16) -> Self::Meta {}

    fn meta_word(_meta: &Self::Meta) -> &[u8; 4] {
        &[0; 4]
    }

    fn meta_len(_meta: Self::Meta) -> u16 {
        8
    }
}

impl KeyScheme for VarKey {
    type Meta = VarMeta;
    const FIXED: bool = false;

    fn meta_new(word: [u8; 4], len: u16) -> Self::Meta {
        VarMeta { word, len }
    }

    fn meta_word(meta: &Self::Meta) -> &[u8; 4] {
        &meta.word
    }

    fn meta_len(meta: Self::Meta) -> u16 {
        meta.len
    }
}

/// A probe key, parsed once per operation.
struct Probe<'a> {
    prefix: u64,
    suffix: &'a [u8],
    len: u16,
}

/// Zero-padded big-endian prefix of `key` (order-preserving together
/// with the suffix + len tie-breaks — see the module doc).
fn key_prefix(key: &[u8]) -> u64 {
    let take = key.len().min(8);
    let mut buf = [0u8; 8];
    buf[..take].copy_from_slice(&key[..take]);
    u64::from_be_bytes(buf)
}

fn make_probe<S: KeyScheme>(key: &[u8]) -> Probe<'_> {
    if S::FIXED {
        assert!(key.len() == 8, "Fixed8 keys are exactly 8 bytes");
    } else {
        assert!(key.len() <= ORDERED_KEY_MAX, "key exceeds ORDERED_KEY_MAX");
    }
    let head = key.len().min(8);
    Probe { prefix: key_prefix(key), suffix: &key[head..], len: key.len() as u16 }
}

// --- node pools ---------------------------------------------------------

/// Leaf node: SoA arrays so the prefix region is one contiguous SIMD
/// scan. `next` chains leaves left-to-right for range cursors.
struct Leaf<S: KeyScheme, const F: usize> {
    count: u16,
    next: u32,
    prefixes: [u64; F],
    metas: [S::Meta; F],
    refs: [u64; F],
}

/// Internal node: up to `F - 1` separators and `F` children. The
/// separator at `i` fences child `i` from child `i + 1`: pairs strictly
/// below it live left, pairs at or above it live right.
struct Internal<S: KeyScheme, const F: usize> {
    count: u16,
    prefixes: [u64; F],
    metas: [S::Meta; F],
    refs: [u64; F],
    children: [u32; F],
}

impl<S: KeyScheme, const F: usize> Leaf<S, F> {
    fn new() -> Self {
        Leaf {
            count: 0,
            next: NONE,
            prefixes: [0; F],
            metas: [S::Meta::default(); F],
            refs: [0; F],
        }
    }
}

impl<S: KeyScheme, const F: usize> Internal<S, F> {
    fn new() -> Self {
        Internal {
            count: 0,
            prefixes: [0; F],
            metas: [S::Meta::default(); F],
            refs: [0; F],
            children: [NONE; F],
        }
    }
}

impl<S: KeyScheme, const F: usize> PoolNode for Leaf<S, F> {
    fn set_free(&mut self, next: u32) {
        self.next = next;
        if cfg!(debug_assertions) {
            self.count = FREE_MARK;
        }
    }

    fn free_link(&self) -> u32 {
        self.next
    }

    fn is_free(&self) -> bool {
        self.count == FREE_MARK
    }
}

impl<S: KeyScheme, const F: usize> PoolNode for Internal<S, F> {
    fn set_free(&mut self, next: u32) {
        self.children[0] = next;
        if cfg!(debug_assertions) {
            self.count = FREE_MARK;
        }
    }

    fn free_link(&self) -> u32 {
        self.children[0]
    }

    fn is_free(&self) -> bool {
        self.count == FREE_MARK
    }
}

/// The count of a node a pool holds free: above any fanout.
const FREE_MARK: u16 = u16::MAX;

/// A pair as a node holds it, `(prefix, meta, entry_ref)`: a leaf's entry,
/// which owns the block its meta names, or a separator, which reads the block
/// of the first entry on its right and owns nothing.
type Pair<S> = (u64, <S as KeyScheme>::Meta, u64);

// --- the tree ---------------------------------------------------------------

/// One secondary index's ordered `(key bytes, entry_ref)` set. `F` is
/// the node fanout. Default 32 — the S01 L4 A/B verdict
/// (`.artifacts/m4.5/s01/`): fanout 32 won the two binding hot paths
/// (hot point probe −9%, insert −4% random / −11% sequential) against
/// fanout 64's +5% memory and +2.8 ns amortized `next()`; every §4.1
/// budget passes at either fanout, so the gate-relevant rows decided.
pub struct OrderedMap<S: KeyScheme, const F: usize = 32> {
    leaves: Pool<Leaf<S, F>>,
    internals: Pool<Internal<S, F>>,
    heap: KeyHeap,
    /// Root node id (`NONE` = empty tree). At `height == 0` the root is
    /// a leaf; otherwise an internal whose subtrees bottom out in
    /// leaves after exactly `height` hops (all leaves share a depth).
    root: u32,
    height: u16,
    len: u64,
    /// Bumped on every successful mutation; with the instance stamp, which
    /// the heap holds, it tells a cursor's intact hint from one that must
    /// re-seek.
    epoch: u64,
    /// A bracket's share of the tree, from its first admit to its close.
    share: Share,
    _scheme: PhantomData<S>,
}

impl<S: KeyScheme, const F: usize> OrderedMap<S, F> {
    const LEAF_MIN: usize = F / 2;
    const SEP_MAX: usize = F - 1;
    const SEP_MIN: usize = (F - 1) / 2;

    /// An empty tree, the one instance `stamp` names.
    pub fn new(stamp: InstanceStamp) -> Self {
        const { assert!(F >= 8, "fanout: at least 8") };
        const { assert!(F <= 256, "fanout: at most 256") };
        const { assert!(F.is_multiple_of(2), "fanout: even") };
        OrderedMap {
            leaves: Pool::new(),
            internals: Pool::new(),
            heap: KeyHeap::new(stamp),
            root: NONE,
            height: 0,
            len: 0,
            epoch: 0,
            share: Share::Unshared,
            _scheme: PhantomData,
        }
    }

    pub fn len(&self) -> u64 {
        self.len
    }

    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// L5 attribution snapshot from maintained counts; O(1).
    pub fn memory(&self) -> OrderedMapMemory {
        OrderedMapMemory {
            leaf_bytes: self.leaves.reserved_bytes(),
            internal_bytes: self.internals.reserved_bytes(),
            heap_bytes: self.heap.reserved_bytes(),
            slack_bytes: self.leaves.slack_bytes()
                + self.internals.slack_bytes()
                + self.heap.slack_bytes(),
            entries: self.len,
        }
    }

    /// Empties the tree in O(1) and makes it the instance `stamp` names:
    /// every chunk is a spare, [`trim_step`](Self::trim_step)'s to free. No
    /// allocator call.
    pub fn truncate(&mut self, stamp: InstanceStamp) {
        debug_assert!(!self.has_share(), "no share, skipped or held, is open across a truncate");
        self.leaves.truncate();
        self.internals.truncate();
        self.heap.truncate(stamp);
        self.root = NONE;
        self.height = 0;
        self.len = 0;
        // The stamp tells the instances apart, so the count starts again.
        self.epoch = 0;
        debug_assert_eq!(self.leaves.live(), 0, "an empty tree holds no node");
        debug_assert_eq!(self.internals.live(), 0, "an empty tree holds no node");
    }

    /// Whether a trim step that keeps `keep` spares a pool can free
    /// something: a node pool has a spare beyond them, or the heap's last
    /// chunk is one. A heap's spares under a live last chunk are pinned.
    #[inline]
    pub fn trim_marked(&self, keep: u32) -> bool {
        self.leaves.trim_marked(keep)
            || self.internals.trim_marked(keep)
            || self.heap.trim_marked(keep)
    }

    /// Frees spare chunks from the end of each pool and of the heap, down to
    /// `keep` each, while `budget` covers a chunk and the table it leaves too
    /// large.
    /// Answers the allocations freed, never above `budget`.
    pub fn trim_step(&mut self, budget: u32, keep: u32) -> u32 {
        debug_assert!(
            !self.has_share(),
            "a trim waits for the share's close: its draws read owned free"
        );
        let mut freed = self.leaves.trim_step(budget, keep);
        freed += self.internals.trim_step(budget.saturating_sub(freed), keep);
        freed += self.heap.trim_step(budget.saturating_sub(freed), keep);
        freed
    }

    /// Chunks the tree holds, spares included.
    pub fn chunks(&self) -> u64 {
        u64::from(self.leaves.chunks())
            + u64::from(self.internals.chunks())
            + u64::from(self.heap.chunks())
    }

    /// What of the backing a diagnostic reads and no operation does; a read
    /// a chunk of the heap.
    pub fn backing(&self) -> OrderedMapBacking {
        OrderedMapBacking {
            heap_free_bytes: self.heap.free_bytes(),
            heap_pinned_bytes: self.heap.pinned_bytes(),
            reserve_shorts: self.reserve_shorts(),
        }
    }

    /// Owned-only draws that found nothing owned, since the tree was made.
    pub fn reserve_shorts(&self) -> u64 {
        self.leaves.shorts() + self.internals.shorts() + self.heap.shorts()
    }

    /// Whether this tree issued `hint` and has not been mutated since
    /// (ADR-0213 D3).
    #[inline]
    fn issued(&self, hint: &Hint) -> bool {
        let here = cfg!(inf_canary_cursor_epoch_only) || hint.instance == self.heap.instance();
        here && hint.epoch == self.epoch
    }

    // -- comparisons ------------------------------------------------------

    /// Entry key vs probe key (no ref) — `(prefix, suffix, len)`.
    fn cmp_key(&self, prefix: u64, meta: &S::Meta, probe: &Probe<'_>) -> Ordering {
        let by_prefix = prefix.cmp(&probe.prefix);
        if S::FIXED || by_prefix != Ordering::Equal {
            return by_prefix;
        }
        // The long key first: in a run of equal prefixes nearly every key
        // that a compare reaches is one.
        let len = S::meta_len(*meta);
        let suffix = if usize::from(len) > KEY_NODE_BYTES {
            let addr = u32::from_le_bytes(*S::meta_word(meta));
            self.heap.get(addr, usize::from(len) - PREFIX_BYTES)
        } else {
            Self::held_suffix(meta)
        };
        suffix.cmp(probe.suffix).then(len.cmp(&probe.len))
    }

    /// The suffix of a key its node holds whole.
    #[cold]
    fn held_suffix(meta: &S::Meta) -> &[u8] {
        &S::meta_word(meta)[..usize::from(S::meta_len(*meta)).saturating_sub(PREFIX_BYTES)]
    }

    /// The block a key reads its suffix in: an entry its own, a separator the
    /// first entry's on its right. A key its node holds reads none.
    #[inline]
    fn block(meta: &S::Meta) -> Option<u32> {
        let reads = !S::FIXED && usize::from(S::meta_len(*meta)) > KEY_NODE_BYTES;
        reads.then(|| u32::from_le_bytes(*S::meta_word(meta)))
    }

    /// A key's bytes past the prefix.
    #[inline]
    fn suffix<'a>(&'a self, meta: &'a S::Meta) -> &'a [u8] {
        let len = usize::from(S::meta_len(*meta)).saturating_sub(PREFIX_BYTES);
        match Self::block(meta) {
            Some(addr) => self.heap.get(addr, len),
            None => &S::meta_word(meta)[..len],
        }
    }

    /// A held pair's key, to compare others with.
    fn probe_of<'a>(&'a self, pair: &'a Pair<S>) -> Probe<'a> {
        Probe { prefix: pair.0, suffix: self.suffix(&pair.1), len: S::meta_len(pair.1) }
    }

    /// Entry pair vs probe pair.
    fn cmp_pair(
        &self,
        prefix: u64,
        meta: &S::Meta,
        entry_ref: u64,
        probe: &Probe<'_>,
        probe_ref: u64,
    ) -> Ordering {
        self.cmp_key(prefix, meta, probe).then(entry_ref.cmp(&probe_ref))
    }

    /// First slot in `leaf` whose pair is `>= (probe, probe_ref)` (or
    /// `>` when `allow_equal` is false). Prefix jump + a scalar walk
    /// bounded by the equal-prefix run. The prefix jump strategy is the
    /// S01 A/B's to pick (`.artifacts/m4.5/s01/`) — see
    /// [`Self::leaf_prefix_jump`].
    fn leaf_lower_bound(
        &self,
        leaf: &Leaf<S, F>,
        probe: &Probe<'_>,
        probe_ref: u64,
        allow_equal: bool,
    ) -> usize {
        let count = leaf.count as usize;
        let mut idx = Self::leaf_prefix_jump(&leaf.prefixes[..count], probe.prefix);
        while idx < count {
            let order = self.cmp_pair(
                leaf.prefixes[idx],
                &leaf.metas[idx],
                leaf.refs[idx],
                probe,
                probe_ref,
            );
            let advance = order == Ordering::Less || (!allow_equal && order == Ordering::Equal);
            if !advance {
                break;
            }
            idx += 1;
        }
        idx
    }

    /// Early-exit prefix scan: touches only the cache lines up to the
    /// boundary (~half the leaf on average) at the price of one
    /// well-predicted mispredict per search, where the branchless
    /// count-scan streams the whole prefix array. Early-vs-count is an
    /// S01 A/B row (`.artifacts/m4.5/s01/`); the count-scan stays
    /// reachable through [`OrderedMap::contains_scalar_search`].
    fn leaf_prefix_jump(prefixes: &[u64], probe: u64) -> usize {
        let mut idx = 0;
        while idx < prefixes.len() && prefixes[idx] < probe {
            idx += 1;
        }
        idx
    }

    /// Child index for `(probe, probe_ref)` in an internal node: the
    /// number of separators `<=` the pair (pairs equal to a separator
    /// route right — "left strictly below, right at-or-above").
    fn route_child(&self, node: &Internal<S, F>, probe: &Probe<'_>, probe_ref: u64) -> usize {
        let count = node.count as usize;
        let mut idx = lower_bound_u64(&node.prefixes[..count], probe.prefix);
        while idx < count {
            let order = self.cmp_pair(
                node.prefixes[idx],
                &node.metas[idx],
                node.refs[idx],
                probe,
                probe_ref,
            );
            if order == Ordering::Greater {
                break;
            }
            idx += 1;
        }
        idx
    }

    /// Descend to the leaf owning `(probe, probe_ref)`, recording the
    /// internal path (bounded — MAX_HEIGHT is an internal invariant).
    fn descend(
        &self,
        probe: &Probe<'_>,
        probe_ref: u64,
        path: &mut [(u32, u16); MAX_HEIGHT],
    ) -> u32 {
        assert!((self.height as usize) < MAX_HEIGHT, "tree height invariant violated");
        let mut node = self.root;
        for slot in path.iter_mut().take(self.height as usize) {
            let internal = self.internals.get(node);
            let child = self.route_child(internal, probe, probe_ref);
            *slot = (node, child as u16);
            node = internal.children[child];
        }
        node
    }

    // -- insert -------------------------------------------------------------

    /// Insert the pair; `Ok(false)` when it is already present (the
    /// ADR-0072 D5 insert-if-absent semantics). On `Err` (capacity) the
    /// tree is unchanged — allocations happen before structure moves.
    pub fn insert(&mut self, key: &[u8], entry_ref: PkRef) -> Result<bool, OrderedMapError> {
        let entry_ref = entry_ref.0;
        let probe = make_probe::<S>(key);
        if self.root == NONE {
            return self.insert_first(&probe, entry_ref);
        }
        let mut path = [(NONE, 0u16); MAX_HEIGHT];
        let leaf_id = self.descend(&probe, entry_ref, &mut path);
        let leaf = self.leaves.get(leaf_id);
        let idx = self.leaf_lower_bound(leaf, &probe, entry_ref, true);
        let exact = idx < leaf.count as usize
            && self.cmp_pair(
                leaf.prefixes[idx],
                &leaf.metas[idx],
                leaf.refs[idx],
                &probe,
                entry_ref,
            ) == Ordering::Equal;
        if exact {
            return Ok(false);
        }
        if (leaf.count as usize) < F {
            let meta = self.store_meta(&probe)?;
            let leaf = self.leaves.get_mut(leaf_id);
            shift_right(leaf, idx);
            write_slot(leaf, idx, probe.prefix, meta, entry_ref);
            leaf.count += 1;
            if idx == 0 {
                self.repoint(leaf_id, &path);
            }
        } else {
            self.insert_split(leaf_id, idx, &probe, entry_ref, &path)?;
        }
        self.len += 1;
        self.epoch += 1;
        Ok(true)
    }

    /// Append a pair known to exceed every present pair — the sidecar
    /// bulk-load path (M4.5-S06, ADR-0250 D5): hop the rightmost spine
    /// (no comparisons), one order check against the current maximum,
    /// write at the leaf tail. A full leaf takes the ordinary
    /// [`insert_split`](Self::insert_split) plan/commit, whose
    /// rightmost-append heuristic splits full/empty — appended trees
    /// load with full leaves (less slack than a randomly-built one, L5).
    /// Semantics equal `insert` on strictly-ascending input (proptested);
    /// out-of-order input is a typed refusal because the caller's bytes
    /// come from disk — the loader maps it to a body-class discard.
    ///
    /// # Errors
    /// [`AppendError::OutOfOrder`] when the pair is not strictly greater
    /// than the tree's maximum; [`AppendError::Map`] for capacity
    /// refusals (the tree is unchanged either way).
    pub fn append(&mut self, key: &[u8], entry_ref: PkRef) -> Result<(), AppendError> {
        let entry_ref = entry_ref.0;
        let probe = make_probe::<S>(key);
        if self.root == NONE {
            self.insert_first(&probe, entry_ref).map_err(AppendError::Map)?;
            return Ok(());
        }
        // The rightmost spine: child `count` at every internal level.
        let mut path = [(NONE, 0u16); MAX_HEIGHT];
        assert!((self.height as usize) < MAX_HEIGHT, "tree height invariant violated");
        let mut node = self.root;
        for slot in path.iter_mut().take(self.height as usize) {
            let internal = self.internals.get(node);
            let child = internal.count as usize;
            *slot = (node, child as u16);
            node = internal.children[child];
        }
        let leaf_id = node;
        let leaf = self.leaves.get(leaf_id);
        debug_assert_eq!(leaf.next, NONE, "the rightmost spine ends at the rightmost leaf");
        let count = leaf.count as usize;
        debug_assert!(count > 0, "a rooted tree keeps every leaf non-empty");
        let last = count - 1;
        let order = self.cmp_pair(
            leaf.prefixes[last],
            &leaf.metas[last],
            leaf.refs[last],
            &probe,
            entry_ref,
        );
        if order != Ordering::Less {
            return Err(AppendError::OutOfOrder);
        }
        if count < F {
            let meta = self.store_meta(&probe).map_err(AppendError::Map)?;
            let leaf = self.leaves.get_mut(leaf_id);
            write_slot(leaf, count, probe.prefix, meta, entry_ref);
            leaf.count += 1;
        } else {
            // idx == F on the rightmost leaf: the split heuristic keeps
            // the full leaf and starts a fresh one with this entry.
            self.insert_split(leaf_id, F, &probe, entry_ref, &path).map_err(AppendError::Map)?;
        }
        self.len += 1;
        self.epoch += 1;
        Ok(())
    }

    fn insert_first(&mut self, probe: &Probe<'_>, entry_ref: u64) -> Result<bool, OrderedMapError> {
        let meta = self.store_meta(probe)?;
        let mut leaf = Leaf::new();
        write_slot(&mut leaf, 0, probe.prefix, meta, entry_ref);
        leaf.count = 1;
        match self.draw_leaf(leaf) {
            Ok(id) => self.root = id,
            Err(error) => {
                self.free_meta(meta);
                return Err(error);
            }
        }
        self.len = 1;
        self.epoch += 1;
        Ok(true)
    }

    /// Store the probe's suffix (VarKey) and build the entry meta.
    fn store_meta(&mut self, probe: &Probe<'_>) -> Result<S::Meta, OrderedMapError> {
        let mut word = [0; INLINE_BYTES];
        match word.get_mut(..probe.suffix.len()) {
            Some(inline) => inline.copy_from_slice(probe.suffix),
            None => word = self.draw_block(probe.suffix)?.to_le_bytes(),
        }
        Ok(S::meta_new(word, probe.len))
    }

    /// Free an entry's block (remove and failure paths).
    fn free_meta(&mut self, meta: S::Meta) {
        if let Some(addr) = Self::block(&meta) {
            let released = self.heap.release(addr, usize::from(S::meta_len(meta)) - PREFIX_BYTES);
            debug_assert_eq!(released, Ok(()), "a key's block is live at its length");
        }
    }

    // -- separators -----------------------------------------------------------

    /// The separator between `left`, the last pair on its left, and `right`,
    /// the first on its right: the shortest key above `left`'s and at or
    /// below `right`'s, with no ref. Nothing shorter parts two entries of one
    /// key, so there it is `right` itself.
    fn sep_between(&self, left: &Pair<S>, right: &Pair<S>) -> Pair<S> {
        if S::FIXED {
            return *right;
        }
        let shared = self.shared_bytes(left, right);
        if shared == usize::from(S::meta_len(right.1)) {
            debug_assert!(left.2 < right.2, "two entries of one key are in ref order");
            return *right;
        }
        let parts = if cfg!(inf_canary_sep_keeps_shared_only) { 0 } else { 1 };
        self.cut(right, shared + parts, 0)
    }

    /// `sep` as it reads `first`, the new first entry on its right: at its
    /// own length, or `first`'s when that is shorter, and with its ref while
    /// its bytes stay the same. It is above everything on its left: `first`
    /// is above the entry it read, or starts with its bytes.
    fn repointed(&self, sep: &Pair<S>, first: &Pair<S>) -> Pair<S> {
        let (kept, first_len) = (S::meta_len(sep.1), S::meta_len(first.1));
        let kept =
            if cfg!(inf_canary_sep_keeps_length_past_key) { kept } else { kept.min(first_len) };
        let moved = self.cut(first, usize::from(kept), 0);
        let keeps_ref = sep.2 != 0
            && (self.cmp_key(moved.0, &moved.1, &self.probe_of(sep)) == Ordering::Equal
                || cfg!(inf_canary_sep_repoint_keeps_ref));
        if keeps_ref { (moved.0, moved.1, sep.2) } else { moved }
    }

    /// The first `kept` bytes of `pair`'s key under `entry_ref`; past what a
    /// node holds they are read in `pair`'s block.
    fn cut(&self, pair: &Pair<S>, kept: usize, entry_ref: u64) -> Pair<S> {
        let mut prefix = pair.0;
        if kept < PREFIX_BYTES {
            prefix &= !(u64::MAX >> (8 * kept));
        }
        let mut word = [0; INLINE_BYTES];
        if kept > KEY_NODE_BYTES {
            debug_assert!(Self::block(&pair.1).is_some(), "a cut is no longer than its key");
            word = *S::meta_word(&pair.1);
        } else if kept > PREFIX_BYTES {
            let suffix = &self.suffix(&pair.1)[..kept - PREFIX_BYTES];
            word[..suffix.len()].copy_from_slice(suffix);
        }
        (prefix, S::meta_new(word, kept as u16), entry_ref)
    }

    /// How many bytes two keys share from their first.
    fn shared_bytes(&self, a: &Pair<S>, b: &Pair<S>) -> usize {
        // Past a short key's end its prefix word is padding, not bytes.
        let shorter = usize::from(S::meta_len(a.1).min(S::meta_len(b.1)));
        let differ = a.0 ^ b.0;
        if differ != 0 {
            return shorter.min(differ.leading_zeros() as usize / 8);
        }
        let suffixes = self.suffix(&a.1).iter().zip(self.suffix(&b.1));
        shorter.min(PREFIX_BYTES) + suffixes.take_while(|(a, b)| a == b).count()
    }

    /// Where the separator on the left of `path`'s leaf is: at the deepest
    /// ancestor the path leaves by another child than its first. The
    /// leftmost leaf has none, and no other separator reads the leaf.
    fn left_sep(&self, path: &[(u32, u16); MAX_HEIGHT]) -> Option<(u32, usize)> {
        let (node_id, child) =
            path[..self.height as usize].iter().rev().find(|(_, child)| *child > 0)?;
        Some((*node_id, *child as usize - 1))
    }

    /// A separator that keeps its own block, as a whole copy of `right`'s key.
    #[cfg(inf_canary_sep_copies_whole_key)]
    fn copied_whole(&mut self, right: Pair<S>) -> Pair<S> {
        let suffix = self.suffix(&right.1).to_vec();
        match self.heap.alloc(&suffix) {
            Ok(addr) if suffix.len() > INLINE_BYTES => {
                (right.0, S::meta_new(addr.to_le_bytes(), S::meta_len(right.1)), right.2)
            }
            Ok(_) | Err(_) => right,
        }
    }

    /// Re-points the separator on a leaf's left at the leaf's first entry,
    /// which the operation on `path` changed. The entry it read is still
    /// live: a removal frees its block after this.
    fn repoint(&mut self, leaf_id: u32, path: &[(u32, u16); MAX_HEIGHT]) {
        if S::FIXED || cfg!(inf_canary_sep_repoint_missed) {
            return;
        }
        let Some((node_id, sep_idx)) = self.left_sep(path) else { return };
        let sep = read_sep(self.internals.get(node_id), sep_idx);
        let moved = self.repointed(&sep, &read_slot(self.leaves.get(leaf_id), 0));
        write_sep_only(self.internals.get_mut(node_id), sep_idx, moved);
    }

    /// Whether the separator on the left of `path`'s leaf reads the block of
    /// `meta`.
    fn is_read(&self, path: &[(u32, u16); MAX_HEIGHT], meta: &S::Meta) -> bool {
        let read = self
            .left_sep(path)
            .and_then(|(node_id, at)| Self::block(&self.internals.get(node_id).metas[at]));
        read.is_some() && read == Self::block(meta)
    }

    /// A fault [`validate`](Self::validate) names, for the suites of what
    /// calls it.
    #[cfg(any(test, feature = "test-support"))]
    pub fn plant_fault(&mut self) {
        self.len += 1;
    }

    /// The heap names no chunk past those it holds, so a need its owned
    /// blocks cannot cover is `HeapFull`: for the suites of the admit's
    /// refusal by class (ADR-0139 A1.4).
    #[cfg(test)]
    pub fn plant_heap_full(&mut self) {
        self.heap.geometry.chunks_max = self.heap.chunks();
    }

    /// Whether the separator on the left of `path`'s leaf, where it reads a
    /// block, reads that of the leaf's first entry.
    fn names_first(&self, leaf_id: u32, path: &[(u32, u16); MAX_HEIGHT]) -> bool {
        self.left_sep(path).is_none_or(|(node_id, at)| {
            let read = Self::block(&self.internals.get(node_id).metas[at]);
            read.is_none() || read == Self::block(&self.leaves.get(leaf_id).metas[0])
        })
    }

    /// Full-leaf insert: plan every allocation (entry meta, split nodes,
    /// grown root), then commit with infallible moves only. The plan phase is
    /// fully rolled back on `Err`.
    fn insert_split(
        &mut self,
        leaf_id: u32,
        idx: usize,
        probe: &Probe<'_>,
        entry_ref: u64,
        path: &[(u32, u16); MAX_HEIGHT],
    ) -> Result<(), OrderedMapError> {
        // Rightmost-append heuristic: appending to the end of the
        // rightmost leaf splits full/empty, so ascending corpora
        // (timestamps) fill nodes instead of halving them.
        let rightmost = self.leaves.get(leaf_id).next == NONE;
        let at = if rightmost && idx == F { F } else { F / 2 };

        // Plan: entry meta, the right leaf, one internal per full ancestor,
        // the new root.
        let mut plan = InsertPlan::<S>::default();
        if let Err(error) = self.plan_split(&mut plan, probe, path) {
            self.rollback_plan(&plan);
            return Err(error);
        }
        let new = (probe.prefix, plan.entry_meta, entry_ref);
        let (left, right) = parted(self.leaves.get(leaf_id), at, idx, new);
        let sep = self.sep_between(&left, &right);
        #[cfg(inf_canary_sep_copies_whole_key)]
        let sep = self.copied_whole(right);

        // Commit (infallible): split the leaf, place the entry, thread
        // the separator upward through the pre-allocated nodes.
        self.split_leaf_into(leaf_id, plan.right_leaf, at);
        let (target, target_idx) =
            if at == F || idx > at { (plan.right_leaf, idx - at) } else { (leaf_id, idx) };
        {
            let leaf = self.leaves.get_mut(target);
            shift_right(leaf, target_idx);
            write_slot(leaf, target_idx, probe.prefix, plan.entry_meta, entry_ref);
            leaf.count += 1;
        }
        // Before the cascade moves the separators `path` names.
        if idx == 0 {
            self.repoint(leaf_id, path);
        }
        self.commit_sep_cascade(&plan, sep, path);
        Ok(())
    }

    /// The allocation half of [`Self::insert_split`].
    fn plan_split(
        &mut self,
        plan: &mut InsertPlan<S>,
        probe: &Probe<'_>,
        path: &[(u32, u16); MAX_HEIGHT],
    ) -> Result<(), OrderedMapError> {
        plan.entry_meta_planned = Some(self.store_meta(probe)?);
        plan.right_leaf = self.draw_leaf(Leaf::new())?;
        // One internal split per consecutively-full ancestor, walking
        // from the immediate parent toward the root. A leaf-only tree
        // has no ancestors: the split itself grows the first root.
        plan.grow_root = self.height == 0;
        for level in (0..self.height as usize).rev() {
            if (self.internals.get(path[level].0).count as usize) < Self::SEP_MAX {
                plan.full_run = (self.height as usize - 1) - level;
                plan.grow_root = false;
                break;
            }
            plan.full_run = self.height as usize - level;
            plan.grow_root = level == 0;
        }
        for _ in 0..plan.full_run {
            plan.push_internal(self.draw_internal()?);
        }
        if plan.grow_root {
            plan.new_root = self.draw_internal()?;
        }
        plan.entry_meta_final();
        Ok(())
    }

    /// Release everything a partially-built plan allocated.
    fn rollback_plan(&mut self, plan: &InsertPlan<S>) {
        if let Some(meta) = plan.entry_meta_planned {
            self.free_meta(meta);
        }
        if plan.right_leaf != NONE {
            self.leaves.release(plan.right_leaf);
        }
        for i in 0..plan.internal_count {
            self.internals.release(plan.internals[i]);
        }
        if plan.new_root != NONE {
            self.internals.release(plan.new_root);
        }
    }

    /// Move entries `at..` of `leaf_id` into the pre-allocated right
    /// sibling and stitch the chain.
    fn split_leaf_into(&mut self, leaf_id: u32, right_id: u32, at: usize) {
        let (left, right) = self.leaves.get2_mut(leaf_id, right_id);
        let moved = left.count as usize - at;
        right.prefixes[..moved].copy_from_slice(&left.prefixes[at..at + moved]);
        right.metas[..moved].copy_from_slice(&left.metas[at..at + moved]);
        right.refs[..moved].copy_from_slice(&left.refs[at..at + moved]);
        right.count = moved as u16;
        right.next = left.next;
        left.next = right_id;
        left.count = at as u16;
    }

    /// Thread the separator upward: insert into the first non-full
    /// ancestor, splitting the full run through pre-allocated nodes.
    fn commit_sep_cascade(
        &mut self,
        plan: &InsertPlan<S>,
        mut sep: Pair<S>,
        path: &[(u32, u16); MAX_HEIGHT],
    ) {
        let mut right_child = plan.right_leaf;
        let mut planned_splits = plan.internals[..plan.internal_count].iter();
        for level in (0..self.height as usize).rev() {
            let (node_id, child_idx) = path[level];
            let at = child_idx as usize;
            if (self.internals.get(node_id).count as usize) < Self::SEP_MAX {
                let node = self.internals.get_mut(node_id);
                shift_right_internal(node, at);
                write_sep(node, at, sep, right_child);
                node.count += 1;
                debug_assert!(planned_splits.next().is_none(), "every planned internal is spent");
                debug_assert_eq!(plan.new_root, NONE, "the planned root is spent");
                return;
            }
            let new_right = *planned_splits.next().expect("plan covered the full run");
            let evicted = self.split_internal_into(node_id, new_right);
            let mid = Self::SEP_MAX / 2;
            let (target, target_at) =
                if at <= mid { (node_id, at) } else { (new_right, at - (mid + 1)) };
            let node = self.internals.get_mut(target);
            shift_right_internal(node, target_at);
            write_sep(node, target_at, sep, right_child);
            node.count += 1;
            sep = evicted;
            right_child = new_right;
        }
        // Every level split: grow a pre-allocated root.
        debug_assert!(planned_splits.next().is_none(), "every planned internal is spent");
        let root = self.internals.get_mut(plan.new_root);
        write_sep_only(root, 0, sep);
        root.children[0] = self.root;
        root.children[1] = right_child;
        root.count = 1;
        self.root = plan.new_root;
        self.height += 1;
    }

    /// Split a full internal into the pre-allocated right node; the
    /// middle separator is evicted, to move up.
    fn split_internal_into(&mut self, node_id: u32, right_id: u32) -> Pair<S> {
        let (left, right) = self.internals.get2_mut(node_id, right_id);
        let mid = Self::SEP_MAX / 2;
        let moved = Self::SEP_MAX - mid - 1;
        right.prefixes[..moved].copy_from_slice(&left.prefixes[mid + 1..mid + 1 + moved]);
        right.metas[..moved].copy_from_slice(&left.metas[mid + 1..mid + 1 + moved]);
        right.refs[..moved].copy_from_slice(&left.refs[mid + 1..mid + 1 + moved]);
        right.children[..moved + 1].copy_from_slice(&left.children[mid + 1..mid + 2 + moved]);
        right.count = moved as u16;
        left.count = mid as u16;
        (left.prefixes[mid], left.metas[mid], left.refs[mid])
    }

    // -- point lookup ---------------------------------------------------------

    /// Exact-pair membership (ADR-0072 D5's remove-if-present twin).
    pub fn contains(&self, key: &[u8], entry_ref: PkRef) -> bool {
        let entry_ref = entry_ref.0;
        if self.root == NONE {
            return false;
        }
        let probe = make_probe::<S>(key);
        let mut path = [(NONE, 0u16); MAX_HEIGHT];
        let leaf_id = self.descend(&probe, entry_ref, &mut path);
        let leaf = self.leaves.get(leaf_id);
        let idx = self.leaf_lower_bound(leaf, &probe, entry_ref, true);
        idx < leaf.count as usize
            && self.cmp_pair(
                leaf.prefixes[idx],
                &leaf.metas[idx],
                leaf.refs[idx],
                &probe,
                entry_ref,
            ) == Ordering::Equal
    }

    /// Bench-only count-scan twin of [`Self::contains`]: the leaf
    /// prefix jump streams the whole prefix array branchlessly instead
    /// of exiting early — the other arm of the S01 leaf-search A/B
    /// (L4). Hidden, not frozen API.
    #[doc(hidden)]
    pub fn contains_scalar_search(&self, key: &[u8], entry_ref: PkRef) -> bool {
        let entry_ref = entry_ref.0;
        if self.root == NONE {
            return false;
        }
        let probe = make_probe::<S>(key);
        let mut node = self.root;
        for _ in 0..self.height {
            let internal = self.internals.get(node);
            let count = internal.count as usize;
            let mut idx =
                inf_simd::scalar_lower_bound_u64(&internal.prefixes[..count], probe.prefix);
            while idx < count
                && self.cmp_pair(
                    internal.prefixes[idx],
                    &internal.metas[idx],
                    internal.refs[idx],
                    &probe,
                    entry_ref,
                ) != Ordering::Greater
            {
                idx += 1;
            }
            node = internal.children[idx];
        }
        let leaf = self.leaves.get(node);
        let count = leaf.count as usize;
        let mut idx = inf_simd::scalar_lower_bound_u64(&leaf.prefixes[..count], probe.prefix);
        while idx < count
            && self.cmp_pair(
                leaf.prefixes[idx],
                &leaf.metas[idx],
                leaf.refs[idx],
                &probe,
                entry_ref,
            ) == Ordering::Less
        {
            idx += 1;
        }
        idx < count
            && self.cmp_pair(
                leaf.prefixes[idx],
                &leaf.metas[idx],
                leaf.refs[idx],
                &probe,
                entry_ref,
            ) == Ordering::Equal
    }

    // -- remove -------------------------------------------------------------

    /// Remove the exact pair; `false` when absent (remove-if-present).
    /// Removal cannot fail: it allocates nothing.
    ///
    /// `aliases` is the witness that the ref's alias group was enumerated
    /// (ADR-0139 D2 rule 2), and the entry ref is the one it enumerated:
    /// an entry is a fact about every document that shares the ref, so a
    /// removal decided on the hash alone, or on another ref than the one
    /// seen, does not compile. Whether a member still holds `key` is the
    /// caller's evaluation — the tree cannot read documents.
    pub fn remove(&mut self, key: &[u8], aliases: &AliasView<'_>) -> bool {
        self.remove_pair(key, aliases.pk_ref())
    }

    /// Takes a pair on behalf of no document, as a flush does (ADR-0250 D9):
    /// the whole ref goes, and what its documents yield is put back before
    /// the tree is read. `owed` is the witness that the ref will be asked.
    #[cfg(feature = "doc")]
    pub(crate) fn take(&mut self, key: &[u8], owed: &crate::index_reconcile::OwedRef) -> bool {
        self.remove_pair(key, owed.pk_ref())
    }

    fn remove_pair(&mut self, key: &[u8], PkRef(entry_ref): PkRef) -> bool {
        if self.root == NONE {
            return false;
        }
        let probe = make_probe::<S>(key);
        let mut path = [(NONE, 0u16); MAX_HEIGHT];
        let leaf_id = self.descend(&probe, entry_ref, &mut path);
        let leaf = self.leaves.get(leaf_id);
        let idx = self.leaf_lower_bound(leaf, &probe, entry_ref, true);
        let exact = idx < leaf.count as usize
            && self.cmp_pair(
                leaf.prefixes[idx],
                &leaf.metas[idx],
                leaf.refs[idx],
                &probe,
                entry_ref,
            ) == Ordering::Equal;
        if !exact {
            return false;
        }
        let meta = leaf.metas[idx];
        {
            let leaf = self.leaves.get_mut(leaf_id);
            shift_left(leaf, idx);
            leaf.count -= 1;
        }
        self.len -= 1;
        self.epoch += 1;
        if self.leaves.get(leaf_id).count == 0 {
            self.settle_emptied(leaf_id, meta, &path);
            return true;
        }
        if idx == 0 && cfg!(not(inf_canary_sep_repoint_after_free)) {
            self.repoint(leaf_id, &path);
        }
        self.free_removed(meta, Some(&path));
        #[cfg(inf_canary_sep_repoint_after_free)]
        self.repoint(leaf_id, &path);
        self.rebalance_leaf(leaf_id, &path);
        true
    }

    /// A leaf its removal emptied, the rightmost alone under a parent, gets
    /// its first entry at the rebalance: a borrow makes its separator anew,
    /// a merge drops it. The removed entry's block is freed after that.
    fn settle_emptied(&mut self, leaf_id: u32, meta: S::Meta, path: &[(u32, u16); MAX_HEIGHT]) {
        let borrowed = self.rebalance_leaf(leaf_id, path);
        debug_assert!(!borrowed || self.names_first(leaf_id, path), "a borrow makes its separator");
        self.free_removed(meta, borrowed.then_some(path));
    }

    /// Frees a removed entry's block, which no separator reads: `path` is the
    /// entry's, or none when a merge dropped the separator on its left.
    fn free_removed(&mut self, meta: S::Meta, path: Option<&[(u32, u16); MAX_HEIGHT]>) {
        debug_assert!(
            !path.is_some_and(|path| self.is_read(path, &meta)),
            "a separator reads the block a removal frees"
        );
        self.free_meta(meta);
    }

    /// Restore the leaf minimum after a removal, then walk the path
    /// upward fixing internal underflow (bounded by height). One borrow a
    /// removal (ADR-0227 D5): the rightmost split leaves the last leaf short,
    /// and it heals an entry a removal. Answers whether the leaf borrowed.
    fn rebalance_leaf(&mut self, leaf_id: u32, path: &[(u32, u16); MAX_HEIGHT]) -> bool {
        if self.height == 0 {
            if self.leaves.get(leaf_id).count == 0 {
                self.leaves.release(leaf_id);
                self.root = NONE;
            }
            return false;
        }
        let count = self.leaves.get(leaf_id).count as usize;
        if count >= Self::LEAF_MIN {
            return false;
        }
        // The plant: a leaf a removal left short but not empty is not
        // rebalanced, so a leaf under a parent stays below its minimum
        // (I7's floor, which `validate` reads).
        if cfg!(inf_canary_rebalance_skipped) && count > 0 {
            return false;
        }
        let level = self.height as usize - 1;
        let (parent_id, child_idx) = path[level];
        if self.leaf_borrow(parent_id, child_idx as usize, leaf_id) {
            // The plant: the leaf borrows again until it is back at its
            // minimum, so one removal borrows more than once (I7).
            #[cfg(inf_canary_borrow_loops)]
            while (self.leaves.get(leaf_id).count as usize) < Self::LEAF_MIN
                && self.leaf_borrow(parent_id, child_idx as usize, leaf_id)
            {}
            return true;
        }
        self.leaf_merge(parent_id, child_idx as usize, leaf_id);
        self.rebalance_internals(path, level);
        false
    }

    /// Try to borrow one entry from a leaf sibling above the minimum, and
    /// part the two anew.
    fn leaf_borrow(&mut self, parent_id: u32, child_idx: usize, leaf_id: u32) -> bool {
        let parent_count = self.internals.get(parent_id).count as usize;
        if child_idx > 0 {
            let left_id = self.internals.get(parent_id).children[child_idx - 1];
            let left = self.leaves.get(left_id);
            let left_count = left.count as usize;
            if left_count > Self::LEAF_MIN {
                // Left's last entry becomes our first.
                let moved = read_slot(left, left_count - 1);
                let sep = self.sep_between(&read_slot(left, left_count - 2), &moved);
                let (left, cur) = self.leaves.get2_mut(left_id, leaf_id);
                shift_right(cur, 0);
                write_slot(cur, 0, moved.0, moved.1, moved.2);
                cur.count += 1;
                left.count -= 1;
                write_sep_only(self.internals.get_mut(parent_id), child_idx - 1, sep);
                return true;
            }
        }
        if child_idx < parent_count {
            let right_id = self.internals.get(parent_id).children[child_idx + 1];
            let right = self.leaves.get(right_id);
            if right.count as usize > Self::LEAF_MIN {
                // Right's second entry becomes right's first.
                let moved = read_slot(right, 0);
                let sep = self.sep_between(&moved, &read_slot(right, 1));
                let (right, cur) = self.leaves.get2_mut(right_id, leaf_id);
                write_slot(cur, cur.count as usize, moved.0, moved.1, moved.2);
                cur.count += 1;
                shift_left(right, 0);
                right.count -= 1;
                write_sep_only(self.internals.get_mut(parent_id), child_idx, sep);
                return true;
            }
        }
        false
    }

    /// Merge the underflowing leaf with a sibling, neither above the minimum
    /// (no borrow was made), and drop their separator from the parent.
    fn leaf_merge(&mut self, parent_id: u32, child_idx: usize, leaf_id: u32) {
        // Canonical form: merge the RIGHT node into the LEFT node.
        let parent = self.internals.get(parent_id);
        let (left_id, right_id, sep_idx) = match child_idx.checked_sub(1) {
            Some(before) => (parent.children[before], leaf_id, before),
            None => (leaf_id, parent.children[child_idx + 1], child_idx),
        };
        let (left, right) = self.leaves.get2_mut(left_id, right_id);
        let (lc, rc) = (left.count as usize, right.count as usize);
        debug_assert!(lc + rc <= F, "leaf merge must fit one node");
        left.prefixes[lc..lc + rc].copy_from_slice(&right.prefixes[..rc]);
        left.metas[lc..lc + rc].copy_from_slice(&right.metas[..rc]);
        left.refs[lc..lc + rc].copy_from_slice(&right.refs[..rc]);
        left.count = (lc + rc) as u16;
        left.next = right.next;
        self.leaves.release(right_id);
        self.drop_sep(parent_id, sep_idx);
    }

    /// Remove separator `sep_idx` and the child pointer to its right.
    fn drop_sep(&mut self, node_id: u32, sep_idx: usize) {
        let node = self.internals.get_mut(node_id);
        let count = node.count as usize;
        node.prefixes.copy_within(sep_idx + 1..count, sep_idx);
        node.metas.copy_within(sep_idx + 1..count, sep_idx);
        node.refs.copy_within(sep_idx + 1..count, sep_idx);
        node.children.copy_within(sep_idx + 2..count + 1, sep_idx + 1);
        node.count -= 1;
    }

    /// Fix internal underflow from `level` upward after a child merge.
    fn rebalance_internals(&mut self, path: &[(u32, u16); MAX_HEIGHT], mut level: usize) {
        loop {
            let node_id = path[level].0;
            if node_id == self.root {
                if self.internals.get(node_id).count == 0 {
                    // A fence-less root has exactly one child: collapse.
                    self.root = self.internals.get(node_id).children[0];
                    self.internals.release(node_id);
                    self.height -= 1;
                }
                return;
            }
            if self.internals.get(node_id).count as usize >= Self::SEP_MIN {
                return;
            }
            let (parent_id, child_idx) = path[level - 1];
            if self.internal_borrow(parent_id, child_idx as usize, node_id) {
                return;
            }
            self.internal_merge(parent_id, child_idx as usize, node_id);
            level -= 1;
        }
    }

    /// Rotate one separator through the parent from a richer sibling
    /// (it still stands between the same two leaves: no allocation).
    fn internal_borrow(&mut self, parent_id: u32, child_idx: usize, node_id: u32) -> bool {
        let parent_count = self.internals.get(parent_id).count as usize;
        if child_idx > 0 {
            let left_id = self.internals.get(parent_id).children[child_idx - 1];
            if self.internals.get(left_id).count as usize > Self::SEP_MIN {
                // Parent fence comes down in front; left's last goes up.
                let down = read_sep(self.internals.get(parent_id), child_idx - 1);
                let (left, cur) = self.internals.get2_mut(left_id, node_id);
                let last = left.count as usize - 1;
                let moved_child = left.children[last + 1];
                let up = (left.prefixes[last], left.metas[last], left.refs[last]);
                left.count -= 1;
                let count = cur.count as usize;
                cur.prefixes.copy_within(0..count, 1);
                cur.metas.copy_within(0..count, 1);
                cur.refs.copy_within(0..count, 1);
                cur.children.copy_within(0..count + 1, 1);
                write_sep_only(cur, 0, down);
                cur.children[0] = moved_child;
                cur.count += 1;
                write_sep_only(self.internals.get_mut(parent_id), child_idx - 1, up);
                return true;
            }
        }
        if child_idx < parent_count {
            let right_id = self.internals.get(parent_id).children[child_idx + 1];
            if self.internals.get(right_id).count as usize > Self::SEP_MIN {
                // Parent fence comes down at our end; right's first goes up.
                let down = read_sep(self.internals.get(parent_id), child_idx);
                let (right, cur) = self.internals.get2_mut(right_id, node_id);
                let at = cur.count as usize;
                let moved_child = right.children[0];
                let up = (right.prefixes[0], right.metas[0], right.refs[0]);
                write_sep_only(cur, at, down);
                cur.children[at + 1] = moved_child;
                cur.count += 1;
                let rc = right.count as usize;
                right.prefixes.copy_within(1..rc, 0);
                right.metas.copy_within(1..rc, 0);
                right.refs.copy_within(1..rc, 0);
                right.children.copy_within(1..rc + 1, 0);
                right.count -= 1;
                write_sep_only(self.internals.get_mut(parent_id), child_idx, up);
                return true;
            }
        }
        false
    }

    /// Merge an underflowing internal with a minimum sibling: the parent
    /// fence comes down between them (no allocation).
    fn internal_merge(&mut self, parent_id: u32, child_idx: usize, node_id: u32) {
        let (left_id, right_id, sep_idx) = if child_idx > 0 {
            (self.internals.get(parent_id).children[child_idx - 1], node_id, child_idx - 1)
        } else {
            (node_id, self.internals.get(parent_id).children[child_idx + 1], child_idx)
        };
        let down = read_sep(self.internals.get(parent_id), sep_idx);
        let (left, right) = self.internals.get2_mut(left_id, right_id);
        let (lc, rc) = (left.count as usize, right.count as usize);
        debug_assert!(lc + 1 + rc <= Self::SEP_MAX, "internal merge must fit");
        write_sep_only(left, lc, down);
        left.prefixes[lc + 1..lc + 1 + rc].copy_from_slice(&right.prefixes[..rc]);
        left.metas[lc + 1..lc + 1 + rc].copy_from_slice(&right.metas[..rc]);
        left.refs[lc + 1..lc + 1 + rc].copy_from_slice(&right.refs[..rc]);
        left.children[lc + 1..lc + 2 + rc].copy_from_slice(&right.children[..rc + 1]);
        left.count = (lc + 1 + rc) as u16;
        self.internals.release(right_id);
        // The fence moved down: drop the parent's slot.
        self.drop_sep(parent_id, sep_idx);
    }

    // -- cursor support ---------------------------------------------------

    /// Leftmost leaf id (`NONE` when empty).
    fn leftmost_leaf(&self) -> u32 {
        if self.root == NONE {
            return NONE;
        }
        let mut node = self.root;
        for _ in 0..self.height {
            node = self.internals.get(node).children[0];
        }
        node
    }

    /// Position of the first pair `>=` (`>` when `allow_equal` is
    /// false) the probe pair, hopping to the next leaf when the owning
    /// leaf ends below it.
    fn seek(&self, probe: &Probe<'_>, probe_ref: u64, allow_equal: bool) -> Option<(u32, usize)> {
        if self.root == NONE {
            return None;
        }
        let mut path = [(NONE, 0u16); MAX_HEIGHT];
        let leaf_id = self.descend(probe, probe_ref, &mut path);
        let leaf = self.leaves.get(leaf_id);
        let idx = self.leaf_lower_bound(leaf, probe, probe_ref, allow_equal);
        if idx < leaf.count as usize {
            return Some((leaf_id, idx));
        }
        let next = leaf.next;
        if next == NONE {
            return None;
        }
        debug_assert!(self.leaves.get(next).count > 0, "chained leaves are non-empty");
        Some((next, 0))
    }

    /// Write the key at `slot` of `leaf` into `out`; returns the ref.
    fn emit_key(&self, leaf: &Leaf<S, F>, slot: usize, out: &mut Vec<u8>) -> u64 {
        out.clear();
        if S::FIXED {
            out.extend_from_slice(&leaf.prefixes[slot].to_be_bytes());
        } else {
            let meta = &leaf.metas[slot];
            let head = usize::from(S::meta_len(*meta)).min(PREFIX_BYTES);
            out.extend_from_slice(&leaf.prefixes[slot].to_be_bytes()[..head]);
            out.extend_from_slice(self.suffix(meta));
        }
        leaf.refs[slot]
    }
}

/// The allocations an [`OrderedMap::insert_split`] needs, gathered
/// before any structure moves (rolled back wholesale on failure).
struct InsertPlan<S: KeyScheme> {
    entry_meta_planned: Option<S::Meta>,
    entry_meta: S::Meta,
    right_leaf: u32,
    internals: [u32; MAX_HEIGHT],
    internal_count: usize,
    full_run: usize,
    grow_root: bool,
    new_root: u32,
}

impl<S: KeyScheme> Default for InsertPlan<S> {
    fn default() -> Self {
        InsertPlan {
            entry_meta_planned: None,
            entry_meta: S::Meta::default(),
            right_leaf: NONE,
            internals: [NONE; MAX_HEIGHT],
            internal_count: 0,
            full_run: 0,
            grow_root: false,
            new_root: NONE,
        }
    }
}

impl<S: KeyScheme> InsertPlan<S> {
    fn push_internal(&mut self, id: u32) {
        self.internals[self.internal_count] = id;
        self.internal_count += 1;
    }

    /// The plan is complete: the entry meta is committed to use (no
    /// longer rolled back — commit consumes it).
    fn entry_meta_final(&mut self) {
        self.entry_meta = self.entry_meta_planned.take().expect("meta planned");
    }
}

// --- slot helpers (leaf) -----------------------------------------------

fn write_slot<S: KeyScheme, const F: usize>(
    leaf: &mut Leaf<S, F>,
    idx: usize,
    prefix: u64,
    meta: S::Meta,
    entry_ref: u64,
) {
    leaf.prefixes[idx] = prefix;
    leaf.metas[idx] = meta;
    leaf.refs[idx] = entry_ref;
}

fn read_slot<S: KeyScheme, const F: usize>(leaf: &Leaf<S, F>, idx: usize) -> Pair<S> {
    debug_assert!(idx < leaf.count as usize, "a slot that holds an entry");
    (leaf.prefixes[idx], leaf.metas[idx], leaf.refs[idx])
}

/// The last pair on the left and the first on the right of a split of `leaf`
/// at `at`, once `new` is in it at `idx`: in the right half past `at`, or
/// alone when the rightmost leaf stays whole.
fn parted<S: KeyScheme, const F: usize>(
    leaf: &Leaf<S, F>,
    at: usize,
    idx: usize,
    new: Pair<S>,
) -> (Pair<S>, Pair<S>) {
    if at == F {
        return (read_slot(leaf, F - 1), new);
    }
    (if idx == at { new } else { read_slot(leaf, at - 1) }, read_slot(leaf, at))
}

fn shift_right<S: KeyScheme, const F: usize>(leaf: &mut Leaf<S, F>, idx: usize) {
    let count = leaf.count as usize;
    debug_assert!(count < F);
    debug_assert!(idx <= count);
    leaf.prefixes.copy_within(idx..count, idx + 1);
    leaf.metas.copy_within(idx..count, idx + 1);
    leaf.refs.copy_within(idx..count, idx + 1);
}

fn shift_left<S: KeyScheme, const F: usize>(leaf: &mut Leaf<S, F>, idx: usize) {
    let count = leaf.count as usize;
    debug_assert!(idx < count);
    leaf.prefixes.copy_within(idx + 1..count, idx);
    leaf.metas.copy_within(idx + 1..count, idx);
    leaf.refs.copy_within(idx + 1..count, idx);
}

// --- slot helpers (internal) ---------------------------------------------

/// Open slot `idx` for a separator + right child (arrays shift right).
fn shift_right_internal<S: KeyScheme, const F: usize>(node: &mut Internal<S, F>, idx: usize) {
    let count = node.count as usize;
    debug_assert!(count < F - 1);
    debug_assert!(idx <= count);
    node.prefixes.copy_within(idx..count, idx + 1);
    node.metas.copy_within(idx..count, idx + 1);
    node.refs.copy_within(idx..count, idx + 1);
    node.children.copy_within(idx + 1..count + 1, idx + 2);
}

/// Write separator + right child at `idx` (arrays already shifted).
fn write_sep<S: KeyScheme, const F: usize>(
    node: &mut Internal<S, F>,
    idx: usize,
    sep: Pair<S>,
    right_child: u32,
) {
    write_sep_only(node, idx, sep);
    node.children[idx + 1] = right_child;
}

fn write_sep_only<S: KeyScheme, const F: usize>(
    node: &mut Internal<S, F>,
    idx: usize,
    sep: Pair<S>,
) {
    node.prefixes[idx] = sep.0;
    node.metas[idx] = sep.1;
    node.refs[idx] = sep.2;
}

fn read_sep<S: KeyScheme, const F: usize>(node: &Internal<S, F>, idx: usize) -> Pair<S> {
    (node.prefixes[idx], node.metas[idx], node.refs[idx])
}

// --- cursor ------------------------------------------------------------------

/// Where the cursor resumes from on its next `next()`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CursorPos {
    /// Before the first pair.
    Start,
    /// At or after `(key_buf, entry_ref)` — a fresh inclusive bound.
    AtOrAfter,
    /// Strictly after `(key_buf, entry_ref)` — the last returned pair.
    After,
}

/// A range cursor over an [`OrderedMap`]. It owns its resume pair and
/// never borrows the tree between calls — mutate freely in between; the
/// cursor re-seeks (the pagination freeze, plan §3.2). Amortized
/// `next()` is an in-leaf advance while the tree is unmutated.
pub struct OrderedCursor {
    pos: CursorPos,
    key_buf: Vec<u8>,
    entry_ref: u64,
    hint: Option<Hint>,
}

/// Where a cursor's last pair is, in the tree that issued the hint and until
/// that tree's next mutation.
#[derive(Clone, Copy)]
struct Hint {
    leaf: u32,
    slot: u32,
    instance: InstanceId,
    epoch: u64,
}

impl OrderedCursor {
    /// Cursor over the whole tree, in `(key, ref)` order.
    pub fn from_start() -> OrderedCursor {
        OrderedCursor { pos: CursorPos::Start, key_buf: Vec::new(), entry_ref: 0, hint: None }
    }

    /// Whether no pair was read through it yet.
    #[cfg(feature = "doc")]
    pub(crate) fn is_at_start(&self) -> bool {
        matches!(self.pos, CursorPos::Start)
    }

    /// Cursor from `key`: `inclusive` starts at the first pair whose
    /// key is `>= key` (any ref); otherwise strictly past every ref of
    /// `key` (a `begins_with`/resume upper-edge shape).
    pub fn from_key(key: &[u8], inclusive: bool) -> OrderedCursor {
        let mut cursor = OrderedCursor::from_start();
        cursor.key_buf.extend_from_slice(key);
        if inclusive {
            cursor.pos = CursorPos::AtOrAfter;
            cursor.entry_ref = 0;
        } else {
            cursor.pos = CursorPos::After;
            cursor.entry_ref = u64::MAX;
        }
        cursor
    }

    /// Cursor strictly after the exact `(key, entry_ref)` pair — the
    /// page-resume shape (ADR-0080 D4). Unlike `from_key(key, false)`,
    /// which skips *every* ref of `key`, this resumes mid-key: a
    /// multi-valued index holds many refs under one key and a page
    /// boundary must not skip the rest of them.
    pub fn resume_after(key: &[u8], entry_ref: PkRef) -> OrderedCursor {
        let entry_ref = entry_ref.0;
        let mut cursor = OrderedCursor::from_start();
        cursor.key_buf.extend_from_slice(key);
        cursor.pos = CursorPos::After;
        cursor.entry_ref = entry_ref;
        cursor
    }

    /// Cursor at the exact `(key, entry_ref)` pair or the first one after
    /// it: a page's seek on a cell above the resume bound's, where the pair
    /// itself is not yet consumed (ADR-0141 D4's `At`).
    pub fn resume_at(key: &[u8], entry_ref: PkRef) -> OrderedCursor {
        let mut cursor = OrderedCursor::from_start();
        cursor.key_buf.extend_from_slice(key);
        cursor.pos = CursorPos::AtOrAfter;
        cursor.entry_ref = entry_ref.0;
        cursor
    }

    /// The next pair, or `None` past the end. A cursor at the end stays
    /// valid: pairs inserted later beyond the resume point will be
    /// returned by subsequent calls (the M1 SCAN posture).
    pub fn next<'c, S: KeyScheme, const F: usize>(
        &'c mut self,
        map: &OrderedMap<S, F>,
    ) -> Option<(&'c [u8], PkRef)> {
        // One table read a pair: the leaf the step lands on is the one
        // its key is read from.
        let (leaf, node, slot) = match self.hint {
            Some(hint) if map.issued(&hint) => Self::advance_hint(map, hint),
            Some(_) | None => {
                self.seek_position(map).map(|(leaf, slot)| (leaf, map.leaves.get(leaf), slot))
            }
        }?;
        self.entry_ref = map.emit_key(node, slot, &mut self.key_buf);
        self.pos = CursorPos::After;
        let (instance, epoch) = (map.heap.instance(), map.epoch);
        self.hint = Some(Hint { leaf, slot: slot as u32, instance, epoch });
        Some((self.key_buf.as_slice(), PkRef(self.entry_ref)))
    }

    /// Fast path: the tree is the hint's and unmutated since, so the cached
    /// (leaf, slot) is still exact — step within/into leaves.
    fn advance_hint<S: KeyScheme, const F: usize>(
        map: &OrderedMap<S, F>,
        hint: Hint,
    ) -> Option<(u32, &Leaf<S, F>, usize)> {
        let leaf = map.leaves.get(hint.leaf);
        let next_slot = hint.slot as usize + 1;
        if next_slot < leaf.count as usize {
            return Some((hint.leaf, leaf, next_slot));
        }
        if leaf.next == NONE {
            return None;
        }
        Some((leaf.next, map.leaves.get(leaf.next), 0))
    }

    /// Slow path: re-seek from the owned resume pair (one descent).
    fn seek_position<S: KeyScheme, const F: usize>(
        &self,
        map: &OrderedMap<S, F>,
    ) -> Option<(u32, usize)> {
        match self.pos {
            CursorPos::Start => {
                let leaf = map.leftmost_leaf();
                (leaf != NONE).then_some((leaf, 0))
            }
            CursorPos::AtOrAfter => {
                let probe = make_probe::<S>(&self.key_buf);
                map.seek(&probe, self.entry_ref, true)
            }
            CursorPos::After => {
                let probe = make_probe::<S>(&self.key_buf);
                map.seek(&probe, self.entry_ref, false)
            }
        }
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::instance::InstanceIssuer;
    use crate::instance::tests::stamp;
    use inf_alloc::CountingAllocator;
    use inf_foundation::fault::{self, FaultSpec};
    use proptest::prelude::*;
    use proptest::test_runner::{TestCaseError, TestRunner};
    use std::collections::BTreeSet;

    /// Counts what each test's own thread allocates and frees.
    #[global_allocator]
    pub(crate) static ALLOC: CountingAllocator = CountingAllocator::new();

    pub(super) fn pk(raw: u64) -> PkRef {
        PkRef::from_key_hash(raw)
    }

    /// These suites drive a bare tree: no record table, so no aliases.
    pub(crate) fn view(raw: u64) -> AliasView<'static> {
        AliasView::unaliased_for_tests(pk(raw))
    }

    // Moved into the test module (ADR-0106 D3 / ADR-0107 D2): an inline
    // `#[cfg(test)]` item is scanned as production by the release-assert
    // census; a test-only checker lives where the census strips it.
    impl<S: KeyScheme, const F: usize> OrderedMap<S, F> {
        pub(super) fn check_invariants(&self) {
            self.heap.walk().expect("a sound heap");
            assert_eq!(self.validate(), Ok(()), "a sound tree");
        }

        #[cfg(feature = "doc")]
        pub(crate) fn instance(&self) -> InstanceId {
            self.heap.instance()
        }

        #[cfg(feature = "doc")]
        /// An owned-only draw of an empty tree, which finds nothing owned.
        pub(crate) fn draw_short(&mut self) {
            assert!(self.leaves.alloc_owned(Leaf::new()).is_err(), "an empty tree owns nothing");
        }
    }

    type FixedMap = OrderedMap<Fixed8, 16>;
    type VarMap = OrderedMap<VarKey, 16>;

    /// An owned-only draw that finds nothing owned is counted, whichever of
    /// the three it is of, and a truncate keeps the count.
    #[test]
    fn a_short_draw_is_counted() {
        let mut issuer = InstanceIssuer::new();
        let mut map: OrderedMap<VarKey> = OrderedMap::new(issuer.mint());
        assert!(map.leaves.alloc_owned(Leaf::new()).is_err());
        assert!(map.internals.alloc_owned(Internal::new()).is_err());
        assert!(map.heap.alloc_owned(&[0; 9]).is_err());
        assert_eq!(map.reserve_shorts(), 3);
        map.truncate(issuer.mint());
        assert_eq!(map.insert(b"a key of more than twelve bytes", pk(1)), Ok(true));
        assert_eq!(map.reserve_shorts(), 3, "a growing draw is no shortfall");
    }

    fn key8(v: u64) -> [u8; 8] {
        v.to_be_bytes()
    }

    #[test]
    fn fixed8_basics() {
        let mut map = FixedMap::new(stamp());
        assert!(map.insert(&key8(5), pk(1)).unwrap());
        assert!(map.insert(&key8(5), pk(2)).unwrap(), "same key, new ref is a new pair");
        assert!(!map.insert(&key8(5), pk(1)).unwrap(), "exact pair is idempotent");
        assert!(map.contains(&key8(5), pk(1)));
        assert!(!map.contains(&key8(5), pk(3)));
        assert!(map.remove(&key8(5), &view(1)));
        assert!(!map.remove(&key8(5), &view(1)), "remove-if-present");
        assert_eq!(map.len(), 1);
        map.check_invariants();
    }

    #[test]
    fn var_key_order_is_memcmp() {
        // Keys engineered around the zero-padding edge: "a" < "a\0" <
        // "a\0\0" < "a\x01" < "ab" < 9-byte keys sharing a prefix.
        let keys: Vec<&[u8]> =
            vec![b"a", b"a\0", b"a\0\0", b"a\x01", b"ab", b"abcdefgh", b"abcdefgh\0", b"abcdefghi"];
        let mut map = VarMap::new(stamp());
        for (i, key) in keys.iter().enumerate() {
            assert!(map.insert(key, pk(i as u64)).unwrap());
        }
        let mut cursor = OrderedCursor::from_start();
        let mut got = Vec::new();
        while let Some((key, entry_ref)) = cursor.next(&map) {
            got.push((key.to_vec(), entry_ref.to_raw()));
        }
        let mut want: Vec<(Vec<u8>, u64)> =
            keys.iter().enumerate().map(|(i, key)| (key.to_vec(), i as u64)).collect();
        want.sort();
        assert_eq!(got, want);
        map.check_invariants();
    }

    /// A compare orders keys as their bytes, on either side of each length
    /// where a key's suffix moves: none to 8 bytes, in its node to 12, then in
    /// a block. The keys share a run, so the prefixes are equal until past it
    /// and the suffixes, or the lengths alone, decide.
    #[test]
    fn a_compare_orders_keys_as_their_bytes() {
        let mut keys = BTreeSet::new();
        for len in [0, 1, 7, 8, 9, 11, 12, 13, 14, 17, 64, ORDERED_KEY_MAX] {
            let run = vec![0x5A; len];
            for at in [0, 7, 8, 11, 12, 13, len.wrapping_sub(1)] {
                for byte in [0x00, 0x59, 0x5B, 0xFF] {
                    let mut key = run.clone();
                    if let Some(held) = key.get_mut(at) {
                        *held = byte;
                    }
                    keys.insert(key);
                }
            }
            keys.insert(run);
        }
        let mut map = VarMap::new(stamp());
        for key in &keys {
            assert_eq!(map.insert(key, pk(1)), Ok(true));
        }
        let (mut leaf, mut slot) = (map.leftmost_leaf(), 0);
        let (mut in_a_node, mut in_a_block) = (0, 0);
        for key in &keys {
            if slot == map.leaves.get(leaf).count {
                (leaf, slot) = (map.leaves.get(leaf).next, 0);
            }
            let (prefix, meta, _) = read_slot(map.leaves.get(leaf), usize::from(slot));
            slot += 1;
            for probe in &keys {
                let got = map.cmp_key(prefix, &meta, &make_probe::<VarKey>(probe));
                assert_eq!(got, key.cmp(probe), "{key:02x?} beside {probe:02x?}");
            }
            let read = VarMap::block(&meta).is_some();
            assert_eq!(read, key.len() > 12, "{} bytes", key.len());
            in_a_block += u32::from(read);
            in_a_node += u32::from(!read && key.len() > 8);
        }
        assert!(in_a_node > 20 && in_a_block > 20, "VACUOUS: {in_a_node} and {in_a_block} keys");
        map.check_invariants();
    }

    #[test]
    fn split_merge_round_trip() {
        let mut map = FixedMap::new(stamp());
        let n = 10_000u64;
        for v in 0..n {
            assert!(map.insert(&key8(v.wrapping_mul(0x9E37_79B9_7F4A_7C15)), pk(v)).unwrap());
        }
        assert_eq!(map.len(), n);
        map.check_invariants();
        for v in 0..n {
            assert!(map.remove(&key8(v.wrapping_mul(0x9E37_79B9_7F4A_7C15)), &view(v)));
        }
        assert_eq!(map.len(), 0);
        assert!(map.is_empty());
        map.check_invariants();
        assert_eq!(map.memory().entries, 0);
    }

    #[test]
    fn sequential_fill_uses_rightmost_split() {
        let mut map = FixedMap::new(stamp());
        for v in 0..2_000u64 {
            map.insert(&key8(v), pk(v)).unwrap();
        }
        map.check_invariants();
        // Ascending inserts with the rightmost heuristic leave interior
        // leaves full: reserved bytes stay near the entry payload.
        let memory = map.memory();
        let per_entry = memory.total_bytes() as f64 / memory.entries as f64;
        assert!(per_entry < 40.0, "sequential fill per-entry {per_entry:.1} B");
    }

    #[test]
    fn cursor_resumes_across_mutations() {
        let mut map = FixedMap::new(stamp());
        for v in 0..500u64 {
            map.insert(&key8(v * 2), pk(v)).unwrap();
        }
        let mut cursor = OrderedCursor::from_start();
        let mut seen = Vec::new();
        for _ in 0..250 {
            let (key, _) = cursor.next(&map).unwrap();
            seen.push(u64::from_be_bytes(key.try_into().unwrap()));
        }
        // Mutate mid-scan: delete everything already seen, insert odds.
        for v in seen.clone() {
            assert!(map.remove(&key8(v), &view(v / 2)));
        }
        for v in 0..100u64 {
            map.insert(&key8(v * 2 + 1), pk(1_000 + v)).unwrap();
        }
        while let Some((key, _)) = cursor.next(&map) {
            seen.push(u64::from_be_bytes(key.try_into().unwrap()));
        }
        // Every pair present for the whole scan (the surviving evens
        // past the resume point) was returned exactly once here.
        for survivor in (250..500u64).map(|v| v * 2) {
            assert_eq!(seen.iter().filter(|&&k| k == survivor).count(), 1, "key {survivor}");
        }
        map.check_invariants();
    }

    /// A cursor that has returned `pulls` of 300 pairs, and the tree that
    /// takes their tree's place.
    fn replaced_under_a_cursor(pulls: u64) -> (OrderedCursor, FixedMap) {
        let mut issuer = InstanceIssuer::new();
        let mut map = FixedMap::new(issuer.mint());
        for v in 0..300u64 {
            map.insert(&key8(v), pk(v)).unwrap();
        }
        let mut cursor = OrderedCursor::from_start();
        for v in 0..pulls {
            assert_eq!(cursor.next(&map), Some((key8(v).as_slice(), pk(v))));
        }
        let hint = cursor.hint.expect("a pull leaves a hint");
        assert!(map.issued(&hint), "a hint is its own tree's until that tree moves");
        (cursor, FixedMap::new(issuer.mint()))
    }

    /// A cursor's hint is honoured only by the tree that issued it (ADR-0213
    /// D3): a tree that took that tree's place, at the epoch the hint was
    /// issued at, answers with its first pair past the resume pair.
    #[test]
    fn a_hint_is_void_in_a_tree_that_did_not_issue_it() {
        for (pulls, below) in [(2, 0), (2, 1), (200, 150)] {
            let (mut cursor, mut map) = replaced_under_a_cursor(pulls);
            for v in (0..below).chain(1_000..1_300 - below) {
                map.insert(&key8(v), pk(v)).unwrap();
            }
            assert_eq!(map.epoch, 300, "the epoch the hint was issued at");
            let got = cursor.next(&map).map(|(key, _)| u64::from_be_bytes(key.try_into().unwrap()));
            assert_eq!(got, Some(1_000), "the first pair past the resume pair ({pulls}, {below})");
            let hint = cursor.hint.expect("a pull leaves a hint");
            assert!(map.issued(&hint), "a re-seek leaves a hint of the tree it read");
        }
    }

    /// The same of a tree that holds no leaf of the hint's id.
    #[test]
    fn a_hint_of_a_leaf_the_tree_lacks_is_never_read() {
        let (mut cursor, mut map) = replaced_under_a_cursor(290);
        for _ in 0..150 {
            assert!(map.insert(&key8(9), pk(9)).unwrap());
            assert!(map.remove(&key8(9), &view(9)));
        }
        assert_eq!(map.epoch, 300, "the epoch the hint was issued at");
        assert_eq!(cursor.next(&map), None, "nothing is past the resume pair");
        assert!(map.insert(&key8(1_000), pk(1_000)).unwrap());
        assert_eq!(cursor.next(&map), Some((key8(1_000).as_slice(), pk(1_000))));
    }

    /// Whatever happened to the tree and whichever tree it is now, a cursor
    /// answers with the first pair past its own.
    #[test]
    fn a_cursor_answers_the_first_pair_past_its_own() {
        let (mut issuer, mut rng) = (InstanceIssuer::new(), 0xADA_0213u64);
        let mut draw = |below: u64| {
            rng ^= rng << 13;
            rng ^= rng >> 7;
            rng ^= rng << 17;
            rng % below
        };
        let mut map: OrderedMap<Fixed8, 8> = OrderedMap::new(issuer.mint());
        let (mut held, mut last, mut cursor) = (BTreeSet::new(), None, OrderedCursor::from_start());
        // Hints honoured, and hints at the tree's epoch that another issued.
        let (mut honoured, mut met) = (0u32, 0u32);
        for step in 0..if cfg!(miri) { 2_000 } else { 40_000 } {
            match draw(12) {
                0 => {
                    map = OrderedMap::new(issuer.mint());
                    held.clear();
                }
                1 => (cursor, last) = (OrderedCursor::from_start(), None),
                2..5 => {
                    let v = draw(48);
                    assert_eq!(map.remove(&key8(v), &view(v)), held.remove(&v));
                }
                5..9 => {
                    let v = draw(48);
                    assert_eq!(map.insert(&key8(v), pk(v)), Ok(held.insert(v)));
                }
                _ => {
                    if let Some(hint) = cursor.hint.filter(|hint| hint.epoch == map.epoch) {
                        let own = hint.instance == map.heap.instance();
                        (honoured, met) = (honoured + u32::from(own), met + u32::from(!own));
                    }
                    let want = held.iter().copied().find(|v| last.is_none_or(|last| *v > last));
                    let got = cursor.next(&map);
                    let got = got.map(|(key, _)| u64::from_be_bytes(key.try_into().unwrap()));
                    assert_eq!(got, want, "step {step}: the first pair past {last:?}");
                    last = got.or(last);
                }
            }
        }
        assert!(honoured > 100, "VACUOUS: {honoured} hints honoured");
        assert!(cfg!(miri) || met > 100, "VACUOUS: {met} hints of another tree at its epoch");
    }

    #[test]
    fn from_key_bounds() {
        let mut map = FixedMap::new(stamp());
        for v in [10u64, 20, 20, 30] {
            let next_ref = map.len();
            map.insert(&key8(v), pk(next_ref)).unwrap();
        }
        let mut cursor = OrderedCursor::from_key(&key8(20), true);
        let (key, _) = cursor.next(&map).unwrap();
        assert_eq!(u64::from_be_bytes(key.try_into().unwrap()), 20);
        let mut cursor = OrderedCursor::from_key(&key8(20), false);
        let (key, _) = cursor.next(&map).unwrap();
        assert_eq!(u64::from_be_bytes(key.try_into().unwrap()), 30);
    }

    // The S09 page-resume shape (ADR-0080 D4): strictly after an exact
    // (key, ref) pair — mid-key, unlike `from_key(_, false)`, which
    // skips every ref of the key. Also across mutation: the cursor
    // owns its pair and re-seeks.
    #[test]
    fn resume_after_resumes_mid_key() {
        let mut map = FixedMap::new(stamp());
        for (v, r) in [(10u64, 0u64), (20, 1), (20, 2), (20, 3), (30, 4)] {
            map.insert(&key8(v), pk(r)).unwrap();
        }
        let mut cursor = OrderedCursor::resume_after(&key8(20), pk(1));
        let (key, entry_ref) = cursor.next(&map).unwrap();
        assert_eq!((u64::from_be_bytes(key.try_into().unwrap()), entry_ref.to_raw()), (20, 2));
        // Mutation between calls: a pair inserted behind the resume
        // point stays invisible; one at the resume key's tail shows.
        map.insert(&key8(15), pk(9)).unwrap();
        map.insert(&key8(20), pk(7)).unwrap();
        let (key, entry_ref) = cursor.next(&map).unwrap();
        assert_eq!((u64::from_be_bytes(key.try_into().unwrap()), entry_ref.to_raw()), (20, 3));
        let (key, entry_ref) = cursor.next(&map).unwrap();
        assert_eq!((u64::from_be_bytes(key.try_into().unwrap()), entry_ref.to_raw()), (20, 7));
        let (key, entry_ref) = cursor.next(&map).unwrap();
        assert_eq!((u64::from_be_bytes(key.try_into().unwrap()), entry_ref.to_raw()), (30, 4));
        assert!(cursor.next(&map).is_none());
    }

    #[derive(Clone, Debug)]
    enum Op {
        Insert(Vec<u8>, u64),
        Remove(Vec<u8>, u64),
    }

    /// A run around the 8 and 12 bytes a node holds, and a short tail: keys
    /// that share all a node holds, that start others, and that differ in
    /// length alone.
    fn key_strategy() -> impl Strategy<Value = Vec<u8>> + Clone {
        let run = prop::sample::select(vec![0usize, 1, 7, 8, 11, 12, 13]);
        let tail = prop::collection::vec(0u8..3, 0..4);
        (run, tail).prop_map(|(run, tail)| [vec![1; run], tail].concat())
    }

    fn op_strategy() -> impl Strategy<Value = Op> {
        // Small key/ref spaces force duplicates, deep splits and merges.
        let key = key_strategy();
        let entry_ref = 0u64..4;
        prop_oneof![
            3 => (key.clone(), entry_ref.clone()).prop_map(|(k, r)| Op::Insert(k, r)),
            2 => (key, entry_ref).prop_map(|(k, r)| Op::Remove(k, r)),
        ]
    }

    /// One model step: mirror the op into a `BTreeSet` of pairs.
    fn apply_op(map: &mut VarMap, model: &mut BTreeSet<(Vec<u8>, u64)>, op: &Op) {
        match op {
            Op::Insert(key, entry_ref) => {
                let inserted = map.insert(key, pk(*entry_ref)).unwrap();
                assert_eq!(inserted, model.insert((key.clone(), *entry_ref)));
            }
            Op::Remove(key, entry_ref) => {
                let removed = map.remove(key, &view(*entry_ref));
                assert_eq!(removed, model.remove(&(key.clone(), *entry_ref)));
            }
        }
        map.check_invariants();
    }

    fn full_scan(map: &VarMap) -> Vec<(Vec<u8>, u64)> {
        let mut cursor = OrderedCursor::from_start();
        let mut out = Vec::new();
        while let Some((key, entry_ref)) = cursor.next(map) {
            out.push((key.to_vec(), entry_ref.to_raw()));
        }
        out
    }

    // The S06 loader path (ADR-0250 D5): append equals insert on
    // ascending input, refuses everything else typed, and fills leaves
    // full/empty (the tree the loader builds is denser, not looser).
    #[test]
    fn append_matches_insert_on_ascending_input() {
        let mut appended = FixedMap::new(stamp());
        let mut inserted = FixedMap::new(stamp());
        let n = 5_000u64;
        for v in 0..n {
            appended.append(&key8(v / 3), pk(v)).expect("ascending");
            assert!(inserted.insert(&key8(v / 3), pk(v)).unwrap());
        }
        appended.check_invariants();
        assert_eq!(appended.len(), inserted.len());
        assert_eq!(full_scan_fixed(&appended), full_scan_fixed(&inserted));
        // Duplicates and regressions refuse typed — the tree unchanged.
        assert_eq!(appended.append(&key8((n - 1) / 3), pk(n - 1)), Err(AppendError::OutOfOrder));
        assert_eq!(appended.append(&key8(0), pk(0)), Err(AppendError::OutOfOrder));
        assert_eq!(appended.len(), n);
        appended.check_invariants();
    }

    #[test]
    fn append_interleaves_with_ordinary_mutation() {
        // The loader owns the tree only until replay ends; afterwards
        // the live path mutates it — appends and inserts must compose.
        let mut map = VarMap::new(stamp());
        for i in 0..600u64 {
            let key = format!("k{i:05}");
            map.append(key.as_bytes(), pk(i)).expect("ascending");
        }
        assert!(map.remove(b"k00007", &view(7)));
        assert!(map.insert(b"a-before-everything", pk(1)).unwrap());
        map.append(b"z-after-everything", pk(9)).expect("still the maximum edge");
        assert_eq!(map.append(b"k99999", pk(1)), Err(AppendError::OutOfOrder));
        map.check_invariants();
    }

    pub(super) type VarMap8 = OrderedMap<VarKey, 8>;

    /// Leaf occupancy along the chain (test oracle for node shapes).
    pub(super) fn leaf_counts<S: KeyScheme, const F: usize>(map: &OrderedMap<S, F>) -> Vec<usize> {
        let mut out = Vec::new();
        let mut leaf = map.leftmost_leaf();
        while leaf != NONE {
            let node = map.leaves.get(leaf);
            out.push(node.count as usize);
            leaf = node.next;
        }
        out
    }

    fn key_with_suffix(i: u64, suffix_len: usize) -> Vec<u8> {
        let mut key = i.to_be_bytes().to_vec();
        key.extend(std::iter::repeat_n(b's', suffix_len));
        key
    }

    // A separator owns no bytes, so a borrow draws none: at a heap with no
    // block left a removal restores its leaf, and calls no allocator.
    #[test]
    fn a_removal_draws_nothing() {
        let mut map = VarMap8::new(stamp());
        // Sequential fill: leaves 8, 8, 8, 4 (rightmost splits fill full).
        for i in 0..28u64 {
            map.append(&key_with_suffix(i, 8), pk(i)).expect("ascending");
        }
        assert_eq!(leaf_counts(&map), vec![8, 8, 8, 4], "fill shape");
        map.heap.geometry.chunks_max = 1;
        let fillers: Vec<u32> = std::iter::from_fn(|| map.heap.alloc(&[0; 12]).ok()).collect();
        assert_eq!(map.heap.alloc(&[0; 12]), Err(OrderedMapError::HeapFull));
        let mut removes = |i: u64| {
            let (key, aliases) = (key_with_suffix(i, 8), view(i));
            let calls = ALLOC.thread_allocations();
            let removed = map.remove(&key, &aliases);
            assert_eq!(ALLOC.thread_allocations(), calls, "a removal called the allocator");
            assert!(removed);
            leaf_counts(&map)
        };
        assert_eq!(removes(27), vec![8, 8, 7, 4], "a borrow from the left");
        assert_eq!(removes(0), vec![7, 8, 7, 4]);
        assert_eq!(removes(26), vec![7, 8, 6, 4], "one borrow a removal");
        let last = (1..26).rev().map(&mut removes).last();
        assert_eq!(last, Some(vec![]), "every borrow and merge of a drain");
        for addr in fillers {
            assert_eq!(map.heap.release(addr, 12), Ok(()));
        }
        map.check_invariants();
    }

    /// Every `try` of `op` refused in turn until it runs clean: each
    /// refusal is `NoMemory` and leaves the tree as it was. Answers the
    /// refusals.
    fn refuse_each_try<S: KeyScheme>(
        map: &mut OrderedMap<S>,
        op: impl Fn(&mut OrderedMap<S>) -> Result<(), OrderedMapError>,
    ) -> u64 {
        let (mut nth, mut refused) = (1, 0);
        loop {
            let before = (map.len(), map.epoch, map.height, map.memory().total_bytes());
            fault::arm(crate::fault::IDX_BACKING_REFUSE, FaultSpec::Nth(nth));
            let got = op(map);
            let fired = fault::fired(crate::fault::IDX_BACKING_REFUSE);
            fault::disarm(crate::fault::IDX_BACKING_REFUSE);
            if fired == 0 {
                assert_eq!(got, Ok(()));
                return refused;
            }
            refused += 1;
            assert_eq!(got, Err(OrderedMapError::NoMemory), "try {nth}");
            assert_eq!((map.len(), map.epoch, map.height), (before.0, before.1, before.2));
            // What an earlier try of the same op took stays, owned free, so
            // the next call makes one try fewer before the one that follows.
            let kept = map.memory().total_bytes() != before.3;
            assert!(nth > 1 || !kept, "the refused try kept");
            nth += u64::from(!kept);
            map.check_invariants();
        }
    }

    #[test]
    fn a_refused_chunk_or_table_leaves_the_tree_unchanged() {
        let scrambled = |v: u64| key8(v.wrapping_mul(0x9E37_79B9_7F4A_7C15));
        let (mut fixed, mut var) =
            (OrderedMap::<Fixed8>::new(stamp()), OrderedMap::<VarKey>::new(stamp()));
        let mut appended = OrderedMap::<Fixed8>::new(stamp());
        let mut suffixed = OrderedMap::<VarKey>::new(stamp());
        let mut refused = [0u64; 4];
        for v in 0..3_000u64 {
            refused[0] += refuse_each_try(&mut fixed, |map| {
                map.insert(&scrambled(v), pk(v)).map(|inserted| assert!(inserted))
            });
            refused[1] += refuse_each_try(&mut var, |map| {
                map.insert(&scrambled(v), pk(v)).map(|inserted| assert!(inserted))
            });
            refused[2] += refuse_each_try(&mut appended, |map| {
                map.append(&key8(v), pk(v)).map_err(|error| match error {
                    AppendError::Map(error) => error,
                    AppendError::OutOfOrder => panic!("the keys ascend"),
                })
            });
            refused[3] += refuse_each_try(&mut suffixed, |map| {
                // A run past a node's bytes: each separator reads a block.
                let key = [[7; 8], [7; 8], scrambled(v)].concat();
                map.insert(&key, pk(v)).map(|inserted| assert!(inserted))
            });
        }
        // Its heap's heads, chunks and tables, beside what the pools draw.
        let chunks = suffixed.memory().heap_bytes.div_ceil(32 << 10);
        assert!(refused[3] > refused[1] + chunks, "VACUOUS: {} refusals", refused[3]);
        suffixed.check_invariants();
        for (map, refused) in [(&fixed, refused[0]), (&appended, refused[2])] {
            // At least a chunk for 64 leaves, the pages of the second one
            // included, each refused once.
            let leaf_chunks = map.memory().leaf_bytes / (64 * size_of::<Leaf<Fixed8, 32>>() as u64);
            assert!(refused > leaf_chunks, "VACUOUS: {refused} refusals, {leaf_chunks} chunks");
            map.check_invariants();
        }
        assert!(refused[1] >= refused[0], "VACUOUS: {} refusals", refused[1]);
        var.check_invariants();
    }

    fn full_scan_fixed(map: &FixedMap) -> Vec<(Vec<u8>, u64)> {
        let mut cursor = OrderedCursor::from_start();
        let mut out = Vec::new();
        while let Some((key, entry_ref)) = cursor.next(map) {
            out.push((key.to_vec(), entry_ref.to_raw()));
        }
        out
    }

    /// What a run at the heap's ceiling met: inserts a heap that owns all its
    /// chunks refused, and keys of a block it took after one.
    #[derive(Clone, Copy, Debug, Default)]
    struct Ceiling {
        refused: u32,
        relieved: u32,
    }

    // The same model at a heap ceiling the ops keep hitting (the
    // regime the storm does not reach): an insert `HeapFull`
    // leaves the tree unchanged, a remove never panics, and contents
    // still equal the model.
    fn at_the_heap_ceiling(ops: &[Op], chunks_max: u32) -> Result<Ceiling, TestCaseError> {
        let mut map = VarMap::new(stamp());
        // Chunks of four of the smallest block, which each of the ops'
        // longer keys takes.
        map.heap.geometry = heap::Geometry {
            block_units_max: 4,
            chunk_bytes_min: 64,
            chunk_bytes_max: 64,
            chunks_a_size: 1,
            chunks_max,
        };
        let mut model = BTreeSet::new();
        let mut met = Ceiling::default();
        for op in ops {
            match op {
                Op::Insert(key, entry_ref) => match map.insert(key, pk(*entry_ref)) {
                    Ok(inserted) => {
                        prop_assert_eq!(inserted, model.insert((key.clone(), *entry_ref)));
                        let block = inserted && key.len() > KEY_NODE_BYTES;
                        met.relieved += u32::from(block && met.refused > 0);
                    }
                    Err(OrderedMapError::HeapFull) => {
                        met.refused += u32::from(chunks_max > 0);
                        let len = model.len() as u64;
                        prop_assert_eq!(map.len(), len, "refused insert changed the tree");
                    }
                    Err(other) => prop_assert!(false, "unexpected {other:?}"),
                },
                Op::Remove(key, entry_ref) => {
                    prop_assert_eq!(
                        map.remove(key, &view(*entry_ref)),
                        model.remove(&(key.clone(), *entry_ref))
                    );
                }
            }
            map.check_invariants();
        }
        let want: Vec<(Vec<u8>, u64)> = model.iter().cloned().collect();
        prop_assert_eq!(full_scan(&map), want);
        Ok(met)
    }

    /// Over random op sequences and ceilings, most of which the ops reach.
    #[test]
    fn matches_btree_model_at_the_heap_ceiling() {
        let [runs, refused, relieved] = [0u32; 3].map(core::cell::Cell::new);
        let mut runner = TestRunner::new(ProptestConfig::with_source_file(file!()));
        let cases = (prop::collection::vec(op_strategy(), 1..400), 0u32..5);
        let run = runner.run(&cases, |(ops, chunks_max)| {
            let met = at_the_heap_ceiling(&ops, chunks_max)?;
            runs.set(runs.get() + 1);
            refused.set(refused.get() + u32::from(met.refused > 0));
            relieved.set(relieved.get() + u32::from(met.relieved > 0));
            Ok(())
        });
        if let Err(failed) = run {
            panic!("{failed}");
        }
        let [runs, refused, relieved] = [runs, refused, relieved].map(|count| count.get());
        assert!(refused * 4 > runs, "VACUOUS: {refused} of {runs} runs reached the ceiling");
        assert!(relieved * 4 > runs, "VACUOUS: {relieved} of {runs} runs drew past a refusal");
    }

    proptest! {
        // Append == insert over arbitrary ascending pair streams (the
        // ADR-0250 D5 equivalence, VarKey edition — zero-padding edges
        // included by the small alphabet).
        #[test]
        fn append_equals_insert_proptest(
            pairs in prop::collection::btree_set(
                (prop::collection::vec(0u8..4, 0..10), 0u64..8), 1..200),
        ) {
            let mut appended = VarMap::new(stamp());
            let mut inserted = VarMap::new(stamp());
            for (key, entry_ref) in &pairs {
                appended.append(key, pk(*entry_ref)).expect("btree_set iterates ascending");
                prop_assert!(inserted.insert(key, pk(*entry_ref)).unwrap());
            }
            appended.check_invariants();
            prop_assert_eq!(full_scan(&appended), full_scan(&inserted));
        }

        // The model equivalence AC: random op sequences, identical
        // contents AND iteration order vs the BTreeSet model. The
        // 10⁶-op storm variant lives in tests/ordered_storm.rs.
        #[test]
        fn matches_btree_model(ops in prop::collection::vec(op_strategy(), 1..400)) {
            let mut map = VarMap::new(stamp());
            let mut model = BTreeSet::new();
            for op in &ops {
                apply_op(&mut map, &mut model, op);
            }
            map.check_invariants();
            let scanned = full_scan(&map);
            let want: Vec<(Vec<u8>, u64)> = model.iter().cloned().collect();
            prop_assert_eq!(scanned, want);
        }

        // Cursor-under-mutation: pairs present for the WHOLE scan are
        // returned at least once regardless of interleaved mutations.
        // "Present throughout" = in the initial set and never named by
        // any Remove op (a removed-and-reinserted pair may legitimately
        // dodge the cursor).
        #[test]
        fn cursor_under_mutation_returns_survivors(
            initial in prop::collection::btree_set(
                (prop::collection::vec(0u8..4, 0..10), 0u64..4), 1..120),
            ops in prop::collection::vec(op_strategy(), 0..120),
            stride in 1usize..8,
        ) {
            let mut map = VarMap::new(stamp());
            let mut model: BTreeSet<(Vec<u8>, u64)> = initial.iter().cloned().collect();
            for (key, entry_ref) in &initial {
                map.insert(key, pk(*entry_ref)).unwrap();
            }
            let mut cursor = OrderedCursor::from_start();
            let mut returned = Vec::new();
            let mut op_iter = ops.iter();
            loop {
                let mut progressed = false;
                for _ in 0..stride {
                    if let Some((key, entry_ref)) = cursor.next(&map) {
                        returned.push((key.to_vec(), entry_ref.to_raw()));
                        progressed = true;
                    }
                }
                if let Some(op) = op_iter.next() {
                    apply_op(&mut map, &mut model, op);
                } else if !progressed {
                    break;
                }
            }
            let touched: BTreeSet<(Vec<u8>, u64)> = ops.iter().filter_map(|op| match op {
                Op::Remove(key, entry_ref) => Some((key.clone(), *entry_ref)),
                Op::Insert(..) => None,
            }).collect();
            for pair in initial.iter().filter(|p| !touched.contains(*p)) {
                prop_assert!(
                    returned.contains(pair),
                    "survivor pair {:?} missing from scan", pair
                );
            }
            map.check_invariants();
        }
    }
}

#[cfg(test)]
mod storm {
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
            assert_eq!(
                self.map.memory().total_bytes() as i64,
                self.held_bytes,
                "the bytes it reports"
            );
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
            for reached in
                [storm::<Fixed8>(seed, 6_000, 40_000), storm::<VarKey>(seed, 6_000, 40_000)]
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
}
