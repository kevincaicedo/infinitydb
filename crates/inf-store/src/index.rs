//! Index **v0** (M0-S14, master plan §7.3): per-cell open-addressing table,
//! Swiss-style — 1 control byte per slot (7-bit hash fragment, SIMD
//! group-probed 16 at a time via `inf-simd`) + an 8-byte slot
//! `{addr:48, fp:15, used:1}`. No keys, no TTLs, no values in the table:
//! key verification fetches the record (the store provides the comparison
//! closure), which the batch prefetch pipeline overlaps (L3/L4).
//!
//! Probing is hashbrown-shape: triangular group stride over a power-of-two
//! group count (visits every group). Deletion writes tombstones; tombstones
//! recycle on insert and are swept by rehash. Growth doubles capacity and
//! re-places every live slot via the caller's `hash_of` (the index stores
//! only 22 fingerprint bits, deliberately — §7.3 keeps it dense).
//!
//! **M4-S02 reinterpretation (§3.2):** the slot layout is frozen; what the
//! 48-bit field *means* is a property of the table's namespace mode —
//! [`MemoryMode`] tables store `ArenaAddr` (the M0/M1 path, byte-identical
//! by monomorphization), [`TieredMode`] tables store `LogicalAddr` into
//! the M4 address space. The discrimination is table-granular and
//! type-level: one table serves one namespace (M1), and the two meanings
//! can never coexist in one table by construction. Tiered tables carry a
//! full-hash sidecar (`Ext = u64`) because `grow` must re-place slots
//! whose records are cold — rehash-by-record-read would turn growth into
//! a disk storm (the §3.3 index-only rule); memory tables' sidecar is
//! zero-sized and every touch of it compiles away.
//!
//! Growth is stop-and-copy on the foreground write path (every key
//! rehashed under SipHash; a 16 M-key doubling is one multi-hundred-
//! millisecond stall), attributed by `StoreStats::index_grows`. The M1
//! reserve for an incremental split-order migration (one group per
//! MAINTAIN slice, on the per-table `(live, tombstones)` bookkeeping) was
//! never taken up; it stays a design item, not a plan in flight (review
//! 2026-08-30, lane L05).

use core::ops::ControlFlow;

use inf_alloc::ArenaAddr;
use inf_foundation::LogicalAddr;
use inf_simd::{eq_mask16, high_bit_mask16, prefetch_read};

use crate::instance::{InstanceId, InstanceStamp};

pub(crate) const GROUP: usize = crate::limits::INDEX_GROUP_SLOTS;
const CTRL_EMPTY: u8 = 0x80;
const CTRL_TOMB: u8 = 0xFE;
/// Numerator of the maximum load factor (live + tombstones ≤ 85% of slots).
const LOAD_NUM: usize = 85;
const LOAD_DEN: usize = 100;
/// How many slots ahead of the one it places a growth asks for a record: more
/// than the keys hashed while a line comes from memory, and few enough that
/// the lines asked for are still near when their turn comes.
pub(crate) const GROW_AHEAD: usize = 2 * GROUP;

/// Table-granular meaning of the frozen 48-bit slot field (M4-S02).
/// Monomorphized — never a runtime branch: memory-mode tables compile to
/// the identical pre-M4 instruction path AND the identical struct layout
/// (`ExtStore = ()` occupies zero bytes, so field offsets do not move —
/// the S02 asm-diff artifact checks byte identity, not intent).
pub trait SlotMode {
    /// What the 48-bit slot payload denotes.
    type Addr: Copy + Eq;
    /// Per-slot sidecar storage. `()` for memory tables — zero bytes in
    /// the struct, every touch compiles away. A full-hash array for
    /// tiered tables: grow re-places cold-addressed slots from it, never
    /// from a record read (§3.3 index-only rule).
    type ExtStore;
    /// Sidecar bytes per slot (feeds `memory_bytes`, L5 — the tiered
    /// sidecar is attributed, not hidden).
    const EXT_BYTES_PER_SLOT: usize;
    fn addr_to_raw(addr: Self::Addr) -> u64;
    fn addr_from_raw(raw: u64) -> Self::Addr;
    fn ext_new(capacity: usize) -> Self::ExtStore;
    fn ext_set(store: &mut Self::ExtStore, pos: usize, hash: u64);
    /// The stored hash for `pos` (grow's re-placement source). Memory
    /// mode has none — callers pass the record-derived hash instead.
    fn ext_hash(store: &Self::ExtStore, pos: usize) -> u64;
    /// Whether the slot at `pos` may belong to `hash`, beyond the
    /// ctrl-tag filter — the exact-pair discipline `position_of` stands
    /// on (ADR-0057 D4, enforced since M4-S14). Tiered tables compare
    /// the full sidecar hash: addresses are per-life (§3.1), so after a
    /// recovery a `(tag, addr)` match alone can name a *different key's*
    /// slot — a displacement replay would then remove a live key
    /// (never-none violation, found by the m4-recovery sweep). Memory
    /// tables have no sidecar and no cross-life addresses (arena offsets
    /// are unique among live records), so tag + addr stays exact there
    /// and this compiles to `true` (the S02 identity untouched).
    fn ext_matches(store: &Self::ExtStore, pos: usize, hash: u64) -> bool;
}

/// Memory-mode tables: the 48-bit field is an [`ArenaAddr`] (M0 freeze).
pub struct MemoryMode;

impl SlotMode for MemoryMode {
    type Addr = ArenaAddr;
    type ExtStore = ();
    const EXT_BYTES_PER_SLOT: usize = 0;

    #[inline]
    fn addr_to_raw(addr: ArenaAddr) -> u64 {
        addr.to_raw()
    }

    #[inline]
    fn addr_from_raw(raw: u64) -> ArenaAddr {
        ArenaAddr::from_raw(raw).expect("slot addr is 48-bit by masking")
    }

    #[inline]
    fn ext_new(_capacity: usize) {}

    #[inline]
    fn ext_set(_store: &mut (), _pos: usize, _hash: u64) {}

    #[inline]
    fn ext_hash(_store: &(), _pos: usize) -> u64 {
        0 // never consulted: memory-mode grow hashes the record's key
    }

    #[inline]
    fn ext_matches(_store: &(), _pos: usize, _hash: u64) -> bool {
        true // no sidecar: tag + addr is already exact within one life
    }
}

/// Tiered-mode tables: the 48-bit field is a [`LogicalAddr`] into the
/// namespace's address space (M4-S01); the sidecar keeps the full key
/// hash so rehash never touches a record.
pub struct TieredMode;

impl SlotMode for TieredMode {
    type Addr = LogicalAddr;
    type ExtStore = Box<[u64]>;
    const EXT_BYTES_PER_SLOT: usize = size_of::<u64>();

    #[inline]
    fn addr_to_raw(addr: LogicalAddr) -> u64 {
        addr.to_raw()
    }

    #[inline]
    fn addr_from_raw(raw: u64) -> LogicalAddr {
        LogicalAddr::from_raw(raw).expect("slot addr is 48-bit by masking")
    }

    #[inline]
    fn ext_new(capacity: usize) -> Box<[u64]> {
        vec![0u64; capacity].into_boxed_slice()
    }

    #[inline]
    fn ext_set(store: &mut Box<[u64]>, pos: usize, hash: u64) {
        store[pos] = hash;
    }

    #[inline]
    fn ext_hash(store: &Box<[u64]>, pos: usize) -> u64 {
        store[pos]
    }

    #[inline]
    fn ext_matches(store: &Box<[u64]>, pos: usize, hash: u64) -> bool {
        store[pos] == hash
    }
}

/// 8-byte slot: `addr:48 | fp:15 | used:1` (frozen layout, §3.2).
#[derive(Copy, Clone, Default)]
struct Slot(u64);

impl Slot {
    const ADDR_MASK: u64 = (1 << 48) - 1;

    #[inline]
    fn new(addr_raw: u64, fp15: u16) -> Slot {
        debug_assert!(addr_raw <= Self::ADDR_MASK);
        debug_assert!(fp15 < (1 << 15));
        Slot(addr_raw | (u64::from(fp15) << 48) | (1 << 63))
    }

    #[inline]
    fn addr_raw(self) -> u64 {
        self.0 & Self::ADDR_MASK
    }

    #[inline]
    fn fp15(self) -> u16 {
        ((self.0 >> 48) & 0x7FFF) as u16
    }
}

/// Hash fragments: group index from the low bits, 7-bit control tag from the
/// top, 15-bit slot fingerprint from the bits between — disjoint, so the
/// effective filter is 22 bits before a record fetch.
#[inline]
fn h2(hash: u64) -> u8 {
    (hash >> 57) as u8 & 0x7F
}

#[inline]
fn fp15(hash: u64) -> u16 {
    ((hash >> 42) & 0x7FFF) as u16
}

