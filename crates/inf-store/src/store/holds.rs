//! A store's mutators borrow their cell (ADR-0224 D1, D2), and a stored
//! body is freed, moved or edited only with the hold table's answer
//! (ADR-0212 D9 with A1).
//!
//! A cell holds up to sixteen databases and its named namespaces, each a
//! [`CellStore`] with its own arenas. A step that retires a version a reader
//! still holds may have to free a version that lies in another store of the
//! cell (ADR-0212 D9: one retained account and one order a cell), so a step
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
//! counts it (ADR-0212 OD-13).

use core::ops::Deref;

use inf_alloc::{Arena, ArenaAddr, ArenaConfig};
use inf_log::NsId;

use super::{CellStore, RecordIndex, StoreConfig, StoreStats};
use crate::doc::{DocPayload, DocStore};
use crate::evict::EvictState;
use crate::instance::InstanceId;
use crate::limits::REPLY_RETAINED_CHARGE_BYTES_MIN;

/// The store a lend borrows (ADR-0224 D1), and a version's store in its
/// cell's hold table.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Lent {
    /// Numbered database `n`, `n < DEFAULT_DBS`.
    Db(usize),
    /// The named namespace whose id this is.
    Named(NsId),
}

/// Which arena of a store holds a version's body.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum ArenaKind {
    /// The record arena: a string's value, an inline document.
    Record,
    /// The document arena: a tape's blob, a tree.
    Doc,
}

/// A stored version's identity in its cell (ADR-0212 A1.3): its store, the
/// store's instance, the arena and the address (a tree's root reference).
/// A freed address is recycled and a flush re-mints the instance, so the
/// table lists a version only while its bytes are allocated.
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

/// The table's order over versions.
type KeyOrder = (Lent, InstanceId, ArenaKind, u64);

impl VersionKey {
    fn order(self) -> KeyOrder {
        (self.store, self.instance, self.arena, self.addr)
    }
}

/// The hold table's answer for a step about to free, move or edit a
/// version's body (ADR-0212 D9). Not `Copy`, and built only by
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
/// in-place rewrite takes.
#[derive(Debug)]
pub struct Unheld {
    key: VersionKey,
}

impl Unheld {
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
    entry: u32,
}

/// Bytes a [`HeldArena`] keeps for retired versions, in its store
/// report's units: `report()` subtracts each from
/// its field, so a held retirement lowers `used_bytes` as an inline free
/// would and the retained free moves it no further (ADR-0212 OD-13).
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
        self.arena.resize_in_place(unheld.addr(), old, new)
    }

    /// The bytes of the version the proof names, to rewrite in place.
    pub(crate) fn bytes_mut(&mut self, unheld: &Unheld, len: usize) -> &mut [u8] {
        self.own(unheld);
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
            crate::doc::body_key(addr, crate::record::RecordView::new(self.arena.bytes(addr, len))),
            (body.key.arena, body.key.addr),
            "the answer names another document's body",
        );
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
}

/// A version's place in the retained account (ADR-0212 D9 with A1).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum EntryState {
    /// Still its key's version; a reader holds it.
    Live,
    /// Retired while a reader held it: kept and charged.
    Held,
    /// Retired, and its last hold returned: kept and charged, freed oldest
    /// first.
    Queued,
    /// Its bytes left with its store's arena while a hold still names it;
    /// the entry leaves with its last hold.
    Gone,
}

#[derive(Debug)]
struct Entry {
    key: VersionKey,
    holds: u32,
    state: EntryState,
    /// Set at a held retirement.
    body: Option<Body>,
    charge_bytes: u64,
}

/// A read hold on one version: the handle a reader keeps across steps,
/// never an address.
#[derive(Debug, PartialEq, Eq)]
pub struct HoldId(u32);

/// The cell's hold table (ADR-0212 D9 with A1), owned by the keyspace and
/// lent with every store.
///
/// The table is the steel thread's: its entries, listing and queue are
/// growable vectors that only a hold grows, and no production step takes a
/// hold yet. The capped table, the Held order and the cap rule replace them
/// before a stream captures.
#[derive(Debug, Default)]
pub struct CellHolds {
    /// Read holds open in the cell: zero is `answer`'s fast path.
    holds_live: u32,
    entries: Vec<Option<Entry>>,
    vacant: Vec<u32>,
    /// The versions a hold names that are still their key's, in key order:
    /// `answer`'s probe.
    listed: Vec<(KeyOrder, u32)>,
    /// Queued entries, oldest first.
    queue: Vec<u32>,
    /// The retained account, bytes charged (ADR-0212 A1.1).
    retained_charge_bytes: u64,
}

