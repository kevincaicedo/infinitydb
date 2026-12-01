//! The writer's index half at the detached inbox, which the simulator
//! drives as the node's thread does: every message sequence against a port
//! of the lifecycle model's writer, which shares no code with it. After
//! each message `META` is decoded from the file system as a boot decodes
//! it, and the hint and the counters are read as a cell reads them. A
//! failure opens with the property it breaks.
#![cfg(feature = "doc")]

use std::collections::BTreeSet;
use std::path::Path;
use std::sync::Arc;

use inf_foundation::CellCount;
use inf_log::NsId;
use inf_log::fs::SegmentFs;
use inf_log::fs::mem::MemFs;
use inf_store::{
    INDEXES_PER_NODE_MAX, IndexCatalog, IndexDeclaration, IndexDelta, IndexId, IndexKeyType,
    IndexPair, IndexSpec, IndexState, Keyspace, NsCatalog, NsExport, NsMode, NsSpec,
    ReadinessDelta, StoreConfig,
};

use super::{ControlHandle, ControlInbox, DdlNotice, INDEX_SLOTS};
use crate::limits::READINESS_PAIRS_PER_SWAP_MAX;

const DIR: &str = "/node";
/// Two named namespaces; database 0 stands for one that is never dropped.
const NAMED: [u32; 2] = [16, 17];
const DB: u32 = 0;

fn namespace(id: u32) -> NsSpec {
    NsSpec {
        id: NsId(id),
        name: format!("ns{id}").into_bytes(),
        mode: NsMode::Memory,
        fsync: None,
        policy: None,
        maxmemory: None,
        tier: None,
    }
}

fn program() -> Vec<u8> {
    inf_doc::path::compile(b"$.price").expect("a valid path").as_bytes().to_vec()
}

fn record(id: u32, ns: u32, state: IndexState) -> IndexSpec {
    IndexSpec {
        id: IndexId(id),
        generation: u64::from(id),
        ns: NsId(ns),
        name: format!("by{id}").into_bytes(),
        program: program(),
        key_type: IndexKeyType::I64,
        state,
    }
}

/// A section of `entries`, its counters past them.
fn section(entries: Vec<IndexSpec>) -> IndexCatalog {
    let top = entries.iter().map(|r| r.id.0).max().unwrap_or(0);
    IndexCatalog { next_id: top + 1, next_generation: u64::from(top) + 1, entries }
}

/// `export` claiming `index`, in the build whose exports have an index
/// section; no other build's export can.
fn claiming(export: NsExport, index: &IndexCatalog) -> NsExport {
    #[cfg(inf_canary_idx_snapshot_wins)]
    let export = NsExport { index: Some(index.clone()), ..export };
    let _ = index;
    export
}

/// The port of the model's writer: what it holds, derived from messages
/// alone.
#[derive(Clone)]
struct Model {
    recs: Vec<IndexSpec>,
    next_id: u32,
    next_generation: u64,
    live: BTreeSet<u32>,
    hint: Vec<u64>,
    stale: u64,
    applied: u64,
    confirmed: u64,
}

impl Model {
    fn of(catalog: &NsCatalog) -> Model {
        let dropping = |r: &&IndexSpec| r.state != IndexState::Dropping;
        let mut model = Model {
            recs: catalog.index.entries.iter().filter(dropping).cloned().collect(),
            next_id: catalog.index.next_id,
            next_generation: catalog.index.next_generation,
            live: catalog.entries.iter().map(|e| e.id.0).collect(),
            hint: Vec::new(),
            stale: 0,
            applied: 0,
            confirmed: 0,
        };
        model.recs.sort_by_key(|r| r.id.0);
        model.derive();
        model
    }

    fn derive(&mut self) {
        let of = |r: &IndexSpec| if r.state == IndexState::Ready { r.generation } else { 0 };
        self.hint = self.recs.iter().map(of).collect();
        self.hint.resize(INDEXES_PER_NODE_MAX, 0);
    }

    /// One readiness delta; whether it must be written.
    fn ready(&mut self, pair: IndexPair) -> bool {
        let exact = |r: &&mut IndexSpec| (r.id, r.generation) == (pair.id, pair.generation);
        match self.recs.iter_mut().find(exact) {
            None => self.stale += 1,
            Some(r) if r.state == IndexState::Ready => self.confirmed += 1,
            Some(r) => {
                r.state = IndexState::Ready;
                self.applied += 1;
                return true;
            }
        }
        false
    }