/// The work of one group: its load and its slots (ADR-0245 D5), what a leg
/// needs left to move its position.
pub(crate) const GROUP_WORK: u32 = 1 + GROUP as u32;

/// A leg's one work counter (ADR-0245 D5, D7.2, A1.2): the units it may
/// spend and the units it spent, its program's reading, its walk's or its
/// pager's and its residual's. It opens with the reading spent, since the
/// leg read its program before its first group or entry. The walk takes a
/// unit only while one is left and stops before what it cannot pay; a
/// residual's units are debited whole after the record ran, past the limit
/// if they pass it, and the counter then reads as spent, so the leg ends at
/// its next charge. The store sees units, never fuel or a scale. Width: a
/// leg spends at most its limit, its reading and one record's units, a
/// `u64` no leg nears; the sums saturate there rather than wrap.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LegWork {
    limit: u64,
    spent: u64,
    /// Units of the leg's program's reading, spent as the counter opened.
    reading: u64,
    /// Units debited by the leg's residual, its records' charges.
    debited: u64,
    /// The most units of one debit counted after the work they paid for ran
    /// (a residual's meter part, ADR-0245 D7.6): the one overrun a leg's
    /// bound excuses.
    late: u64,
}

impl LegWork {
    /// The reading of a counter that charges none: a walk under no budget, and
    /// an index count leg, whose bound is its entries alone (ADR-0245 A1.2).
    pub const READING_UNCHARGED: u64 = 0;

    /// A counter of `limit` units, its program's `reading` spent (ADR-0245
    /// A1.2). A leg sent less than its reading and one group's work keeps
    /// both, so it still moves: its limit is the greater of the two. With no
    /// reading the limit is `limit` as given, down to one entry, since a count
    /// page's next cell is sent what is left of it.
    #[must_use]
    pub const fn new(limit: u64, reading: u64) -> LegWork {
        let floor = reading.saturating_add(GROUP_WORK as u64);
        let limit = if reading > 0 && limit < floor { floor } else { limit };
        // The plant: the counter opens with nothing spent.
        let reading = if cfg!(inf_canary_ql_reading_uncharged) { 0 } else { reading };
        LegWork { limit, spent: reading, reading, debited: 0, late: 0 }
    }

    /// The units the leg may spend.
    #[must_use]
    pub fn limit(&self) -> u64 {
        self.limit
    }

    /// The units spent, past the limit by at most one debit.
    #[must_use]
    pub fn spent(&self) -> u64 {
        self.spent
    }

    /// The units left: none once a debit passed the limit.
    #[must_use]
    pub fn left(&self) -> u64 {
        self.limit.saturating_sub(self.spent)
    }

    /// The units its program's reading took.
    #[must_use]
    pub fn reading(&self) -> u64 {
        self.reading
    }

    /// The units the residual's debits took, the reading's and the walk's or
    /// pager's excluded.
    #[must_use]
    pub fn debited(&self) -> u64 {
        self.debited
    }

    /// The most late units of one debit.
    #[must_use]
    pub fn late(&self) -> u64 {
        self.late
    }

    /// Takes one unit of the walk's or the pager's, or answers `false` with
    /// none left.
    #[inline]
    pub fn spend_one(&mut self) -> bool {
        if self.spent >= self.limit {
            return false;
        }
        self.spent += 1;
        true
    }

    /// Debits `units` whole, past the limit if they pass it; `late` of them
    /// were counted after the work they paid for ran.
    pub fn debit(&mut self, units: u64, late: u64) {
        debug_assert!(late <= units, "a debit's late part is part of it");
        self.spent = self.spent.saturating_add(units);
        self.debited = self.debited.saturating_add(units);
        self.late = self.late.max(late);
    }
}

/// Per-cell record index. Stores 48-bit addresses only; their meaning is
/// the table's [`SlotMode`].
pub struct Index<M: SlotMode = MemoryMode> {
    ctrl: Box<[u8]>,
    slots: Box<[Slot]>,
    /// Sidecar, parallel to `slots`. Zero bytes (no field, no code) for
    /// [`MemoryMode`]; the full key hashes for [`TieredMode`].
    ext: M::ExtStore,
    /// Power-of-two slot count; `capacity / 16` groups.
    capacity: usize,
    live: usize,
    tombstones: usize,
    /// Stop-and-copy rebuilds so far (doublings and same-size tombstone
    /// recycles) — every entry re-places, so a [`ChainPos`] cut under an
    /// older count is void (ADR-0117 D2).
    rebuilds: u64,
    /// What tells this table from the one whose place it took, at any count
    /// of rebuilds (ADR-0213 D3); a rebuild keeps it.
    instance: InstanceId,
}

/// A position inside one home group's probe chain — the checkpoint
/// walk's in-chain resume (ADR-0117 D2), beside the group cursor of
/// ADR-0221 D8. Exact across removals (slots never move; `remove`
/// writes EMPTY only into groups that already hold one, so no chain
/// shortens under it) and across inserts (a filled slot behind the
/// position is a mid-walk write the log tail covers); void across a
/// rebuild, which the `rebuilds` count detects, and in a table that took
/// the issuer's place, which its instance stamp detects (ADR-0213 D3) —
/// the home group then restarts from its head, re-emitting at most one
/// chain (duplicates only, never a miss; a walk sees at most `log₂`
/// doublings).
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct ChainPos {
    instance: InstanceId,
    rebuilds: u64,
    home: usize,
    group: usize,
    stride: usize,
    slot: usize,
}

/// The checkpoint walk's resumable position over one index: a home-group
/// cursor (reverse-binary order, ADR-0221 D8) plus an optional in-chain
/// resume inside that group (ADR-0117 D2). `START` names the beginning;
/// a completed walk hands `START` back.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct WalkCursor {
    pub group: u64,
    pub chain: Option<ChainPos>,
}

impl WalkCursor {
    pub const START: WalkCursor = WalkCursor { group: 0, chain: None };

    /// True at a pass boundary: nothing of this index was walked yet
    /// (or the walk completed and reset).
    #[must_use]
    pub fn at_start(&self) -> bool {
        self.group == 0 && self.chain.is_none()
    }
}

// A `.SCAN` position's fields, read by the scan walk (and its tests).
#[cfg(any(feature = "doc", test))]
impl ChainPos {
    /// Its home group.
    #[cfg(feature = "doc")]
    pub(crate) fn home(&self) -> usize {
        self.home
    }

    /// The rebuild count it was cut under: a `.SCAN` position's epoch.
    #[cfg(feature = "doc")]
    pub(crate) fn rebuilds(&self) -> u64 {
        self.rebuilds
    }

    /// The probe step of its group in its home's chain.
    pub(crate) fn stride(&self) -> usize {
        self.stride
    }

    /// The slot inside its group it stops before.
    pub(crate) fn slot(&self) -> usize {
        self.slot
    }
}

/// How one [`Index::probe_exact_bounded`] walk ended. Three outcomes, so
/// an enum: only `ChainEnd` proves the whole chain was seen — negative
/// evidence ("no other record has this hash") is valid on nothing else.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum ProbeEnd {
    /// An `EMPTY` (or the full cycle) ended the chain after `groups`
    /// control groups were loaded: every candidate was visited.
    ChainEnd { groups: u32 },
    /// `groups_max` groups were loaded and the chain had not ended.
    GroupBudget,
    /// `visit` returned `Break` after `groups` groups were loaded.
    Stopped { groups: u32 },
}

/// The position of a resumable home-group walk
/// ([`Index::home_group_cursor`]).
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct HomeGroupCursor {
    mask: usize,
    home: usize,
    group: usize,
    stride: usize,
}

impl HomeGroupCursor {
    /// The home group this cursor walks.
    #[must_use]
    pub fn home(&self) -> usize {
        self.home
    }
}

impl<M: SlotMode> Index<M> {
    /// What tells this table from the one whose place it took (ADR-0213
    /// D3): a retained version's key carries it.
    pub(crate) fn instance(&self) -> InstanceId {
        self.instance
    }

    /// The bytes one probe group occupies: its control bytes, its 8-byte
    /// slots and their sidecar — what a walk of the group reads.
    pub const GROUP_BYTES: usize = GROUP * (1 + size_of::<Slot>() + M::EXT_BYTES_PER_SLOT);

    /// A table that can hold `at_least` entries without growing, the one
    /// instance `stamp` names.
    pub fn with_capacity(at_least: usize, stamp: InstanceStamp) -> Index<M> {
        let slots = (at_least.max(1) * LOAD_DEN).div_ceil(LOAD_NUM);
        let capacity = slots.next_power_of_two().max(GROUP);
        Index {
            ctrl: vec![CTRL_EMPTY; capacity].into_boxed_slice(),
            slots: vec![Slot::default(); capacity].into_boxed_slice(),
            ext: M::ext_new(capacity),
            capacity,
            live: 0,
            tombstones: 0,
            rebuilds: 0,
            instance: stamp.into_id(),
        }
    }