impl CellHolds {
    /// The answer for a step about to free, move or edit `key`'s body:
    /// while the cell holds no read hold, one load and one branch.
    #[inline]
    pub fn answer(&self, key: VersionKey) -> Answer {
        // The plant: the no-hold branch removed, so every free and rewrite
        // probes the table: the canary of the fast path's cost.
        if self.holds_live == 0 && !cfg!(inf_canary_reply_answer_probes_always) {
            return Answer::Unheld(Unheld { key });
        }
        self.probe(key)
    }

    fn probe(&self, key: VersionKey) -> Answer {
        match self.listed.binary_search_by_key(&key.order(), |(order, _)| *order) {
            Ok(at) => Answer::Held(HeldMark { entry: self.listed[at].1 }),
            Err(_) => Answer::Unheld(Unheld { key }),
        }
    }

    /// The retained account's charged bytes, the cell's
    /// (`reply_retained_bytes`).
    #[must_use]
    pub fn retained_charge_bytes(&self) -> u64 {
        self.retained_charge_bytes
    }

    /// Read holds open in the cell.
    #[must_use]
    pub fn holds_live(&self) -> u32 {
        self.holds_live
    }

    /// Takes a read hold on `key`, the live version of its key.
    #[cfg(any(test, feature = "test-support"))]
    pub fn capture(&mut self, key: VersionKey) -> HoldId {
        let entry = match self.listed.binary_search_by_key(&key.order(), |(order, _)| *order) {
            Ok(at) => self.listed[at].1,
            Err(at) => {
                let fresh =
                    Entry { key, holds: 0, state: EntryState::Live, body: None, charge_bytes: 0 };
                let entry = self.occupy(fresh);
                self.listed.insert(at, (key.order(), entry));
                entry
            }
        };
        self.entry_mut(entry).holds += 1;
        self.holds_live += 1;
        HoldId(entry)
    }

    /// Returns a read hold: a Held version left with none becomes Queued, a
    /// gone one's entry leaves.
    #[cfg(any(test, feature = "test-support"))]
    pub fn return_hold(&mut self, hold: HoldId) {
        let HoldId(entry) = hold;
        let left = {
            let it = self.entry_mut(entry);
            it.holds -= 1;
            it.holds
        };
        self.holds_live -= 1;
        if left > 0 {
            return;
        }
        match self.entry_mut(entry).state {
            EntryState::Live => {
                let key = self.entry_mut(entry).key;
                self.unlist(key);
                self.vacate(entry);
            }
            EntryState::Held => {
                self.entry_mut(entry).state = EntryState::Queued;
                self.queue.push(entry);
            }
            EntryState::Gone => self.vacate(entry),
            EntryState::Queued => debug_assert!(false, "a Queued version has no hold"),
        }
    }

    #[cfg(any(test, feature = "test-support"))]
    fn occupy(&mut self, entry: Entry) -> u32 {
        if let Some(at) = self.vacant.pop() {
            self.entries[at as usize] = Some(entry);
            return at;
        }
        let at = u32::try_from(self.entries.len()).expect("hold entries fit in u32");
        self.entries.push(Some(entry));
        at
    }

    fn vacate(&mut self, entry: u32) {
        self.entries[entry as usize] = None;
        self.vacant.push(entry);
    }

    fn entry_mut(&mut self, entry: u32) -> &mut Entry {
        self.entries[entry as usize].as_mut().expect("a hold names a live entry")
    }

    fn unlist(&mut self, key: VersionKey) {
        if let Ok(at) = self.listed.binary_search_by_key(&key.order(), |(order, _)| *order) {
            self.listed.remove(at);
        }
    }