    fn drop_namespace(&mut self, ns: u32) {
        self.live.remove(&ns);
        self.recs.retain(|r| r.ns.0 != ns);
        self.derive();
    }
}

struct Rig {
    fs: MemFs,
    control: Arc<ControlHandle>,
    inbox: ControlInbox,
    model: Model,
}

impl Rig {
    /// A boot of a catalog that holds `index`, both namespaces live.
    fn of(index: IndexCatalog) -> Rig {
        let seed = NsExport::new(40, NAMED.map(namespace).to_vec()).with_index(index);
        let fs = MemFs::new();
        fs.create_dir_all(Path::new(DIR)).expect("the data directory");
        inf_log::meta::write_meta(&fs, Path::new(DIR), &seed.encode()).expect("seed META");
        Rig::boot(fs)
    }

    fn boot(fs: MemFs) -> Rig {
        let meta = super::load_catalog_from(&fs, Path::new(DIR));
        let meta = meta.unwrap_or_else(|e| panic!("writer.floors_cover: a boot refuses META: {e}"));
        let meta = meta.expect("META exists");
        let cells = CellCount::new(2).expect("two cells");
        let parts = ControlHandle::detached_with_catalog::<MemFs>(Some(&meta), cells, 0);
        let (control, inbox, _issuers, _tier) = parts.expect("the catalog boots");
        let rig = Rig { fs, control, inbox, model: Model::of(&meta) };
        rig.judge_hint("writer.hint_derived: a boot");
        rig
    }

    fn meta(&self) -> NsCatalog {
        let meta = super::load_catalog_from(&self.fs, Path::new(DIR));
        meta.unwrap_or_else(|e| panic!("writer.floors_cover: META does not decode: {e}"))
            .expect("META exists")
    }

    fn drain(&mut self) {
        self.inbox.drain(&self.fs, Path::new(DIR)).expect("the META swap");
    }

    fn judge_hint(&self, at: &str) {
        let board = self.control.index_board();
        let hint: Vec<u64> = (0..INDEX_SLOTS).map(|slot| board.hint(slot)).collect();
        assert_eq!(hint, self.model.hint, "{at}");
    }

    /// `META` and the hint are the model's, as is every counter.
    fn judge(&self, property: &str) {
        let meta = self.meta();
        let dropping = meta.index.entries.iter().find(|r| r.state == IndexState::Dropping);
        assert_eq!(dropping, None, "writer.dropping_removed");
        assert_eq!(meta.index.entries, self.model.recs, "{property}: the records");
        let counters = (meta.index.next_id, meta.index.next_generation);
        let floors = (self.model.next_id, self.model.next_generation);
        assert_eq!(counters, floors, "writer.floors_cover: the counters");
        let named: BTreeSet<u32> = meta.entries.iter().map(|e| e.id.0).collect();
        assert_eq!(named, self.model.live, "the namespace section");
        self.judge_counts();
        self.judge_hint("writer.hint_derived: at rest");
    }

    fn judge_counts(&self) {
        let g = &self.control.gauges;
        assert_eq!(g.idx_delta_stale(), self.model.stale, "writer.stale_counted");
        let counts = (g.idx_readiness_applied(), g.idx_readiness_confirmed());
        assert_eq!(counts, (self.model.applied, self.model.confirmed), "writer.readiness_outcome");
    }

    /// `pairs` posted together, as one tick of cell 0 posts them.
    fn report(&mut self, pairs: &[IndexPair]) {
        let before = self.control.persisted_epoch();
        let mut writes = false;
        for pair in pairs {
            assert!(self.control.report_ready(ReadinessDelta(*pair)), "the inbox has room");
            writes |= self.model.ready(*pair);
        }
        self.model.derive();
        self.drain();
        let swaps = self.control.persisted_epoch() - before;
        assert_eq!(swaps, u64::from(writes), "writer.confirmed_writes_nothing: {pairs:?}");
        self.judge("writer.ready_by_delta");
    }

    fn export(&self) -> NsExport {
        NsExport::new(40, self.model.live.iter().map(|id| namespace(*id)).collect())
    }

