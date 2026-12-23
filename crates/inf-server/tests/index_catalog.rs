#![allow(
    clippy::disallowed_methods,
    reason = "test-only: filesystem fixtures outside cell code (ADR-0144 D5)"
)]
//! M4.5-S03 (ADR-0216 D7, D8, D13): the index declaration lifecycle across the
//! control plane — the 8-cell propagation race (no planning before the
//! last owning cell reports ready), drop-during-query typed binding
//! failure, and the restart path through the real `META` swap (catalog
//! persist → load → seed, the ADR-0216 D8 semantics over actual files).

#![cfg(feature = "doc")]

use inf_log::fs::SegmentFs as _;
use inf_server::{ControlHandle, StdSegmentFs, load_catalog};
use inf_store::{
    FsyncClass, IndexBindError, IndexCatalog, IndexDeclaration, IndexId, IndexPair, IndexSpec,
    IndexState, Keyspace, NsCatalog, NsExport, NsId, NsMode, NsSpec, ReadinessDelta, StoreConfig,
};

#[path = "../../../tests/crash-matrix/receipt.rs"]
mod receipt;

const CELLS: u16 = 8;

fn ledger_spec() -> NsSpec {
    NsSpec {
        id: NsId(16),
        name: b"ledger".to_vec(),
        mode: NsMode::Durable,
        fsync: Some(FsyncClass::Everysec),
        policy: None,
        maxmemory: None,
        tier: None,
        path_entries_max: None,
    }
}

fn idx_spec(id: u32, generation: u64, name: &[u8]) -> IndexSpec {
    IndexSpec {
        id: IndexId(id),
        generation,
        ns: NsId(16),
        name: name.to_vec(),
        program: inf_doc::path::compile(b"$.price").expect("valid path").as_bytes().to_vec(),
        key_type: inf_store::IndexKeyType::F64,
        state: IndexState::Declared,
    }
}

fn cell_count() -> inf_foundation::CellCount {
    inf_foundation::CellCount::new(CELLS).expect("eight cells")
}

/// Eight cells' registries plus the control handle — the DDL fan's
/// destination set, driven directly (the wire-level verbs are not driven
/// here). The
/// control plane boots from a catalog naming `ledger`, so its counter is
/// past `ledger`'s id as every `META` it writes must be.
fn fleet() -> (Vec<Keyspace>, std::sync::Arc<ControlHandle>, inf_server::ControlInbox) {
    let census = inf_foundation::bounded::CapCensus::new(inf_foundation::CellId(0)).0;
    let seed = inf_store::NsCatalog {
        next_id: ledger_spec().id.0 + 1,
        entries: vec![ledger_spec()],
        index: inf_store::IndexCatalog::default(),
        dropped: Vec::new(),
    };
    let (fs, dir) = (inf_log::fs::mem::MemFs::new(), std::path::Path::new("/node"));
    fs.create_dir_all(dir).expect("the data directory");
    inf_log::meta::write_meta(&fs, dir, &seed.encode()).expect("seed META");
    let seed = inf_store::DurableCatalog::open(&fs, dir).expect("META opens");
    let (control, inbox, _issuers, _tier) =
        ControlHandle::detached_with_catalog::<StdSegmentFs>(&seed, cell_count(), 0)
            .expect("the catalog boots");
    let mut cells = Vec::new();
    for _ in 0..CELLS {
        let mut ks = Keyspace::new(
            StoreConfig::default(),
            &inf_foundation::bounded::CapCensus::new(inf_foundation::CellId(0)).0,
        );
        ks.ns_create(ledger_spec(), &census).expect("ns create");
        cells.push(ks);
    }
    (cells, control, inbox)
}

