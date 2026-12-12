//! A namespace's path entry limit is its maintenance's B (ADR-0244 D1,
//! ADR-0227 D15): a store built from a spec at v measures every index's
//! insert half under v, its removal half and its in-place lane at the
//! ceiling. The rows are the lowered-B rows of `index_maint_meter.rs`, with B
//! carried from the namespace's `CREATE` rather than set by a test hook.
//!
//! Entries are counted by hand: 1 for each child `[*]` passes.
#![allow(
    clippy::disallowed_methods,
    reason = "test target: each call starts its own entry meter, not cell code"
)]
#![cfg(feature = "doc")]

use inf_doc::apply::{ApplyOp, Number};
use inf_doc::path::compile;
use inf_doc::{CanonicalDoc, JsonParser, ScalarPatch};
use inf_foundation::time::Nanos;
use inf_store::{
    AttachState, BackfillBudget, IdxMaintRefusal, IndexId, IndexKeyType, IndexSpec, IndexState,
    KeyHasher, Keyspace, NsId, NsMode, NsSpec, OpError, OrderedCursor, ParkedBy, PathEntriesMax,
    PathMutation, PkRef, StopCause, StoreConfig, WriteClass,
};

const NS: NsId = NsId(16);
const NOW: Nanos = Nanos(1_000_000_000);
const KEY: &[u8] = b"doc";
/// The namespace's limit: far under the ceiling, so a row's documents stay
/// small.
const V: u32 = 1_024;
/// One document a tick, one step: a walk the rows can stop between keys.
const SLICE: BackfillBudget = BackfillBudget { max_docs: 1, max_steps: 1 };

fn parse(json: &str) -> Vec<u8> {
    JsonParser::new().parse(json.as_bytes()).expect("fixture")
}

fn array(count: usize, element: &str) -> String {
    format!("[{}]", vec![element; count].join(","))
}

/// A keyspace holding namespace `NS`, created at `limit`.
fn keyspace_at(limit: u32) -> Keyspace {
    let census = inf_foundation::bounded::CapCensus::new(inf_foundation::CellId(0)).0;
    let mut ks = Keyspace::new(StoreConfig::default(), &census);
    let spec = NsSpec {
        id: NS,
        name: b"limited".to_vec(),
        mode: NsMode::Memory,
        fsync: None,
        policy: None,
        maxmemory: None,
        tier: None,
        path_entries_max: PathEntriesMax::new(u64::from(limit)),
    };
    ks.ns_create(spec, &census).expect("the namespace");
    ks.ns_store_mut(NS).expect("materialized");
    ks
}

/// A read's limit on a cell is its store's (ADR-0244 D1): a named
/// namespace's v; a numbered database's the ceiling, whatever the base
/// config carries, as it has no `CREATE`; the ceiling where the cell holds no
/// store of the namespace, so the read finds no document there.
#[test]
fn a_reads_limit_on_a_cell_is_its_stores() {
    let ceiling = u64::from(inf_store::NS_PATH_ENTRIES_MAX);
    let census = inf_foundation::bounded::CapCensus::new(inf_foundation::CellId(0)).0;
    let base = StoreConfig {
        doc_max_path_entries: PathEntriesMax::new(7).expect("in range"),
        ..StoreConfig::default()
    };
    let mut ks = Keyspace::new(base, &census);
    let spec = NsSpec {
        id: NS,
        name: b"limited".to_vec(),
        mode: NsMode::Memory,
        fsync: None,
        policy: None,
        maxmemory: None,
        tier: None,
        path_entries_max: PathEntriesMax::new(u64::from(V)),
    };
    ks.ns_create(spec, &census).expect("the namespace");
    ks.ns_store_mut(NS).expect("materialized");
    assert_eq!(ks.doc_max_path_entries(NsId(0)), ceiling, "db0 keeps the ceiling");
    assert_eq!(ks.doc_max_path_entries(NsId(5)), ceiling, "no store of db5 yet");
    let _ = ks.db_mut(5);
    assert_eq!(ks.doc_max_path_entries(NsId(5)), ceiling, "db5 keeps the ceiling");
    assert_eq!(ks.doc_max_path_entries(NS), u64::from(V), "the named namespace's v");
    assert_eq!(ks.doc_max_path_entries(NsId(17)), ceiling, "no store of namespace 17");
}