    /// A `SET`, its export claiming `index` where an export can.
    fn set(&mut self, index: &IndexCatalog) {
        drop(self.control.request_set(claiming(self.export(), index), NsId(NAMED[0])));
        self.drain();
        self.judge("writer.snapshot_inert: a SET");
    }

    /// A namespace `DROP`, fanned, its export claiming `index`.
    fn drop_namespace(&mut self, ns: u32, index: &IndexCatalog) {
        let export = claiming(self.export(), index);
        drop(self.control.request_drop(export, NsId(ns), false));
        self.model.drop_namespace(ns);
        self.drain();
        self.control.post_notice(DdlNotice::DropFanned { id: NsId(ns), stamp: None });
        self.drain();
        self.judge("writer.snapshot_inert: a DROP");
    }

    /// The book's declaration of the counters' next pair, carried by the
    /// next payload.
    fn declare(&mut self, ns: u32) {
        let pair =
            IndexPair { id: IndexId(self.model.next_id), generation: self.model.next_generation };
        let name = format!("by{}", pair.id.0).into_bytes();
        let declared =
            IndexDeclaration::try_new(pair, NsId(ns), name, program(), IndexKeyType::I64);
        let delta = IndexDelta::Create(declared.expect("a valid declaration"));
        let live = self.inbox.writer.namespaces.entries.clone();
        let verdict = self.inbox.writer.book.apply(delta, &live);
        assert_eq!(verdict, inf_store::ddl::IndexVerdict::Accepted);
        let spec = record(pair.id.0, ns, IndexState::Declared);
        self.model.recs.push(IndexSpec { generation: pair.generation, ..spec });
        self.model.next_id += 1;
        self.model.next_generation += 1;
        self.model.derive();
        self.set(&IndexCatalog::default());
    }
}

fn pair(id: u32) -> IndexPair {
    IndexPair { id: IndexId(id), generation: u64::from(id) }
}

/// K11: an export that claims every record `Ready`, a retired record, every
/// record `Declared`, or none, on a `SET` and on a `DROP`.
#[test]
fn no_export_reaches_the_index_catalog() {
    let held = || vec![record(2, DB, IndexState::Ready), record(3, NAMED[1], IndexState::Declared)];
    let every = |state| section(held().into_iter().map(|r| IndexSpec { state, ..r }).collect());
    let retired = section([vec![record(1, DB, IndexState::Ready)], held()].concat());
    let none = IndexCatalog { next_id: 4, next_generation: 4, entries: Vec::new() };
    let (ready, declared) = (every(IndexState::Ready), every(IndexState::Declared));
    for claimed in [ready, retired, declared, none] {
        let mut rig = Rig::of(section(held()));
        rig.set(&claimed);
        rig.drop_namespace(NAMED[0], &claimed);
        let rig = Rig::boot(rig.fs);
        rig.judge("writer.snapshot_inert: a boot");
    }
}

/// A delta of a ready record is confirmed, one of no record is stale, and
/// neither writes `META`; a batch that applies one writes once.
#[test]
fn only_an_applied_delta_writes_and_only_a_dropped_one_is_stale() {
    let records = vec![record(1, DB, IndexState::Ready), record(2, DB, IndexState::Backfilling)];
    let mut rig = Rig::of(section(records));
    rig.report(&[pair(1)]);
    rig.report(&[pair(9), IndexPair { generation: 1, ..pair(2) }]);
    rig.report(&[pair(9), pair(1), pair(2), pair(2)]);
    rig.report(&[pair(1), pair(2)]);
}