/// The S03 propagation race AC: create on an 8-cell node — the catalog
/// must not flip to `ready` (and planning must refuse) until the last
/// owning cell reports ready at the exact generation.
#[test]
fn no_planning_until_the_last_cell_reports_ready() {
    let (mut cells, control, _inbox) = fleet();
    let (id, generation) = (IndexId(1), 1u64);
    let slot = 0usize;
    // Fan: declare on every cell, then start backfill everywhere.
    for ks in &mut cells {
        ks.idx_create(idx_spec(id.0, generation, b"by-price")).expect("fan apply");
        ks.idx_set_catalog_state(id, IndexState::Backfilling).expect("edge");
        ks.idx_set_cell_state(id, IndexState::Backfilling).expect("edge");
    }
    let board = control.index_board();
    // Cells complete their walks one at a time; before the last report
    // the fleet check must hold the catalog in `backfilling` and every
    // compile check must refuse typed.
    for cell in 0..CELLS {
        assert!(!board.fleet_ready(slot, generation), "cell {cell} has not reported yet");
        for ks in &cells {
            assert_eq!(
                ks.idx_registry().validate_binding(NsId(16), id, generation),
                Err(IndexBindError::NotReady(IndexState::Backfilling)),
                "planning refused while any cell is behind"
            );
        }
        cells[usize::from(cell)].idx_set_cell_state(id, IndexState::Ready).expect("edge");
        board.publish_ready(cell, slot, generation);
    }
    assert!(board.fleet_ready(slot, generation), "all cells reported");
    // A stale-generation report is never ready (the rebuild ABA guard).
    assert!(!board.fleet_ready(slot, generation + 1));
    // The catalog flip fans; planning opens on every cell.
    for ks in &mut cells {
        ks.idx_set_catalog_state(id, IndexState::Ready).expect("edge");
        ks.idx_registry().validate_binding(NsId(16), id, generation).expect("plans");
    }
}

/// Drop-during-query: a cursor bound to `{id, generation}` fails typed
/// the moment the catalog mirrors through `dropping`, and stays failed
/// (UnknownIndex) after teardown — never a wrong page.
#[test]
fn drop_during_query_fails_the_binding_typed() {
    let (mut cells, control, _inbox) = fleet();
    let (id, generation) = (IndexId(1), 1u64);
    for ks in &mut cells {
        ks.idx_create(idx_spec(id.0, generation, b"by-price")).expect("fan apply");
        ks.idx_set_catalog_state(id, IndexState::Backfilling).expect("edge");
        ks.idx_set_catalog_state(id, IndexState::Ready).expect("edge");
    }
    // A standing cursor binds {ns, id, generation}; the drop mirrors
    // through `dropping` first (§3.1), then cells tear down.
    cells[0].idx_registry().validate_binding(NsId(16), id, generation).expect("bound");
    for ks in &mut cells {
        ks.idx_set_catalog_state(id, IndexState::Dropping).expect("edge");
    }
    assert_eq!(
        cells[0].idx_registry().validate_binding(NsId(16), id, generation),
        Err(IndexBindError::NotReady(IndexState::Dropping))
    );
    for (cell, ks) in cells.iter_mut().enumerate() {
        control.index_board().clear(cell as u16, 0);
        ks.idx_drop_finish(id).expect("teardown");
    }
    assert_eq!(
        cells[0].idx_registry().validate_binding(NsId(16), id, generation),
        Err(IndexBindError::UnknownIndex)
    );
    // Re-creating under the same name takes a fresh id + generation —
    // the old binding can never resolve against the successor.
    let (id2, generation2) = (IndexId(2), 2u64);
    cells[0].idx_create(idx_spec(id2.0, generation2, b"by-price")).expect("recreate");
    assert_eq!(
        cells[0].idx_registry().validate_binding(NsId(16), id, generation),
        Err(IndexBindError::UnknownIndex)
    );
}

