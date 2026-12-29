//! A store's mutators borrow their cell (ADR-0224 D1, D2), and a stored
//! body is freed, moved or edited only with the hold table's answer
//! (ADR-0229 D9).
//!
//! A cell holds up to sixteen databases and its named namespaces, each a
//! [`CellStore`] with its own arenas. A step that retires a version a reader
//! still holds may have to free a version that lies in another store of the
//! cell (ADR-0229 D9: one retained account and one order a cell), so a step
//! that can free, move or edit a stored body borrows every arena of its
//! cell. [`StoreMut`] is that borrow: the store a command or a loop lends,
//! the cell's [`CellHolds`] and [`OtherArenas`], the cell's other stores
//! split around it. One splitting body of the cell's store containers
//! builds every one, with no allocation and no runtime borrow check.
//!
//! `StoreMut` dereferences to `&CellStore` and has no `DerefMut`: every
//! mutation of a store is a method of `StoreMut`, so no `&mut CellStore`
//! leaves the keyspace.
//!
//! The typed free: both arenas of a store are [`HeldArena`]s, which free a
//! body only for [`CellLend::retire_record`], [`CellLend::retire_payload`]
//! and the retained free, and rewrite one in place only with an
//! [`Unheld`]. Only [`CellHolds::answer`] builds an [`Answer`], so a site
//! that frees or edits a body without asking does not compile. A version a
//! reader holds is retired Held: its bytes stay at their address, its
//! charge enters the retained account, and its store's report no longer
//! counts it (ADR-0229 OD-13).

use core::ops::Deref;
use std::rc::Rc;

use inf_alloc::{Arena, ArenaAddr, ArenaConfig};
use inf_foundation::bounded::{
    Admission, Cap, CapCensus, CapError, CappedMap, CappedSlab, Lookup, LookupMut, MapBuilt,
    MapRetired, SlabBuilt, SlabReserved, SlabRetired, SlotId, Taken, WrapWithProof,
};
use inf_foundation::time::Nanos;
use inf_log::NsId;

use super::{CellStore, RecordIndex, StoreConfig, StoreStats};
use crate::doc::{DocPayload, DocStore};
use crate::evict::EvictState;
use crate::instance::InstanceId;
use crate::limits::{
    REPLY_RELEASES_PER_TURN, REPLY_RETAINED_BYTES_MAX, REPLY_RETAINED_CHARGE_BYTES_MIN,
    reply_hold_caps,
};

mod capacity;
mod effects;
mod owners;
pub use capacity::{EndCause, Ended, OpenAsk, Refusals, Refused};
pub use owners::{
    CountClause, FabricIn, StaleOrder, StallClock, StreamKind, StreamLimits, StreamOwner,
};
use owners::{OwnerId, OwnerMark};

#[cfg(feature = "test-support")]
pub use effects::{EffectKey, EffectOwner, FreedBody, RetainedEffect, RetainedRead, RetiredCause};
pub(crate) use effects::{LogKey, retained, retained_cause, retained_key};

/// The store a lend borrows (ADR-0224 D1), and a version's store in its
/// cell's hold table.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Lent {
    /// Numbered database `n`, `n < DEFAULT_DBS`.
    Db(usize),
    /// The named namespace whose id this is.
    Named(NsId),
    /// No store: the cell's stores are all others (a MAINTAIN turn). No
    /// version is of this store.
    Cell,
}

/// Which arena of a store holds a version's body.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum ArenaKind {
    /// The record arena: a string's value, an inline document.
    Record,
    /// The document arena: a tape's blob, a tree.
    Doc,
}

/// A stored version's identity in its cell (ADR-0229 D9): its store, the
/// store's instance, the arena and the address (a tree's root reference).
/// A freed address is recycled and a flush re-mints the instance, so a
/// listed key is never a later version's: a live version a flush took stays
/// listed under its old instance until its last hold returns.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VersionKey {
    pub(crate) store: Lent,
    pub(crate) instance: InstanceId,
    pub(crate) arena: ArenaKind,
    pub(crate) addr: u64,
}

/// The store half of a [`VersionKey`]: a lent store's identity.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct StoreKey {
    pub(crate) store: Lent,
    pub(crate) instance: InstanceId,
}

impl StoreKey {
    /// The key of the body at `addr` in this store's `arena`.
    pub(crate) fn version(self, arena: ArenaKind, addr: u64) -> VersionKey {
        VersionKey { store: self.store, instance: self.instance, arena, addr }
    }
}

impl VersionKey {
    /// The version's exact key in the table's listing: its instance, unique
    /// in the cell, beside its arena's bit, then its address. Exact because
    /// an instance stamp stays under 2^63 (`InstanceIssuer::mint`).
    fn listing_key(self) -> (u64, u64) {
        let arena = match self.arena {
            ArenaKind::Record => 0,
            ArenaKind::Doc => 1,
        };
        ((self.instance.get() << 1) | arena, self.addr)
    }
}

/// The arena and key address of a stored value's body, the one version a
/// hold on the value names (ADR-0229 D9): the record itself for a body in
/// its record (a string, an inline document), its handle's blob for a
/// tape, its handle's root for a tree. An open captures this key, and a
/// retirement or an in-place write takes its answer for it, so what a hold
/// keeps is what its stream reads.
pub(crate) fn body_key(record: ArenaAddr, payload: DocPayload) -> (ArenaKind, u64) {
    match payload {
        DocPayload::None => (ArenaKind::Record, record.to_raw()),
        #[cfg(feature = "doc")]
        DocPayload::Inline { .. } => (ArenaKind::Record, record.to_raw()),
        #[cfg(feature = "doc")]
        DocPayload::Blob { addr, .. } => (ArenaKind::Doc, addr.to_raw()),
        #[cfg(feature = "doc")]
        DocPayload::Tree { root, .. } => (ArenaKind::Doc, root.to_raw()),
    }
}

/// A stored value's body as an open reads it (ADR-0229 D9): the record its
/// key resolved to and that record's document payload, taken in one step.
/// The version a read's hold names is the body's ([`body_key`]), and the
/// bytes its stream is lent each step are that body's
/// ([`StoreMut::doc_bytes`]).
#[derive(Clone, Copy, Debug)]
pub struct LiveBody {
    store: StoreKey,
    record: ArenaAddr,
    payload: DocPayload,
}

/// What the read of a body counts once an open serves it: said where its
/// key is looked up ([`StoreMut::open_body`]) and paid by the open that
/// admits it ([`StoreMut::open_stream`]), so no stream leaves uncounted.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CountedAs {
    /// A command's read of its key: one hit and one mark of the key's
    /// access, as the read that answers it whole pays.
    KeyRead,
    /// A statement's fetch of a record it judged: neither, as the reads
    /// that judge a record and answer it in a page pay neither.
    StatementRead,
}

/// A live body as an open's capture takes it ([`StoreMut::open_body`]):
/// the body, what its read counts and the hash of the key it counts it to,
/// and the key its `Captured` books the body's version to. Apart from
/// [`LiveBody`], which a stream keeps, so none of them widens the producer
/// slot the idle bill counts.
#[derive(Clone, Copy, Debug)]
pub struct OpenBody {
    body: LiveBody,
    hash: u64,
    counted_as: CountedAs,
    log_key: LogKey,
}

impl OpenBody {
    /// The body the stream keeps and reads.
    #[must_use]
    pub fn body(&self) -> LiveBody {
        self.body
    }

    /// The version a hold on the body names.
    #[must_use]
    pub fn version(&self) -> VersionKey {
        self.body.version()
    }
}

impl LiveBody {
    /// The version a hold on the body names.
    #[must_use]
    pub fn version(&self) -> VersionKey {
        // The plant: the hold names the record, a document's shell, while
        // its stream reads the body, which a retirement then frees inline.
        if cfg!(inf_canary_reply_live_body_shell) {
            return self.store.version(ArenaKind::Record, self.record.to_raw());
        }
        let (arena, addr) = body_key(self.record, self.payload);
        self.store.version(arena, addr)
    }

    /// The store, and its instance, the body was read in.
    #[cfg(feature = "doc")]
    pub(crate) fn store(&self) -> StoreKey {
        self.store
    }

    /// The record the key resolved to: an inline body's bytes.
    #[cfg(feature = "doc")]
    pub(crate) fn record(&self) -> ArenaAddr {
        self.record
    }

    /// The record's document payload, as the open read it.
    #[cfg(feature = "doc")]
    pub(crate) fn payload(&self) -> DocPayload {
        self.payload
    }
}

/// The hold table's answer for a step about to free, move or edit a
/// version's body (ADR-0229 D9). Not `Copy`, and built only by
/// [`CellHolds::answer`].
#[derive(Debug)]
#[must_use = "a free, move or edit of a stored body takes the hold table's answer"]
pub enum Answer {
    /// No reader holds the version: free it inline or edit it in place.
    Unheld(Unheld),
    /// A reader holds it: its body stays at its address, a replacement is
    /// a fresh allocation, and the version is retired Held.
    Held(HeldMark),
}

/// No reader holds the version it names: the proof an inline free or an
/// in-place rewrite takes. Every write access a [`HeldArena`] grants
/// through it owes the log its `Edited` (ADR-0229 A2, I35): the lane that
/// wrote commits it ([`CellLend::edited`]) or states that no byte moved
/// ([`Unheld::restored`]); under `test-support` a proof dropped with a
/// write owed stops the cell, so no in-place lane can skip its edit.
#[derive(Debug)]
pub struct Unheld {
    key: VersionKey,
    #[cfg(feature = "test-support")]
    owed: std::cell::Cell<EditOwed>,
}

/// Whether a write through an [`Unheld`] awaits its `Edited`.
#[cfg(feature = "test-support")]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum EditOwed {
    No,
    Owed,
}

#[cfg(feature = "test-support")]
impl Drop for Unheld {
    fn drop(&mut self) {
        assert!(
            std::thread::panicking() || self.owed.get() == EditOwed::No,
            "an in-place write through an Unheld logged no Edited",
        );
    }
}

impl Unheld {
    fn new(key: VersionKey) -> Unheld {
        Unheld {
            key,
            #[cfg(feature = "test-support")]
            owed: std::cell::Cell::new(EditOwed::No),
        }
    }

    /// Write access granted through the proof: its edit is owed.
    #[inline]
    fn wrote(&self) {
        #[cfg(feature = "test-support")]
        self.owed.set(EditOwed::Owed);
    }

    /// Every byte written through the proof is as it was before: a probe
    /// that declined before its first write, or a resize undone.
    #[inline]
    pub(crate) fn restored(&self) {
        #[cfg(feature = "test-support")]
        self.owed.set(EditOwed::No);
    }

    /// The address of the version the proof names, a record or a tape's
    /// blob: an in-place write takes its address from the proof, so it
    /// cannot reach bytes the table was not asked about.
    fn addr(&self) -> ArenaAddr {
        ArenaAddr::from_raw(self.key.addr).expect("a record's or a blob's key is its address")
    }
}

/// A reader holds the version: the table's entry for it.
#[derive(Debug)]
pub struct HeldMark {
    entry: EntryId,
}

/// Bytes a [`HeldArena`] keeps for retired versions, in its store
/// report's units: `report()` subtracts each from
/// its field, so a held retirement lowers `used_bytes` as an inline free
/// would and the retained free moves it no further (ADR-0229 OD-13).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Retained {
    /// Requested bytes and allocations of record extents
    /// (`records_live_bytes`, `live_records`).
    pub(crate) live_bytes: u64,
    pub(crate) allocs: u64,
    /// A tape's blob bytes (`doc_tape_bytes`).
    pub(crate) tape_bytes: u64,
    /// A tree's node and slack bytes (`doc_arena_bytes`, `doc_slack_bytes`).
    pub(crate) tree_bytes: u64,
    pub(crate) slack_bytes: u64,
}

/// A store's arena behind the typed free (ADR-0224 D2): it frees a body
/// only for a retirement or the retained free and rewrites one in place
/// only with an [`Unheld`]. Reads go through `Deref` to the arena; there is
/// no `DerefMut`. Dropped while it keeps a retired version, it fails its
/// assert: a store is reset or dropped only after its retained entries are
/// unlinked ([`CellLend::reset_store`], [`CellLend::drop_store`]).
pub struct HeldArena {
    arena: Arena,
    /// Which of its store's arenas this is: a proof for a version of the
    /// other one names no bytes here.
    kind: ArenaKind,
    retained: Retained,
}

impl Deref for HeldArena {
    type Target = Arena;

    fn deref(&self) -> &Arena {
        &self.arena
    }
}

impl Drop for HeldArena {
    fn drop(&mut self) {
        debug_assert!(
            std::thread::panicking() || self.retained == Retained::default(),
            "an arena dropped with retired versions in it: unlink them first",
        );
    }
}

impl HeldArena {
    /// Built only in this module, for a new store or a flush's reset: a
    /// store's arena is replaced only by [`CellLend::reset_store`]
    /// (ADR-0224 D2).
    fn new(cfg: ArenaConfig, kind: ArenaKind) -> HeldArena {
        HeldArena { arena: Arena::new(cfg), kind, retained: Retained::default() }
    }

    /// The proof names a version of this arena.
    fn own(&self, unheld: &Unheld) {
        debug_assert_eq!(unheld.key.arena, self.kind, "the answer names the other arena's version");
    }

    /// What this arena keeps for retired versions.
    pub(crate) fn retained(&self) -> Retained {
        // The plant: retired versions left in their store's report, so a
        // hold moves the `maxmemory` comparable until the retained free.
        if cfg!(inf_canary_reply_retained_in_comparable) {
            return Retained::default();
        }
        self.retained
    }

    /// The record head byte at `addr` (its CLOCK bits): outside every
    /// hold's extent, so it takes no answer.
    pub(crate) fn head_mut(&mut self, addr: ArenaAddr) -> &mut u8 {
        &mut self.arena.bytes_mut(addr, 1)[0]
    }

    /// A stored document record's 15-byte prefix: outside every hold's
    /// extent, so it takes no answer.
    #[cfg(feature = "doc")]
    pub(crate) fn doc_prefix_mut(&mut self, addr: ArenaAddr, len: usize) -> &mut [u8] {
        let value_off = crate::record::RecordView::new(self.arena.bytes(addr, len)).value_offset();
        let end = value_off + crate::doc::VALUE_PREFIX_LEN;
        &mut self.arena.bytes_mut(addr, len)[value_off..end]
    }

    /// Resizes the allocation the proof names in place
    /// (`Arena::resize_in_place`), for a rewrite no reader can see.
    pub(crate) fn resize(&mut self, unheld: &Unheld, old: usize, new: usize) -> bool {
        self.own(unheld);
        let resized = self.arena.resize_in_place(unheld.addr(), old, new);
        if resized {
            unheld.wrote();
        }
        resized
    }

    /// The bytes of the version the proof names, to rewrite in place.
    pub(crate) fn bytes_mut(&mut self, unheld: &Unheld, len: usize) -> &mut [u8] {
        self.own(unheld);
        unheld.wrote();
        self.arena.bytes_mut(unheld.addr(), len)
    }

    /// A stored document record, whose body the proof names (the record
    /// itself for an inline body, its handle's blob or tree otherwise), to
    /// rewrite its handle or bump its version in place.
    #[cfg(feature = "doc")]
    pub(crate) fn doc_shell_mut(
        &mut self,
        addr: ArenaAddr,
        len: usize,
        body: &Unheld,
    ) -> &mut [u8] {
        debug_assert_eq!(
            self.kind,
            ArenaKind::Record,
            "a document's record is in the record arena"
        );
        debug_assert_eq!(
            body_key(addr, crate::doc::payload_of(&self.arena, addr, len)),
            (body.key.arena, body.key.addr),
            "the answer names another document's body",
        );
        // An inline body is the record itself: its write is the body's.
        if body.key.arena == ArenaKind::Record {
            body.wrote();
        }
        self.arena.bytes_mut(addr, len)
    }

    /// The tree the proof names, with this arena, for its in-place edit or
    /// its free: its root is the proof's.
    #[cfg(feature = "doc")]
    pub(crate) fn lend_tree(
        &mut self,
        unheld: &Unheld,
        mem: inf_doc::DocMemReport,
    ) -> (inf_doc::ArenaDoc, &mut Arena) {
        unheld.wrote();
        self.tree(unheld, mem)
    }

    /// The tree the proof names, with this arena, for its free: the proof
    /// is spent, no edit owed.
    #[cfg(feature = "doc")]
    pub(crate) fn lend_tree_to_free(
        &mut self,
        unheld: Unheld,
        mem: inf_doc::DocMemReport,
    ) -> (inf_doc::ArenaDoc, &mut Arena) {
        self.tree(&unheld, mem)
    }

    #[cfg(feature = "doc")]
    fn tree(
        &mut self,
        unheld: &Unheld,
        mem: inf_doc::DocMemReport,
    ) -> (inf_doc::ArenaDoc, &mut Arena) {
        self.own(unheld);
        let root = inf_doc::DocRef::from_raw(unheld.key.addr).expect("a tree's key is its root");
        (inf_doc::ArenaDoc::from_parts(root, mem), &mut self.arena)
    }

    /// The arena, for a body this step builds and has not published: it
    /// allocates, writes, and frees only what `build` itself allocated.
    pub(crate) fn build_fresh<T>(&mut self, build: impl FnOnce(&mut Arena) -> T) -> T {
        build(&mut self.arena)
    }

    /// Frees the allocation of the version the proof names.
    pub(crate) fn free(&mut self, unheld: Unheld, len: usize) {
        self.own(&unheld);
        self.arena.free(unheld.addr(), len);
    }

    /// The retained free of a record extent: the field and its retained
    /// count fall together, so the store's report does not move.
    fn free_retained(&mut self, addr: ArenaAddr, len: usize) {
        self.retained.live_bytes -= len as u64;
        self.retained.allocs -= 1;
        self.arena.free(addr, len);
    }
}

/// What a held retirement keeps until the retained free.
#[derive(Clone, Copy, Debug)]
enum Body {
    /// A record extent in the record arena.
    Record { addr: ArenaAddr, len: usize },
    /// A tape's blob or a tree in the document arena.
    Doc(DocPayload),
    /// A read stream's own bytes (ADR-0229 D9 rule 3): its buffer, not the
    /// store's, so a revocation frees the charge and marks the record, and
    /// the stream drops its buffer at its own next step.
    Own(OwnerId),
}

/// A version's place in the retained account (ADR-0229 D9).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum EntryState {
    /// Still its key's version; a reader holds it.
    Live,
    /// Retired while a reader held it: kept, charged, in the Held order.
    Held,
    /// Retired, and its last hold returned: kept, charged, in the queue.
    Queued,
    /// Its bytes are freed (revoked, or gone with its store's arena) while
    /// a hold still names it; the entry leaves with its last hold.
    Gone,
}

/// A hold's and a thread's name for an entry: its slot's index, the
/// generation its occupant took and the table's instance.
type EntryId = SlotId<u32>;