/// One swap for the deltas queued together, up to a batch's bound; a batch
/// ends at another message; a full inbox refuses and loses nothing.
#[test]
fn a_batch_is_one_swap() {
    let cap = u32::try_from(READINESS_PAIRS_PER_SWAP_MAX).expect("a small cap");
    let all = || section((1..=cap).map(|id| record(id, DB, IndexState::Declared)).collect());
    let pairs: Vec<IndexPair> = (1..=cap).map(pair).collect();
    for count in [1, READINESS_PAIRS_PER_SWAP_MAX - 1, READINESS_PAIRS_PER_SWAP_MAX] {
        Rig::of(all()).report(&pairs[..count]);
    }
    // One past the bound: the last delta is the next batch's, confirmed.
    let mut rig = Rig::of(all());
    rig.report(&[pairs.as_slice(), &[pair(1)]].concat());
    // A `SET` between two deltas: three swaps, in queue order.
    let mut rig = Rig::of(all());
    assert!(rig.control.report_ready(ReadinessDelta(pair(1))));
    drop(rig.control.request_set(rig.export(), NsId(NAMED[0])));
    assert!(rig.control.report_ready(ReadinessDelta(pair(2))));
    rig.model.ready(pair(1));
    rig.model.ready(pair(2));
    rig.model.derive();
    rig.drain();
    assert_eq!(rig.control.persisted_epoch(), 3);
    rig.judge("writer.ready_by_delta");
    // A full inbox.
    let mut rig = Rig::of(all());
    let sent = (0..300).filter(|_| rig.control.report_ready(ReadinessDelta(pair(1)))).count();
    assert_eq!(sent, 256, "a refused send is the next tick's");
    rig.model.ready(pair(1));
    rig.model.confirmed += 255;
    rig.model.derive();
    rig.drain();
    assert_eq!(rig.control.persisted_epoch(), 1, "one swap, the other batches confirmed");
    rig.judge("writer.ready_by_delta");
}

/// A swap that fails publishes nothing: no hint, no word. The host stops.
#[test]
fn the_hint_names_only_what_is_durable() {
    let mut rig = Rig::of(section(vec![record(1, DB, IndexState::Declared)]));
    assert!(rig.control.report_ready(ReadinessDelta(pair(1))));
    assert!(rig.inbox.drain(&rig.fs, Path::new("/gone")).is_err(), "the swap fails");
    assert_eq!(rig.control.index_board().hint(0), 0, "writer.hint_durable: before its swap");
    assert_eq!(rig.control.persisted_epoch(), 0);
    let rig = Rig::boot(rig.fs);
    assert_eq!(rig.meta().index.entries[0].state, IndexState::Declared);
}

/// A boot derives the hint of every ready record before it answers.
#[test]
fn a_boot_derives_the_hint() {
    let ready = vec![record(1, DB, IndexState::Declared), record(2, DB, IndexState::Ready)];
    let rig = Rig::of(section(ready));
    assert_eq!(rig.control.index_board().hint(1), 2, "writer.hint_derived");
}

/// A legacy `Dropping` record: neither the book nor a cell seeds it, and the
/// first swap's payload lacks it, a readiness one or a namespace one.
#[test]
fn a_dropping_record_leaves_at_the_first_swap() {
    let legacy = || {
        section(vec![record(1, DB, IndexState::Dropping), record(2, DB, IndexState::Backfilling)])
    };
    let mut rig = Rig::of(legacy());
    let mut cell = Keyspace::new(StoreConfig::default());
    let census = inf_foundation::bounded::CapCensus::new(inf_foundation::CellId(0)).0;
    cell.seed_catalog(&rig.meta(), &census).expect("the cell seeds");
    assert!(cell.idx_registry().get_by_id(IndexId(1)).is_none());
    rig.report(&[pair(2)]);
    Rig::of(legacy()).set(&IndexCatalog::default());
}

/// Ten quiet ticks of cell 0 after a namespace `DROP` moved the ranks: it
/// sends nothing once the hint names what it serves.
#[test]
fn cell_0_goes_quiet_after_a_rank_shift() {
    let records = vec![record(1, NAMED[0], IndexState::Ready), record(2, DB, IndexState::Ready)];
    let mut rig = Rig::of(section(records));
    let mut cell = Keyspace::new(StoreConfig::default());
    let census = inf_foundation::bounded::CapCensus::new(inf_foundation::CellId(0)).0;
    cell.seed_catalog(&rig.meta(), &census).expect("the cell seeds");
    for id in [IndexId(1), IndexId(2)] {
        cell.idx_registry_mut().set_catalog_state(id, IndexState::Ready).expect("an edge");
    }
    drop(rig.control.request_drop(rig.export(), NsId(NAMED[0]), false));
    rig.model.drop_namespace(NAMED[0]);
    rig.drain();
    cell.ns_drop_uncataloged(b"ns16").expect("the cell applies the drop");
    for _ in 0..10 {
        let board = Arc::clone(rig.control.index_board());
        for pair in cell.idx_ready_unconfirmed(|slot| board.hint(slot)) {
            assert!(rig.control.report_ready(ReadinessDelta(pair)));
        }
        rig.drain();
    }
    let confirmed = rig.control.gauges.idx_readiness_confirmed();
    assert_eq!(confirmed, 0, "writer.hint_derived: cell 0 still sends on a quiet node");
    rig.judge("writer.ns_live");
}