/// The restart AC over the real control-plane store: a boot seeds the
/// writer's book from `META`, a namespace `SET` whose cell holds no index
/// is swapped through the inbox drain (the exact control-thread path), and
/// the next boot reads the declarations back — states map per ADR-0216 D8,
/// the counters never regress, and driving the rebuild to completion
/// restores `ready`.
#[test]
fn declarations_survive_restart_through_the_meta_swap() {
    let census = inf_foundation::bounded::CapCensus::new(inf_foundation::CellId(0)).0;
    let dir =
        std::env::temp_dir().join(format!("inf-m45-s03-meta-{}-{}", std::process::id(), line!()));
    std::fs::create_dir_all(&dir).expect("mkdir");
    let (ready_id, ready_generation) = (IndexId(1), 1u64);
    let dropping_id = IndexId(2);
    let ready = IndexSpec { state: IndexState::Ready, ..idx_spec(1, 1, b"was-ready") };
    let dropping = IndexSpec { state: IndexState::Dropping, ..idx_spec(2, 2, b"mid-drop") };
    let index =
        inf_store::IndexCatalog { next_id: 3, next_generation: 3, entries: vec![ready, dropping] };
    let seed = inf_store::NsExport::new(17, vec![ledger_spec()]).with_index(index);
    inf_log::meta::write_meta(&StdSegmentFs, &dir, &seed.encode()).expect("seed META");
    let boot = inf_store::DurableCatalog::open(&StdSegmentFs, &dir).expect("META opens");
    let (control, mut inbox, _issuers, _tier) =
        ControlHandle::detached_with_catalog::<StdSegmentFs>(&boot, cell_count(), 0)
            .expect("the catalog boots");
    let mut origin = Keyspace::new(
        StoreConfig::default(),
        &inf_foundation::bounded::CapCensus::new(inf_foundation::CellId(0)).0,
    );
    origin.ns_create(ledger_spec(), &census).expect("ns create");
    drop(control.request_set(origin.export_catalog(control.next_ns_id()), NsId(16)));
    inbox.drain(&StdSegmentFs, &dir).expect("META swap");
    assert_eq!(control.persisted_epoch(), 1, "the swap answered: the word covers its request");

    // "Reboot": load the catalog, re-seed control plane + a fresh cell.
    let loaded = load_catalog(&dir).expect("readable").expect("present");
    let counters = (loaded.index.next_id, loaded.index.next_generation);
    assert_eq!(counters, (3, 3), "ids and generations never regress");
    let mut fresh = Keyspace::new(
        StoreConfig::default(),
        &inf_foundation::bounded::CapCensus::new(inf_foundation::CellId(0)).0,
    );
    fresh.seed_catalog(&loaded, &census).expect("seed");
    let reg = fresh.idx_registry();
    assert!(reg.get_by_id(dropping_id).is_none(), "dropping resumed its drop");
    let survivor = reg.get_by_id(ready_id).expect("declaration survives");
    assert_eq!(survivor.state, IndexState::Backfilling, "readiness regresses at boot (D4)");
    assert_eq!(survivor.generation, ready_generation, "no boot generation bump (D4)");
    assert_eq!(reg.was_ready(ready_id), Some(true), "the S06 sidecar hint");
    // Rebuild completes → the pre-crash-ready index serves again.
    fresh.idx_set_catalog_state(ready_id, IndexState::Ready).expect("edge");
    fresh
        .idx_registry()
        .validate_binding(NsId(16), ready_id, ready_generation)
        .expect("ready again after rebuild");
    std::fs::remove_dir_all(&dir).ok();
}

/// One acceptance of each kind the catalog writer swaps for.
#[derive(Clone, Copy, Debug)]
enum Acceptance {
    /// A namespace `DROP` of `ns17`.
    NsDrop,
    /// A declaration delta: the `Create` of the counters' next pair.
    Declare,
    /// Cell 0's readiness delta of the `Backfilling` index.
    Ready,
}