    /// Live entries.
    #[inline]
    pub fn len(&self) -> usize {
        self.live
    }

    /// True when empty.
    #[inline]
    pub fn is_empty(&self) -> bool {
        self.live == 0
    }

    /// Slot capacity (the table grows itself; this is for reporting).
    #[inline]
    pub fn capacity(&self) -> usize {
        self.capacity
    }

    /// Stop-and-copy rebuilds so far (doublings and same-size tombstone
    /// recycles). Between two rebuilds no entry changes slot, so a walk
    /// stamped with this count and still matching it saw every entry
    /// present throughout exactly once (ADR-0117 D2; ADR-0008 A1 rule 6).
    #[inline]
    pub fn rebuilds(&self) -> u64 {
        self.rebuilds
    }

    /// Exact table footprint in bytes (feeds `index_bytes`, L5) — the
    /// tiered sidecar is attributed here, not hidden.
    #[inline]
    pub fn memory_bytes(&self) -> usize {
        self.capacity * (1 + size_of::<Slot>() + M::EXT_BYTES_PER_SLOT)
    }

    #[inline]
    fn group_mask(&self) -> usize {
        self.capacity / GROUP - 1
    }

    #[inline]
    fn ctrl_group(&self, group: usize) -> &[u8; 16] {
        self.ctrl[group * GROUP..group * GROUP + GROUP].try_into().expect("group-aligned")
    }

    /// Prefetch the probe path for `hash` — the batch pipeline calls this
    /// for every key in a parse batch before any `find` (L3/L4).
    #[inline]
    pub fn prefetch(&self, hash: u64) {
        let group = (hash as usize) & self.group_mask();
        prefetch_read(&raw const self.ctrl[group * GROUP]);
        prefetch_read((&raw const self.slots[group * GROUP]).cast());
    }

    /// Finds the address whose record matches, where `verify(addr)` performs
    /// the key comparison (fingerprint false positives reach it; full-key
    /// equality is the store's job).
    #[inline]
    pub fn find(&self, hash: u64, mut verify: impl FnMut(M::Addr) -> bool) -> Option<M::Addr> {
        let (tag, fp) = (h2(hash), fp15(hash));
        let mask = self.group_mask();
        let mut group = (hash as usize) & mask;
        let mut stride = 0;
        loop {
            let ctrl = self.ctrl_group(group);
            let mut candidates = eq_mask16(ctrl, tag);
            while candidates != 0 {
                let i = candidates.trailing_zeros() as usize;
                candidates &= candidates - 1;
                let slot = self.slots[group * GROUP + i];
                if slot.fp15() == fp {
                    let addr = M::addr_from_raw(slot.addr_raw());
                    if verify(addr) {
                        return Some(addr);
                    }
                }
            }
            // An EMPTY anywhere in the group terminates the probe chain
            // (tombstones do not — deleted slots were once links).
            if eq_mask16(ctrl, CTRL_EMPTY) != 0 {
                return None;
            }
            stride += 1;
            if stride > mask {
                return None; // every group visited (full-of-tombstones guard)
            }
            group = (group + stride) & mask;
        }
    }

    /// The **one** probe-chain walk over fragment matches (ADR-0139 D9):
    /// visits, in probe order, every slotted address that passes the
    /// 22-bit fragment (control tag **and** `fp15`) and — on tiered
    /// tables — the full sidecar hash (`ext_matches`). On memory tables
    /// a visited slot is therefore only a *candidate*: the caller
    /// re-hashes the record's key to confirm 64 bits.
    ///
    /// The group budget lives here because only the traversal can keep
    /// it: a group is charged when its control bytes are loaded, match
    /// or not, so a chain of match-free full groups is bounded too. A
    /// chain that ends **in** its `groups_max`-th group is
    /// [`ProbeEnd::ChainEnd`]; one that needs another is
    /// [`ProbeEnd::GroupBudget`]. The full-cycle exit (every group seen,
    /// a table saturated with tombstones) is `ChainEnd`. `visit`
    /// returning `Break` stops the walk at once.
    pub fn probe_exact_bounded(
        &self,
        hash: u64,
        groups_max: usize,
        mut visit: impl FnMut(M::Addr) -> ControlFlow<()>,
    ) -> ProbeEnd {
        let (tag, fp) = (h2(hash), fp15(hash));
        let mask = self.group_mask();
        let mut group = (hash as usize) & mask;
        let mut stride = 0;
        let mut groups: u32 = 0;
        loop {
            #[cfg(not(inf_canary_walk_callback_cap))]
            if groups as usize >= groups_max {
                return ProbeEnd::GroupBudget;
            }
            #[cfg(inf_canary_walk_callback_cap)]
            let _ = groups_max;
            let ctrl = self.ctrl_group(group);
            groups += 1;
            let mut candidates = eq_mask16(ctrl, tag);
            while candidates != 0 {
                let i = candidates.trailing_zeros() as usize;
                candidates &= candidates - 1;
                let pos = group * GROUP + i;
                let slot = self.slots[pos];
                if slot.fp15() == fp
                    && M::ext_matches(&self.ext, pos, hash)
                    && visit(M::addr_from_raw(slot.addr_raw())).is_break()
                {
                    return ProbeEnd::Stopped { groups };
                }
            }
            // An EMPTY anywhere in the group terminates the probe chain
            // (tombstones do not — deleted slots were once links).
            if eq_mask16(ctrl, CTRL_EMPTY) != 0 {
                return ProbeEnd::ChainEnd { groups };
            }
            stride += 1;
            if stride > mask {
                return ProbeEnd::ChainEnd { groups }; // every group was seen
            }
            group = (group + stride) & mask;
        }
    }

    /// Visits every slotted address that passes the control tag, `fp15`
    /// and — on tiered tables — the **full** sidecar hash, in probe
    /// order, until the chain ends. The M4.5-S37 shadow probe (ADR-0093
    /// D2): a cold candidate is a *shadow* only when its 64-bit hash
    /// equals the key's — a fingerprint-only match is another key and is
    /// left alone. Diagnostics-class cost (one chain walk); the eligible
    /// write pays it once, after `lookup` reported a cold candidate.
    /// A call of [`probe_exact_bounded`](Self::probe_exact_bounded) with
    /// the whole table as its budget — there is no second traversal.
    pub fn each_exact(&self, hash: u64, mut visit: impl FnMut(M::Addr)) {
        let end = self.probe_exact_bounded(hash, self.group_count(), |addr| {
            visit(addr);
            ControlFlow::Continue(())
        });
        debug_assert!(
            matches!(end, ProbeEnd::ChainEnd { .. }),
            "a whole-table budget always reaches the chain's end: {end:?}"
        );
    }

    /// Diagnostics: groups visited until the probe for `hash` terminates
    /// (found-and-verified, or empty slot). Feeds the probe-length
    /// histogram artifact (M0-S14 AC) — not a hot-path API.
    pub fn probe_groups(&self, hash: u64, mut verify: impl FnMut(M::Addr) -> bool) -> usize {
        let (tag, fp) = (h2(hash), fp15(hash));
        let mask = self.group_mask();
        let mut group = (hash as usize) & mask;
        let mut stride = 0;
        let mut visited = 1;
        loop {
            let ctrl = self.ctrl_group(group);
            let mut candidates = eq_mask16(ctrl, tag);
            while candidates != 0 {
                let i = candidates.trailing_zeros() as usize;
                candidates &= candidates - 1;
                let slot = self.slots[group * GROUP + i];
                if slot.fp15() == fp && verify(M::addr_from_raw(slot.addr_raw())) {
                    return visited;
                }
            }
            if eq_mask16(ctrl, CTRL_EMPTY) != 0 || stride >= mask {
                return visited;
            }
            stride += 1;
            visited += 1;
            group = (group + stride) & mask;
        }
    }

    /// True when the next insert must be preceded by [`grow`](Self::grow).
    /// Split out (rather than growing inside `insert`) because re-placement
    /// needs the caller's `hash_of` — the table doesn't store full hashes
    /// (memory mode) or wants the caller's say (tiered).
    #[inline]
    pub fn needs_grow(&self) -> bool {
        (self.live + self.tombstones + 1) * LOAD_DEN > self.capacity * LOAD_NUM
    }

    /// Inserts `addr` under `hash`. Precondition: the key is absent (the
    /// caller always `find`s first) and `needs_grow()` is false.
    pub fn insert(&mut self, hash: u64, addr: M::Addr) {
        debug_assert!(!self.needs_grow(), "caller must grow first");
        let mask = self.group_mask();
        let mut group = (hash as usize) & mask;
        let mut stride = 0;
        loop {
            // First special slot (empty or tombstone) in probe order.
            let specials = high_bit_mask16(self.ctrl_group(group));
            if specials != 0 {
                let i = specials.trailing_zeros() as usize;
                let pos = group * GROUP + i;
                if self.ctrl[pos] == CTRL_TOMB {
                    self.tombstones -= 1;
                }
                self.ctrl[pos] = h2(hash);
                self.slots[pos] = Slot::new(M::addr_to_raw(addr), fp15(hash));
                M::ext_set(&mut self.ext, pos, hash);
                self.live += 1;
                return;
            }
            stride += 1;
            assert!(stride <= mask, "insert found no slot — load invariant broken");
            group = (group + stride) & mask;
        }
    }