fn declare(ks: &mut Keyspace, id: u32, path: &str) {
    ks.idx_create(IndexSpec {
        id: IndexId(id),
        generation: u64::from(id),
        ns: NS,
        name: format!("idx-{id}").into_bytes(),
        program: compile(path.as_bytes()).expect("path compiles").as_bytes().to_vec(),
        key_type: IndexKeyType::I64,
        state: IndexState::Declared,
    })
    .expect("declare");
}

fn phase(ks: &Keyspace, id: u32) -> AttachState {
    ks.idx_phase(NS, IndexId(id)).expect("attached")
}

/// `body` over `keys` in one bracket, as the plane runs a write.
fn bracketed<R>(
    ks: &mut Keyspace,
    keys: &[&[u8]],
    path: Option<(&str, WriteClass)>,
    body: impl FnOnce(&mut inf_store::StoreMut<'_>) -> R,
) -> Result<R, IdxMaintRefusal> {
    let mutation = path.map(|(path, class)| PathMutation {
        program: compile(path.as_bytes()).expect("path compiles"),
        class,
    });
    ks.idx_bracket_enter(NS).expect("the guard is free");
    let bracket = match ks.idx_bracket_begin(NS, keys, mutation.as_ref()) {
        Ok(bracket) => bracket,
        Err(refusal) => {
            ks.idx_bracket_exit(NS);
            return Err(refusal);
        }
    };
    let result = body(&mut ks.ns_store_mut(NS).expect("the store"));
    ks.idx_bracket_commit(NS, bracket);
    ks.idx_bracket_exit(NS);
    Ok(result)
}

/// `JSON.SET key $ json`, or its admit's refusal.
fn put(ks: &mut Keyspace, key: &[u8], json: &str) -> Result<(), OpError> {
    let idoc = parse(json);
    let document = CanonicalDoc::validate(&idoc).expect("canonical fixture");
    let root = Some(("$", WriteClass::Keeps));
    bracketed(ks, &[key], root, |store| store.json_set(key, &document, Default::default(), NOW))
        .expect("a root write's pre-half admits it")
        .map(drop)
}

/// A keyspace at v with index 1 on `path` walked over the empty store.
fn indexed(path: &str) -> Keyspace {
    let mut ks = keyspace_at(V);
    declare(&mut ks, 1, path);
    ks.idx_backfill_tick(NOW, BackfillBudget::default());
    assert_eq!(phase(&ks, 1), AttachState::Converged, "VACUOUS: index 1 walked the empty store");
    ks
}

/// A state that passes v under a converged index is refused `EntryFlood`
/// before anything changes, and one at v is admitted; its `DEL` is admitted.
#[test]
fn a_rewrite_past_the_namespace_limit_is_refused_and_its_del_admitted() {
    let mut ks = indexed("$[*].zz");
    let at_v = array(V as usize, "0");
    assert_eq!(put(&mut ks, KEY, &at_v), Ok(()), "a state of v entries is admitted");
    let past = put(&mut ks, KEY, &array(V as usize + 1, "0"));
    let flood = Err(OpError::IndexMaintenance(IdxMaintRefusal::EntryFlood));
    assert_eq!(past, flood, "a rewrite past v is refused at its admit");
    let held = ks.ns_store_mut(NS).expect("store").json_freeze(KEY, NOW).expect("read");
    assert_eq!(held, Some(parse(&at_v)), "the refused rewrite changed nothing");
    assert!(!ks.idx_degraded(NS, IndexId(1)).expect("attached"), "nothing degrades");
    let deleted = bracketed(&mut ks, &[KEY], None, |store| store.del(KEY, NOW));
    assert_eq!(deleted, Ok(true), "a removal is never refused");
}

/// A patch of a document the index holds is admitted under v. The row shows
/// admission alone: a document the index admitted under v measures at most
/// v on the in-place lane too, so no namespace's v tells that lane's ceiling
/// (ADR-0227 D15) from v; `index_maint_meter`'s row that lowers B after
/// admission holds the ceiling.
#[test]
fn an_in_place_patch_under_the_namespace_limit_is_admitted() {
    let mut ks = indexed("$.v[*]");
    let json = format!(r#"{{"v":{},"n":1}}"#, array(600, "0"));
    assert_eq!(put(&mut ks, KEY, &json), Ok(()), "VACUOUS: the document is held");
    let program = compile(b"$.n").expect("path compiles");
    let incr = ApplyOp::NumIncrBy(Number::I64(1));
    let path = Some(("$.n", WriteClass::Keeps));
    let patched = bracketed(&mut ks, &[KEY], path, |store| {
        store.json_patch_scalar(KEY, &program, &incr, NOW)
    })
    .expect("the patch's pre-half admits it");
    assert!(matches!(patched, Ok(Some(ScalarPatch::Number(_)))), "the patch: {patched:?}");
}

/// Small documents and `big`, past v under `$[*].zz`, stored before index 1
/// is declared on it: nothing measured them under an index.
fn stored_before_the_index(big: &[u8]) -> Keyspace {
    let mut ks = keyspace_at(V);
    for key in [&b"d0"[..], b"d1"] {
        put(&mut ks, key, r#"[{"zz":1}]"#).expect("no index measures it");
    }
    put(&mut ks, big, &array(2 * V as usize, "0")).expect("no index measures it");
    declare(&mut ks, 1, "$[*].zz");
    ks
}

fn parked_by_own_measure() -> AttachState {
    AttachState::Parked(ParkedBy::Stop(StopCause::OwnMeasure))
}

/// `CREATE INDEX` over a document stored before it and past v parks the
/// build at that document, and counts the park; it never converges.
#[test]
fn a_build_over_a_document_past_the_namespace_limit_parks() {
    let mut ks = stored_before_the_index(b"big");
    assert_eq!(ks.idx_backfill_info().parked, 0, "VACUOUS: nothing parked before the walk");
    for _ in 0..64 {
        ks.idx_backfill_tick(NOW, SLICE);
    }
    let red = "the build converged over a document past v";
    assert_eq!(phase(&ks, 1), parked_by_own_measure(), "{red}");
    assert_eq!(ks.idx_backfill_info().parked, 1, "one park counted (`idx_backfill_parked`)");
}

/// The small key a build of index 1 on `ks` has walked while it still
/// builds, or `None` where it parked at the large one first.
fn walked_small_key(ks: &mut Keyspace) -> Option<&'static [u8]> {
    let hasher = KeyHasher::default();
    let held = |ks: &Keyspace, key: &[u8]| {
        let at = PkRef::from_key_hash(hasher.hash(key)).to_raw();
        let tree = ks.idx_tree(NS, IndexId(1)).expect("attached");
        let mut cursor = OrderedCursor::from_start();
        let mut found = false;
        while let Some((_, entry)) = tree.cursor_next(&mut cursor) {
            found |= entry.to_raw() == at;
        }
        found
    };
    for _ in 0..64 {
        ks.idx_backfill_tick(NOW, SLICE);
        if !matches!(phase(ks, 1), AttachState::Building(_)) {
            return None;
        }
        if let Some(key) = [&b"d0"[..], b"d1"].into_iter().find(|key| held(ks, key)) {
            return Some(key);
        }
    }
    None
}

/// A `RENAME` of that document over a key the build has walked is admitted,
/// and the build is parked at its commit. The large key's name is the first
/// whose place in the walk is after a small one's.
#[test]
fn a_rename_past_the_namespace_limit_under_a_build_parks_it() {
    let names: [&[u8]; 8] =
        [b"big0", b"big1", b"big2", b"big3", b"big4", b"big5", b"big6", b"big7"];
    let mut renamed = 0;
    for big in names {
        let mut ks = stored_before_the_index(big);
        let Some(target) = walked_small_key(&mut ks) else { continue };
        let moved =
            bracketed(&mut ks, &[big, target], None, |store| store.rename(big, target, NOW));
        assert_eq!(moved, Ok(Ok(true)), "the RENAME under the build is admitted");
        let red = "the build walks on unparked past its commit";
        assert_eq!(phase(&ks, 1), parked_by_own_measure(), "{red}");
        renamed += 1;
    }
    assert!(renamed > 0, "VACUOUS: every large key was walked before a small one");
}