/// The entry table: a slot is taken back only when no hold names it, so a
/// generation wraps with no holder of an old handle (`WrapWithProof`).
type Entries = CappedSlab<Entry, u32, WrapWithProof>;

/// The versions a hold names that are still their key's, by their exact
/// listing key: `answer`'s probe.
type Listing = CappedMap<(u64, u64), EntryId>;

#[derive(Debug)]
struct Entry {
    key: VersionKey,
    holds: u32,
    /// The `Asked` count: one a hold of each stream whose `Next` was read
    /// and is not yet served, and one for own bytes; at most L + S, which
    /// a const assertion keeps in a `u16`.
    asked: u16,
    state: EntryState,
    /// Set at a held retirement.
    body: Option<Body>,
    charge_bytes: u64,
    /// Its freshness, the stamp: the clock at the last served step (a
    /// capture or a pull) of any stream that held it, Live or Held. A
    /// retirement keeps it and an ended holder's last stamp stays; a tie is
    /// broken by `retire_seq` (ADR-0229 D9, *Freshness*).
    fresh_ms: u64,
    retire_seq: u64,
    /// Neighbours in the thread its state names: the live versions, the
    /// Held order or the queue. A Gone entry is in none.
    prev: Option<EntryId>,
    next: Option<EntryId>,
}

impl Entry {
    fn order(&self) -> (u64, u64) {
        (self.fresh_ms, self.retire_seq)
    }
}

fn entry(entries: &Entries, at: EntryId) -> &Entry {
    let found = match entries.get(at) {
        Lookup::Live(it) => Some(it),
        Lookup::Stale | Lookup::Vacant => None,
    };
    found.expect("a thread or a hold names a live entry")
}

fn entry_mut(entries: &mut Entries, at: EntryId) -> &mut Entry {
    let found = match entries.get_mut(at) {
        LookupMut::Live(it) => Some(it),
        LookupMut::Stale | LookupMut::Vacant => None,
    };
    found.expect("a thread or a hold names a live entry")
}

/// An order threaded through the entries: the live versions, the Held
/// order, least fresh first, or the queue, oldest first. An entry is in at
/// most one, the one its state names.
#[derive(Clone, Copy, Debug, Default)]
struct Thread {
    head: Option<EntryId>,
    tail: Option<EntryId>,
    len: u32,
}

impl Thread {
    /// Threads `at` after `after` (`None`: at the head).
    fn insert_after(&mut self, entries: &mut Entries, after: Option<EntryId>, at: EntryId) {
        let next = match after {
            None => self.head,
            Some(after) => entry(entries, after).next,
        };
        {
            let it = entry_mut(entries, at);
            debug_assert!(it.prev.is_none() && it.next.is_none(), "an entry is in one thread");
            it.prev = after;
            it.next = next;
        }
        match after {
            None => self.head = Some(at),
            Some(after) => entry_mut(entries, after).next = Some(at),
        }
        match next {
            None => self.tail = Some(at),
            Some(next) => entry_mut(entries, next).prev = Some(at),
        }
        self.len += 1;
    }

    fn push_back(&mut self, entries: &mut Entries, at: EntryId) {
        self.insert_after(entries, self.tail, at);
    }

    /// Threads `at` by its (freshness, retirement) order: from the tail,
    /// since a stamp is the newest clock and a retirement the newest
    /// sequence.
    fn insert_ordered(&mut self, entries: &mut Entries, at: EntryId) {
        let order = entry(entries, at).order();
        let mut after = self.tail;
        while let Some(before) = after
            && entry(entries, before).order() > order
        {
            after = entry(entries, before).prev;
        }
        self.insert_after(entries, after, at);
    }

    fn unlink(&mut self, entries: &mut Entries, at: EntryId) {
        let (prev, next) = {
            let it = entry_mut(entries, at);
            (it.prev.take(), it.next.take())
        };
        match prev {
            None => self.head = next,
            Some(prev) => entry_mut(entries, prev).next = next,
        }
        match next {
            None => self.tail = prev,
            Some(next) => entry_mut(entries, next).prev = prev,
        }
        self.len -= 1;
    }

    /// The first entry from the head that `keep` accepts.
    fn first(&self, entries: &Entries, keep: impl Fn(&Entry) -> bool) -> Option<EntryId> {
        let mut at = self.head;
        while let Some(here) = at {
            let it = entry(entries, here);
            if keep(it) {
                return Some(here);
            }
            at = it.next;
        }
        None
    }
}

/// A hold record's handle: its slot in the table's hold records.
pub(super) type HoldRecordId = SlotId<u32>;

/// The hold records: a slot is taken back only when its owner's list lets
/// go of it, in the step that returns the hold, so a generation wraps with
/// no holder of an old handle (`WrapWithProof`).
type HoldRecords = CappedSlab<HoldRecord, u32, WrapWithProof>;

/// One read hold (ADR-0229 D9): the entry it names and the next hold of its
/// owner's list. A stream keeps its owner record's handle alone; a pull, a
/// return and the reference cap walk the list.
#[derive(Clone, Copy, Debug)]
struct HoldRecord {
    entry: EntryId,
    next: Option<HoldRecordId>,
}

/// An owner record's hold list: its head and the holds on it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct HoldList {
    pub(super) head: Option<HoldRecordId>,
    pub(super) count: u32,
}

fn hold_record(records: &HoldRecords, at: HoldRecordId) -> HoldRecord {
    let found = match records.get(at) {
        Lookup::Live(it) => Some(*it),
        Lookup::Stale | Lookup::Vacant => None,
    };
    found.expect("an owner's list names a live hold record")
}

/// What one read hold occupies: its hold record, its entry slot and the
/// listing's leaf and branch slots (ADR-0229 D9 rule 1), the bytes
/// `REPLY_HOLD_REFERENCE_BYTES` charges it.
pub(crate) const fn hold_reference_bytes() -> usize {
    HoldRecords::SLOT_BYTES + Entries::SLOT_BYTES + Listing::ENTRY_SLOT_BYTES
}

/// A stream's own step at its producer: both read its sources and stamp
/// what it holds by one path (ADR-0249 D9).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum OwnStep {
    /// A `Next`: its chunk is read behind this step.
    Next,
    /// A `Keep`: no byte is read.
    Keep,
}

/// What a stream's own step reads of its holds (ADR-0229 D9).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Pulled {
    /// Every source is its own: each Held one is stamped with this pull.
    Sources,
    /// A source was taken (revoked, flushed or dropped): the stream returns
    /// its holds and answers `Released`.
    Released,
}

/// One retiring step's work (ADR-0229 D9): the versions its cap rule
/// freed, at most ⌈its charge ÷ the least charge⌉, and the holds it
/// returned, none.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct StepWork {
    pub charge_bytes: u64,
    pub versions_freed: u32,
    pub holds_returned: u32,
}

/// The counters of the caps an open meets (ADR-0229 D9; FB7 to FB9) and
/// of a writer's step at the retained cap, the cell's, each over the
/// cell's life.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ReplyCounts {
    /// Opens decided, admitted or refused: what moves every count but the
    /// last, so a reader of the others copies them where this moved.
    pub opens_decided: u64,
    /// Streams the count clause ended: `reply_stream_count_releases`.
    pub count_releases: u64,
    /// Opens the count clause refused: `reply_stream_opens_refused`.
    pub opens_refused: Refusals,
    /// Streams the reference clause ended: `reply_reference_releases`.
    pub reference_releases: u64,
    /// Captures the reference clause refused: `reply_captures_refused`.
    pub captures_refused: Refusals,
    /// Reads the retained clause refused: `reply_own_bytes_refused`.
    pub own_bytes_refused: Refusals,
    /// Streams either cap ended: `reply_streams_capped`.
    pub streams_capped: u64,
    /// A writer's revocations of a version or own bytes that were not
    /// stalled: `reply_retained_live_revokes`.
    pub retained_live_revokes: u64,
}

/// One MAINTAIN turn's release (ADR-0229 D9): at least one Queued version,
/// then until `REPLY_RELEASES_PER_TURN` versions or one maximum value's
/// bytes.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct TurnWork {
    pub versions_freed: u32,
    pub bytes_freed: u64,
}

/// The hold table proper (ADR-0229 D9), built whole at the cell's boot and
/// resident: L + S + R entries and as many listing slots, L + S hold
/// records, S owner records in their stale order. Its containers are
/// capped, on the cell's census (ADR-0163 D2).
struct HoldTable {
    entries: Entries,
    listed: Listing,
    records: HoldRecords,
    live: Thread,
    held: Thread,
    queue: Thread,
    /// The producer's owner records in their stale order, and the cell's
    /// stall clock.
    order: StaleOrder,
}

/// The cell's hold table (ADR-0229 D9), owned by the keyspace and lent with
/// every store, and its retained account.
///
/// A retained version is charged at least the least charge and the cap
/// rule holds the account to its cap at every step's end, so the Held and
/// Queued entries are at most R, the cap over the least charge, plus the
/// one a step is retiring. A retirement takes no entry (a Live one becomes
/// Held in its slot); a capture takes one.
pub struct CellHolds {
    /// Read holds open in the cell: zero is `answer`'s fast path.
    holds_live: u32,
    /// The table, sized by the server's stream limits at assembly. `None`
    /// for a store the server did not assemble: no remote stream exists
    /// there, so L + S + R is zero, no entry or record is built, and the
    /// count clause refuses every open.
    table: Option<HoldTable>,
    /// The retained account, bytes charged (ADR-0229 D9), and its cap,
    /// `REPLY_RETAINED_BYTES_MAX`: one maximum reply, at least 128 MiB.
    retained_charge_bytes: u64,
    retained_cap_bytes: u64,
    /// The account's high water, the cell's: at most the cap plus the one
    /// version a step is retiring (ADR-0229 D9's bound).
    retained_high_water_bytes: u64,
    /// The plant's switch: a multi-key DEL's cap rule deferred to its end.
    #[cfg(inf_canary_reply_del_cap_once)]
    cap_deferred: bool,
    /// References open in the cell, the holds less the reserve ones:
    /// `reply_holder_bytes` over `REPLY_HOLD_REFERENCE_BYTES`, at most L.
    references: u32,
    /// The counters of the caps an open meets and of a writer's step.
    counts: ReplyCounts,
    next_retire: u64,
    /// The last retiring step's work (FM2's counter).
    last_retirement: StepWork,
    /// The effect log and its cause register, the harness's to arm
    /// (ADR-0229 A2): absent from a shipped build.
    #[cfg(feature = "test-support")]
    effects: effects::EffectLog,
    /// A MAINTAIN turn's count, the test's setter's.
    #[cfg(feature = "test-support")]
    releases_per_turn: u64,
}

impl core::fmt::Debug for CellHolds {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("CellHolds")
            .field("holds_live", &self.holds_live)
            .field("entries", &self.entries())
            .field("records", &self.hold_records())
            .field("retained", &self.retained_versions())
            .field("retained_charge_bytes", &self.retained_charge_bytes)
            .field("retained_cap_bytes", &self.retained_cap_bytes)
            .finish_non_exhaustive()
    }
}

/// A cell's retained cap: one maximum reply of `cfg`, at least
/// `REPLY_RETAINED_BYTES_MAX` (ADR-0229 D9).
fn retained_cap_bytes(cfg: &StoreConfig) -> u64 {
    let reply = u64::try_from(cfg.doc_max_reply_bytes).unwrap_or(u64::MAX);
    REPLY_RETAINED_BYTES_MAX.max(reply)
}

/// The hold table's containers for a cell of `cfg` and the server's
/// `limits`, each one's slots and slot stride, in its build's order: the
/// entries, the listing's leaves and branches, the hold records and the
/// owner records. Every slot is resident from the cell's boot, so the idle
/// bill reads them (ADR-0229 D9; F13).
///
/// # Errors
/// `CapError::Layout` as [`CellHolds`]'s build refuses the same limits.
pub fn reply_hold_table_slots(
    cfg: &StoreConfig,
    limits: StreamLimits,
) -> Result<[(u32, usize); 5], CapError> {
    let [entries, listing, records] = reply_hold_caps(retained_cap_bytes(cfg), limits.streams_max)?;
    let owners = crate::limits::reply_stream_owners_cap(limits.streams_max)?;
    let listed = listing.entries_max();
    Ok([
        (entries.entries_max(), Entries::SLOT_BYTES),
        (listed, Listing::LEAF_SLOT_BYTES),
        (listed.saturating_sub(1), Listing::BRANCH_SLOT_BYTES),
        (records.entries_max(), HoldRecords::SLOT_BYTES),
        (owners.entries_max(), owners::OWNER_SLOT_BYTES),
    ])
}

/// The table a handle names: an entry's, a hold record's or an owner
/// record's handle is built only by the table, so it exists only where the
/// table does.
fn table_mut(table: &mut Option<HoldTable>) -> &mut HoldTable {
    table.as_mut().expect("a handle names a record of the hold table")
}

impl CellHolds {
    /// A cell's hold table: its retained cap one maximum reply of `cfg`, at
    /// least 128 MiB (ADR-0229 D9); with the server's `streams`, passed at
    /// assembly, its L + S + R entries and listing slots, L + S hold records
    /// and S owner records on `census`, each built whole by steps before it
    /// serves; with none, no table at all.
    ///
    /// # Errors
    /// `CapError::Layout` for an R past `REPLY_HOLD_ENTRIES_MAX` or an S
    /// past the owner records' ceiling, `Alloc` for a refused step; what
    /// was built retires by steps first.
    pub(crate) fn new(
        cfg: &StoreConfig,
        streams: Option<StreamLimits>,
        census: &Rc<CapCensus>,
    ) -> Result<CellHolds, CapError> {
        let retained_cap_bytes = retained_cap_bytes(cfg);
        let table = match streams {
            Some(limits) => Some(HoldTable::new(retained_cap_bytes, limits, census)?),
            None => None,
        };
        Ok(CellHolds {
            holds_live: 0,
            table,
            retained_charge_bytes: 0,
            retained_cap_bytes,
            retained_high_water_bytes: 0,
            #[cfg(inf_canary_reply_del_cap_once)]
            cap_deferred: false,
            references: 0,
            counts: ReplyCounts::default(),
            next_retire: 0,
            last_retirement: StepWork::default(),
            #[cfg(feature = "test-support")]
            effects: effects::EffectLog::new(),
            #[cfg(feature = "test-support")]
            releases_per_turn: REPLY_RELEASES_PER_TURN as u64,
        })
    }

    /// A pass's one reading of the cell's clock and how its FABRIC-IN
    /// ended, for the stall clock (ADR-0229 D9): the plane's, once a pass,
    /// before any Prepared of the pass.
    pub fn pass(&mut self, now: Nanos, fabric_in: FabricIn) {
        if let Some(table) = &mut self.table {
            table.order.pass(now, fabric_in);
        }
    }

    /// The stall clock in milliseconds: what stamps and the stalled test
    /// read. Zero where no stream exists.
    #[must_use]
    pub fn stall_ms(&self) -> u64 {
        self.table.as_ref().map_or(0, |table| table.order.stall_ms())
    }

    /// Owner records in use, and S: `(0, 0)` where the server assembled no
    /// table.
    #[must_use]
    pub fn stream_records(&self) -> (u32, u32) {
        self.table.as_ref().map_or((0, 0), |table| table.order.records())
    }

    /// The count clause of an open's capacity test (ADR-0229 D9): a free
    /// record, the stalled head, or a refusal, which is every open's where
    /// S is zero.
    #[must_use]
    pub fn count_clause(&self) -> CountClause {
        self.table.as_ref().map_or(CountClause::Refused, |table| table.order.count_clause())
    }

    /// FABRIC-IN's mark of a `Next` read and not yet served (ADR-0229 D9,
    /// *Demand*): the stream leaves the order, and each entry it holds
    /// gains one a hold, its own bytes' one, the `Asked` count, so what it
    /// holds is no room for any open's clause however long the serve. A
    /// second mark before the serve marks nothing.
    pub fn stream_asked(&mut self, owner: &StreamOwner) {
        let table = table_mut(&mut self.table);
        if table.order.is_asked(owner) {
            return;
        }
        retained!(self, RetainedEffect::Asked { owner: EffectOwner::of(owner.id()) });
        // The plant: the mark stamps each entry and counts nothing, so a
        // serve that waits the threshold makes the version room again.
        if cfg!(inf_canary_reply_stream_asked_stamps_at_mark) {
            let now = table.order.stall_ms();
            table.order.asked(owner);
            table.for_each_entry(owner.id(), |table, at| table.stamp(at, now));
            return;
        }
        table.order.asked(owner);
        table.count_asked(owner.id(), true);
    }

    /// A stream's end, whichever end it is (ADR-0229 D9's one `end`): its
    /// `Asked` count comes off, its holds return, its list walked once, its
    /// own bytes are freed, then its record leaves the order and is free.
    pub fn end_stream(&mut self, owner: StreamOwner) {
        let at = owner.id();
        // The model's `_end`: its end first, then its returns, then its own
        // free.
        #[cfg(feature = "test-support")]
        let capped = self.effects.capped.take();
        retained!(self, RetainedEffect::Ended { owner: EffectOwner::of(at), capped });
        #[cfg(feature = "test-support")]
        self.push_returns(&owner);
        let table = table_mut(&mut self.table);
        if table.order.is_asked(&owner) {
            table.count_asked(at, false);
        }
        let reserve = u32::from(table.order.reserve(at));
        let references = table.order.hold_list_at(at).count - reserve;
        let settled = table.return_holds(&owner);
        self.holds_live -= settled;
        self.references -= references;
        self.free_own(at);
        table_mut(&mut self.table).order.end(owner);
    }

    /// A stream's own bytes leave with it: the entry is free and its
    /// charge returns; the stream drops its buffer.
    fn free_own(&mut self, at: OwnerId) {
        let table = table_mut(&mut self.table);
        let Some(own) = table.order.own(at) else {
            return;
        };
        table.order.set_own(at, None);
        // A revoked one (the plant's kept entry) left the account already.
        if entry(&table.entries, own).state == EntryState::Held {
            retained!(
                self,
                RetainedEffect::Freed {
                    body: FreedBody::Own(EffectOwner::of(at)),
                    at: entry(&table.entries, own).key.instance.get(),
                }
            );
            table.held.unlink(&mut table.entries, own);
            self.retained_charge_bytes -= entry(&table.entries, own).charge_bytes;
        }
        table.vacate(own);
    }

    /// Moves the stall clock to `ms` in one drained pass: a test's clock.
    #[cfg(test)]
    pub(crate) fn run_to_ms(&mut self, ms: u64) {
        table_mut(&mut self.table).order.run_to_ms(ms);
    }

    /// The `Asked` count of `key`'s live entry: a test's read.
    #[cfg(test)]
    pub(crate) fn asked_of(&self, key: VersionKey) -> Option<u16> {
        let table = self.table.as_ref()?;
        let at = *table.listed.get(key.listing_key())?;
        Some(entry(&table.entries, at).asked)
    }