    /// Swaps the address stored for an existing entry (same key, record
    /// moved by an update). Panics if `(hash, old)` is not present — that is
    /// an index/store desync.
    pub fn replace(&mut self, hash: u64, old: M::Addr, new: M::Addr) {
        let pos = self.position_of(hash, old).expect("replace target present");
        self.slots[pos] = Slot::new(M::addr_to_raw(new), fp15(hash));
    }

    /// True when the exact `(hash, addr)` pair is slotted — the M4-S12
    /// ref-apply idempotency probe (ADR-0057 D4: the walker's at-least-
    /// once re-emission may duplicate a ref; a duplicated slot would
    /// outlive the single displacement removal and serve stale bytes).
    #[must_use]
    pub fn contains_pair(&self, hash: u64, addr: M::Addr) -> bool {
        self.position_of(hash, addr).is_some()
    }

    /// Removes the entry holding `addr` if present; false when absent.
    /// The M4-S12 displacement-replay primitive (ADR-0057 D4): a
    /// `ColdDisplace` names an old-life address that may or may not have
    /// been re-slotted by a checkpoint ref — absence is a legal
    /// interleaving (walked-late image), never a desync.
    pub fn remove_if_present(&mut self, hash: u64, addr: M::Addr) -> bool {
        let Some(pos) = self.position_of(hash, addr) else { return false };
        self.remove_at(pos);
        true
    }

    /// Removes the entry holding `addr`. Panics if absent (desync).
    pub fn remove(&mut self, hash: u64, addr: M::Addr) {
        let pos = self.position_of(hash, addr).expect("remove target present");
        self.remove_at(pos);
    }

    fn remove_at(&mut self, pos: usize) {
        // If the slot's group has an empty, no probe chain passes THROUGH
        // this group — the slot can return to EMPTY instead of tombstoning.
        let group = pos / GROUP;
        let has_empty = eq_mask16(self.ctrl_group(group), CTRL_EMPTY) != 0;
        if has_empty {
            self.ctrl[pos] = CTRL_EMPTY;
        } else {
            self.ctrl[pos] = CTRL_TOMB;
            self.tombstones += 1;
        }
        self.slots[pos] = Slot::default();
        self.live -= 1;
    }

    /// Home-group scan emitting `(addr, full hash)` from the sidecar —
    /// the M4-S12 checkpoint walker's enumeration primitive (ADR-0057
    /// D1): identical guarantee to [`scan_home_group`]
    /// (Self::scan_home_group), but no closure ever touches a record, so
    /// the cold majority walks at index speed with zero cold reads. Only
    /// meaningful for modes with a real sidecar ([`TieredMode`]); memory
    /// tables keep the record-hashing walk.
    pub fn scan_home_group_ext(&self, group: usize, mut emit: impl FnMut(M::Addr, u64)) {
        let mask = self.group_mask();
        let home = group & mask;
        let mut group = home;
        let mut stride = 0;
        loop {
            let ctrl = self.ctrl_group(group);
            for (i, &c) in ctrl.iter().enumerate() {
                if c & 0x80 == 0 {
                    let pos = group * GROUP + i;
                    let hash = M::ext_hash(&self.ext, pos);
                    if (hash as usize) & mask == home {
                        emit(M::addr_from_raw(self.slots[pos].addr_raw()), hash);
                    }
                }
            }
            if eq_mask16(ctrl, CTRL_EMPTY) != 0 {
                return;
            }
            stride += 1;
            if stride > mask {
                return;
            }
            group = (group + stride) & mask;
        }
    }

    /// Whether this table issued `pos` and no entry has moved since
    /// (ADR-0213 D3).
    #[inline]
    fn issued(&self, pos: &ChainPos) -> bool {
        let here = cfg!(inf_canary_chainpos_rebuilds_only) || pos.instance == self.instance;
        here && pos.rebuilds == self.rebuilds
    }

    /// One home group's probe chain, resumable at a [`ChainPos`] (ADR-0117
    /// D2): visits every live slot from the position (or the chain's head
    /// when `resume` is `None`, another table's or predates a rebuild), handing `visit`
    /// the slot index, its position and the walk's counter; `visit` returns
    /// `false` to stop *before* consuming that slot, and the position comes
    /// back so the next call resumes exactly there. `None` = the chain ended.
    ///
    /// `work` is charged here, one unit a group loaded and one an occupied
    /// slot examined, whatever its home, and the walk stops before the
    /// group or slot it cannot pay for (ADR-0245 D5): a visitor sees home
    /// slots alone and a group of tombstones never calls it, so no visitor
    /// can bound the walk. The visit is handed the same counter, which a
    /// leg's residual debits (D7.2). A caller with no budget passes
    /// `u64::MAX` units, more than a chain holds, and
    /// [`LegWork::READING_UNCHARGED`].
    fn walk_chain(
        &self,
        home_group: usize,
        resume: Option<ChainPos>,
        work: &mut LegWork,
        mut visit: impl FnMut(usize, ChainPos, &mut LegWork) -> bool,
    ) -> Option<ChainPos> {
        let mask = self.group_mask();
        let home = home_group & mask;
        let mut pos = match resume {
            Some(p) if self.issued(&p) && p.home == home => p,
            _ => ChainPos {
                instance: self.instance,
                rebuilds: self.rebuilds,
                home,
                group: home,
                stride: 0,
                slot: 0,
            },
        };
        // The plant: work is charged by the scan's visitor, at home slots alone.
        let charged = !cfg!(inf_canary_scan_work_in_visitor);
        loop {
            if charged && !work.spend_one() {
                return Some(pos);
            }
            let ctrl = self.ctrl_group(pos.group);
            while pos.slot < GROUP {
                if ctrl[pos.slot] & 0x80 == 0 {
                    if charged && !work.spend_one() {
                        return Some(pos);
                    }
                    if !visit(pos.group * GROUP + pos.slot, pos, work) {
                        return Some(pos);
                    }
                }
                pos.slot += 1;
            }
            if eq_mask16(ctrl, CTRL_EMPTY) != 0 {
                return None;
            }
            pos.stride += 1;
            if pos.stride > mask {
                return None;
            }
            pos.group = (pos.group + pos.stride) & mask;
            pos.slot = 0;
        }
    }

    /// [`scan_home_group`](Self::scan_home_group) resumable at a
    /// [`ChainPos`] (ADR-0117 D2): `emit(addr, pos)` returns `false` to
    /// stop before that entry; the returned position resumes there.
    pub fn scan_home_group_from(
        &self,
        home_group: usize,
        resume: Option<ChainPos>,
        hash_of: impl FnMut(M::Addr) -> u64,
        emit: impl FnMut(M::Addr, ChainPos) -> bool,
    ) -> Option<ChainPos> {
        let mut unbudgeted = LegWork::new(u64::MAX, LegWork::READING_UNCHARGED);
        let mut emit = emit;
        let emit = |addr, pos, _: &mut LegWork| emit(addr, pos);
        self.scan_home_group_charged(home_group, resume, &mut unbudgeted, hash_of, emit)
    }

    /// [`scan_home_group_from`](Self::scan_home_group_from) under a work
    /// budget, charged by the walk itself (ADR-0245 D5): a `.SCAN` leg's
    /// chain. It stops before the group or slot `work` cannot pay for, and
    /// that position comes back as a stop of `emit`'s would; `emit` is
    /// handed `work` with each home slot, for the leg's residual to debit.
    pub(crate) fn scan_home_group_charged(
        &self,
        home_group: usize,
        resume: Option<ChainPos>,
        work: &mut LegWork,
        mut hash_of: impl FnMut(M::Addr) -> u64,
        mut emit: impl FnMut(M::Addr, ChainPos, &mut LegWork) -> bool,
    ) -> Option<ChainPos> {
        let mask = self.group_mask();
        let home = home_group & mask;
        self.walk_chain(home_group, resume, work, |slot, pos, work| {
            let addr = M::addr_from_raw(self.slots[slot].addr_raw());
            (hash_of(addr) as usize) & mask != home || emit(addr, pos, work)
        })
    }

    #[cfg(feature = "doc")]
    /// The live table's group mask, as a `.SCAN` position reads it: a
    /// position's `home` is read under it and its `stride` may not pass it
    /// (ADR-0241 D4.1).
    pub(crate) fn scan_mask(&self) -> u64 {
        self.group_mask() as u64
    }