/// A payload carries the counters past what the book accepted: a boot
/// decodes it, and issues no pair again.
#[test]
fn a_payload_carries_the_books_counters() {
    let mut rig = Rig::of(IndexCatalog::default());
    rig.declare(DB);
    rig.declare(NAMED[0]);
    rig.drop_namespace(NAMED[0], &IndexCatalog::default());
    let mut rig = Rig::boot(rig.fs);
    rig.judge("writer.floors_cover: a boot");
    assert_eq!((rig.model.next_id, rig.model.next_generation), (3, 3));
    rig.declare(DB);
}

/// The first readiness swap of a boot writes the section it read, and one
/// inside a DDL's window writes the section that DDL shaped: a `DROP`'s
/// namespace does not return, before or after its notice.
#[test]
fn a_readiness_swap_writes_the_section_last_written() {
    let records = || (1..=3).map(|id| record(id, DB, IndexState::Declared)).collect();
    let mut rig = Rig::of(section(records()));
    let retained = |rig: &Rig| rig.control.gauges.catalog_ns_retained_bytes();
    let encoded = |rig: &Rig| rig.meta().encode().len() - index_bytes(&rig.meta()) - 1;
    assert_eq!(retained(&rig), encoded(&rig) as u64, "the boot's section");
    rig.report(&[pair(1)]);
    drop(rig.control.request_drop(rig.export(), NsId(NAMED[1]), false));
    rig.model.drop_namespace(NAMED[1]);
    rig.drain();
    rig.report(&[pair(2)]);
    rig.control.post_notice(DdlNotice::DropFanned { id: NsId(NAMED[1]), stamp: None });
    rig.drain();
    rig.report(&[pair(3)]);
    assert_eq!(retained(&rig), encoded(&rig) as u64, "the dropped namespace's entry is gone");
}

/// The index section's bytes: a v3 payload's, less the same one's as v2.
fn index_bytes(catalog: &NsCatalog) -> usize {
    let bare = NsCatalog { index: IndexCatalog::default(), ..catalog.clone() };
    catalog.encode().len() - bare.encode().len()
}

/// Any sequence of messages and boots: `META`'s index section, the hint and
/// the counters are the model's after each.
#[test]
fn every_payload_is_the_books() {
    let mut reached = [0u32; 6];
    for seed in 0..96u64 {
        let mut draw = seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1;
        let mut below = move |n: u64| {
            draw ^= draw << 13;
            draw ^= draw >> 7;
            draw ^= draw << 17;
            draw % n
        };
        let mut rig = Rig::of(section(vec![
            record(1, DB, IndexState::Dropping),
            record(2, NAMED[0], IndexState::Ready),
            record(3, DB, IndexState::Backfilling),
        ]));
        // The legacy record leaves at the first swap.
        rig.set(&IndexCatalog::default());
        for _ in 0..40 {
            let op = below(6) as usize;
            let forged = section(vec![record(1, DB, IndexState::Ready)]);
            match op {
                0 if rig.model.recs.len() < 8 => rig.declare(DB),
                1 => rig.set(&forged),
                2 if below(6) == 0 && !rig.model.live.is_empty() => {
                    let ns = *rig.model.live.first().expect("one is live");
                    rig.drop_namespace(ns, &forged);
                }
                3 => rig = Rig::boot(rig.fs),
                4 => {
                    let top = u64::from(rig.model.next_id) + 1;
                    let mut named = || pair(u32::try_from(1 + below(top)).expect("small"));
                    let pairs = [named(), named(), named()];
                    rig.report(&pairs);
                }
                _ => {
                    if let Some(held) = rig.model.recs.last().cloned() {
                        rig.report(&[IndexPair { id: held.id, generation: held.generation }]);
                    }
                }
            }
            reached[op] += 1;
            rig.judge("writer.book_is_durable");
        }
        let m = &rig.model;
        reached[5] += u32::from(m.stale > 0 && m.applied > 0 && m.confirmed > 0);
    }
    assert!(reached.iter().all(|n| *n > 0), "VACUOUS: {reached:?}");
}