    /// A record taken with no capacity test: a test's stream, which then
    /// captures through the act alone.
    #[cfg(test)]
    pub(crate) fn open_record(&mut self, kind: StreamKind) -> Option<StreamOwner> {
        self.table.as_mut()?.order.open(kind)
    }

    /// The act of a capture with no capacity test: a test's hold.
    #[cfg(test)]
    pub(crate) fn capture_act(&mut self, owner: &StreamOwner, key: VersionKey) {
        self.capture(owner, key, LogKey::NONE, false);
    }

    /// The counters of the caps an open meets and of a writer's step, the
    /// cell's.
    #[must_use]
    #[inline]
    pub fn counts(&self) -> &ReplyCounts {
        &self.counts
    }

    /// References open in the cell, at most L: `reply_holder_bytes` is
    /// this times `REPLY_HOLD_REFERENCE_BYTES`.
    #[must_use]
    pub fn references(&self) -> u32 {
        self.references
    }

    /// The answer for a step about to free, move or edit `key`'s body:
    /// while the cell holds no read hold, one load and one branch.
    #[inline]
    pub fn answer(&self, key: VersionKey) -> Answer {
        // The plant: the no-hold branch removed, so every free and rewrite
        // probes the table: the canary of the fast path's cost.
        if self.holds_live == 0 && !cfg!(inf_canary_reply_answer_probes_always) {
            return Answer::Unheld(Unheld::new(key));
        }
        self.probe(key)
    }

    fn probe(&self, key: VersionKey) -> Answer {
        let listed = self.table.as_ref().and_then(|table| table.listed.get(key.listing_key()));
        match listed {
            Some(&entry) => Answer::Held(HeldMark { entry }),
            None => Answer::Unheld(Unheld::new(key)),
        }
    }

    /// The retained account's charged bytes, the cell's
    /// (`reply_retained_bytes`).
    #[must_use]
    pub fn retained_charge_bytes(&self) -> u64 {
        self.retained_charge_bytes
    }

    /// The retained account's high water since the cell began, the cell's.
    #[must_use]
    pub fn retained_high_water_bytes(&self) -> u64 {
        self.retained_high_water_bytes
    }

    /// The retained account's cap, the cell's.
    #[must_use]
    pub fn retained_cap_bytes(&self) -> u64 {
        self.retained_cap_bytes
    }

    /// Read holds open in the cell.
    #[must_use]
    pub fn holds_live(&self) -> u32 {
        self.holds_live
    }

    /// Versions Held and Queued.
    #[must_use]
    pub fn retained_versions(&self) -> (u32, u32) {
        self.table.as_ref().map_or((0, 0), |table| (table.held.len, table.queue.len))
    }

    /// The entries the table holds, and the most it may, L + S + R: its
    /// census row's live count and cap. `(0, 0)` with no table.
    #[must_use]
    pub fn entries(&self) -> (u32, u32) {
        self.table
            .as_ref()
            .map_or((0, 0), |table| (table.entries.len(), table.listed.entries_max()))
    }

    /// The hold records in use, and the most, L + S. `(0, 0)` with no
    /// table.
    #[must_use]
    pub fn hold_records(&self) -> (u32, u32) {
        self.table
            .as_ref()
            .map_or((0, 0), |table| (table.records.len(), table.records.capacity_now()))
    }

    /// The last retiring step's work.
    #[must_use]
    pub fn last_retirement(&self) -> StepWork {
        self.last_retirement
    }

    /// The most versions one retiring step may free (ADR-0229 D9).
    #[must_use]
    pub fn step_frees_max(charge_bytes: u64) -> u64 {
        charge_bytes.div_ceil(REPLY_RETAINED_CHARGE_BYTES_MIN)
    }

    /// Takes a read hold on `key`, the live version of its key, for the
    /// stream `owner`, in the open's capture act, after the capacity test
    /// found room: a hold record on the owner's list, and a served step,
    /// which stamps the version with the stall clock, shared or not
    /// (ADR-0229 D9, *Freshness*). A reserve hold is no reference.
    fn capture(&mut self, owner: &StreamOwner, key: VersionKey, log_key: LogKey, reserve: bool) {
        retained!(
            self,
            RetainedEffect::Captured {
                owner: EffectOwner::of(owner.id()),
                version: key.into(),
                key_hash: log_key.0,
            }
        );
        let _ = log_key;
        let table = table_mut(&mut self.table);
        let now_ms = table.order.stall_ms();
        let at = match table.listed.get(key.listing_key()) {
            Some(&found) => found,
            None => table.occupy(key),
        };
        let it = entry_mut(&mut table.entries, at);
        debug_assert_eq!(it.state, EntryState::Live, "a capture names a live version");
        it.fresh_ms = now_ms;
        it.holds += 1;
        let mut list = table.order.hold_list(owner);
        let record = HoldRecord { entry: at, next: list.head };
        let taken = match table.records.reserve() {
            SlabReserved::Slot(slot) => Some(slot.publish(record)),
            SlabReserved::Full | SlabReserved::Exhausted => None,
        };
        list.head = Some(taken.expect("a capture finds a free hold record"));
        list.count += 1;
        table.order.set_hold_list(owner, list);
        if reserve {
            table.order.set_reserve(owner.id());
        } else {
            self.references += 1;
        }
        self.holds_live += 1;
    }

    /// A stream's own step (ADR-0229 D9) in `store`, the store its step
    /// lends: it walks its owner's list and reads every hold's entry, ends
    /// `Released` on a lost source, and otherwise stamps each version it
    /// holds, Live or Held, with this pull. A source is lost when its
    /// bytes are freed (Gone) or when its entry carries another instance
    /// than the store's: a flush re-mints the instance and leaves a live
    /// version's entry listed under the old one (every read hold on the
    /// store is dead from that step), one compare a hold.
    pub(crate) fn pull(&mut self, owner: &StreamOwner, store: StoreKey, step: OwnStep) -> Pulled {
        let table = table_mut(&mut self.table);
        if table.order.mark(owner) != OwnerMark::None {
            return Pulled::Released;
        }
        let head = table.order.hold_list(owner).head;
        // The plant: the entry's state read alone, so a hold on a flushed
        // store's live version reads on in the new arena and never learns
        // `Released`.
        let instance_read = !cfg!(inf_canary_reply_flush_keeps_holds);
        let mut at = head;
        while let Some(here) = at {
            let HoldRecord { entry: named, next } = hold_record(&table.records, here);
            at = next;
            let lost = match table.entries.get(named) {
                Lookup::Live(it) => {
                    debug_assert_eq!(it.key.store, store.store, "a stream holds its store's");
                    it.state == EntryState::Gone
                        || (instance_read && it.key.instance != store.instance)
                }
                Lookup::Stale | Lookup::Vacant => true,
            };
            if lost {
                return Pulled::Released;
            }
        }
        // A served `Next`: the `Asked` count comes off, each entry is
        // stamped, and a read relinks at the order's tail, stamped.
        let at = owner.id();
        if table.order.is_asked(owner) {
            table.count_asked(at, false);
        }
        let now_ms = table.order.stall_ms();
        // The plant: a Keep stamps its stream and not the entries it holds.
        if step == OwnStep::Next || !cfg!(inf_canary_reply_keep_skips_entries) {
            table.for_each_entry(at, |table, entry| table.stamp(entry, now_ms));
        }
        if table.order.is_read(owner) {
            table.order.served(owner);
        }
        retained!(self, RetainedEffect::Pulled { owner: EffectOwner::of(owner.id()) });
        Pulled::Sources
    }

    /// A version's charge: the bytes its free releases, at least the least
    /// charge (ADR-0229 D9).
    fn charge(bytes: u64) -> u64 {
        // The plant: a version charged its bytes alone, so the queue holds
        // more versions than the cap over the least charge, and one
        // retiring step frees past its bound.
        if cfg!(inf_canary_reply_charge_below_floor) {
            return bytes;
        }
        bytes.max(REPLY_RETAINED_CHARGE_BYTES_MIN)
    }

    /// A held retirement: the entry leaves the listing, is charged, and
    /// joins the Held order at its stamp, which the retirement keeps
    /// (ADR-0229 D9, *Freshness*).
    fn retire_held(&mut self, mark: HeldMark, body: Body, bytes: u64) -> u64 {
        // The plant: the source's bytes uncharged, the version charged the
        // least charge whatever its free releases.
        let bytes = if cfg!(inf_canary_reply_source_uncharged) { 0 } else { bytes };
        let charge = Self::charge(bytes);
        let seq = self.next_retire;
        self.next_retire += 1;
        let table = table_mut(&mut self.table);
        let now = table.order.stall_ms();
        table.live.unlink(&mut table.entries, mark.entry);
        let key = {
            let it = entry_mut(&mut table.entries, mark.entry);
            debug_assert_eq!(it.state, EntryState::Live);
            it.state = EntryState::Held;
            it.body = Some(body);
            it.charge_bytes = charge;
            it.retire_seq = seq;
            // The plant: a retirement stamps a shared version, so a version
            // its stalled holders share reads as fresh as the writer's step.
            if it.holds > 1 && cfg!(inf_canary_reply_stream_fresh_from_retirement) {
                it.fresh_ms = now;
            }
            it.key
        };
        let listed = table.listed.remove(key.listing_key());
        debug_assert_eq!(listed, Some(mark.entry), "a Live entry is listed under its key");
        table.held.insert_ordered(&mut table.entries, mark.entry);
        let versions = u64::from(table.held.len) + u64::from(table.queue.len);
        self.retained_charge_bytes += charge;
        self.retained_high_water_bytes =
            self.retained_high_water_bytes.max(self.retained_charge_bytes);
        debug_assert!(
            versions <= self.retained_cap_bytes / REPLY_RETAINED_CHARGE_BYTES_MIN + 1,
            "retained versions past the cap over the least charge",
        );
        charge
    }

    /// The cap rule's next victim (ADR-0229 D9): the cell's oldest Queued
    /// version, else its least fresh Held one, whichever store holds it,
    /// with that store.
    fn cap_victim(&self, lent: Lent) -> Option<(EntryId, Lent)> {
        let table = self.table.as_ref()?;
        // The plant: the order read over the lent store's versions alone.
        let own_only = cfg!(inf_canary_reply_cap_own_store_only);
        let in_order = |it: &Entry| !own_only || it.key.store == lent;
        // The plant: the queue skipped, so a Held version is revoked while
        // a Queued one waits.
        let queued = if cfg!(inf_canary_reply_cap_skips_queued) {
            None
        } else {
            table.queue.first(&table.entries, in_order)
        };
        let at = queued.or_else(|| table.held.first(&table.entries, in_order))?;
        Some((at, entry(&table.entries, at).key.store))
    }

    /// The oldest Queued version and its bytes, as its free releases them:
    /// a MAINTAIN turn's next.
    fn queue_head(&self) -> Option<(EntryId, u64)> {
        let table = self.table.as_ref()?;
        let at = table.queue.head?;
        Some((at, body_bytes(entry(&table.entries, at))))
    }

    /// Takes a retained version's bytes back: a Queued entry leaves; a Held
    /// one is revoked, Gone until its last hold returns, its holders
    /// visited by no one (ADR-0229 D9). Returns the key, the body to free
    /// where it lies, and the holds returned.
    fn take_retained(&mut self, at: EntryId) -> (VersionKey, Body, u32) {
        let table = table_mut(&mut self.table);
        let state = entry(&table.entries, at).state;
        match state {
            EntryState::Queued => table.queue.unlink(&mut table.entries, at),
            EntryState::Held => table.held.unlink(&mut table.entries, at),
            EntryState::Live | EntryState::Gone => debug_assert!(false, "only a retained one"),
        }
        let (key, body, charge, holds) = {
            let it = entry_mut(&mut table.entries, at);
            it.state = EntryState::Gone;
            let body = it.body.take().expect("a retained version keeps its body");
            (it.key, body, it.charge_bytes, it.holds)
        };
        let mut returned = 0;
        if let Body::Own(owner) = body {
            // Own bytes are no hold: the entry is free in this step and the
            // stream reads the mark at its own next step (ADR-0229 D9 rule
            // 3). The plant keeps the entry until that step.
            debug_assert_eq!(holds, 0, "own bytes are no hold");
            retained!(
                self,
                RetainedEffect::Freed {
                    body: FreedBody::Own(EffectOwner::of(owner)),
                    at: key.instance.get(),
                }
            );
            table.order.set_mark(owner, OwnerMark::OwnLost);
            if cfg!(inf_canary_reply_own_bytes_entry_kept) {
                entry_mut(&mut table.entries, at).body = Some(body);
            } else {
                table.order.set_own(owner, None);
                table.vacate(at);
            }
        } else if holds == 0 {
            table.vacate(at);
        } else if cfg!(inf_canary_reply_eager_revoke) {
            // The plant: a revocation that visits its holders and returns
            // their holds in the writer's step.
            returned = self.return_holders(at);
        }
        self.retained_charge_bytes -= charge;
        self.holds_live -= returned;
        (key, body, returned)
    }

    /// The `eager_revoke` plant's visit: each owner on the stale order whose
    /// list names `at` is marked `Revoked` and returns every hold through
    /// the one return path, `Returned` logged, as a reference cap's victim
    /// does; the holds settled. The revoked entry leaves with its last hold.
    fn return_holders(&mut self, at: EntryId) -> u32 {
        let mut settled = 0;
        let mut here = table_mut(&mut self.table).order.head();
        while let Some(owner_at) = here {
            let table = table_mut(&mut self.table);
            here = table.order.next(owner_at);
            if !table.lists_entry(owner_at, at) {
                continue;
            }
            table.order.set_mark(owner_at, OwnerMark::Revoked);
            let owner = StaleOrder::handle(owner_at);
            #[cfg(feature = "test-support")]
            self.push_returns(&owner);
            let table = table_mut(&mut self.table);
            self.references -= table.order.references_at(owner_at);
            settled += table.return_holds(&owner);
        }
        settled
    }

    /// Whether a live, Held or Queued entry is of `store`'s instance: the
    /// versions whose bytes the store's arenas still hold. A live entry a
    /// flush left under the old instance names none of them.
    fn names_store(&self, store: StoreKey) -> bool {
        let Some(table) = &self.table else {
            return false;
        };
        let of_store = |it: &Entry| it.key.instance == store.instance;
        [table.live, table.held, table.queue]
            .iter()
            .any(|thread| thread.first(&table.entries, of_store).is_some())
    }
}

/// A MAINTAIN turn's count without the feature: the const, so the shipped
/// loop reads what it read before.
#[cfg(not(feature = "test-support"))]
impl CellHolds {
    #[inline]
    fn releases_per_turn(&self) -> u64 {
        REPLY_RELEASES_PER_TURN as u64
    }
}

/// The harness's half of the retained account (ADR-0229 A2): the log
/// armed, drained and read, and the test's cap and turn.
#[cfg(feature = "test-support")]
impl CellHolds {
    fn releases_per_turn(&self) -> u64 {
        self.releases_per_turn
    }

    /// The `Returned` of each hold record `owner`'s list walks, before the
    /// table returns them: the table cannot reach the log.
    fn push_returns(&mut self, owner: &StreamOwner) {
        if !self.effects.armed() {
            return;
        }
        let table = table_mut(&mut self.table);
        let mut at = table.order.hold_list(owner).head;
        while let Some(here) = at {
            let HoldRecord { entry: named, next } = hold_record(&table.records, here);
            at = next;
            if let Lookup::Live(it) = table.entries.get(named) {
                let version = it.key.into();
                self.effects
                    .push(RetainedEffect::Returned { owner: EffectOwner::of(owner.id()), version });
            }
        }
    }

    /// Arms the log at `bound` effects a step, in the scenario that reads it.
    pub fn arm_retained(&mut self, bound: usize) {
        // R, the cap over the least charge, and the one a step retires.
        let r = self.retained_cap_bytes / REPLY_RETAINED_CHARGE_BYTES_MIN + 1;
        let queue = usize::try_from(r).unwrap_or(0);
        self.effects.arm(bound, queue);
    }

    /// The drain: the step's batch and the read, handed to `seen`
    /// when the batch holds an effect or `always`; then the log is empty.
    /// `counts` is the keyspace's fold, `(evicted, expired)`.
    pub fn drain_retained(
        &mut self,
        now_ms: u64,
        counts: (u64, u64),
        always: bool,
        seen: impl FnOnce(&[RetainedEffect], &RetainedRead),
    ) {
        if !self.effects.armed() || (!always && self.effects.batch().is_empty()) {
            return;
        }
        self.fill_read(now_ms, counts);
        seen(self.effects.batch(), &self.effects.read);
        self.effects.clear();
    }

    /// The read between iterations (`reply_retained_for_sim`).
    pub fn retained_read(&mut self, now_ms: u64, counts: (u64, u64)) -> &RetainedRead {
        self.fill_read(now_ms, counts);
        &self.effects.read
    }

    /// Whether a release turn has anything to free: its drain hands a
    /// batch whenever the queue was not empty at its start (A2 rule 4).
    #[must_use]
    pub fn retained_queued(&self) -> bool {
        self.retained_versions().1 > 0
    }

    fn fill_read(&mut self, now_ms: u64, (evicted, expired): (u64, u64)) {
        let (held, queued) = self.retained_versions();
        let log_high_water = self.effects.high_water() as u64;
        let read = &mut self.effects.read;
        read.charge_bytes = self.retained_charge_bytes;
        read.high_water_bytes = self.retained_high_water_bytes;
        read.cap_bytes = self.retained_cap_bytes;
        read.references = self.references;
        read.holds_live = self.holds_live;
        read.held = held;
        read.queued = queued;
        read.stall_ms = self.table.as_ref().map_or(0, |table| table.order.stall_ms());
        read.releases_per_turn = u32::try_from(self.releases_per_turn).unwrap_or(u32::MAX);
        read.evicted_keys = evicted;
        read.expired_keys = expired;
        read.log_high_water = log_high_water;
        read.now_ms = now_ms;
        read.queue.clear();
        let Some(table) = &self.table else { return };
        let mut at = table.queue.head;
        while let Some(here) = at {
            let it = entry(&table.entries, here);
            read.queue.push(match it.body {
                Some(Body::Own(owner)) => FreedBody::Own(EffectOwner::of(owner)),
                _ => FreedBody::Version(it.key.into()),
            });
            at = it.next;
        }
    }

    /// The account empty: no Held, Queued or own entry, charge zero.
    fn retained_empty(&self) -> bool {
        self.retained_charge_bytes == 0 && self.retained_versions() == (0, 0)
    }

    /// The test's cap: only on an empty account, at least the
    /// least charge. The table stays as built.
    pub fn set_retained_cap_for_sim(&mut self, bytes: u64) {
        assert!(self.retained_empty(), "the retained cap moves on an empty account alone");
        assert!(bytes >= REPLY_RETAINED_CHARGE_BYTES_MIN, "a retained cap below the least charge");
        self.retained_cap_bytes = bytes;
    }