    #[cfg(feature = "doc")]
    /// A position before `slot` of the `stride`-th group of `home`'s probe
    /// chain, issued by this table at its live rebuild count: what a `.SCAN`
    /// position inside a group resumes at once its instance and epoch are
    /// judged. The group is derived from `home` and `stride`, the probe's
    /// triangular step, never carried. `None`: a `stride` past the mask or a
    /// `slot` past a group, which this table never issued.
    pub(crate) fn chain_pos_at(&self, home: u64, stride: u64, slot: u64) -> Option<ChainPos> {
        let mask = self.scan_mask();
        if stride > mask || slot >= GROUP as u64 {
            return None;
        }
        // stride ≤ mask < 2^58, so stride × (stride + 1) fits a u128 exactly;
        // `as u64` keeps it mod 2^64, which keeps it mod mask + 1, a power of
        // two no larger: the group the probe's wrapping step reaches.
        let step = (u128::from(stride) * (u128::from(stride) + 1) / 2) as u64;
        let group = (home & mask).wrapping_add(step) & mask;
        Some(ChainPos {
            instance: self.instance,
            rebuilds: self.rebuilds,
            home: (home & mask) as usize,
            group: group as usize,
            stride: stride as usize,
            slot: slot as usize,
        })
    }

    #[cfg(feature = "doc")]
    /// This table's stamp as a `.SCAN` position carries it (ADR-0141 A1.1).
    pub(crate) fn instance_value(&self) -> core::num::NonZeroU64 {
        self.instance.nonzero()
    }

    /// [`scan_home_group_ext`](Self::scan_home_group_ext) resumable at a
    /// [`ChainPos`] (ADR-0117 D2): `emit(addr, hash, pos)` returns `false`
    /// to stop before that entry; the returned position resumes there.
    pub fn scan_home_group_ext_from(
        &self,
        home_group: usize,
        resume: Option<ChainPos>,
        mut emit: impl FnMut(M::Addr, u64, ChainPos) -> bool,
    ) -> Option<ChainPos> {
        let mask = self.group_mask();
        let home = home_group & mask;
        let mut unbudgeted = LegWork::new(u64::MAX, LegWork::READING_UNCHARGED);
        self.walk_chain(home_group, resume, &mut unbudgeted, |slot, pos, _| {
            let hash = M::ext_hash(&self.ext, slot);
            (hash as usize) & mask != home
                || emit(M::addr_from_raw(self.slots[slot].addr_raw()), hash, pos)
        })
    }

    /// A resumable home-group walk positioned at `group`'s home (M4.5-S37,
    /// ADR-0093 A4′): [`scan_home_group_step`](Self::scan_home_group_step)
    /// visits the chain one 16-slot probe group at a time, so a caller
    /// that mutates between steps holds a scratch bounded by the group,
    /// never by the chain.
    #[must_use]
    pub fn home_group_cursor(&self, group: usize) -> HomeGroupCursor {
        let mask = self.group_mask();
        let home = group & mask;
        HomeGroupCursor { mask, home, group: home, stride: 0 }
    }

    /// One step of a home-group walk: emits `(addr, full hash)` for the
    /// live entries of the cursor's current probe group whose home is
    /// the cursor's, then advances it; `false` once the chain has ended
    /// (this was its last group). Same guarantee as
    /// [`scan_home_group_ext`](Self::scan_home_group_ext) taken group by
    /// group. Valid across removals between steps: `remove` writes EMPTY
    /// only into groups that already hold one, so no chain shortens
    /// under a cursor — and never across growth (debug-asserted: the
    /// cursor carries the mask it was cut for).
    pub fn scan_home_group_step(
        &self,
        cursor: &mut HomeGroupCursor,
        mut emit: impl FnMut(M::Addr, u64),
    ) -> bool {
        let mask = self.group_mask();
        debug_assert_eq!(cursor.mask, mask, "a home-group cursor outlived a grow");
        let ctrl = self.ctrl_group(cursor.group);
        for (i, &c) in ctrl.iter().enumerate() {
            if c & 0x80 == 0 {
                let pos = cursor.group * GROUP + i;
                let hash = M::ext_hash(&self.ext, pos);
                if (hash as usize) & mask == cursor.home {
                    emit(M::addr_from_raw(self.slots[pos].addr_raw()), hash);
                }
            }
        }
        if eq_mask16(ctrl, CTRL_EMPTY) != 0 {
            return false;
        }
        cursor.stride += 1;
        if cursor.stride > mask {
            return false;
        }
        cursor.group = (cursor.group + cursor.stride) & mask;
        true
    }

    fn position_of(&self, hash: u64, addr: M::Addr) -> Option<usize> {
        let tag = h2(hash);
        let raw = M::addr_to_raw(addr);
        let mask = self.group_mask();
        let mut group = (hash as usize) & mask;
        let mut stride = 0;
        loop {
            let ctrl = self.ctrl_group(group);
            let mut candidates = eq_mask16(ctrl, tag);
            while candidates != 0 {
                let i = candidates.trailing_zeros() as usize;
                candidates &= candidates - 1;
                let pos = group * GROUP + i;
                if self.slots[pos].addr_raw() == raw && M::ext_matches(&self.ext, pos, hash) {
                    return Some(pos);
                }
            }
            if eq_mask16(ctrl, CTRL_EMPTY) != 0 {
                return None;
            }
            stride += 1;
            if stride > mask {
                return None;
            }
            group = (group + stride) & mask;
        }
    }

    /// The slot holding `(hash, addr)`, if slotted — test-support only
    /// (the mid-pass leg of ADR-0008 A1 rule 6 places keys relative to
    /// the sweep's cursor).
    #[cfg(any(test, feature = "test-support"))]
    #[must_use]
    pub fn slot_of(&self, hash: u64, addr: M::Addr) -> Option<usize> {
        self.position_of(hash, addr)
    }

    /// Probe groups in the table (the SCAN cursor space — one cursor value
    /// per home group).
    #[inline]
    pub fn group_count(&self) -> usize {
        self.capacity / GROUP
    }

    /// Home-group scan (M1-S02): emits every live address whose **home**
    /// group (the group its full hash maps to, via `hash_of`) equals
    /// `group`, by walking the probe chain reachable from it. Triangular
    /// probing displaces entries off their home group, but every displaced
    /// entry lives within its home's find-chain (groups visited until the
    /// first one holding an EMPTY slot — `remove` only writes EMPTY into
    /// groups that already have one, so chains never shorten), which makes
    /// home-group enumeration exhaustive.
    ///
    /// Combined with reverse-binary cursor increments this gives the SCAN
    /// guarantee across doubling growth: a home group `g` at capacity `C`
    /// splits into exactly `{g, g + C/16}` at `2C`.
    pub fn scan_home_group(
        &self,
        group: usize,
        mut hash_of: impl FnMut(M::Addr) -> u64,
        mut emit: impl FnMut(M::Addr),
    ) {
        let mask = self.group_mask();
        let home = group & mask;
        let mut group = home;
        let mut stride = 0;
        loop {
            let ctrl = self.ctrl_group(group);
            for (i, &c) in ctrl.iter().enumerate() {
                if c & 0x80 == 0 {
                    let addr = M::addr_from_raw(self.slots[group * GROUP + i].addr_raw());
                    if (hash_of(addr) as usize) & mask == home {
                        emit(addr);
                    }
                }
            }
            if eq_mask16(ctrl, CTRL_EMPTY) != 0 {
                return;
            }
            stride += 1;
            if stride > mask {
                return;
            }
            group = (group + stride) & mask;
        }
    }

    /// Bounded clock-hand walk (M1-S06): emits every live address in the
    /// slot window `[start_slot, start_slot + max_slots)` (wrapping) and
    /// returns the next hand position. The eviction sweep owns the budget;
    /// the index only iterates — candidate policy lives in `evict.rs`
    /// (the §3.2 candidate-iterator seam).
    pub fn live_walk(
        &self,
        start_slot: usize,
        max_slots: usize,
        mut emit: impl FnMut(M::Addr),
    ) -> usize {
        let mask = self.capacity - 1;
        let start = start_slot & mask;
        let span = max_slots.min(self.capacity);
        for i in 0..span {
            let pos = (start + i) & mask;
            if self.ctrl[pos] & 0x80 == 0 {
                emit(M::addr_from_raw(self.slots[pos].addr_raw()));
            }
        }
        (start + span) & mask
    }

    /// First live address at or after `start_slot` (wrapping) — the
    /// RANDOMKEY probe (two-level random is the documented deviation; the
    /// caller rolls the slot).
    pub fn live_from(&self, start_slot: usize) -> Option<M::Addr> {
        if self.live == 0 {
            return None;
        }
        let start = start_slot & (self.capacity - 1);
        let (tail, head) = (&self.ctrl[start..], &self.ctrl[..start]);
        for (i, &c) in tail.iter().chain(head.iter()).enumerate() {
            if c & 0x80 == 0 {
                let slot = self.slots[(start + i) & (self.capacity - 1)];
                return Some(M::addr_from_raw(slot.addr_raw()));
            }
        }
        None
    }