    /// A held retirement: the entry leaves the listing, is kept and charged
    /// at least the least charge (ADR-0212 A1.1).
    fn retire_held(&mut self, mark: HeldMark, body: Body, bytes: u64) {
        let charge = bytes.max(REPLY_RETAINED_CHARGE_BYTES_MIN);
        let key = {
            let entry = self.entry_mut(mark.entry);
            debug_assert_eq!(entry.state, EntryState::Live);
            entry.state = EntryState::Held;
            entry.body = Some(body);
            entry.charge_bytes = charge;
            entry.key
        };
        self.unlist(key);
        self.retained_charge_bytes += charge;
    }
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
            Lent::Named(id) => self.named.iter_mut().find_map(|side| {
                let at = side.binary_search_by_key(&id.0, |entry| entry.id.0).ok()?;
                Some(side[at].store.as_mut())
            }),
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

    /// How many of the cell's stores other than the lent one are
    /// materialized: the stores a retained free may reach.
    #[must_use]
    pub fn other_stores(&self) -> usize {
        let dbs = self.others.dbs.iter().flat_map(|side| side.iter()).flatten().count();
        dbs + self.others.named.iter().map(|side| side.len()).sum::<usize>()
    }

    /// Whether the hold table names a version of the lent store.
    pub(crate) fn names_lent_store(&self) -> bool {
        self.holds.entries.iter().flatten().any(|entry| entry.key.store == self.lent)
    }

    /// Retires a record extent (ADR-0212 D9): unheld, freed inline; held,
    /// kept at its address, charged, and out of its store's report.
    pub(crate) fn retire_record(
        &mut self,
        records: &mut HeldArena,
        (addr, len): (ArenaAddr, usize),
        answer: Answer,
    ) {
        match answer {
            Answer::Unheld(unheld) => {
                debug_assert_eq!(
                    unheld.key.addr,
                    addr.to_raw(),
                    "the answer names another version"
                );
                records.free(unheld, len);
            }
            Answer::Held(mark) => {
                records.retained.live_bytes += len as u64;
                records.retained.allocs += 1;
                self.holds.retire_held(mark, Body::Record { addr, len }, len as u64);
            }
        }
    }

    /// Retires a document payload: a blob or a tree takes the answer for
    /// its key; an inline body lies in its record, retired with it, so only
    /// the domain's counters move.
    pub(crate) fn retire_payload(
        &mut self,
        docs: &mut DocStore,
        store: StoreKey,
        payload: DocPayload,
    ) {
        let Some(addr) = payload_key(payload) else {
            docs.release_logical(payload);
            return;
        };
        match self.holds.answer(store.version(ArenaKind::Doc, addr)) {
            Answer::Unheld(unheld) => docs.release(payload, unheld),
            Answer::Held(mark) => {
                let bytes = docs.retain(payload);
                self.holds.retire_held(mark, Body::Doc(payload), bytes);
            }
        }
    }

    /// Frees the oldest Queued version where it lies, in `own` or another
    /// store of the cell; `false` when none is Queued.
    pub(crate) fn free_queued_oldest(&mut self, own: &mut CellStore) -> bool {
        if self.holds.queue.is_empty() {
            return false;
        }
        let entry = self.holds.queue.remove(0);
        let (key, body, charge) = {
            let it = self.holds.entry_mut(entry);
            debug_assert_eq!(it.state, EntryState::Queued);
            (it.key, it.body.take().expect("a Queued version keeps its body"), it.charge_bytes)
        };
        let lent = self.lent;
        let store = if key.store == lent {
            own
        } else {
            self.others.find(key.store).expect("a retained version's store is materialized")
        };
        // A release assert: a free in another instance frees another
        // version's bytes.
        assert_eq!(store.instance(), key.instance, "a retained free in another store instance");
        // The retained free moves no store's report: the bytes left it at
        // their retirement (ADR-0212 OD-13).
        let used = store.used_bytes();
        free_body(store, body);
        debug_assert_eq!(store.used_bytes(), used, "a retained free moved its store's report");
        self.holds.retained_charge_bytes -= charge;
        self.holds.vacate(entry);
        true
    }