    /// The test's turn count: 1 to the const, on an empty
    /// account.
    pub fn set_reply_turn_for_sim(&mut self, versions: u64) {
        assert!(self.retained_empty(), "the turn's count moves on an empty account alone");
        assert!(
            (1..=REPLY_RELEASES_PER_TURN as u64).contains(&versions),
            "a turn's count outside 1 to REPLY_RELEASES_PER_TURN",
        );
        self.releases_per_turn = versions;
    }
}

#[cfg(feature = "test-support")]
impl CellLend<'_> {
    pub(crate) fn retained_log(&mut self) -> &mut effects::EffectLog {
        &mut self.holds.effects
    }
}

impl HoldTable {
    /// The table for a retained cap of `retained_cap_bytes` and the
    /// server's `limits`, each container built whole by steps.
    fn new(
        retained_cap_bytes: u64,
        limits: StreamLimits,
        census: &Rc<CapCensus>,
    ) -> Result<HoldTable, CapError> {
        let [entries_cap, listing_cap, records_cap] =
            reply_hold_caps(retained_cap_bytes, limits.streams_max)?;
        let entries = build_slab(entries_cap, census)?;
        let listed = match build_listing(listing_cap, census) {
            Ok(listed) => listed,
            Err(refused) => {
                retire_slab(entries);
                return Err(refused);
            }
        };
        let built = build_slab(records_cap, census).and_then(|records| {
            match StaleOrder::new(limits, census) {
                Ok(order) => Ok((records, order)),
                Err(refused) => {
                    retire_slab(records);
                    Err(refused)
                }
            }
        });
        let (records, order) = match built {
            Ok(built) => built,
            Err(refused) => {
                retire_listing(listed);
                retire_slab(entries);
                return Err(refused);
            }
        };
        Ok(HoldTable {
            entries,
            listed,
            records,
            live: Thread::default(),
            held: Thread::default(),
            queue: Thread::default(),
            order,
        })
    }

    /// A Live entry for `key`, listed and on the live thread.
    fn occupy(&mut self, key: VersionKey) -> EntryId {
        let fresh = Entry {
            key,
            holds: 0,
            asked: 0,
            state: EntryState::Live,
            body: None,
            charge_bytes: 0,
            fresh_ms: 0,
            retire_seq: 0,
            prev: None,
            next: None,
        };
        let at = match self.entries.reserve() {
            SlabReserved::Slot(slot) => Some(slot.publish(fresh)),
            SlabReserved::Full | SlabReserved::Exhausted => None,
        };
        let at = at.expect("a capture finds a free hold entry");
        match self.listed.admit(key.listing_key()) {
            Admission::Vacant(slot) => slot.publish(at),
            Admission::Occupied(_) | Admission::Full => {
                debug_assert!(false, "a new entry's key is unlisted and the listing has room");
            }
        }
        self.live.push_back(&mut self.entries, at);
        at
    }

    /// A served step's stamp on a version it holds: a Held one moves in the
    /// Held order; a Live one is stamped in place.
    fn stamp(&mut self, at: EntryId, now_ms: u64) {
        let it = entry_mut(&mut self.entries, at);
        match it.state {
            EntryState::Held => {
                it.fresh_ms = now_ms;
                self.held.unlink(&mut self.entries, at);
                self.held.insert_ordered(&mut self.entries, at);
            }
            // The plant: a pull stamps a live version it holds alone, so a
            // shared one stays at its last capture, however recently another
            // holder pulled it.
            EntryState::Live
                if it.holds > 1 && cfg!(inf_canary_reply_stream_shared_starts_stale) => {}
            EntryState::Live => it.fresh_ms = now_ms,
            EntryState::Queued | EntryState::Gone => {}
        }
    }

    /// Whether a hold on the record at `owner`'s list names `named`.
    fn lists_entry(&self, owner: OwnerId, named: EntryId) -> bool {
        let mut at = self.order.hold_list_at(owner).head;
        while let Some(here) = at {
            let record = hold_record(&self.records, here);
            if record.entry == named {
                return true;
            }
            at = record.next;
        }
        false
    }

    /// Calls `visit` on each entry the record at `owner` names: its holds'
    /// and its own bytes', at most 1,025.
    fn for_each_entry(&mut self, owner: OwnerId, mut visit: impl FnMut(&mut Self, EntryId)) {
        let mut at = self.order.hold_list_at(owner).head;
        while let Some(here) = at {
            let HoldRecord { entry: named, next } = hold_record(&self.records, here);
            at = next;
            visit(self, named);
        }
        if let Some(own) = self.order.own(owner) {
            visit(self, own);
        }
    }

    /// The `Asked` count of each entry the record at `owner` names, up by
    /// one a hold at FABRIC-IN's mark, down at the serve or the end: a key
    /// named twice is held twice, so counted twice (ADR-0229 D9).
    fn count_asked(&mut self, owner: OwnerId, up: bool) {
        // The plant: the mark and the serve count an entry once however
        // many holds name it, so a key named twice drifts.
        let by_entry = cfg!(inf_canary_reply_stream_mark_by_entry);
        let mut seen: Option<EntryId> = None;
        self.for_each_entry(owner, |table, at| {
            if by_entry && seen == Some(at) {
                return;
            }
            seen = Some(at);
            let it = entry_mut(&mut table.entries, at);
            if up {
                it.asked += 1;
            } else {
                debug_assert!(it.asked > 0, "a serve or an end uncounts a mark it made");
                it.asked = it.asked.saturating_sub(1);
            }
        });
    }

    /// Returns every hold on `owner`'s list, each record freed in this step,
    /// and empties the list: the holds settled, for the cell's live count.
    fn return_holds(&mut self, owner: &StreamOwner) -> u32 {
        let list = self.order.hold_list(owner);
        let mut at = list.head;
        let (mut walked, mut settled) = (0, 0);
        while let Some(here) = at {
            let taken = match self.records.take(here) {
                Taken::Value(record) => Some(record),
                Taken::Stale | Taken::Vacant => None,
            };
            let HoldRecord { entry: named, next } =
                taken.expect("an owner's list names a live hold record");
            at = next;
            walked += 1;
            settled += u32::from(self.return_entry(named));
        }
        debug_assert_eq!(walked, list.count, "an owner's list holds its count");
        self.order.set_hold_list(owner, HoldList::default());
        settled
    }

    /// One hold of `at` returns: a Held version left with none becomes
    /// Queued, a gone one's entry leaves, a live one leaves the listing.
    /// `false` for an entry the table already took back (a revocation that
    /// returned its holds): nothing settles twice.
    fn return_entry(&mut self, at: EntryId) -> bool {
        let (left, state) = match self.entries.get_mut(at) {
            LookupMut::Live(it) => {
                it.holds -= 1;
                (it.holds, it.state)
            }
            LookupMut::Stale | LookupMut::Vacant => return false,
        };
        if left > 0 {
            return true;
        }
        match state {
            EntryState::Live => {
                self.live.unlink(&mut self.entries, at);
                let key = entry(&self.entries, at).key;
                let listed = self.listed.remove(key.listing_key());
                debug_assert_eq!(listed, Some(at), "a Live entry is listed under its key");
                self.vacate(at);
            }
            EntryState::Held => {
                self.held.unlink(&mut self.entries, at);
                entry_mut(&mut self.entries, at).state = EntryState::Queued;
                self.queue.push_back(&mut self.entries, at);
            }
            EntryState::Gone => self.vacate(at),
            EntryState::Queued => debug_assert!(false, "a Queued version has no hold"),
        }
        true
    }

    /// Frees a slot no hold names and no thread holds: its generation
    /// moves, so a handle to it is stale.
    fn vacate(&mut self, at: EntryId) {
        let taken = self.entries.take(at);
        debug_assert!(matches!(taken, Taken::Value(_)), "a vacated entry is live");
    }

    /// The thread an entry in `state` is on; a Gone entry is on none.
    fn thread(&self, state: EntryState) -> Thread {
        match state {
            EntryState::Live => self.live,
            EntryState::Held => self.held,
            EntryState::Queued => self.queue,
            EntryState::Gone => Thread::default(),
        }
    }
}

/// A capped slab of the table, built whole by steps: one chunk or directory
/// a step.
fn build_slab<T>(
    cap: Cap,
    census: &Rc<CapCensus>,
) -> Result<CappedSlab<T, u32, WrapWithProof>, CapError> {
    let mut builder = CappedSlab::builder(cap, census)?;
    loop {
        builder = match builder.step() {
            SlabBuilt::More(next) => next,
            SlabBuilt::Live(slab) => return Ok(slab),
            SlabBuilt::Refused(mut retiring, refused) => loop {
                retiring = match retiring.step() {
                    SlabRetired::More(next) => next,
                    SlabRetired::Done => return Err(refused),
                };
            },
        };
    }
}

/// The listing, built whole by steps.
fn build_listing(cap: Cap, census: &Rc<CapCensus>) -> Result<Listing, CapError> {
    let mut builder = Listing::builder(cap, census)?;
    loop {
        builder = match builder.step() {
            MapBuilt::More(next) => next,
            MapBuilt::Live(listed) => return Ok(listed),
            MapBuilt::Refused(mut retiring, refused) => loop {
                retiring = match retiring.step() {
                    MapRetired::More(next) => next,
                    MapRetired::Done => return Err(refused),
                };
            },
        };
    }
}

/// A built listing retired by steps, when a later build is refused.
fn retire_listing(listed: Listing) {
    let mut retiring = listed.retire();
    loop {
        retiring = match retiring.step() {
            MapRetired::More(next) => next,
            MapRetired::Done => return,
        };
    }
}

/// A built slab of the table retired by steps, when a later build is
/// refused.
fn retire_slab<T>(slab: CappedSlab<T, u32, WrapWithProof>) {
    let mut retiring = slab.retire();
    loop {
        retiring = match retiring.step() {
            SlabRetired::More(next) => next,
            SlabRetired::Done => return,
        };
    }
}

/// The lent store's two arenas and its identity: where a version of the
/// lent store is freed.
pub(crate) struct Own<'a> {
    pub(crate) records: &'a mut HeldArena,
    pub(crate) docs: &'a mut DocStore,
    pub(crate) key: StoreKey,
}

/// The cell's stores other than the lent one, split around it. Reachable
/// only to free a retained version where it lies (ADR-0224 D1).
pub struct OtherArenas<'a> {
    /// The numbered databases before and after the lent one.
    dbs: [&'a mut [Option<Box<CellStore>>]; 2],
    /// The named stores before and after the lent one, in id order.
    named: [&'a mut [NamedStore]; 2],
}

impl OtherArenas<'_> {
    /// The other store `store` names, found by id: a database by its index,
    /// a named store by binary search.
    fn find(&mut self, store: Lent) -> Option<&mut CellStore> {
        match store {
            Lent::Db(db) => {
                let [before, after] = &mut self.dbs;
                let found = if db < before.len() {
                    before.get_mut(db)
                } else {
                    after.get_mut(db.checked_sub(before.len() + 1)?)
                };
                found?.as_deref_mut()
            }
            // The plant: a named store taken by its position, not found by
            // its id.
            Lent::Named(_) if cfg!(inf_canary_reply_victim_store_by_position) => {
                self.named.iter_mut().find_map(|side| Some(side.first_mut()?.store.as_mut()))
            }
            Lent::Named(id) => self.named.iter_mut().find_map(|side| {
                let at = side.binary_search_by_key(&id.0, |entry| entry.id.0).ok()?;
                Some(side[at].store.as_mut())
            }),
            Lent::Cell => None,
        }
    }
}

/// The cell's half of a lend: its hold table and its other stores.
pub struct CellLend<'a> {
    lent: Lent,
    holds: &'a mut CellHolds,
    others: OtherArenas<'a>,
}

impl CellLend<'_> {
    /// The cell's hold table.
    #[must_use]
    pub fn holds(&self) -> &CellHolds {
        self.holds
    }

    /// The cell's hold table, for a stream's capture, pull and return.
    pub fn holds_mut(&mut self) -> &mut CellHolds {
        self.holds
    }

    /// How many of the cell's stores other than the lent one are
    /// materialized: the stores a retained free may reach.
    #[must_use]
    pub fn other_stores(&self) -> usize {
        let dbs = self.others.dbs.iter().flat_map(|side| side.iter()).flatten().count();
        dbs + self.others.named.iter().map(|side| side.len()).sum::<usize>()
    }

    /// An in-place rewrite through `unheld` of `key`'s record or body
    /// committed, its body now `bytes()` long: the act's one `Edited` (I35),
    /// whatever lane wrote. The key is a parameter so no lane logs an edit
    /// the port cannot pair with its document's other version. `bytes` is
    /// read only when the log is armed.
    #[cfg_attr(
        not(feature = "test-support"),
        expect(unused_variables, reason = "the key and the bytes are the log's alone")
    )]
    pub(crate) fn edited(&mut self, unheld: &Unheld, key: LogKey, bytes: impl FnOnce() -> u64) {
        retained!(
            self.holds,
            RetainedEffect::Edited { version: unheld.key.into(), bytes: bytes(), key_hash: key.0 }
        );
        unheld.restored();
    }

    /// Retires a record extent (ADR-0229 D9): unheld, freed inline; held,
    /// kept at its address, charged, out of its store's report, and the cap
    /// rule runs.
    pub(crate) fn retire_record(
        &mut self,
        own: &mut Own<'_>,
        (addr, len): (ArenaAddr, usize),
        answer: Answer,
    ) {
        retained!(
            self.holds,
            RetainedEffect::Retired {
                version: own.key.version(ArenaKind::Record, addr.to_raw()).into(),
                bytes: len as u64,
                held: matches!(answer, Answer::Held(_)),
                cause: self.holds.effects.cause,
                key_hash: self.holds.effects.key_hash,
            }
        );
        match answer {
            Answer::Unheld(unheld) => {
                debug_assert_eq!(
                    unheld.key.addr,
                    addr.to_raw(),
                    "the answer names another version"
                );
                retained!(
                    self.holds,
                    RetainedEffect::Freed {
                        body: FreedBody::Version(unheld.key.into()),
                        at: own.key.instance.get(),
                    }
                );
                own.records.free(unheld, len);
            }
            Answer::Held(mark) => {
                own.records.retained.live_bytes += len as u64;
                own.records.retained.allocs += 1;
                let charge = self.holds.retire_held(mark, Body::Record { addr, len }, len as u64);
                self.after_held_retirement(own, charge);
            }
        }
    }

    /// Retires the document payload of the record at `record`: a blob or a
    /// tree takes the answer for its body's key ([`body_key`]); an inline
    /// body lies in its record, retired with it, so only the domain's
    /// counters move.
    pub(crate) fn retire_payload(
        &mut self,
        own: &mut Own<'_>,
        record: ArenaAddr,
        payload: DocPayload,
    ) {
        let (arena, addr) = body_key(record, payload);
        if arena == ArenaKind::Record {
            own.docs.release_logical(payload);
            return;
        }
        let version = own.key.version(arena, addr);
        match self.holds.answer(version) {
            Answer::Unheld(unheld) => {
                retained!(
                    self.holds,
                    RetainedEffect::Retired {
                        version: unheld.key.into(),
                        bytes: payload_bytes(payload),
                        held: false,
                        cause: self.holds.effects.cause,
                        key_hash: self.holds.effects.key_hash,
                    }
                );
                retained!(
                    self.holds,
                    RetainedEffect::Freed {
                        body: FreedBody::Version(unheld.key.into()),
                        at: own.key.instance.get(),
                    }
                );
                own.docs.release(payload, unheld);
            }
            Answer::Held(mark) => {
                let bytes = own.docs.retain(payload);
                // The plant (I35): the held payload's act left out of the log.
                #[cfg(not(inf_canary_reply_effect_log_drops))]
                retained!(
                    self.holds,
                    RetainedEffect::Retired {
                        version: version.into(),
                        bytes,
                        held: true,
                        cause: self.holds.effects.cause,
                        key_hash: self.holds.effects.key_hash,
                    }
                );
                let charge = self.holds.retire_held(mark, Body::Doc(payload), bytes);
                self.after_held_retirement(own, charge);
            }
        }
    }

    /// A held retirement's cap rule, in its step (ADR-0229 D9): while
    /// the account is over its cap, the cell's oldest Queued version is
    /// freed, else its least fresh Held one revoked, each where it lies. So
    /// a multi-key step passes the cap by at most the version it retires,
    /// and ends each key at or under it.
    fn after_held_retirement(&mut self, own: &mut Own<'_>, charge_bytes: u64) {
        // The plant: a multi-key DEL's retirements leave the rule to one run
        // after its last key, so the step passes the cap by every key's.
        #[cfg(inf_canary_reply_del_cap_once)]
        if self.holds.cap_deferred {
            return;
        }
        let mut work = StepWork { charge_bytes, ..StepWork::default() };
        while self.holds.retained_charge_bytes > self.holds.retained_cap_bytes {
            let Some((at, store)) = self.holds.cap_victim(self.lent) else {
                debug_assert!(false, "an account over its cap has a victim");
                break;
            };
            // The plant: a victim in another store left for that store's
            // next step, so the account ends this step over its cap.
            if cfg!(inf_canary_reply_cap_other_store_later) && store != self.lent {
                break;
            }
            if !self.holds.retained_stalled(at) {
                self.holds.counts.retained_live_revokes += 1;
            }
            let (key, body, returned) = self.holds.take_retained(at);
            self.free_where_it_lies(Some(&mut *own), key, body);
            work.versions_freed += 1;
            work.holds_returned += returned;
        }
        debug_assert!(
            self.holds.retained_charge_bytes <= self.holds.retained_cap_bytes,
            "a retiring step ends with the retained account at most its cap",
        );
        self.holds.last_retirement = work;
    }

    /// A MAINTAIN turn (ADR-0229 D9): Queued versions freed oldest first,
    /// each where it lies, at least one, then until
    /// `REPLY_RELEASES_PER_TURN` versions or one maximum value's bytes.
    pub(crate) fn release_turn(&mut self) -> TurnWork {
        let mut work = TurnWork::default();
        while let Some((at, bytes)) = self.holds.queue_head() {
            let versions = u64::from(work.versions_freed);
            if versions > 0
                && (versions >= self.holds.releases_per_turn()
                    || work.bytes_freed >= crate::record::MAX_VAL_LEN as u64)
            {
                break;
            }
            let (key, body, _) = self.holds.take_retained(at);
            self.free_where_it_lies(None, key, body);
            work.versions_freed += 1;
            work.bytes_freed += bytes;
        }
        work
    }

    /// The retained free of `body` where it lies: in the lent store, or in
    /// the other store its key names, found by id. Its instance is asserted
    /// there (a free in another instance frees another version's bytes),
    /// and it moves no store's report (ADR-0229 OD-13).
    fn free_where_it_lies(&mut self, own: Option<&mut Own<'_>>, key: VersionKey, body: Body) {
        // Own bytes are the stream's buffer: no arena holds them.
        if let Body::Own(_) = body {
            return;
        }
        if let Some(own) = own.filter(|own| own.key.store == key.store) {
            retained!(
                self.holds,
                RetainedEffect::Freed {
                    body: FreedBody::Version(key.into()),
                    at: own.key.instance.get(),
                }
            );
            assert_eq!(own.key.instance, key.instance, "a retained free in another store instance");
            free_body(own.records, own.docs, body);
            return;
        }
        let store =
            self.others.find(key.store).expect("a retained version's store is materialized");
        retained!(
            self.holds,
            RetainedEffect::Freed {
                body: FreedBody::Version(key.into()),
                at: store.instance().get(),
            }
        );
        assert_eq!(store.instance(), key.instance, "a retained free in another store instance");
        let used = store.used_bytes();
        let CellStore { arena, docs, .. } = &mut *store;
        free_body(arena, docs, body);
        debug_assert_eq!(store.used_bytes(), used, "a retained free moved its store's report");
    }

    /// Unlinks and uncharges the lent store's retained entries before its
    /// arenas are reset or dropped (ADR-0224 D2, ADR-0229 D9): a Held
    /// version leaves with the arena, Gone while a hold names it, and a
    /// Queued one is free. A live version is not visited: it stays listed
    /// under the instance it was captured in, which no later key of the
    /// store carries, and its holders learn by that instance at their own
    /// pull. So the walk is the Held order and the queue, at most the cap
    /// over the least charge.
    fn unlink_store(&mut self, store: &mut CellStore) {
        let instance = store.instance();
        retained!(
            self.holds,
            RetainedEffect::StoreDropped { store: self.lent, instance: instance.get() }
        );
        let lent = self.lent;
        let CellHolds { table, retained_charge_bytes, .. } = &mut *self.holds;
        let Some(table) = table else {
            return;
        };
        for state in [EntryState::Held, EntryState::Queued] {
            // One pass from the head: the next link is read before an entry
            // of the store leaves its thread.
            let mut at = table.thread(state).head;
            while let Some(here) = at {
                let (next, of_store) = {
                    let it = entry(&table.entries, here);
                    (it.next, it.key.store == lent)
                };
                at = next;
                if !of_store {
                    continue;
                }
                debug_assert_eq!(entry(&table.entries, here).key.instance, instance);
                let HoldTable { entries, held, queue, .. } = &mut *table;
                match state {
                    EntryState::Held => held.unlink(entries, here),
                    EntryState::Queued => queue.unlink(entries, here),
                    EntryState::Live | EntryState::Gone => {
                        debug_assert!(false, "the walk reads the retained threads alone");
                    }
                }
                let it = entry_mut(&mut table.entries, here);
                it.state = EntryState::Gone;
                let (body, charge, left) = (it.body.take(), it.charge_bytes, it.holds);
                let body = body.expect("a retained version keeps its body");
                // An own-bytes entry is free in the flush's step and its
                // record marked, as the cap's revocation does (ADR-0229 D9).
                if let Body::Own(owner) = body {
                    table.order.set_own(owner, None);
                    table.order.set_mark(owner, OwnerMark::OwnLost);
                }
                unretain(store, body);
                *retained_charge_bytes -= charge;
                if left == 0 {
                    table.vacate(here);
                }
            }
        }
    }

    /// A flush: the store's retained entries unlinked and uncharged, then
    /// its arenas replaced whole under a new instance (ADR-0229 D9); the
    /// document lineage survives it (ADR-0043 D6).
    pub(crate) fn reset_store(&mut self, store: &mut CellStore) {
        self.unlink_store(store);
        store.arena = HeldArena::new(store.cfg.arena, ArenaKind::Record);
        reset_docs(&mut store.docs, &store.cfg);
    }

    /// A namespace drop or the boot re-seed: the store's retained entries
    /// unlinked and uncharged, then the store dropped.
    pub(crate) fn drop_store(&mut self, mut store: Box<CellStore>) {
        self.unlink_store(&mut store);
        drop(store);
    }
}