    /// Doubles capacity (also sweeping tombstones), re-placing every live
    /// address via `hash_of(addr, stored_hash)` — memory-mode stores hash
    /// the record's key (`stored_hash` is 0, there is no sidecar); tiered
    /// tables return the sidecar hash and never touch a record (a
    /// cold-address record read inside grow would be a disk walk — the
    /// §3.3 index-only rule).
    /// Growth is stop-and-copy: one synchronous pass allocates the new table
    /// and reinserts every entry.
    pub fn grow(&mut self, hash_of: impl FnMut(M::Addr, u64) -> u64) {
        self.grow_ahead(|_| {}, hash_of);
    }

    /// [`grow`](Self::grow) for a `hash_of` that reads a record. Each lies on a line
    /// of its own, and a keyed hash (ADR-0232 D1) is long enough that the
    /// processor alone overlaps few of those misses; so `ask` is given the
    /// address of the live slot [`GROW_AHEAD`] further on, to prefetch it. The
    /// new table's lines need none: a doubling fills it in two ascending runs.
    pub fn grow_ahead(
        &mut self,
        mut ask: impl FnMut(M::Addr),
        mut hash_of: impl FnMut(M::Addr, u64) -> u64,
    ) {
        // Tombstone-heavy tables rehash at the same size (recycle), others double.
        let new_capacity =
            if self.tombstones >= self.live { self.capacity } else { self.capacity * 2 };
        let mut next = Index {
            ctrl: vec![CTRL_EMPTY; new_capacity].into_boxed_slice(),
            slots: vec![Slot::default(); new_capacity].into_boxed_slice(),
            ext: M::ext_new(new_capacity),
            capacity: new_capacity,
            live: 0,
            tombstones: 0,
            rebuilds: self.rebuilds + 1,
            instance: self.instance,
        };
        for pos in 0..self.capacity {
            let ahead = pos + GROW_AHEAD;
            if self.ctrl.get(ahead).is_some_and(|ctrl| ctrl & 0x80 == 0) {
                ask(M::addr_from_raw(self.slots[ahead].addr_raw()));
            }
            if self.ctrl[pos] & 0x80 == 0 {
                let addr = M::addr_from_raw(self.slots[pos].addr_raw());
                next.insert(hash_of(addr, M::ext_hash(&self.ext, pos)), addr);
            }
        }
        *self = next;
    }
}

impl<M: SlotMode> core::fmt::Debug for Index<M> {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("Index")
            .field("live", &self.live)
            .field("tombstones", &self.tombstones)
            .field("capacity", &self.capacity)
            .finish()
    }
}

#[allow(clippy::disallowed_types, reason = "test-only: std containers in test code (ADR-0163 D2)")]
#[cfg(test)]
mod tests {
    use super::*;
    use crate::instance::InstanceIssuer;
    use crate::instance::tests::stamp;
    use inf_foundation::hash64;
    use std::collections::HashMap;

    /// Test rig: "records" are entries in a Vec; ArenaAddr = index into it.
    struct Rig {
        keys: Vec<Vec<u8>>,
        index: Index,
    }

    impl Rig {
        fn new() -> Rig {
            Rig { keys: Vec::new(), index: Index::with_capacity(4, stamp()) }
        }

        fn hash(key: &[u8]) -> u64 {
            hash64(key, 0xC0FFEE)
        }

        fn addr(i: usize) -> ArenaAddr {
            ArenaAddr::from_raw(i as u64).expect("small")
        }

        fn get(&self, key: &[u8]) -> Option<u64> {
            self.index
                .find(Self::hash(key), |a| self.keys[a.to_raw() as usize] == key)
                .map(|a| a.to_raw())
        }

        fn upsert(&mut self, key: &[u8]) -> u64 {
            let hash = Self::hash(key);
            let keys = &self.keys;
            if let Some(old) = self.index.find(hash, |a| keys[a.to_raw() as usize] == key) {
                return old.to_raw();
            }
            if self.index.needs_grow() {
                let keys = &self.keys;
                self.index.grow(|a, _| Self::hash(&keys[a.to_raw() as usize]));
            }
            self.keys.push(key.to_vec());
            let addr = Self::addr(self.keys.len() - 1);
            self.index.insert(hash, addr);
            addr.to_raw()
        }

        fn remove(&mut self, key: &[u8]) -> bool {
            let hash = Self::hash(key);
            let keys = &self.keys;
            match self.index.find(hash, |a| keys[a.to_raw() as usize] == key) {
                Some(addr) => {
                    self.index.remove(hash, addr);
                    true
                }
                None => false,
            }
        }
    }

    /// Tiered-mode rig (M4-S02): addresses are `LogicalAddr`s into a Vec;
    /// `grow` re-places from the hash sidecar — the rig can PROVE no
    /// record was read by never providing record access to the closure.
    struct TieredRig {
        keys: Vec<Vec<u8>>,
        index: Index<TieredMode>,
    }

    impl TieredRig {
        fn new() -> TieredRig {
            TieredRig { keys: Vec::new(), index: Index::with_capacity(4, stamp()) }
        }

        fn get(&self, key: &[u8]) -> Option<u64> {
            self.index
                .find(Rig::hash(key), |a| self.keys[a.to_raw() as usize] == key)
                .map(|a| a.to_raw())
        }

        fn upsert(&mut self, key: &[u8]) -> u64 {
            let hash = Rig::hash(key);
            let keys = &self.keys;
            if let Some(old) = self.index.find(hash, |a| keys[a.to_raw() as usize] == key) {
                return old.to_raw();
            }
            if self.index.needs_grow() {
                // The sidecar is the only hash source: no key access here.
                self.index.grow(|_, ext| ext);
            }
            self.keys.push(key.to_vec());
            let addr = LogicalAddr::from_raw(self.keys.len() as u64 - 1).expect("small");
            self.index.insert(hash, addr);
            addr.to_raw()
        }

        fn remove(&mut self, key: &[u8]) -> bool {
            let hash = Rig::hash(key);
            let keys = &self.keys;
            match self.index.find(hash, |a| keys[a.to_raw() as usize] == key) {
                Some(addr) => {
                    self.index.remove(hash, addr);
                    true
                }
                None => false,
            }
        }
    }

    #[test]
    fn insert_find_remove_basics() {
        let mut rig = Rig::new();
        assert_eq!(rig.get(b"k1"), None);
        let a = rig.upsert(b"k1");
        assert_eq!(rig.get(b"k1"), Some(a));
        assert_eq!(rig.upsert(b"k1"), a, "upsert of present key is a find");
        assert!(rig.remove(b"k1"));
        assert_eq!(rig.get(b"k1"), None);
        assert!(!rig.remove(b"k1"));
        assert!(rig.index.is_empty());
    }

    #[test]
    fn replace_swaps_address_in_place() {
        let mut rig = Rig::new();
        rig.upsert(b"key");
        let hash = Rig::hash(b"key");
        rig.keys.push(b"key".to_vec()); // the "moved record"
        let new_addr = Rig::addr(rig.keys.len() - 1);
        rig.index.replace(hash, Rig::addr(0), new_addr);
        assert_eq!(rig.get(b"key"), Some(new_addr.to_raw()));
        assert_eq!(rig.index.len(), 1);
    }

    /// M0-S14 AC shape: random op sequence vs a HashMap oracle.
    #[test]
    fn storm_matches_hashmap_oracle() {
        let ops: usize = if cfg!(miri) { 2_000 } else { 100_000 };
        let mut rig = Rig::new();
        let mut oracle: HashMap<Vec<u8>, u64> = HashMap::new();
        let mut x: u64 = 0x1234_5678_9ABC_DEF1;
        let mut rand = move || {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            x
        };
        for op in 0..ops {
            let key = format!("key:{}", rand() % 512).into_bytes();
            match rand() % 3 {
                0 => {
                    let got = rig.upsert(&key);
                    let want = *oracle.entry(key.clone()).or_insert(got);
                    assert_eq!(got, want, "op {op}: upsert disagreed");
                }
                1 => {
                    let got = rig.remove(&key);
                    let want = oracle.remove(&key).is_some();
                    assert_eq!(got, want, "op {op}: remove disagreed");
                }
                _ => {
                    let got = rig.get(&key);
                    let want = oracle.get(&key).copied();
                    assert_eq!(got, want, "op {op}: get disagreed");
                }
            }
            assert_eq!(rig.index.len(), oracle.len(), "op {op}: len drift");
        }
        for (key, want) in &oracle {
            assert_eq!(rig.get(key), Some(*want), "final sweep");
        }
    }