    /// Unlinks and uncharges every entry of the lent store before its
    /// arenas are reset or dropped (ADR-0224 D2): a Held or Queued version leaves
    /// with the arena, and a hold on it learns at its own step.
    fn unlink_store(&mut self, store: &mut CellStore) {
        let instance = store.instance();
        let lent = self.lent;
        let holds = &mut *self.holds;
        holds.queue.retain(|entry| {
            holds.entries[*entry as usize].as_ref().is_some_and(|it| it.key.store != lent)
        });
        holds.listed.retain(|(order, _)| order.0 != lent);
        for at in 0..holds.entries.len() {
            let Some(entry) = holds.entries[at].as_mut() else { continue };
            if entry.key.store != lent || entry.state == EntryState::Gone {
                continue;
            }
            debug_assert_eq!(entry.key.instance, instance, "a store keeps one instance's entries");
            if let Some(body) = entry.body.take() {
                unretain(store, body);
                holds.retained_charge_bytes -= entry.charge_bytes;
            }
            entry.state = EntryState::Gone;
            if entry.holds == 0 {
                holds.entries[at] = None;
                holds.vacant.push(u32::try_from(at).expect("hold entries fit in u32"));
            }
        }
    }

    /// A flush: the store's retained entries unlinked and uncharged, then
    /// its arenas replaced whole under a new instance (ADR-0212 A1.3).
    pub(crate) fn reset_store(&mut self, store: &mut CellStore) {
        self.unlink_store(store);
        store.arena = HeldArena::new(store.cfg.arena, ArenaKind::Record);
        store.docs = new_docs(&store.cfg);
    }