/// A retained version's bytes, as its free releases them.
fn body_bytes(it: &Entry) -> u64 {
    match it.body {
        Some(Body::Record { len, .. }) => len as u64,
        Some(Body::Doc(payload)) => payload_bytes(payload),
        Some(Body::Own(_)) | None => 0,
    }
}

impl CellStore {
    /// A store around a fresh record table, its two arenas built here, the
    /// one place an arena is made (ADR-0224 D2).
    pub(super) fn assemble(cfg: StoreConfig, index: RecordIndex, evict: EvictState) -> CellStore {
        CellStore {
            arena: HeldArena::new(cfg.arena, ArenaKind::Record),
            index,
            stats: StoreStats::default(),
            evict,
            docs: new_docs(&cfg),
            idx: crate::index_maint::CellIndexes::new(&cfg),
            cfg,
        }
    }
}

/// A store's fields leave it only together: a `Drop` type moves no field
/// out, so a fresh store cannot hand its arena to a live one, whose arena a
/// flush replaces only through [`CellLend::reset_store`] (ADR-0224 D2).
impl Drop for CellStore {
    fn drop(&mut self) {}
}

#[cfg(feature = "doc")]
fn new_docs(cfg: &StoreConfig) -> DocStore {
    DocStore::new(HeldArena::new(cfg.doc_arena, ArenaKind::Doc))
}

#[cfg(not(feature = "doc"))]
fn new_docs(cfg: &StoreConfig) -> DocStore {
    DocStore::new(cfg)
}

#[cfg(feature = "doc")]
fn reset_docs(docs: &mut DocStore, cfg: &StoreConfig) {
    docs.reset(HeldArena::new(cfg.doc_arena, ArenaKind::Doc));
}

/// A fieldless document store has nothing a flush replaces.
#[cfg(not(feature = "doc"))]
fn reset_docs(_docs: &mut DocStore, _cfg: &StoreConfig) {}

/// The retained free of a body where it lies.
fn free_body(records: &mut HeldArena, docs: &mut DocStore, body: Body) {
    match body {
        Body::Record { addr, len } => records.free_retained(addr, len),
        Body::Doc(payload) => docs.free_retained(payload),
        Body::Own(_) => {}
    }
}

/// A blob's or a tree's bytes, as its retained free releases them.
fn payload_bytes(payload: DocPayload) -> u64 {
    match payload {
        DocPayload::None => 0,
        #[cfg(feature = "doc")]
        DocPayload::Inline { .. } => 0,
        #[cfg(feature = "doc")]
        DocPayload::Blob { len, .. } => u64::from(len),
        #[cfg(feature = "doc")]
        DocPayload::Tree { mem, .. } => (mem.node_bytes + mem.slack_bytes) as u64,
    }
}

/// A body that leaves with its store's arena: its retained count falls,
/// and the arena takes its bytes.
fn unretain(store: &mut CellStore, body: Body) {
    match body {
        Body::Record { len, .. } => {
            store.arena.retained.live_bytes -= len as u64;
            store.arena.retained.allocs -= 1;
        }
        Body::Doc(payload) => store.docs.unretain(payload),
        Body::Own(_) => {}
    }
}

#[cfg(feature = "doc")]
impl DocStore {
    /// A held retirement of a blob or a tree: the document leaves the
    /// domain's live counts, and its bytes stay, kept by the arena's
    /// retained count, which the report subtracts. Returns the bytes its
    /// free will release.
    fn retain(&mut self, payload: DocPayload) -> u64 {
        let bytes = match payload {
            DocPayload::Blob { addr, len } => {
                let dict_len = crate::doc::dict_len_of(self.arena.bytes(addr, len as usize));
                crate::doc::shift(&mut self.domain.intern_bytes, dict_len as usize, 0);
                self.arena.retained.tape_bytes += u64::from(len);
                u64::from(len)
            }
            DocPayload::Tree { mem, .. } => {
                self.arena.retained.tree_bytes += mem.node_bytes as u64;
                self.arena.retained.slack_bytes += mem.slack_bytes as u64;
                (mem.node_bytes + mem.slack_bytes) as u64
            }
            DocPayload::None | DocPayload::Inline { .. } => {
                debug_assert!(false, "only a blob or a tree lies in the document arena");
                return 0;
            }
        };
        self.domain.docs_live -= 1;
        bytes
    }

    /// The retained free of a blob or a tree: the domain's field and the
    /// arena's retained count fall together, so the report does not move.
    fn free_retained(&mut self, payload: DocPayload) {
        self.unretain(payload);
        match payload {
            DocPayload::Blob { addr, len } => {
                crate::doc::shift(&mut self.domain.tape_bytes, len as usize, 0);
                self.arena.arena.free(addr, len as usize);
            }
            DocPayload::Tree { root, mem } => {
                crate::doc::shift(&mut self.domain.arena_bytes, mem.node_bytes, 0);
                crate::doc::shift(&mut self.domain.slack_bytes, mem.slack_bytes, 0);
                inf_doc::ArenaDoc::from_parts(root, mem).free(&mut self.arena.arena);
            }
            DocPayload::None | DocPayload::Inline { .. } => {}
        }
    }

    /// A kept blob or tree that leaves with its arena.
    fn unretain(&mut self, payload: DocPayload) {
        let kept = &mut self.arena.retained;
        match payload {
            DocPayload::Blob { len, .. } => kept.tape_bytes -= u64::from(len),
            DocPayload::Tree { mem, .. } => {
                kept.tree_bytes -= mem.node_bytes as u64;
                kept.slack_bytes -= mem.slack_bytes as u64;
            }
            DocPayload::None | DocPayload::Inline { .. } => {}
        }
    }
}

/// Without documents no body lies in a document arena.
#[cfg(not(feature = "doc"))]
impl DocStore {
    fn retain(&mut self, _payload: DocPayload) -> u64 {
        0
    }

    fn free_retained(&mut self, _payload: DocPayload) {}

    fn unretain(&mut self, _payload: DocPayload) {}
}

/// A store lent with its cell: the receiver of every mutation of a store
/// (ADR-0224 D2). Built only by `Keyspace::lend` and its two arms.
pub struct StoreMut<'a> {
    pub(crate) store: &'a mut CellStore,
    pub(crate) lend: CellLend<'a>,
}

impl Deref for StoreMut<'_> {
    type Target = CellStore;

    fn deref(&self) -> &CellStore {
        self.store
    }
}

impl<'a> StoreMut<'a> {
    /// The store's index attach block (ADR-0076 D1): its DDL sync points and
    /// brackets free, move or edit no stored body.
    #[cfg(feature = "doc")]
    pub(crate) fn idx_mut(&mut self) -> &mut crate::index_maint::CellIndexes {
        &mut self.store.idx
    }

    /// [`idx_mut`](Self::idx_mut) for the lend's whole life.
    #[cfg(feature = "doc")]
    pub(crate) fn into_idx_mut(self) -> &'a mut crate::index_maint::CellIndexes {
        &mut self.store.idx
    }

    /// The cell's half of this lend.
    #[must_use]
    pub fn cell(&self) -> &CellLend<'_> {
        &self.lend
    }

    /// The lent store's identity in its cell's hold table.
    pub(crate) fn store_key(&self) -> StoreKey {
        StoreKey { store: self.lend.lent, instance: self.store.instance() }
    }

    /// Whether the hold table names a version of this store's instance.
    pub(crate) fn names_own_versions(&self) -> bool {
        self.lend.holds.names_store(self.store_key())
    }

    /// A stream's step in this store: [`CellHolds::pull`] with the store's
    /// key, so a hold on a version of an earlier instance is lost.
    pub(crate) fn pull(&mut self, owner: &StreamOwner, step: OwnStep) -> Pulled {
        let store = self.store_key();
        self.lend.holds.pull(owner, store, step)
    }

    /// An open of a stream that reads this store, in its producer's
    /// Prepared: the capacity test, then its acts (ADR-0229 D9). `ended`
    /// hears of each stream a cap ended, its record free, so its producer
    /// frees the slot. An open admitted counts each of its bodies as what
    /// it was read for: the one place a streamed read is counted, and the
    /// one way to the [`StreamOwner`] its stream needs.
    ///
    /// # Errors
    /// The clause that refused it; nothing was taken, returned, ended or
    /// counted.
    pub fn open_stream(
        &mut self,
        ask: &OpenAsk<'_>,
        ended: &mut impl FnMut(Ended),
    ) -> Result<StreamOwner, Refused> {
        let key = self.store_key();
        let mut own = Own { records: &mut self.store.arena, docs: &mut self.store.docs, key };
        let owner = self.lend.open(&mut own, ask, ended)?;
        for open in ask.versions {
            debug_assert!(open.body.store == key, "an open's bodies are its own store's");
            match open.counted_as {
                CountedAs::KeyRead => self.count_served_read(open.hash, open.body.record),
                CountedAs::StatementRead => {}
            }
        }
        Ok(owner)
    }

    /// The live body of `key`'s value in this store at `now`, for an open's
    /// capture: its version is what the open's hold names, a tape's blob and
    /// not the record that names it, booked to `key` (ADR-0229 A2). `None`
    /// for a key absent or expired, which captures nothing. The lookup
    /// counts nothing and marks no access: the open that admits the body
    /// does, `counted_as` what it is read for, and a caller that opens
    /// nothing answers by a read that counts itself.
    pub fn open_body(&mut self, key: &[u8], now: Nanos, counted_as: CountedAs) -> Option<OpenBody> {
        let hash = self.hash_key(key);
        let (record, len) = self.find_unmarked(key, hash, now)?;
        let payload = crate::doc::payload_of(&self.store.arena, record, len);
        let body = LiveBody { store: self.store_key(), record, payload };
        Some(OpenBody { body, hash, counted_as, log_key: self.log_key(key) })
    }

    /// The key an open's `Captured` or an in-place rewrite's `Edited` books
    /// its version to (ADR-0229 A2), hashed only when the log is armed.
    #[cfg(feature = "test-support")]
    pub(crate) fn log_key(&mut self, key: &[u8]) -> LogKey {
        LogKey(if self.lend.retained_log().armed() { self.hash_key(key) } else { 0 })
    }

    #[cfg(not(feature = "test-support"))]
    pub(crate) fn log_key(&mut self, _: &[u8]) -> LogKey {
        LogKey
    }

    /// The hold table's answer for the record at `addr`.
    pub(crate) fn answer_record(&self, addr: ArenaAddr) -> Answer {
        self.lend.holds.answer(self.store_key().version(ArenaKind::Record, addr.to_raw()))
    }

    /// The hold table's answer for the body of the document record at
    /// `record`, whose payload is `payload`: its key is [`body_key`]'s.
    #[cfg(feature = "doc")]
    pub(crate) fn answer_body(&self, record: ArenaAddr, payload: DocPayload) -> Answer {
        let (arena, addr) = body_key(record, payload);
        self.lend.holds.answer(self.store_key().version(arena, addr))
    }

    /// Retires the lent store's record at `(addr, len)` with `answer`.
    pub(crate) fn retire_record(&mut self, record: (ArenaAddr, usize), answer: Answer) {
        let key = self.store_key();
        let mut own = Own { records: &mut self.store.arena, docs: &mut self.store.docs, key };
        self.lend.retire_record(&mut own, record, answer);
    }

    /// Retires the document payload of the lent store's record at `record`.
    pub(crate) fn retire_payload(&mut self, record: ArenaAddr, payload: DocPayload) {
        let key = self.store_key();
        let mut own = Own { records: &mut self.store.arena, docs: &mut self.store.docs, key };
        self.lend.retire_payload(&mut own, record, payload);
    }

    /// The plant's switch: `true` defers the cap rule; `false` ends the
    /// deferral and runs the rule once.
    #[cfg(inf_canary_reply_del_cap_once)]
    pub(crate) fn defer_cap_rule(&mut self, deferred: bool) {
        self.lend.holds.cap_deferred = deferred;
        if !deferred {
            let key = self.store_key();
            let mut own = Own { records: &mut self.store.arena, docs: &mut self.store.docs, key };
            self.lend.after_held_retirement(&mut own, 0);
        }
    }

    /// The cell's half of this lend, for a stream's capture, pull and
    /// return.
    pub fn cell_mut(&mut self) -> &mut CellLend<'a> {
        &mut self.lend
    }
}

/// One materialized named-namespace store with its per-namespace pressure
/// state (ADR-0068 D2 budget leg). Its store is reachable only through
/// [`NamedStore::store`] and a lend: no `&mut CellStore` leaves this module.
pub(crate) struct NamedStore {
    pub(crate) id: NsId,
    store: Box<CellStore>,
    /// This cell's share of the spec's `MAXMEMORY` (`maxmemory /
    /// budget_shares`, floored at 1 so a sub-cell-count budget stays a
    /// budget); 0 = no per-namespace budget (the inheritance leg).
    pub(crate) budget_share: u64,
    /// Cached `used > budget_share`: the same one-branch write-path pattern
    /// as the global `over_limit`, recomputed at the same touch points
    /// (`Keyspace::refresh_pressure`).
    pub(crate) over_limit: bool,
}

impl NamedStore {
    pub(crate) fn new(id: NsId, store: Box<CellStore>, budget_share: u64) -> NamedStore {
        NamedStore { id, store, budget_share, over_limit: false }
    }

    /// The store, to read.
    pub(crate) fn store(&self) -> &CellStore {
        &self.store
    }
}

/// The cell's two store containers (ADR-0224 D1): the numbered databases,
/// materialized on first touch, and the named stores, kept in id order so
/// a lend finds one by binary search and a victim's store by its id. Both
/// are private: a store is added by `materialize_db` or `insert_named`,
/// mutated only through a lend, and dropped only by `drop_named` or
/// `drop_all_named`, which unlink its retained versions first.
pub(crate) struct CellStores {
    dbs: [Option<Box<CellStore>>; crate::keyspace::DEFAULT_DBS],
    named: Vec<NamedStore>,
}

impl CellStores {
    pub(crate) fn new() -> Self {
        Self { dbs: Default::default(), named: Vec::new() }
    }

    /// Database `db`, when materialized.
    pub(crate) fn db(&self, db: usize) -> Option<&CellStore> {
        self.dbs.get(db).and_then(|store| store.as_deref())
    }

    /// The materialized databases, in index order.
    pub(crate) fn dbs(&self) -> impl Iterator<Item = (usize, &CellStore)> {
        let dbs = self.dbs.iter().enumerate();
        dbs.filter_map(|(db, store)| store.as_deref().map(|store| (db, store)))
    }

    /// The named stores, in id order.
    pub(crate) fn named(&self) -> &[NamedStore] {
        &self.named
    }

    /// The named stores' pressure fields, to write: a `NamedStore` lends no
    /// `&mut CellStore`, and a slice adds or drops none.
    pub(crate) fn named_mut(&mut self) -> &mut [NamedStore] {
        &mut self.named
    }

    /// Materializes database `db` with `store`.
    pub(crate) fn materialize_db(&mut self, db: usize, store: CellStore) {
        debug_assert!(self.dbs[db].is_none(), "database {db} materialized twice");
        self.dbs[db] = Some(Box::new(store));
    }

    /// Materializes a named store at `at`, its place in id order.
    pub(crate) fn insert_named(&mut self, at: usize, entry: NamedStore) {
        debug_assert_eq!(self.named_position(entry.id), Err(at), "a named store out of id order");
        self.named.insert(at, entry);
    }