/// A detached node on a fresh file system, booted from a catalog of two
/// namespaces and one index `Backfilling`, sends `kind` with `point` armed
/// at its first pass. Returns `META` before and after the drain, whether the
/// drain was cut and whether the word moved.
fn accept_cut(kind: Acceptance, point: Option<&'static str>) -> (NsCatalog, NsCatalog, bool, bool) {
    use inf_foundation::fault::{self, FaultSpec};
    use inf_log::fs::SegmentFs as _;
    let fs = inf_log::fs::mem::MemFs::new();
    let dir = std::path::Path::new("/node");
    fs.create_dir_all(dir).expect("the data directory");
    let mut gone = ledger_spec();
    (gone.id, gone.name) = (NsId(17), b"gone".to_vec());
    let entries = vec![ledger_spec(), gone];
    let index =
        IndexCatalog { next_id: 2, next_generation: 2, entries: vec![idx_spec(1, 1, b"by")] };
    let boot = NsCatalog { next_id: 40, entries: entries.clone(), index, dropped: Vec::new() };
    inf_log::meta::write_meta(&fs, dir, &boot.encode()).expect("the boot META");
    let boot = inf_store::DurableCatalog::open(&fs, dir).expect("META opens");
    let parts =
        ControlHandle::detached_with_catalog::<inf_log::fs::mem::MemFs>(&boot, cell_count(), 0);
    let (control, mut inbox, _issuers, _tier) = parts.expect("the catalog boots");
    let load = || inf_server::load_catalog_from(&fs, dir).expect("META decodes").expect("META");
    let old = load();
    let before = control.persisted_epoch();
    if let Some(point) = point {
        fault::arm(point, FaultSpec::Nth(1));
    }
    let ticket = control.ddl_try_acquire(0).expect("the ticket is free");
    match kind {
        Acceptance::NsDrop => {
            drop(control.request_drop(NsExport::new(40, entries), NsId(17), false));
        }
        Acceptance::Declare => {
            let id = ticket.reserve_index_id().expect("an id is left");
            let generation = ticket.reserve_index_generation().expect("a generation is left");
            let pair = IndexPair { id: id.id(), generation: generation.generation() };
            let program = idx_spec(2, 2, b"by2").program;
            let declared = IndexDeclaration::try_new(
                pair,
                NsId(16),
                b"by2".to_vec(),
                program,
                inf_store::IndexKeyType::F64,
            );
            let declared = declared.expect("a valid declaration");
            drop(control.request_index_create(declared, id, generation));
        }
        Acceptance::Ready => {
            let pair = IndexPair { id: IndexId(1), generation: 1 };
            assert!(control.report_ready(ReadinessDelta(pair)), "the inbox has room");
        }
    }
    let cut = inbox.drain(&fs, dir).is_err();
    drop(ticket);
    fault::disarm_all();
    let answered = control.persisted_epoch() > before;
    (old, load(), cut, answered)
}

/// The catalog writer's three swap cuts at the detached inbox, for each
/// kind of acceptance: a cut before the swap leaves the old `META` and no
/// answer, one after it the new `META` whole and no answer, one after the
/// answer the new `META` and the word moved (ADR-0189 D2, ADR-0216 D20). A
/// boot is a decode of `META`: the writer holds nothing else.
#[test]
fn a_cut_at_each_step_of_each_acceptance_leaves_meta_old_or_new() {
    use inf_server::fault::{
        CATALOG_CUT_AFTER_ANSWER, CATALOG_CUT_AFTER_SWAP, CATALOG_CUT_BEFORE_SWAP,
    };
    let cuts = [
        (CATALOG_CUT_BEFORE_SWAP, false, false, "meta-old-unanswered"),
        (CATALOG_CUT_AFTER_SWAP, true, false, "meta-new-unanswered"),
        (CATALOG_CUT_AFTER_ANSWER, true, true, "meta-new-answered"),
    ];
    for (point, durable, answers, expect) in cuts {
        for kind in [Acceptance::NsDrop, Acceptance::Declare, Acceptance::Ready] {
            let (old, new, uncut, answered) = accept_cut(kind, None);
            assert!(!uncut && answered, "{kind:?}: the uncut twin is answered");
            assert_ne!(old, new, "{kind:?}: the acceptance changes META");
            let (_, meta, cut, answered) = accept_cut(kind, Some(point));
            assert!(cut, "{point} {kind:?}: the cut never fired");
            assert_eq!(answered, answers, "{point} {kind:?}: writer.ack_after_swap");
            let want = if durable { &new } else { &old };
            assert_eq!(&meta, want, "{point} {kind:?}: META is the old or the new catalog whole");
        }
        receipt::verified(point, expect);
    }
}