    /// M4-S02: the same storm through a tiered-mode table — growth and
    /// tombstone recycling re-place from the sidecar, zero record reads
    /// (structural: the grow closure receives no record access).
    #[test]
    fn tiered_storm_matches_hashmap_oracle() {
        let ops: usize = if cfg!(miri) { 2_000 } else { 100_000 };
        let mut rig = TieredRig::new();
        let mut oracle: HashMap<Vec<u8>, u64> = HashMap::new();
        let mut x: u64 = 0x0FEE_D5EE_D000_0001;
        let mut rand = move || {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            x
        };
        for op in 0..ops {
            let key = format!("key:{}", rand() % 512).into_bytes();
            match rand() % 3 {
                0 => {
                    let got = rig.upsert(&key);
                    let want = *oracle.entry(key.clone()).or_insert(got);
                    assert_eq!(got, want, "op {op}: upsert disagreed");
                }
                1 => {
                    let got = rig.remove(&key);
                    let want = oracle.remove(&key).is_some();
                    assert_eq!(got, want, "op {op}: remove disagreed");
                }
                _ => {
                    let got = rig.get(&key);
                    let want = oracle.get(&key).copied();
                    assert_eq!(got, want, "op {op}: get disagreed");
                }
            }
            assert_eq!(rig.index.len(), oracle.len(), "op {op}: len drift");
        }
        for (key, want) in &oracle {
            assert_eq!(rig.get(key), Some(*want), "final sweep");
        }
    }

    #[test]
    fn tombstone_recycling_bounds_capacity() {
        let mut rig = Rig::new();
        // Insert/delete cycles over a fixed working set must not grow the
        // table unboundedly: rehash-in-place recycles tombstones.
        for round in 0..200 {
            for i in 0..64 {
                rig.upsert(format!("cycle:{i}").as_bytes());
            }
            for i in 0..64 {
                assert!(rig.remove(format!("cycle:{i}").as_bytes()), "round {round}");
            }
        }
        assert!(rig.index.capacity() <= 1024, "capacity ballooned: {:?}", rig.index);
    }

    #[test]
    fn tiered_tombstone_recycling_bounds_capacity() {
        let mut rig = TieredRig::new();
        for round in 0..200 {
            for i in 0..64 {
                rig.upsert(format!("cycle:{i}").as_bytes());
            }
            for i in 0..64 {
                assert!(rig.remove(format!("cycle:{i}").as_bytes()), "round {round}");
            }
        }
        assert!(rig.index.capacity() <= 1024, "capacity ballooned: {:?}", rig.index);
    }

    #[test]
    fn growth_keeps_every_key_findable() {
        let mut rig = Rig::new();
        let n = if cfg!(miri) { 300 } else { 50_000 };
        let mut addrs = Vec::new();
        for i in 0..n {
            addrs.push(rig.upsert(format!("grow:{i}").as_bytes()));
        }
        for (i, want) in addrs.iter().enumerate() {
            assert_eq!(rig.get(format!("grow:{i}").as_bytes()), Some(*want));
        }
        // Load factor honored after growth churn.
        assert!(rig.index.len() * 100 <= rig.index.capacity() * 85);
    }

    /// A growth, and a rebuild at the same size, asks for each live slot past the
    /// first [`GROW_AHEAD`] once, to the last one, in slot order and exactly that
    /// far ahead of its hash; a deleted slot never.
    #[test]
    fn a_growth_asks_for_each_record_once_ahead_of_its_hash() {
        for recycled in [false, true] {
            let mut rig = Rig::new();
            let mut held = 0;
            while held < 400 || rig.index.ctrl[rig.index.capacity - 1] & 0x80 != 0 {
                rig.upsert(format!("grow:{held}").as_bytes());
                held += 1;
            }
            let last = rig.index.slots[rig.index.capacity - 1].addr_raw() as usize;
            let kept: Vec<bool> = (0..held).map(|i| i % 3 != 0 || i == last).collect();
            for i in (0..held).filter(|i| !kept[*i]) {
                assert!(rig.remove(format!("grow:{i}").as_bytes()));
            }
            let (live, capacity) = (rig.index.live, rig.index.capacity);
            if recycled {
                rig.index.tombstones = live;
            }
            let slots = |index: &Index| -> Vec<Option<ArenaAddr>> {
                let live = |pos| index.ctrl[pos] & 0x80 == 0;
                let addr = |pos: usize| ArenaAddr::from_raw(index.slots[pos].addr_raw()).unwrap();
                (0..index.capacity).map(|pos| live(pos).then(|| addr(pos))).collect()
            };
            let old = slots(&rig.index);
            assert!(old[capacity - 1].is_some(), "the last slot is asked for too");
            let (asked, mut hashed) = (core::cell::RefCell::new(Vec::new()), 0);
            let keys = &rig.keys;
            rig.index.grow_ahead(
                |addr| asked.borrow_mut().push(addr),
                |addr, _| {
                    let pos = old.iter().position(|slot| *slot == Some(addr)).expect("a live slot");
                    let reach = (pos + GROW_AHEAD + 1).min(old.len());
                    let want: Vec<_> = old[GROW_AHEAD.min(reach)..reach].iter().flatten().collect();
                    assert_eq!(asked.borrow().iter().collect::<Vec<_>>(), want, "at slot {pos}");
                    hashed += 1;
                    Rig::hash(&keys[addr.to_raw() as usize])
                },
            );
            assert_eq!((hashed, rig.index.len()), (live, live));
            assert_eq!(rig.index.capacity, if recycled { capacity } else { capacity * 2 });
            assert_eq!(asked.into_inner().len(), old[GROW_AHEAD..].iter().flatten().count());
            for (i, kept) in kept.iter().enumerate() {
                assert_eq!(rig.get(format!("grow:{i}").as_bytes()).is_some(), *kept);
            }
        }
    }

    /// A hostile but **admitted** table state (ADR-0139 D9): `full`
    /// consecutive groups of `target`'s probe chain, each filled with 16
    /// entries homed there. 410 of 512 groups is 80 % occupancy — under
    /// the 85 % load rule, which bounds the expected chain only. With
    /// `same_fragment` every entry passes `target`'s 22-bit filter; with
    /// it off none does, so only the traversal can bound the walk.
    fn chained_table(target: u64, full: usize, same_fragment: bool) -> Index {
        chained_entries(target, full, same_fragment).0
    }

    /// [`chained_table`] and each `(hash, addr)` it inserted, in order.
    fn chained_entries(
        target: u64,
        full: usize,
        same_fragment: bool,
    ) -> (Index, Vec<(u64, ArenaAddr)>) {
        let mut index: Index = Index::with_capacity(6_900, stamp());
        assert_eq!(index.group_count(), 512);
        let mask = index.group_mask();
        let fragment = if same_fragment { target } else { !target } & !(mask as u64);
        let mut group = (target as usize) & mask;
        let mut next_addr = 0u64;
        let mut entries = Vec::new();
        for stride in 1..=full {
            for _ in 0..GROUP {
                assert!(!index.needs_grow(), "the state is admitted by the load rule");
                let addr = ArenaAddr::from_raw(next_addr).expect("small");
                index.insert(fragment | group as u64, addr);
                entries.push((fragment | group as u64, addr));
                next_addr += 1;
            }
            group = (group + stride) & mask;
        }
        (index, entries)
    }

    const CHAIN_TARGET: u64 = 0xA5A5_5A5A_DEAD_0000;

    #[test]
    fn bounded_walk_charges_every_loaded_group_match_or_not() {
        // No slot passes the fragment, so `visit` never runs: a budget
        // kept in the callback would walk all 411 groups.
        let index = chained_table(CHAIN_TARGET, 410, false);
        let mut visits = 0usize;
        let mut count = |_| {
            visits += 1;
            ControlFlow::Continue(())
        };
        assert_eq!(index.probe_exact_bounded(CHAIN_TARGET, 32, &mut count), ProbeEnd::GroupBudget);
        assert_eq!(
            index.probe_exact_bounded(CHAIN_TARGET, 410, &mut count),
            ProbeEnd::GroupBudget,
            "the chain needs a 411th group"
        );
        assert_eq!(
            index.probe_exact_bounded(CHAIN_TARGET, 411, &mut count),
            ProbeEnd::ChainEnd { groups: 411 },
            "a chain that ends in its last budgeted group is complete"
        );
        assert_eq!(visits, 0);
    }

    #[test]
    fn bounded_walk_stops_on_break_and_each_exact_sees_the_same_slots() {
        let index = chained_table(CHAIN_TARGET, 410, true);
        let mut all = Vec::new();
        index.each_exact(CHAIN_TARGET, |addr| all.push(addr));
        assert_eq!(all.len(), 410 * GROUP, "every fragment match on the chain");
        let mut seen = Vec::new();
        let end = index.probe_exact_bounded(CHAIN_TARGET, 32, |addr| {
            seen.push(addr);
            ControlFlow::Continue(())
        });
        assert_eq!(end, ProbeEnd::GroupBudget);
        assert_eq!(seen, all[..32 * GROUP], "32 groups loaded, in probe order");
        let mut taken = 0usize;
        let end = index.probe_exact_bounded(CHAIN_TARGET, 32, |_| {
            taken += 1;
            if taken == 17 { ControlFlow::Break(()) } else { ControlFlow::Continue(()) }
        });
        assert_eq!(end, ProbeEnd::Stopped { groups: 2 }, "the 17th match sits in group 2");
    }