    /// The position of named store `id`, or where it would be inserted.
    pub(crate) fn named_position(&self, id: NsId) -> Result<usize, usize> {
        self.named.binary_search_by_key(&id.0, |entry| entry.id.0)
    }

    /// The stores of the cell's rotation order (the eviction and expiry
    /// hands'): databases `0..DEFAULT_DBS`, then the named stores in id order.
    pub(crate) fn positions(&self) -> usize {
        self.dbs.len() + self.named.len()
    }

    /// The named namespace at rotation `position`, if it is one.
    pub(crate) fn named_at(&self, position: usize) -> Option<&NamedStore> {
        self.named.get(position.checked_sub(self.dbs.len())?)
    }

    /// Lend one materialized store with the cell (ADR-0224 D1). `None` when
    /// the store is not materialized.
    pub(crate) fn lend<'a>(
        &'a mut self,
        holds: &'a mut CellHolds,
        lent: Lent,
    ) -> Option<StoreMut<'a>> {
        match lent {
            Lent::Db(db) if db < self.dbs.len() => self.lend_position(holds, db),
            Lent::Db(_) | Lent::Cell => None,
            Lent::Named(id) => {
                let at = self.named_position(id).ok()?;
                self.lend_named(holds, at)
            }
        }
    }

    /// Lend the named store at `at`, its place in id order.
    pub(crate) fn lend_named<'a>(
        &'a mut self,
        holds: &'a mut CellHolds,
        at: usize,
    ) -> Option<StoreMut<'a>> {
        self.lend_position(holds, self.dbs.len() + at)
    }

    /// Lend the cell with no store: every store is another, reachable only
    /// to free a retained version where it lies (a MAINTAIN turn).
    pub(crate) fn lend_cell<'a>(&'a mut self, holds: &'a mut CellHolds) -> CellLend<'a> {
        let others =
            OtherArenas { dbs: [&mut self.dbs, &mut []], named: [&mut self.named, &mut []] };
        CellLend { lent: Lent::Cell, holds, others }
    }

    /// Lend the materialized store at rotation `position`: the one
    /// splitting body, no allocation and no runtime borrow check.
    pub(crate) fn lend_position<'a>(
        &'a mut self,
        holds: &'a mut CellHolds,
        position: usize,
    ) -> Option<StoreMut<'a>> {
        let dbs_len = self.dbs.len();
        if let Some(at) = position.checked_sub(dbs_len) {
            let (before, rest) = self.named.split_at_mut_checked(at)?;
            let (this, after) = rest.split_first_mut()?;
            let lent = Lent::Named(this.id);
            let others = OtherArenas { dbs: [&mut self.dbs, &mut []], named: [before, after] };
            let lend = CellLend { lent, holds, others };
            return Some(StoreMut { store: this.store.as_mut(), lend });
        }
        let (before, rest) = self.dbs.split_at_mut(position);
        let (this, after) = rest.split_first_mut()?;
        let store = this.as_deref_mut()?;
        let others = OtherArenas { dbs: [before, after], named: [&mut self.named, &mut []] };
        Some(StoreMut { store, lend: CellLend { lent: Lent::Db(position), holds, others } })
    }

    /// Drops named store `id` after unlinking its retained entries (a
    /// namespace drop). `false` when it is not materialized.
    pub(crate) fn drop_named(&mut self, holds: &mut CellHolds, id: NsId) -> bool {
        let Ok(at) = self.named_position(id) else { return false };
        let entry = self.named.remove(at);
        let others =
            OtherArenas { dbs: [&mut self.dbs, &mut []], named: [&mut self.named, &mut []] };
        CellLend { lent: Lent::Named(id), holds, others }.drop_store(entry.store);
        true
    }

    /// Drops every store, each after unlinking its retained entries: the
    /// cell's teardown, which no hold outlives (ADR-0229 D9).
    pub(crate) fn drop_all(&mut self, holds: &mut CellHolds) {
        self.drop_all_named(holds);
        for db in 0..self.dbs.len() {
            let Some(store) = self.dbs[db].take() else { continue };
            let others =
                OtherArenas { dbs: [&mut self.dbs, &mut []], named: [&mut self.named, &mut []] };
            CellLend { lent: Lent::Db(db), holds, others }.drop_store(store);
        }
    }

    /// Drops every named store, each after unlinking its retained entries
    /// (the boot re-seed).
    pub(crate) fn drop_all_named(&mut self, holds: &mut CellHolds) {
        while let Some(entry) = self.named.pop() {
            let others =
                OtherArenas { dbs: [&mut self.dbs, &mut []], named: [&mut self.named, &mut []] };
            CellLend { lent: Lent::Named(entry.id), holds, others }.drop_store(entry.store);
        }
    }
}

/// The one way a store-tier test that captures builds its cell (ADR-0229
/// D9): the server passes its own stream limits at assembly, and a store
/// it did not assemble has no hold table.
#[cfg(test)]
pub(crate) mod test_support {
    use std::rc::Rc;

    use inf_foundation::bounded::CapCensus;

    use super::StreamLimits;
    use crate::store::StoreConfig;

    /// The limits a capturing test's cell takes: a small S; the stall
    /// rule's two are the server's values, which the store cannot name.
    pub(crate) const TEST_STREAM_LIMITS: StreamLimits =
        StreamLimits { streams_max: 64, stalled_ms: 10_000, pause_ms: 1_000 };

    /// A keyspace of `cfg`, every store on `census`, its hold table sized
    /// by [`TEST_STREAM_LIMITS`].
    pub(crate) fn capturing_keyspace(cfg: StoreConfig, census: &Rc<CapCensus>) -> crate::Keyspace {
        let seed = crate::KeyspaceSeed::Uncataloged { cfg, specs: Vec::new() };
        seed.build(census, Some(TEST_STREAM_LIMITS)).expect("a keyspace with its hold table")
    }
}

#[cfg(test)]
mod cap_tests {
    // The retained account's cap rule, its Held order and MAINTAIN's turn
    // (ADR-0229 D9), each read against a value worked
    // out by hand from the rule, with no model.

    use inf_foundation::CellId;
    use inf_foundation::bounded::CapCensus;
    use inf_foundation::time::Nanos;
    use inf_log::NsId;

    use super::test_support::{TEST_STREAM_LIMITS, capturing_keyspace};
    use super::{ArenaKind, CellHolds, Pulled, StreamKind, StreamOwner};
    use crate::Keyspace;
    use crate::limits::{
        REPLY_HOLD_REFERENCES_MAX as L, REPLY_RETAINED_BYTES_MAX,
        REPLY_RETAINED_CHARGE_BYTES_MIN as MIN,
    };
    use crate::ns::{NsMode, NsSpec};
    use crate::store::{Lent, SetOptions, StoreConfig};

    const NOW: Nanos = Nanos(1);
    /// A value whose record is charged the least charge.
    const SMALL: usize = 1_000;

    fn cell(cap_bytes: u64) -> Keyspace {
        let mut ks = capturing_keyspace(StoreConfig::default(), &CapCensus::new(CellId(0)).0);
        ks.db_mut(0).lend.holds.retained_cap_bytes = cap_bytes;
        ks
    }

    fn set(ks: &mut Keyspace, lent: Lent, key: &[u8], len: usize) {
        let mut store = ks.lend(lent).expect("materialized");
        store.set(key, &vec![b'v'; len], SetOptions::default(), NOW).expect("set");
    }

    /// A read stream's owner record.
    fn open(ks: &mut Keyspace) -> StreamOwner {
        holds(ks).open_record(StreamKind::Read).expect("a free record")
    }

    /// `owner`, last pulled at `pull_ms`, captures `key`'s value in `lent`.
    fn capture_into(ks: &mut Keyspace, lent: Lent, key: &[u8], owner: &StreamOwner, pull_ms: u64) {
        holds(ks).run_to_ms(pull_ms);
        let mut store = ks.lend(lent).expect("materialized");
        let (addr, _) = store.resolve(key, NOW).expect("stored");
        let version = store.store_key().version(ArenaKind::Record, addr.to_raw());
        store.lend.holds.capture_act(owner, version);
    }

    /// A stream of its own, last pulled at `pull_ms`, captures `key`'s
    /// value in `lent`.
    fn capture(ks: &mut Keyspace, lent: Lent, key: &[u8], pull_ms: u64) -> StreamOwner {
        let owner = open(ks);
        capture_into(ks, lent, key, &owner, pull_ms);
        owner
    }

    /// `key`'s value, written in `lent` and held by a stream of its own,
    /// then overwritten: retired Held.
    fn retire_held(ks: &mut Keyspace, lent: Lent, key: &[u8], pull_ms: u64) -> StreamOwner {
        set(ks, lent, key, SMALL);
        let owner = capture(ks, lent, key, pull_ms);
        set(ks, lent, key, SMALL + 1);
        owner
    }

    /// The stream ends: its holds return.
    fn end(ks: &mut Keyspace, owner: StreamOwner) {
        holds(ks).end_stream(owner);
    }

    fn holds(ks: &mut Keyspace) -> &mut CellHolds {
        &mut *ks.db_mut(0).lend.holds
    }

    /// `owner`'s step over its holds in `lent`, its store.
    fn pull(ks: &mut Keyspace, lent: Lent, owner: &StreamOwner, now_ms: u64) -> Pulled {
        holds(ks).run_to_ms(now_ms);
        ks.pull(lent, owner)
    }

    fn named(ks: &mut Keyspace, census: &std::rc::Rc<CapCensus>, id: u32) {
        let spec = NsSpec {
            id: NsId(id),
            name: format!("ns{id}").into_bytes(),
            mode: NsMode::Memory,
            fsync: None,
            policy: None,
            maxmemory: None,
            tier: None,
            path_entries_max: None,
        };
        ks.ns_create(spec, census).expect("create");
        let _ = ks.ns_store_mut(NsId(id)).expect("registered");
    }

    /// The hold table's entry slab and listing are rows of the cell's census
    /// of L + S + R entries each, R the retained cap over the least charge
    /// plus one, and its hold records a row of L + S (ADR-0229 D9 rule 2,
    /// ADR-0163 D2): a capture takes an entry and a hold record, a held
    /// retirement keeps the entry, a flush leaves a Held one Gone and a live
    /// one listed under its old instance while their holds remain, and the
    /// streams' ends free both, the live count back to zero.
    #[test]
    fn the_hold_table_is_capped_on_the_cell_census() {
        let census = CapCensus::new(CellId(0)).0;
        let mut ks = capturing_keyspace(StoreConfig::default(), &census);
        let s = TEST_STREAM_LIMITS.streams_max;
        let r = u32::try_from(REPLY_RETAINED_BYTES_MAX / MIN + 1).expect("fits");
        for (name, entries) in [
            ("reply-hold-entries", L + s + r),
            ("reply-hold-listing", L + s + r),
            ("reply-hold-records", L + s),
            ("reply-stream-owners", s),
        ] {
            let row = census.row(name).expect("the table's rows are on the cell's census");
            assert_eq!(row.entries_max, entries, "{name}");
            assert_eq!(row.high_water, 0, "{name}");
        }
        assert_eq!(holds(&mut ks).entries(), (0, L + s + r));
        assert_eq!(holds(&mut ks).hold_records(), (0, L + s));
        let held = retire_held(&mut ks, Lent::Db(0), b"held", 0);
        set(&mut ks, Lent::Db(0), b"live", SMALL);
        let live = capture(&mut ks, Lent::Db(0), b"live", 0);
        assert_eq!(holds(&mut ks).entries().0, 2, "a retirement takes no entry");
        assert_eq!(holds(&mut ks).hold_records().0, 2, "a hold record a capture");
        assert_eq!(census.row("reply-hold-entries").expect("row").high_water, 2);
        ks.flush_all(NOW);
        assert_eq!(holds(&mut ks).retained_versions(), (0, 0), "the flush unlinked the Held one");
        assert_eq!(holds(&mut ks).entries().0, 2, "each entry stays while its hold does");
        let pulled = pull(&mut ks, Lent::Db(0), &live, 1);
        assert_eq!(pulled, Pulled::Released, "a flushed source is lost");
        end(&mut ks, held);
        end(&mut ks, live);
        assert_eq!(holds(&mut ks).entries().0, 0, "the last returns free both entries");
        assert_eq!(holds(&mut ks).hold_records().0, 0, "and both hold records");
        assert_eq!(holds(&mut ks).holds_live(), 0);
    }

    /// A stream's holds are on its owner record's list (ADR-0229 D9): one
    /// stream holds three versions, two of one key's (a key named twice
    /// takes two references) and a third shared with another stream; its
    /// pull walks the list, and its end returns all three in that step,
    /// the shared version still listed for the other stream, which then
    /// ends alone. An end that returned no hold leaves the live count up.
    #[test]
    fn a_streams_end_returns_every_hold_on_its_list() {
        let mut ks = cell(REPLY_RETAINED_BYTES_MAX);
        for key in [b"a", b"b"] {
            set(&mut ks, Lent::Db(0), key, SMALL);
        }
        let reader = open(&mut ks);
        for key in [b"a", b"a", b"b"] {
            capture_into(&mut ks, Lent::Db(0), key, &reader, 0);
        }
        let other = capture(&mut ks, Lent::Db(0), b"b", 0);
        let table = holds(&mut ks);
        assert_eq!((table.holds_live(), table.hold_records().0, table.entries().0), (4, 4, 2));
        assert_eq!(pull(&mut ks, Lent::Db(0), &reader, 1), Pulled::Sources, "its list walked");
        end(&mut ks, reader);
        let table = holds(&mut ks);
        assert_eq!(table.holds_live(), 1, "the stream's end returned its three holds");
        assert_eq!((table.hold_records().0, table.entries().0), (1, 1), "b listed for the other");
        assert_eq!(pull(&mut ks, Lent::Db(0), &other, 2), Pulled::Sources);
        end(&mut ks, other);
        assert_eq!((holds(&mut ks).holds_live(), holds(&mut ks).entries().0), (0, 0));
    }

    /// A flush unlinks its store's Held and Queued versions in its step
    /// (ADR-0229 D9): they leave the account with its arena, a Held one
    /// Gone while its hold remains, a Queued one free. It visits no live
    /// version: that entry stays listed under the store's old instance, and
    /// its holder learns `Released` at its own pull, by the instance, as a
    /// Held one's does by its state. A hold in another store keeps its
    /// source; the new arena's version at a flushed address is unheld, and
    /// its capture takes an entry of its own. A pull that reads the entry's
    /// state alone lets the live version's holder read on in the new arena.
    #[test]
    fn a_flushed_source_is_lost_at_its_holders_pull() {
        let mut ks = cell(4 * MIN);
        set(&mut ks, Lent::Db(0), b"live", SMALL);
        let live = capture(&mut ks, Lent::Db(0), b"live", 0);
        let held = retire_held(&mut ks, Lent::Db(0), b"held", 0);
        let queued = retire_held(&mut ks, Lent::Db(0), b"queued", 0);
        end(&mut ks, queued);
        let other = retire_held(&mut ks, Lent::Db(1), b"other", 0);
        assert_eq!(holds(&mut ks).retained_versions(), (2, 1));
        assert_eq!(holds(&mut ks).entries().0, 4);
        ks.flush_ns(NsId(0), NOW);
        let table = holds(&mut ks);
        assert_eq!(table.retained_versions(), (1, 0), "db 0's versions left with its arena");
        assert_eq!(table.retained_charge_bytes(), MIN, "db 1's version alone charged");
        assert_eq!(table.entries().0, 3, "the Queued one free, the live one listed still");
        assert_eq!(table.holds_live(), 3, "the flush visits no holder");
        let pulled = pull(&mut ks, Lent::Db(0), &live, 1);
        assert_eq!(pulled, Pulled::Released, "a flushed live source is lost");
        let pulled = pull(&mut ks, Lent::Db(0), &held, 1);
        assert_eq!(pulled, Pulled::Released, "a flushed Held source is lost");
        let pulled = pull(&mut ks, Lent::Db(1), &other, 1);
        assert_eq!(pulled, Pulled::Sources, "another store's source kept");
        set(&mut ks, Lent::Db(0), b"live", SMALL);
        {
            let mut store = ks.lend(Lent::Db(0)).expect("db 0");
            let (addr, _) = store.resolve(b"live", NOW).expect("stored");
            let answer = store.answer_record(addr);
            assert!(matches!(answer, super::Answer::Unheld(_)), "the new arena's");
        }
        let fresh = capture(&mut ks, Lent::Db(0), b"live", 1);
        assert_eq!(holds(&mut ks).entries().0, 4, "the new instance's capture takes its own");
        assert_eq!(pull(&mut ks, Lent::Db(0), &fresh, 2), Pulled::Sources);
        for hold in [live, held, other, fresh] {
            end(&mut ks, hold);
        }
        assert_eq!(holds(&mut ks).entries().0, 1, "db 1's Queued version keeps its entry");
        assert_eq!(holds(&mut ks).holds_live(), 0);
    }

    /// A dropped namespace has no lend, so a stream holding its versions
    /// reads `Released` at its own step (ADR-0229 D9): its live version's
    /// entry stays until the hold returns.
    #[test]
    fn a_dropped_stores_holder_reads_released() {
        let mut ks = cell(4 * MIN);
        let census = CapCensus::new(CellId(0)).0;
        named(&mut ks, &census, 17);
        let ns = Lent::Named(NsId(17));
        set(&mut ks, ns, b"live", SMALL);
        let live = capture(&mut ks, ns, b"live", 0);
        assert_eq!(pull(&mut ks, ns, &live, 1), Pulled::Sources);
        ks.ns_drop_uncataloged(b"ns17").expect("dropped");
        assert_eq!(pull(&mut ks, ns, &live, 2), Pulled::Released, "a dropped source is lost");
        assert_eq!(holds(&mut ks).entries().0, 1, "its entry stays while its hold does");
        end(&mut ks, live);
        assert_eq!(holds(&mut ks).entries().0, 0);
    }

    /// A multi-key DEL applies the cap rule after each key (ADR-0229 D9's
    /// bound): two Queued versions fill the cap, then a DEL of two held keys
    /// of the same charge frees one Queued version after each, and the
    /// account passes its cap by at most the one version a key retires. A
    /// rule run once after the last key passes it by both.
    #[test]
    fn a_multi_key_del_applies_the_cap_rule_after_each_key() {
        let mut ks = cell(u64::MAX);
        let two = usize::try_from(2 * MIN).expect("fits");
        let mut charge = 0;
        for key in [b"q1", b"q2"] {
            set(&mut ks, Lent::Db(0), key, two);
            let hold = capture(&mut ks, Lent::Db(0), key, 0);
            set(&mut ks, Lent::Db(0), key, 1);
            charge = holds(&mut ks).last_retirement().charge_bytes;
            end(&mut ks, hold);
        }
        assert!(charge > 2 * MIN, "one version over two least charges");
        holds(&mut ks).retained_cap_bytes = 2 * charge;
        holds(&mut ks).retained_high_water_bytes = 0;
        for key in [b"d1", b"d2"] {
            set(&mut ks, Lent::Db(0), key, two);
            let _held = capture(&mut ks, Lent::Db(0), key, 0);
        }
        let removed = ks.lend(Lent::Db(0)).expect("db 0").del_keys([b"d1".as_slice(), b"d2"], NOW);
        assert_eq!(removed, 2);
        let table = holds(&mut ks);
        assert_eq!(table.retained_versions(), (2, 0), "both Queued versions freed");
        assert_eq!(table.retained_charge_bytes(), 2 * charge, "at its cap at the step's end");
        assert!(
            table.retained_high_water_bytes() <= table.retained_cap_bytes() + charge,
            "the DEL passed its cap by more than the one version a key retires: {}",
            table.retained_high_water_bytes(),
        );
    }