    /// A namespace drop or the boot re-seed: the store's retained entries
    /// unlinked and uncharged, then the store dropped.
    pub(crate) fn drop_store(&mut self, mut store: Box<CellStore>) {
        self.unlink_store(&mut store);
        drop(store);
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
            idx: crate::index_maint::CellIndexes::new(),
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

/// A blob's or a tree's key address; `None` for a body in its record.
fn payload_key(payload: DocPayload) -> Option<u64> {
    match payload {
        DocPayload::None => None,
        #[cfg(feature = "doc")]
        DocPayload::Inline { .. } => None,
        #[cfg(feature = "doc")]
        DocPayload::Blob { addr, .. } => Some(addr.to_raw()),
        #[cfg(feature = "doc")]
        DocPayload::Tree { root, .. } => Some(root.to_raw()),
    }
}

/// The retained free of a body where it lies.
fn free_body(store: &mut CellStore, body: Body) {
    match body {
        Body::Record { addr, len } => store.arena.free_retained(addr, len),
        Body::Doc(payload) => store.docs.free_retained(payload),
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

    /// The hold table's answer for the record at `addr`.
    pub(crate) fn answer_record(&self, addr: ArenaAddr) -> Answer {
        self.lend.holds.answer(self.store_key().version(ArenaKind::Record, addr.to_raw()))
    }

    /// The hold table's answer for the document body at `addr` (a tape's
    /// blob address, a tree's root reference).
    #[cfg(feature = "doc")]
    pub(crate) fn answer_doc(&self, addr: u64) -> Answer {
        self.lend.holds.answer(self.store_key().version(ArenaKind::Doc, addr))
    }

    /// Retires the lent store's record at `(addr, len)` with `answer`.
    pub(crate) fn retire_record(&mut self, record: (ArenaAddr, usize), answer: Answer) {
        self.lend.retire_record(&mut self.store.arena, record, answer);
    }

    /// Retires a document payload of the lent store.
    pub(crate) fn retire_payload(&mut self, payload: DocPayload) {
        let store = self.store_key();
        self.lend.retire_payload(&mut self.store.docs, store, payload);
    }

    /// Frees the cell's oldest Queued version where it lies; `false` when
    /// none is Queued.
    pub fn free_queued_oldest(&mut self) -> bool {
        self.lend.free_queued_oldest(self.store)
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
            Lent::Db(_) => None,
            Lent::Named(id) => {
                let at = self.named_position(id).ok()?;
                self.lend_position(holds, self.dbs.len() + at)
            }
        }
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

#[cfg(test)]
mod tests {
    use inf_foundation::CellId;
    use inf_foundation::bounded::CapCensus;
    use inf_log::NsId;

    use crate::Keyspace;
    use crate::ns::{NsMode, NsSpec};
    use crate::store::{Lent, StoreConfig};

    use super::{Answer, ArenaKind};

    fn memory_spec(id: u32, name: &[u8]) -> NsSpec {
        NsSpec {
            id: NsId(id),
            name: name.to_vec(),
            mode: NsMode::Memory,
            fsync: None,
            policy: None,
            maxmemory: None,
            tier: None,
        }
    }

    /// ADR-0224 D1: a lend holds its store and every other materialized
    /// store of the cell, whichever it lends; a named store materialized
    /// before one of lower id is still found by its id (the named stores
    /// are kept in id order), and an unheld lend is `None`.
    #[test]
    fn a_lend_holds_every_other_store_of_its_cell() {
        let mut ks = Keyspace::new(StoreConfig::default());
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

    /// ADR-0212 D9: while the cell holds no read hold, the answer is one
    /// load and one branch and never reads the listing. The test lists a
    /// version under a hold count of zero, a state no capture leaves, so an
    /// answer that probes anyway (the canary's build) reads it and answers
    /// Held.
    #[test]
    fn an_answer_with_no_hold_in_the_cell_reads_no_listing() {
        let mut ks = Keyspace::new(StoreConfig::default());
        let store = ks.db_mut(0);
        let key = store.store_key().version(ArenaKind::Record, 64);
        let hold = store.lend.holds.capture(key);
        assert!(matches!(store.lend.holds.answer(key), Answer::Held(_)), "a held version");
        store.lend.holds.holds_live = 0;
        let answer = store.lend.holds.answer(key);
        assert!(matches!(answer, Answer::Unheld(_)), "the no-hold branch read the listing");
        store.lend.holds.holds_live = 1;
        store.lend.holds.return_hold(hold);
        assert_eq!(store.lend.holds.holds_live(), 0);
    }

    /// An in-place write takes its address from the hold table's answer,
    /// so a proof reaches only the version it names: one for a version of
    /// the document arena writes nothing in the record arena.
    #[cfg(debug_assertions)]
    #[test]
    #[should_panic(expected = "the answer names the other arena's version")]
    fn a_proof_for_the_other_arena_writes_nothing_here() {
        let mut ks = Keyspace::new(StoreConfig::default());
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
        let mut ks = Keyspace::new(cfg);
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

        let mut ks = Keyspace::new(StoreConfig::default());
        let census = CapCensus::new(CellId(0)).0;
        ks.ns_create(memory_spec(17, b"reserved"), &census).expect("create");
        let before = {
            let mut store = ks.ns_store_mut(NsId(17)).expect("registered");
            store.set(b"k", b"v", SetOptions::default(), Nanos(1)).expect("set");
            let (addr, _) = store.resolve(b"k", Nanos(1)).expect("k");
            let key = store.store_key().version(ArenaKind::Record, addr.to_raw());
            if held {
                let _ = store.lend.holds.capture(key);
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
    /// and the retained free moves it no further (ADR-0212 OD-13). Two cells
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
        let mut held = Keyspace::new(cfg);
        let mut plain = Keyspace::new(cfg);
        write(&mut held, &mut parser, 1);
        write(&mut plain, &mut parser, 1);

        let (holds, charge) = {
            let mut store = held.db_mut(0);
            let at = store.store_key();
            let mut holds = Vec::new();
            let mut charge = 0;
            let floor = crate::limits::REPLY_RETAINED_CHARGE_BYTES_MIN;
            let (addr, len) = store.resolve(b"string", NOW).expect("string");
            holds.push(store.lend.holds.capture(at.version(ArenaKind::Record, addr.to_raw())));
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
                holds.push(store.lend.holds.capture(at.version(ArenaKind::Doc, body)));
                charge += bytes.max(floor);
            }
            (holds, charge)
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
        {
            let mut store = held.db_mut(0);
            for hold in holds {
                store.lend.holds.return_hold(hold);
            }
            let mut freed = 0;
            while store.free_queued_oldest() {
                freed += 1;
            }
            assert_eq!(freed, 3);
            assert_eq!(store.cell().holds().retained_charge_bytes(), 0);
        }
        assert_eq!(comparable(report(&held)), comparable(before), "the retained free");
        assert_eq!(report(&held), report(&plain), "every field, once freed");
        assert_eq!(used(&held), used(&plain));
    }
}