    /// The smallest budget: a chain that ends in its first group is
    /// complete under `groups_max = 1`, and a budget of zero loads
    /// nothing. (The full-cycle exit is not constructible here: the load
    /// rule always leaves an `EMPTY` somewhere on a cycle.)
    #[test]
    fn bounded_walk_budget_of_one_and_zero() {
        let mut index: Index = Index::with_capacity(8, stamp());
        assert_eq!(index.group_count(), 1);
        for i in 0..13u64 {
            index.insert(i * 16, ArenaAddr::from_raw(i).expect("small"));
        }
        let visits = core::cell::Cell::new(0usize);
        let count = |_| {
            visits.set(visits.get() + 1);
            ControlFlow::Continue(())
        };
        assert_eq!(index.probe_exact_bounded(0, 1, count), ProbeEnd::ChainEnd { groups: 1 });
        assert_eq!(visits.get(), 13, "small hashes all carry the zero fragment");
        assert_eq!(index.probe_exact_bounded(0, 0, count), ProbeEnd::GroupBudget);
        assert_eq!(visits.get(), 13, "a zero budget loads no group");
    }

    /// A `.SCAN` leg's chain is bounded by its work, charged by the walk a
    /// group loaded and an occupied slot examined (ADR-0141 D5): over 410
    /// full groups of other homes' entries no visit runs, and the walk
    /// stops where its budget does, before the group or slot it cannot pay
    /// for. Planted (`scan_work_in_visitor`), the walk charges nothing, and
    /// the whole chain is walked.
    #[test]
    fn a_scan_chain_stops_where_its_work_is_spent_with_no_home_slot() {
        let index = chained_table(CHAIN_TARGET, 410, false);
        let hash_of = |addr: ArenaAddr| !CHAIN_TARGET & !0x1FF | addr.to_raw() << 9 | 1;
        for budget in [1u64, 2, 17, 100, 2_048] {
            let mut work = LegWork::new(budget, LegWork::READING_UNCHARGED);
            let mut visits = 0u32;
            let stopped = index.scan_home_group_charged(
                CHAIN_TARGET as usize,
                None,
                &mut work,
                hash_of,
                |_, _, _| {
                    visits += 1;
                    true
                },
            );
            assert_eq!(visits, 0, "no slot is the home's");
            let stopped = stopped.expect("a chain of 410 groups walked within its work");
            assert_eq!(work.left(), 0, "budget {budget}: spent whole before it stopped");
            // A group costs its load and its 16 occupied slots: the walk
            // stops before the slot, or the load, the rest cannot pay for.
            let per_group = 1 + GROUP as u64;
            assert_eq!(stopped.stride() as u64, budget / per_group, "budget {budget}: its group");
            let slot = (budget % per_group).saturating_sub(1);
            assert_eq!(stopped.slot() as u64, slot, "budget {budget}: its slot");
        }
    }

    /// The same chain as tombstones: 410 full groups emptied, each group
    /// then holding tombstones and no `EMPTY`, so the chain still runs
    /// through them. No slot is occupied, so no visitor can charge the walk
    /// at all: each group's load is charged by the walk, and the walk stops
    /// before the group its budget cannot load, at that group's first slot.
    /// Planted (`scan_work_in_visitor`), nothing is charged and the whole
    /// chain is walked.
    #[test]
    fn a_scan_chain_of_tombstones_stops_where_its_work_is_spent() {
        let (mut index, entries) = chained_entries(CHAIN_TARGET, 410, false);
        for (hash, addr) in entries {
            index.remove(hash, addr);
        }
        assert_eq!(index.len(), 0, "every entry removed");
        let hash_of = |_: ArenaAddr| -> u64 { panic!("a tombstone hands no address") };
        for budget in [1u64, 2, 17, 100, 410] {
            let mut work = LegWork::new(budget, LegWork::READING_UNCHARGED);
            let mut visits = 0u32;
            let stopped = index.scan_home_group_charged(
                CHAIN_TARGET as usize,
                None,
                &mut work,
                hash_of,
                |_, _, _| {
                    visits += 1;
                    true
                },
            );
            assert_eq!(visits, 0, "no slot is occupied");
            let stopped = stopped.expect("a chain of 410 tombstone groups walked within its work");
            assert_eq!(work.left(), 0, "budget {budget}: spent whole before it stopped");
            assert_eq!(stopped.stride() as u64, budget, "budget {budget}: a group a unit");
            assert_eq!(stopped.slot(), 0, "budget {budget}: before the group it cannot load");
        }
        // The group past the 410 holds an `EMPTY`: a budget that loads it
        // reaches the chain's end.
        let mut work = LegWork::new(411, LegWork::READING_UNCHARGED);
        let end = index.scan_home_group_charged(
            CHAIN_TARGET as usize,
            None,
            &mut work,
            hash_of,
            |_, _, _| true,
        );
        let ended = (end, work.left());
        assert_eq!(ended, (None, 0), "the chain ends at its first group with an EMPTY");
    }

    /// The home group of every entry of [`one_chain`].
    const CHAIN_HOME: u64 = 3;

    fn one_chain_hash(raw: u64) -> u64 {
        CHAIN_HOME | raw << 32
    }

    /// A table of one chain of 40 entries from `first`, doubled `doublings`
    /// times.
    fn one_chain<M: SlotMode>(stamp: InstanceStamp, first: u64, doublings: usize) -> Index<M> {
        let mut index: Index<M> = Index::with_capacity(64, stamp);
        for raw in first..first + 40 {
            index.insert(one_chain_hash(raw), M::addr_from_raw(raw));
        }
        for _ in 0..doublings {
            index.grow(|addr, _| one_chain_hash(M::addr_to_raw(addr)));
        }
        index
    }

    /// The chain's entries from `from`, stopped before its `stop`th.
    fn walk<M: SlotMode>(
        index: &Index<M>,
        from: Option<ChainPos>,
        stop: usize,
    ) -> (Vec<u64>, Option<ChainPos>) {
        let mut seen = Vec::new();
        let hash_of = |addr| one_chain_hash(M::addr_to_raw(addr));
        let pos = index.scan_home_group_from(CHAIN_HOME as usize, from, hash_of, |addr, _| {
            if seen.len() == stop {
                return false;
            }
            seen.push(M::addr_to_raw(addr));
            true
        });
        (seen, pos)
    }

    /// A chain position is honoured only by the table that issued it
    /// (ADR-0213 D3): a table that took its place, rebuilt as often, walks
    /// the home group from its head; so does the same table once rebuilt.
    fn a_position_is_its_tables<M: SlotMode>() {
        let mut issuer = InstanceIssuer::new();
        for doublings in 0..3 {
            let mut table: Index<M> = one_chain(issuer.mint(), 0, doublings);
            let (whole, _) = walk(&table, None, usize::MAX);
            let (before, cut) = walk(&table, None, 20);
            assert!(cut.is_some_and(|cut| cut.stride > 0), "past the home group");
            let (after, end) = walk(&table, cut, usize::MAX);
            assert_eq!(([before, after].concat(), end), (whole, None), "its own table resumes");
            let flushed: Index<M> = one_chain(issuer.mint(), 100, doublings);
            assert_eq!(flushed.rebuilds(), table.rebuilds(), "rebuilt as often");
            let (seen, _) = walk(&flushed, cut, usize::MAX);
            assert_eq!(seen.len(), 40, "{doublings} doublings: a new table restarts the group");
            table.grow(|addr, _| one_chain_hash(M::addr_to_raw(addr)));
            let (seen, _) = walk(&table, cut, usize::MAX);
            assert_eq!(seen.len(), 40, "{doublings} doublings: a rebuild restarts the group");
        }
    }

    #[test]
    fn a_chain_position_is_void_in_a_table_that_did_not_issue_it() {
        a_position_is_its_tables::<MemoryMode>();
        a_position_is_its_tables::<TieredMode>();
    }

    #[test]
    fn memory_bytes_is_nine_per_slot() {
        let index: Index = Index::with_capacity(10_000, stamp());
        assert_eq!(index.memory_bytes(), index.capacity() * 9);
    }

    #[test]
    fn tiered_sidecar_is_attributed_seventeen_per_slot() {
        let index: Index<TieredMode> = Index::with_capacity(10_000, stamp());
        assert_eq!(index.memory_bytes(), index.capacity() * 17);
    }
}