    /// A held version is charged at its retirement what its free releases,
    /// at least the least charge (ADR-0229 D9): a value held by a reader
    /// and overwritten is charged, read against the arena's own count of
    /// the bytes the version's free later releases; a small value the
    /// least charge, one over it its record's bytes.
    #[test]
    fn a_held_version_is_charged_at_its_retirement_what_its_free_releases() {
        let mut ks = cell(REPLY_RETAINED_BYTES_MAX);
        let large = 4 * usize::try_from(MIN).expect("fits");
        let live = |ks: &Keyspace| ks.db(0).expect("db 0").arena.report().live_bytes;
        for len in [SMALL, large] {
            set(&mut ks, Lent::Db(0), b"held", len);
            let owner = capture(&mut ks, Lent::Db(0), b"held", 0);
            set(&mut ks, Lent::Db(0), b"held", SMALL);
            let charged = holds(&mut ks).retained_charge_bytes();
            end(&mut ks, owner);
            let before = live(&ks);
            assert_eq!(ks.release_retained_turn().versions_freed, 1, "the version is freed");
            let freed = before - live(&ks);
            assert!(freed >= len as u64, "engagement: the free released the value");
            assert_eq!(charged, freed.max(MIN), "a {len} B value charged what its free releases");
            assert_eq!(holds(&mut ks).retained_charge_bytes(), 0);
        }
    }

    /// A version a reader holds leaves its store's `maxmemory` comparable at
    /// its retirement, as an inline free would (ADR-0229 OD-13): a namespace
    /// near its `MAXMEMORY` whose stalled reader holds an overwritten value
    /// is not flagged and refuses no write; the cap then frees that version
    /// from another store's step, and the namespace's report does not move.
    /// A comparable that keeps held bytes flags the namespace for a hold.
    #[test]
    fn a_held_version_leaves_its_namespace_budget_at_its_retirement() {
        let mut ks = cell(u64::MAX);
        let census = CapCensus::new(CellId(0)).0;
        let spec = NsSpec {
            id: NsId(16),
            name: b"budget".to_vec(),
            mode: NsMode::Memory,
            fsync: None,
            policy: None,
            maxmemory: Some(1 << 20),
            tier: None,
            path_entries_max: None,
        };
        ks.ns_create(spec, &census).expect("create");
        let ns = Lent::Named(NsId(16));
        let used =
            |ks: &mut Keyspace| ks.ns_store_mut(NsId(16)).expect("materialized").used_bytes();
        let big = 600 << 10;
        set(&mut ks, ns, b"v", big);
        let hold = capture(&mut ks, ns, b"v", 0);
        set(&mut ks, ns, b"v", big + 1);
        ks.refresh_pressure();
        assert!(!ks.ns_over_limit(NsId(16)), "a held version flagged its namespace");
        assert!(matches!(ks.ns_free_for_write(NsId(16), NOW), Some(Ok(()))), "a hold refused");
        let before = used(&mut ks);
        assert!(before < 1 << 20, "the new value alone: {before}");
        let charge = holds(&mut ks).retained_charge_bytes();
        holds(&mut ks).retained_cap_bytes = charge;
        let _fresher = retire_held(&mut ks, Lent::Db(0), b"x", 5);
        assert_eq!(holds(&mut ks).retained_charge_bytes(), MIN, "the namespace's version freed");
        assert_eq!(used(&mut ks), before, "the retained free moved its namespace's report");
        assert_eq!(pull(&mut ks, ns, &hold, 6), Pulled::Released);
    }

    /// The cap frees the cell's oldest Queued version first, though it lies in
    /// another store than the step's, and revokes no Held one while one waits.
    /// A rule that skips the queue, or reads the lent store's versions alone,
    /// revokes a Held version here, and its reader learns `Released`.
    #[test]
    fn the_cap_frees_the_oldest_queued_version_in_another_store_first() {
        let mut ks = cell(2 * MIN);
        let queued = retire_held(&mut ks, Lent::Db(1), b"q", 0);
        end(&mut ks, queued);
        let a = retire_held(&mut ks, Lent::Db(0), b"a", 0);
        assert_eq!(holds(&mut ks).retained_versions(), (1, 1));
        let b = retire_held(&mut ks, Lent::Db(0), b"b", 0);
        let table = holds(&mut ks);
        assert_eq!(table.retained_versions(), (2, 0), "the Queued version freed");
        assert_eq!(table.retained_charge_bytes(), 2 * MIN);
        assert_eq!(table.last_retirement().versions_freed, 1);
        assert_eq!(pull(&mut ks, Lent::Db(0), &a, 1), Pulled::Sources, "a's source kept");
        assert_eq!(pull(&mut ks, Lent::Db(0), &b, 1), Pulled::Sources, "b's source kept");
    }

    /// A victim in another store than the step's is freed in that step, where
    /// it lies, and moves that store's report no further; the writer's step
    /// returns no hold, and the reader learns at its own pull.
    #[test]
    fn a_victim_in_another_store_is_freed_in_the_step_that_passes_the_cap() {
        let mut ks = cell(MIN);
        let x = retire_held(&mut ks, Lent::Db(1), b"x", 0);
        let used = ks.db(1).expect("db 1").used_bytes();
        let y = retire_held(&mut ks, Lent::Db(0), b"y", 5);
        let table = holds(&mut ks);
        assert_eq!(table.retained_charge_bytes(), MIN, "at the cap at the step's end");
        let work = table.last_retirement();
        assert_eq!(work.versions_freed, 1);
        assert_eq!(work.holds_returned, 0, "a writer's step returns no hold");
        assert_eq!(table.holds_live(), 2, "both holds still the readers'");
        assert_eq!(ks.db(1).expect("db 1").used_bytes(), used, "the retained free moves no report");
        assert_eq!(
            pull(&mut ks, Lent::Db(1), &x, 6),
            Pulled::Released,
            "x's reader learns at its own step"
        );
        assert_eq!(pull(&mut ks, Lent::Db(0), &y, 6), Pulled::Sources);
        end(&mut ks, x);
        end(&mut ks, y);
        assert_eq!(holds(&mut ks).retained_versions(), (0, 1));
    }

    /// A victim's named store is found by its id: two named stores, the one
    /// of higher id materialized first, a victim in it freed from a database's
    /// step. Taken by its position, the free lands in the other store and its
    /// instance assert fires.
    #[test]
    fn a_victim_in_a_named_store_is_found_by_its_id() {
        let mut ks = cell(MIN);
        let census = CapCensus::new(CellId(0)).0;
        named(&mut ks, &census, 17);
        named(&mut ks, &census, 16);
        let x = retire_held(&mut ks, Lent::Named(NsId(17)), b"x", 0);
        let _other = retire_held(&mut ks, Lent::Db(0), b"y", 5);
        assert_eq!(holds(&mut ks).retained_charge_bytes(), MIN);
        assert_eq!(
            pull(&mut ks, Lent::Named(NsId(17)), &x, 6),
            Pulled::Released,
            "freed in its own store"
        );
    }

    /// The Held order is by freshness, the latest pull of a stream that holds
    /// the version, then by retirement: a pull stamps its Held versions, so
    /// the version retired first but pulled since outlives one retired later
    /// and never pulled.
    #[test]
    fn the_least_fresh_held_version_is_revoked_and_a_pull_freshens_its_own() {
        let mut ks = cell(2 * MIN);
        let first = retire_held(&mut ks, Lent::Db(0), b"first", 0);
        let second = retire_held(&mut ks, Lent::Db(0), b"second", 0);
        assert_eq!(pull(&mut ks, Lent::Db(0), &first, 10), Pulled::Sources);
        let third = retire_held(&mut ks, Lent::Db(0), b"third", 20);
        assert_eq!(
            pull(&mut ks, Lent::Db(0), &second, 21),
            Pulled::Released,
            "the least fresh revoked"
        );
        assert_eq!(pull(&mut ks, Lent::Db(0), &first, 21), Pulled::Sources);
        assert_eq!(pull(&mut ks, Lent::Db(0), &third, 21), Pulled::Sources);
    }

    /// V1 and V2 (ADR-0229 D9, *Freshness*): V1 held by a live reader
    /// alone, pulled at 57; V2 shared by stalled holders, its stamp 0, its
    /// last capturer ended, retired at 59. A writer's step over the cap
    /// revokes V2: a retirement keeps the stamp and an ended holder's stays.
    #[test]
    fn a_writer_revokes_a_stalled_shared_version_before_a_live_readers_own() {
        let mut ks = cell(2 * MIN);
        set(&mut ks, Lent::Db(0), b"v2", SMALL);
        let stalled = capture(&mut ks, Lent::Db(0), b"v2", 0);
        let _other = capture(&mut ks, Lent::Db(0), b"v2", 0);
        let ended = capture(&mut ks, Lent::Db(0), b"v2", 0);
        let v1 = retire_held(&mut ks, Lent::Db(0), b"v1", 0);
        assert_eq!(pull(&mut ks, Lent::Db(0), &v1, 57), Pulled::Sources);
        end(&mut ks, ended);
        set(&mut ks, Lent::Db(0), b"w", SMALL);
        let w = capture(&mut ks, Lent::Db(0), b"w", 59);
        set(&mut ks, Lent::Db(0), b"v2", SMALL + 1);
        set(&mut ks, Lent::Db(0), b"w", SMALL + 1);
        assert_eq!(pull(&mut ks, Lent::Db(0), &v1, 60), Pulled::Sources, "V1's reader is live");
        assert_eq!(pull(&mut ks, Lent::Db(0), &stalled, 60), Pulled::Released, "V2 revoked");
        assert_eq!(pull(&mut ks, Lent::Db(0), &w, 60), Pulled::Sources);
    }

    /// A version a live reader shares with a stalled holder is as fresh as
    /// the live reader: its capture and its pulls stamp the version, whoever
    /// captured it last. The writer's step over the cap revokes the version
    /// no live reader holds.
    #[test]
    fn a_shared_version_is_as_fresh_as_its_live_reader() {
        let mut ks = cell(2 * MIN);
        set(&mut ks, Lent::Db(0), b"v", SMALL);
        let _stalled = capture(&mut ks, Lent::Db(0), b"v", 0);
        set(&mut ks, Lent::Db(0), b"u", SMALL);
        let pulled = capture(&mut ks, Lent::Db(0), b"u", 0);
        let _last = capture(&mut ks, Lent::Db(0), b"u", 0);
        let w = retire_held(&mut ks, Lent::Db(0), b"w", 40);
        let live = capture(&mut ks, Lent::Db(0), b"v", 50);
        assert_eq!(pull(&mut ks, Lent::Db(0), &pulled, 50), Pulled::Sources);
        set(&mut ks, Lent::Db(0), b"v", SMALL + 1);
        set(&mut ks, Lent::Db(0), b"u", SMALL + 1);
        assert_eq!(pull(&mut ks, Lent::Db(0), &w, 60), Pulled::Released, "the stalest revoked");
        assert_eq!(pull(&mut ks, Lent::Db(0), &live, 60), Pulled::Sources, "captured at 50");
        assert_eq!(pull(&mut ks, Lent::Db(0), &pulled, 60), Pulled::Sources, "pulled at 50");
    }

    /// FM2 (ADR-0229 D9): a retiring step frees at most ⌈its charge ÷ the
    /// least charge⌉ versions. Eight one-byte versions Queued, then one of
    /// twice the least charge retired Held: charged at least the least charge
    /// each, the queue holds two of them and the step frees three; charged
    /// their bytes, it holds all eight, past the cap over the least charge, and
    /// the step would free nine.
    #[test]
    fn a_retiring_step_frees_at_most_its_charge_over_the_least_charge() {
        let mut ks = cell(2 * MIN);
        for round in 0..8u8 {
            let key = [b'k', round];
            set(&mut ks, Lent::Db(0), &key, 1);
            let hold = capture(&mut ks, Lent::Db(0), &key, 0);
            set(&mut ks, Lent::Db(0), &key, 2);
            let work = holds(&mut ks).last_retirement();
            assert!(u64::from(work.versions_freed) <= CellHolds::step_frees_max(work.charge_bytes));
            end(&mut ks, hold);
        }
        let big = usize::try_from(2 * MIN).expect("fits");
        set(&mut ks, Lent::Db(0), b"big", big);
        let _hold = capture(&mut ks, Lent::Db(0), b"big", 0);
        set(&mut ks, Lent::Db(0), b"big", 1);
        let work = holds(&mut ks).last_retirement();
        assert!(work.charge_bytes > 2 * MIN);
        assert!(
            u64::from(work.versions_freed) <= CellHolds::step_frees_max(work.charge_bytes),
            "{work:?}",
        );
        assert_eq!(work.versions_freed, 3);
    }

    /// A MAINTAIN turn frees Queued versions oldest first, at least one, then
    /// until its count or one maximum value's bytes (ADR-0229 D9).
    #[test]
    fn a_maintain_turn_stops_at_its_count_or_one_maximum_value() {
        let mut ks = cell(REPLY_RETAINED_BYTES_MAX);
        let count = crate::limits::REPLY_RELEASES_PER_TURN + 1;
        for round in 0..count {
            let key = format!("k{round}").into_bytes();
            let hold = retire_held(&mut ks, Lent::Db(0), &key, 0);
            end(&mut ks, hold);
        }
        let turn = ks.release_retained_turn();
        assert_eq!(turn.versions_freed as usize, count - 1, "the count's limit");
        assert_eq!(ks.release_retained_turn().versions_freed, 1);
        assert_eq!(ks.release_retained_turn().versions_freed, 0, "nothing Queued");

        let six = 6 << 20;
        for key in [b"a", b"b", b"c", b"d"] {
            set(&mut ks, Lent::Db(0), key, six);
            let hold = capture(&mut ks, Lent::Db(0), key, 0);
            set(&mut ks, Lent::Db(0), key, 1);
            end(&mut ks, hold);
        }
        let turn = ks.release_retained_turn();
        assert_eq!(turn.versions_freed, 3, "past one maximum value's bytes after the third");
        assert!(turn.bytes_freed >= crate::record::MAX_VAL_LEN as u64);
        assert_eq!(ks.release_retained_turn().versions_freed, 1);
        assert_eq!(holds(&mut ks).retained_charge_bytes(), 0);
    }
}

#[cfg(test)]
mod tests {
    use inf_foundation::CellId;
    use inf_foundation::bounded::CapCensus;
    use inf_log::NsId;

    use inf_foundation::time::Nanos;

    use crate::ns::{NsMode, NsSpec};
    use crate::store::{Lent, StoreConfig};
    use crate::{Keyspace, KeyspaceSeed};

    use super::test_support::capturing_keyspace;
    use super::{Answer, ArenaKind, CountClause, FabricIn, StreamKind, StreamLimits};
    use super::{CellHolds, StreamOwner};

    /// A read stream's owner record in `holds`.
    fn open(holds: &mut CellHolds) -> StreamOwner {
        holds.open_record(StreamKind::Read).expect("a free record")
    }

    /// A reference is charged at least what its hold occupies (ADR-0229 D9
    /// rule 1, I3), read at run time beside the const assertion: each of
    /// the table's three containers is a census row resident at its
    /// capacity, so a hold's resident stride is its record's, its entry's
    /// and its listing slot's bytes, each row's resident bytes over its
    /// capacity.
    #[test]
    fn a_reference_is_charged_its_resident_stride() {
        use crate::limits::REPLY_HOLD_REFERENCE_BYTES;
        let census = CapCensus::new(CellId(0)).0;
        let _ks = capturing_keyspace(StoreConfig::default(), &census);
        let rows = [
            ("reply-hold-records", super::HoldRecords::SLOT_BYTES),
            ("reply-hold-entries", super::Entries::SLOT_BYTES),
            ("reply-hold-listing", super::Listing::ENTRY_SLOT_BYTES),
        ];
        let mut stride = 0u64;
        for (name, slot_bytes) in rows {
            let row = census.row(name).expect("the hold table's census row");
            assert_eq!(row.capacity_now, row.entries_max, "{name} is resident at its capacity");
            let resident = u64::from(row.capacity_now) * slot_bytes as u64;
            stride += resident / u64::from(row.capacity_now);
        }
        assert!(
            REPLY_HOLD_REFERENCE_BYTES >= stride,
            "a reference is charged at least its resident stride: {REPLY_HOLD_REFERENCE_BYTES} < \
             {stride}",
        );
    }

    /// A keyspace no server assembled has no hold table at all (ADR-0229
    /// D9): no entry, listing slot, hold record or owner record is built,
    /// so L + S + R is zero, and the count clause refuses every open.
    #[test]
    fn a_store_the_server_did_not_assemble_refuses_every_open() {
        let census = CapCensus::new(CellId(0)).0;
        let mut ks = Keyspace::new(StoreConfig::default(), &census);
        let mut lend = ks.lend(Lent::Db(0)).expect("db0");
        let holds = lend.cell_mut().holds_mut();
        assert_eq!(holds.stream_records(), (0, 0));
        holds.pass(Nanos(60_000_000_000), FabricIn::Drained);
        assert_eq!(holds.stall_ms(), 0, "no stall clock where no stream exists");
        assert_eq!(holds.count_clause(), CountClause::Refused, "S is zero");
        assert!(holds.open_record(StreamKind::Read).is_none(), "no record to take");
        assert_eq!((holds.entries(), holds.hold_records()), ((0, 0), (0, 0)), "no table");
        for name in [
            "reply-hold-entries",
            "reply-hold-listing",
            "reply-hold-records",
            "reply-stream-owners",
        ] {
            assert!(census.row(name).is_none(), "{name}: no table built");
        }
    }

    /// A keyspace built with the server's limits takes S owner records on
    /// its census at assembly, and its stall clock reads the passes: at S
    /// streams the head stalls once its consumer owed a `Next` for the
    /// threshold, and an open takes its record when it ends.
    #[test]
    fn a_seed_built_with_stream_limits_takes_s_records_at_assembly() {
        const MS: u64 = 1_000_000;
        let census = CapCensus::new(CellId(0)).0;
        let limits = StreamLimits { streams_max: 2, stalled_ms: 10_000, pause_ms: 1_000 };
        let seed = KeyspaceSeed::Uncataloged { cfg: StoreConfig::default(), specs: Vec::new() };
        let mut ks = seed.build(&census, Some(limits)).expect("the keyspace");
        let row = census.row("reply-stream-owners").expect("the records' census row");
        assert_eq!(row.entries_max, 2, "S records, resident from assembly");
        let mut now = 0;
        ks.reply_pass(Nanos(now), FabricIn::Drained);
        let first = {
            let mut lend = ks.lend(Lent::Db(0)).expect("db0");
            let holds = lend.cell_mut().holds_mut();
            let first = holds.open_record(StreamKind::Read).expect("a free record");
            let _second = holds.open_record(StreamKind::Read).expect("a free record");
            assert_eq!(holds.stream_records(), (2, 2));
            first
        };
        while now < 10_000 * MS {
            now += 1_000 * MS;
            ks.reply_pass(Nanos(now), FabricIn::Drained);
        }
        let mut lend = ks.lend(Lent::Db(0)).expect("db0");
        let holds = lend.cell_mut().holds_mut();
        assert_eq!(holds.stall_ms(), 10_000);
        let victim = match holds.count_clause() {
            CountClause::Victim(victim) => victim,
            other => panic!("the head is stalled at 10,000 ms: {other:?}"),
        };
        assert!(victim.same(&first), "the stalest stream");
        holds.end_stream(victim);
        assert!(holds.open_record(StreamKind::Read).is_some(), "the victim's record");
    }

    fn memory_spec(id: u32, name: &[u8]) -> NsSpec {
        NsSpec {
            id: NsId(id),
            name: name.to_vec(),
            mode: NsMode::Memory,
            fsync: None,
            policy: None,
            maxmemory: None,
            tier: None,
            path_entries_max: None,
        }
    }

    /// ADR-0224 D1: a lend holds its store and every other materialized
    /// store of the cell, whichever it lends; a named store materialized
    /// before one of lower id is still found by its id (the named stores
    /// are kept in id order), and an unheld lend is `None`.
    #[test]
    fn a_lend_holds_every_other_store_of_its_cell() {
        let mut ks = Keyspace::new(
            StoreConfig::default(),
            &inf_foundation::bounded::CapCensus::new(inf_foundation::CellId(0)).0,
        );
        let census = CapCensus::new(CellId(0)).0;
        ks.ns_create(memory_spec(18, b"later"), &census).expect("create");
        ks.ns_create(memory_spec(17, b"earlier"), &census).expect("create");
        let _ = ks.ns_store_mut(NsId(18)).expect("registered");
        let _ = ks.ns_store_mut(NsId(17)).expect("registered");
        for db in [0, 3, 15] {
            let _ = ks.db_mut(db);
        }
        for lent in [Lent::Db(0), Lent::Db(3), Lent::Db(15), Lent::Named(NsId(17))] {
            let store = ks.lend(lent).expect("materialized");
            assert_eq!(store.cell().other_stores(), 4, "{lent:?}");
        }
        let named = ks.lend(Lent::Named(NsId(18))).expect("materialized");
        assert_eq!(named.cell().other_stores(), 4);
        assert!(ks.lend(Lent::Db(16)).is_none(), "past the last database");
        assert!(ks.lend(Lent::Named(NsId(19))).is_none(), "not this cell's");
        assert_eq!(ks.ns_store(NsId(17)).map(|s| s.len()), Some(0));
    }

    /// ADR-0229 D9: while the cell holds no read hold, the answer is one
    /// load and one branch and never reads the listing. The test lists a
    /// version under a hold count of zero, a state no capture leaves, so an
    /// answer that probes anyway (the canary's build) reads it and answers
    /// Held.
    #[test]
    fn an_answer_with_no_hold_in_the_cell_reads_no_listing() {
        let census = CapCensus::new(CellId(0)).0;
        let mut ks = capturing_keyspace(StoreConfig::default(), &census);
        let store = ks.db_mut(0);
        let key = store.store_key().version(ArenaKind::Record, 64);
        let owner = open(store.lend.holds);
        store.lend.holds.capture_act(&owner, key);
        assert!(matches!(store.lend.holds.answer(key), Answer::Held(_)), "a held version");
        store.lend.holds.holds_live = 0;
        let answer = store.lend.holds.answer(key);
        assert!(matches!(answer, Answer::Unheld(_)), "the no-hold branch read the listing");
        store.lend.holds.holds_live = 1;
        store.lend.holds.end_stream(owner);
        assert_eq!(store.lend.holds.holds_live(), 0);
    }

    /// An in-place write takes its address from the hold table's answer,
    /// so a proof reaches only the version it names: one for a version of
    /// the document arena writes nothing in the record arena.
    #[cfg(debug_assertions)]
    #[test]
    #[should_panic(expected = "the answer names the other arena's version")]
    fn a_proof_for_the_other_arena_writes_nothing_here() {
        let mut ks = Keyspace::new(
            StoreConfig::default(),
            &inf_foundation::bounded::CapCensus::new(inf_foundation::CellId(0)).0,
        );
        let store = ks.db_mut(0);
        let key = store.store_key().version(ArenaKind::Doc, 64);
        let Answer::Unheld(unheld) = store.lend.holds.answer(key) else { panic!("no hold") };
        let _ = store.store.arena.bytes_mut(&unheld, 8);
    }

    /// Two stored tapes, `a` and `b`: the record of `written` takes a
    /// version bump in place with the answer for `b`'s blob.
    #[cfg(feature = "doc")]
    fn doc_shell(written: &[u8]) {
        use crate::JsonSetOptions;
        use crate::doc::{DocPayload, payload_of};
        use inf_doc::{CanonicalDoc, JsonParser};
        use inf_foundation::time::Nanos;

        const NOW: Nanos = Nanos(1);
        let cfg = StoreConfig { doc_morph_bytes_min: 32 * 1024, ..StoreConfig::default() };
        let mut ks = Keyspace::new(
            cfg,
            &inf_foundation::bounded::CapCensus::new(inf_foundation::CellId(0)).0,
        );
        let mut store = ks.db_mut(0);
        let mut parser = JsonParser::new();
        for key in [b"a".as_slice(), b"b"] {
            let pad = format!(r#"{{"pad":"{}"}}"#, "x".repeat(20_000));
            let idoc = parser.parse(pad.as_bytes()).expect("doc");
            let receipt = CanonicalDoc::validate(&idoc).expect("canonical");
            store.json_set(key, &receipt, JsonSetOptions::default(), NOW).expect("json set");
        }
        let a = store.resolve(b"a", NOW).expect("a");
        let b = store.resolve(b"b", NOW).expect("b");
        let DocPayload::Blob { addr: blob, .. } = payload_of(&store.store.arena, b.0, b.1) else {
            panic!("b is a tape");
        };
        let key = store.store_key().version(ArenaKind::Doc, blob.to_raw());
        let Answer::Unheld(unheld) = store.lend.holds.answer(key) else { panic!("no hold") };
        let (addr, len) = if written == b"b" { b } else { a };
        let version = crate::record::RecordView::new(store.store.arena.bytes(addr, len)).version();
        let record = store.store.arena.doc_shell_mut(addr, len, &unheld);
        crate::record::bump_version_in_place(record);
        let after = crate::record::RecordView::new(store.store.arena.bytes(addr, len)).version();
        assert_eq!(after, version + 1, "the version lands in the record the proof's body names");
    }

    /// A document's record is written in place (its handle, its version)
    /// with the answer for its own body.
    #[cfg(feature = "doc")]
    #[test]
    fn a_document_record_is_written_with_its_own_bodys_proof() {
        doc_shell(b"b");
    }

    /// A proof for another document's body writes no record: the record's
    /// handle names the body the proof must name.
    #[cfg(all(feature = "doc", debug_assertions))]
    #[test]
    #[should_panic(expected = "the answer names another document's body")]
    fn a_document_record_refuses_another_bodys_proof() {
        doc_shell(b"a");
    }

    /// A reserve re-mints its store's instance (ADR-0213), recovery's
    /// presize of a named store through the cell's issuer: on an empty store
    /// whose table names no version it reserves; a version retired Held, its
    /// key deleted while a reader holds it, fails the reserve's assert.
    fn reserve_over(held: bool) {
        use crate::store::SetOptions;
        use inf_foundation::time::Nanos;

        let mut ks = capturing_keyspace(StoreConfig::default(), &CapCensus::new(CellId(0)).0);
        let census = CapCensus::new(CellId(0)).0;
        ks.ns_create(memory_spec(17, b"reserved"), &census).expect("create");
        let before = {
            let mut store = ks.ns_store_mut(NsId(17)).expect("registered");
            store.set(b"k", b"v", SetOptions::default(), Nanos(1)).expect("set");
            let (addr, _) = store.resolve(b"k", Nanos(1)).expect("k");
            let key = store.store_key().version(ArenaKind::Record, addr.to_raw());
            if held {
                let owner = open(store.lend.holds);
                store.lend.holds.capture_act(&owner, key);
            }
            assert!(store.del(b"k", Nanos(1)), "deleted");
            store.store_key()
        };
        ks.reserve_ns(NsId(17), 1024);
        let after = ks.lend(Lent::Named(NsId(17))).expect("materialized").store_key();
        assert_ne!(after, before, "a reserve re-mints the instance");
    }

    #[test]
    fn a_reserve_of_a_store_the_table_does_not_name_re_mints_it() {
        reserve_over(false);
    }

    #[cfg(debug_assertions)]
    #[test]
    #[should_panic(expected = "a reserve strands a retained version")]
    fn a_reserve_finds_no_retained_version_of_its_store() {
        reserve_over(true);
    }

    /// A held retirement lowers its store's report as an inline free would,
    /// and the retained free moves it no further (ADR-0229 OD-13). Two cells
    /// take the same writes; in one a reader holds the string's, the tape's
    /// and the tree's versions before each is overwritten. After the
    /// overwrites both reports agree on every field the comparable reads,
    /// and the retained account is each version's charge; after the
    /// retained frees the held cell's report is the plain cell's, field for
    /// field, and the account is empty. A retirement that skipped the hold,
    /// or a retained free that moved the report, reads apart.
    #[cfg(feature = "doc")]
    #[test]
    fn a_held_retirement_reports_as_an_inline_free_and_its_free_moves_nothing() {
        use crate::JsonSetOptions;
        use crate::doc::{DocPayload, payload_of};
        use crate::store::{MemoryReport, SetOptions};
        use inf_doc::{CanonicalDoc, JsonParser};
        use inf_foundation::time::Nanos;

        const NOW: Nanos = Nanos(1);
        let cfg = StoreConfig { doc_morph_bytes_min: 32 * 1024, ..StoreConfig::default() };
        let mut parser = JsonParser::new();
        let doc = |parser: &mut JsonParser, pad: usize| {
            parser.parse(format!(r#"{{"pad":"{}"}}"#, "x".repeat(pad)).as_bytes()).expect("doc")
        };
        // Each overwrite changes the body's size class, so neither cell
        // rewrites in place and both allocate the same replacements.
        let write = |ks: &mut Keyspace, parser: &mut JsonParser, round: usize| {
            let mut store = ks.db_mut(0);
            let value = vec![b'v'; 100 * round];
            store.set(b"string", &value, SetOptions::default(), NOW).expect("set");
            for (key, pad) in [(b"tape".as_slice(), 20_000 / round), (b"tree", 40_000 * round)] {
                let idoc = doc(parser, pad);
                let receipt = CanonicalDoc::validate(&idoc).expect("canonical");
                store.json_set(key, &receipt, JsonSetOptions::default(), NOW).expect("json set");
            }
        };
        let mut held = capturing_keyspace(cfg, &CapCensus::new(CellId(0)).0);
        let mut plain = Keyspace::new(
            cfg,
            &inf_foundation::bounded::CapCensus::new(inf_foundation::CellId(0)).0,
        );
        write(&mut held, &mut parser, 1);
        write(&mut plain, &mut parser, 1);

        let (reader, charge) = {
            let mut store = held.db_mut(0);
            let at = store.store_key();
            let reader = open(store.lend.holds);
            let mut charge = 0;
            let floor = crate::limits::REPLY_RETAINED_CHARGE_BYTES_MIN;
            let (addr, len) = store.resolve(b"string", NOW).expect("string");
            store.lend.holds.capture_act(&reader, at.version(ArenaKind::Record, addr.to_raw()));
            charge += (len as u64).max(floor);
            for key in [b"tape".as_slice(), b"tree"] {
                let (addr, len) = store.resolve(key, NOW).expect("document");
                let (body, bytes) = match payload_of(&store.store.arena, addr, len) {
                    DocPayload::Blob { addr, len } => (addr.to_raw(), u64::from(len)),
                    DocPayload::Tree { root, mem } => {
                        (root.to_raw(), (mem.node_bytes + mem.slack_bytes) as u64)
                    }
                    DocPayload::None | DocPayload::Inline { .. } => panic!("{key:?}: a shell"),
                };
                store.lend.holds.capture_act(&reader, at.version(ArenaKind::Doc, body));
                charge += bytes.max(floor);
            }
            (reader, charge)
        };
        assert!(charge > 3 * crate::limits::REPLY_RETAINED_CHARGE_BYTES_MIN, "one body over");
        write(&mut held, &mut parser, 2);
        write(&mut plain, &mut parser, 2);

        let comparable = |r: MemoryReport| {
            let docs = (r.doc_tape_bytes, r.doc_arena_bytes, r.doc_slack_bytes, r.doc_intern_bytes);
            (r.records_live_bytes, r.live_records, r.docs_live, docs)
        };
        let report = |ks: &Keyspace| ks.db(0).expect("db 0").report();
        let used = |ks: &Keyspace| ks.db(0).expect("db 0").used_bytes();
        assert_eq!(comparable(report(&held)), comparable(report(&plain)), "held as inline");
        assert_eq!(used(&held), used(&plain));
        assert_eq!(held.db_mut(0).cell().holds().retained_charge_bytes(), charge);

        let before = report(&held);
        held.db_mut(0).lend.holds.end_stream(reader);
        assert_eq!(held.release_retained_turn().versions_freed, 3);
        assert_eq!(held.db_mut(0).cell().holds().retained_charge_bytes(), 0);
        assert_eq!(comparable(report(&held)), comparable(before), "the retained free");
        assert_eq!(report(&held), report(&plain), "every field, once freed");
        assert_eq!(used(&held), used(&plain));
    }

    /// A read of a tape document holds its body, the document arena's
    /// blob, not the record that names it (ADR-0229 D9): a `DEL` under the
    /// read retires the record unheld and keeps the blob, charged at its
    /// bytes, so the next document's blob takes other bytes and the read
    /// is lent the document it captured. A capture of the record leaves the
    /// blob unheld: the `DEL` frees it inline, the next write takes its
    /// bytes, and the read is lent another document.
    #[cfg(feature = "doc")]
    #[test]
    fn a_delete_under_a_held_tape_read_keeps_its_body() {
        use crate::JsonSetOptions;
        use crate::doc::{DocPayload, payload_of};
        use crate::store::Pulled;
        use inf_doc::{CanonicalDoc, JsonParser};

        use super::{CountedAs, OpenAsk};

        const NOW: Nanos = Nanos(1);
        const PAD: usize = 64 << 10;
        let mut parser = JsonParser::new();
        let mut doc = |fill: &str| {
            let text = format!(r#"{{"pad":"{}"}}"#, fill.repeat(PAD));
            parser.parse(text.as_bytes()).expect("doc")
        };
        let (held, next) = (doc("x"), doc("y"));
        let mut ks = capturing_keyspace(StoreConfig::default(), &CapCensus::new(CellId(0)).0);
        let mut store = ks.lend(Lent::Db(0)).expect("db 0");
        let receipt = CanonicalDoc::validate(&held).expect("canonical");
        store.json_set(b"tape", &receipt, JsonSetOptions::default(), NOW).expect("json set");
        let (addr, len) = store.resolve(b"tape", NOW).expect("stored");
        let payload = payload_of(&store.store.arena, addr, len);
        assert!(matches!(payload, DocPayload::Blob { .. }), "a tape");
        let body = store.open_body(b"tape", NOW, CountedAs::KeyRead).expect("stored");
        assert_eq!(body.version().arena, ArenaKind::Doc, "the hold names the blob");
        let ask = OpenAsk { kind: StreamKind::Read, versions: &[body], own_bytes: 0 };
        let reader = store.open_stream(&ask, &mut |_| {}).expect("an open with room");

        assert!(store.del(b"tape", NOW), "deleted under the read");
        let receipt = CanonicalDoc::validate(&next).expect("canonical");
        store.json_set(b"next", &receipt, JsonSetOptions::default(), NOW).expect("json set");
        assert_eq!(
            store.pull(&reader, super::OwnStep::Next),
            Pulled::Sources,
            "no cap took the read's source"
        );
        let lent = store.doc_bytes(body.body()).map(<[u8]>::to_vec);
        assert!(lent.as_deref() == Some(held.as_slice()), "lent the document it captured");
        let charged = store.cell().holds().retained_charge_bytes();
        assert!(charged >= PAD as u64, "the body is charged at its bytes, {charged} B");

        store.lend.holds.end_stream(reader);
        assert_eq!(ks.release_retained_turn().versions_freed, 1, "the body, freed once");
        assert_eq!(ks.db_mut(0).cell().holds().retained_charge_bytes(), 0);
    }

    /// Write access through an `Unheld` for `k`'s record: the proof, owing
    /// its `Edited` once the bytes are written.
    #[cfg(feature = "test-support")]
    fn write_through_unheld(ks: &mut Keyspace) -> super::Unheld {
        use crate::store::SetOptions;

        let mut store = ks.db_mut(0);
        store.set(b"k", b"value", SetOptions::default(), Nanos(1)).expect("set");
        let (addr, len) = store.resolve(b"k", Nanos(1)).expect("stored");
        let Answer::Unheld(unheld) = store.answer_record(addr) else { panic!("no hold") };
        store.store.arena.bytes_mut(&unheld, len)[len - 1] = b'w';
        unheld
    }

    fn keyspace() -> Keyspace {
        Keyspace::new(StoreConfig::default(), &CapCensus::new(CellId(0)).0)
    }

    /// I35's guard: a proof dropped owing the `Edited` of a write through it
    /// stops a test build, so an in-place lane that skips its edit is red in
    /// every test that runs it. Green only while the guard stands.
    #[cfg(feature = "test-support")]
    #[test]
    #[should_panic(expected = "logged no Edited")]
    fn a_write_through_an_unheld_dropped_without_its_edit_stops() {
        let mut ks = keyspace();
        let unheld = write_through_unheld(&mut ks);
        drop(unheld);
    }

    /// The control: the same write, its `Edited` committed, drops clean.
    #[cfg(feature = "test-support")]
    #[test]
    fn a_write_through_an_unheld_with_its_edit_drops_clean() {
        let mut ks = keyspace();
        let unheld = write_through_unheld(&mut ks);
        let mut store = ks.db_mut(0);
        let key = store.log_key(b"k");
        store.lend.edited(&unheld, key, || 5);
        drop(unheld);
    }
}
