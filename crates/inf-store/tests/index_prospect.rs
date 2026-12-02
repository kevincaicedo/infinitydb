#![allow(
    clippy::disallowed_types,
    reason = "test target: std containers in test code, outside cell code (ADR-0163 D2)"
)]
//! The pre-apply index contract's pairing (ADR-0139 A1.1): a bracket is a
//! token, the store's open mark and the cell's guard. A begin inside an open
//! bracket, at any site, is refused `NoBracket` and leaves that bracket as it
//! was; a bracket whose commit never ran is found at its guard's exit, and the
//! indexes it took part in close there, until a walk begun after the loss
//! ends. No live command degrades an index on this path: it is refused.
//!
//! The oracle is a hand-kept model `pk → value` per store: the expected tree
//! is `{(enc(value), hash(pk))}` over it. It shares the keyed hasher (the ref
//! is that hash) and `index_key_encode`, and nothing of `index_maint`.

#![cfg(feature = "doc")]

use std::collections::{BTreeMap, BTreeSet};

use inf_doc::PathProgram;
use inf_doc::path::compile;
use inf_doc::{CanonicalDoc, JsonParser};
use inf_foundation::time::Nanos;
use inf_store::{
    BackfillBudget, BackfillPhase, CopyResult, IdxMaintRefusal, IndexId, IndexKeyBuf, IndexKeyType,
    IndexScalar, IndexSpec, IndexState, JsonSetOptions, KeyHasher, Keyspace, NsId, OpError,
    OrderedCursor, PkRef, RebuildRequest, StoreConfig, index_key_encode,
};

const DB0: NsId = NsId(0);
const DB1: NsId = NsId(1);
const IDX_V: IndexId = IndexId(1);
const IDX_W: IndexId = IndexId(2);
const IDX_FAR: IndexId = IndexId(3);
const T0: Nanos = Nanos(1_000_000_000);

fn declare(ks: &mut Keyspace, ns: NsId, id: IndexId, path: &str) {
    let program = compile(path.as_bytes()).expect("valid path").as_bytes().to_vec();
    ks.idx_create(IndexSpec {
        id,
        generation: u64::from(id.0),
        ns,
        name: format!("idx-{}", id.0).into_bytes(),
        program,
        key_type: IndexKeyType::I64,
        state: IndexState::Declared,
    })
    .expect("declare");
    ks.db_mut(ns.0 as usize);
}

/// Ticks this one-cell node's walks until none is left walking.
fn walk(ks: &mut Keyspace, budget: BackfillBudget) {
    for _ in 0..1_000 {
        if ks.idx_backfill_tick(T0, budget).active == 0 {
            return;
        }
    }
    panic!("a walk outlived its tick bound");
}

/// `$.v` and `$.w` on db 0, `$.v` on db 1: one cell, two indexed stores, each
/// index walked and `Ready` in the catalog, as the plane flips it once the
/// fleet reports.
fn fixture() -> Keyspace {
    let mut ks = Keyspace::new(StoreConfig::default());
    declare(&mut ks, DB0, IDX_V, "$.v");
    declare(&mut ks, DB0, IDX_W, "$.w");
    declare(&mut ks, DB1, IDX_FAR, "$.v");
    walk(&mut ks, BackfillBudget::default());
    for id in [IDX_V, IDX_W, IDX_FAR] {
        ks.idx_registry_mut().set_catalog_state(id, IndexState::Ready).expect("walked");
    }
    ks
}

fn set_doc(ks: &mut Keyspace, ns: NsId, key: &[u8], json: &str) {
    let idoc = JsonParser::new().parse(json.as_bytes()).expect("valid test JSON");
    let doc = CanonicalDoc::validate(&idoc).expect("canonical fixture");
    ks.db_mut(ns.0 as usize).json_set(key, &doc, JsonSetOptions::default(), T0).expect("set");
}

/// `JSON.SET key $ json` in its bracket, as the plane runs it.
fn put(ks: &mut Keyspace, ns: NsId, key: &[u8], json: &str) {
    attempt(ks, ns, key, None, json).expect("the pre-half admits");
}

/// A write of `json` (the document after the command; `path` the command's
/// own, for the prune) in its bracket, as the plane runs it: a refused begin
/// runs no body and leaves the document as it was.
fn attempt(
    ks: &mut Keyspace,
    ns: NsId,
    key: &[u8],
    path: Option<&PathProgram>,
    json: &str,
) -> Result<(), IdxMaintRefusal> {
    ks.idx_bracket_enter(ns)?;
    let bracket = match ks.idx_bracket_begin(ns, &[key], path) {
        Ok(bracket) => bracket,
        Err(refusal) => {
            ks.idx_bracket_exit(ns);
            return Err(refusal);
        }
    };
    set_doc(ks, ns, key, json);
    ks.idx_bracket_commit(ns, bracket);
    ks.idx_bracket_exit(ns);
    Ok(())
}

/// The window's gauge on db 0 for `id`.
fn closed(ks: &Keyspace, id: IndexId) -> u64 {
    ks.idx_counters(DB0, id).expect("attached").lost_rebuilding
}

fn tree(ks: &Keyspace, ns: NsId, id: IndexId) -> BTreeSet<(Vec<u8>, PkRef)> {
    let mut out = BTreeSet::new();
    let tree = ks.idx_tree(ns, id).expect("attached");
    let mut cursor = OrderedCursor::from_start();
    while let Some((key, entry_ref)) = tree.cursor_next(&mut cursor) {
        out.insert((key.to_vec(), entry_ref));
    }
    out
}

/// The model's tree: `{(enc(v), hash(pk))}`.
fn expected(rows: &[(&[u8], i64)]) -> BTreeSet<(Vec<u8>, PkRef)> {
    let model: BTreeMap<&[u8], i64> = rows.iter().copied().collect();
    let mut buf = IndexKeyBuf::new();
    model
        .iter()
        .map(|(pk, v)| {
            index_key_encode(IndexKeyType::I64, IndexScalar::I64(*v), &mut buf).expect("i64");
            (buf.as_bytes().to_vec(), PkRef::from_key_hash(KeyHasher::default().hash(pk)))
        })
        .collect()
}

/// A begin inside an open bracket, on its own store or on another of the
/// cell's, answers `NoBracket` and runs nothing; the open bracket's scratch
/// is not wiped, so its commit leaves the trees equal to the model. The red:
/// today's begin, which wiped the open bracket and opened its own.
#[test]
fn a_begin_inside_an_open_bracket_is_refused_and_the_open_one_commits() {
    let mut ks = fixture();
    put(&mut ks, DB0, b"k", r#"{"v":1,"w":1}"#);
    ks.idx_bracket_enter(DB0).expect("the guard is free");
    let bracket = ks.idx_bracket_begin(DB0, &[b"k"], None).expect("the pre-half admits");
    set_doc(&mut ks, DB0, b"k", r#"{"v":2,"w":2}"#);
    for ns in [DB0, DB1] {
        let inner = ks.idx_bracket_enter(ns);
        assert_eq!(
            inner,
            Err(IdxMaintRefusal::NoBracket),
            "a begin inside an open bracket answers NoBracket ({ns:?})"
        );
    }
    ks.idx_bracket_commit(DB0, bracket);
    ks.idx_bracket_exit(DB0);
    assert_eq!(tree(&ks, DB0, IDX_V), expected(&[(b"k", 2)]), "the open bracket committed");
    assert_eq!(tree(&ks, DB0, IDX_W), expected(&[(b"k", 2)]));
    assert_eq!(ks.idx_degraded(DB0, IDX_V), Some(false), "a refusal degrades nothing");
    assert_eq!(ks.idx_counters_total().bracket_lost, 0, "no bracket was lost");
    // The guard is free again: the next bracket opens.
    put(&mut ks, DB0, b"k", r#"{"v":3,"w":3}"#);
    assert_eq!(tree(&ks, DB0, IDX_V), expected(&[(b"k", 3)]));
}

/// `COPY`'s mini-bracket holds the cell's guard around its own begin and
/// commit: inside an open bracket it is refused `NoBracket` before its body
/// runs, into the same database and into another, and changes nothing; with
/// the guard free it is admitted, and the target's tree equals the model. The
/// red: a mini-bracket that begins with no guard of its own.
#[test]
fn a_copy_inside_an_open_bracket_is_refused_and_one_outside_is_admitted() {
    let mut ks = fixture();
    put(&mut ks, DB0, b"src", r#"{"v":7,"w":7}"#);
    put(&mut ks, DB0, b"other", r#"{"v":1,"w":1}"#);
    ks.idx_bracket_enter(DB0).expect("the guard is free");
    let bracket = ks.idx_bracket_begin(DB0, &[b"other"], None).expect("the pre-half admits");
    for (db, target) in [(1, b"far".as_slice()), (0, b"near".as_slice())] {
        let copied = ks.copy_between(0, b"src", db, target, false, T0);
        assert_eq!(
            copied,
            Err(OpError::IndexMaintenance(IdxMaintRefusal::NoBracket)),
            "a COPY inside an open bracket answers NoBracket (db {db})"
        );
        assert!(ks.db_mut(db).get(target, T0).is_none(), "the refused COPY wrote nothing");
    }
    ks.idx_bracket_commit(DB0, bracket);
    ks.idx_bracket_exit(DB0);
    assert_eq!(tree(&ks, DB1, IDX_FAR), expected(&[]), "the refused COPY indexed nothing");
    let rows: [(&[u8], i64); 2] = [(b"src", 7), (b"other", 1)];
    assert_eq!(tree(&ks, DB0, IDX_V), expected(&rows));
    assert_eq!(ks.copy_between(0, b"src", 1, b"far", false, T0), Ok(CopyResult::Copied));
    assert_eq!(ks.copy_between(0, b"src", 0, b"near", false, T0), Ok(CopyResult::Copied));
    assert_eq!(tree(&ks, DB1, IDX_FAR), expected(&[(b"far", 7)]), "the mini-bracket indexed");
    let rows: [(&[u8], i64); 3] = [(b"src", 7), (b"other", 1), (b"near", 7)];
    assert_eq!(tree(&ks, DB0, IDX_V), expected(&rows));
    assert_eq!(ks.idx_degraded(DB1, IDX_FAR), Some(false));
}

/// A bracket whose token is lost after its body wrote, on a store with two
/// `Ready` indexes, its prune leaving `$.w` out (ADR-0139 A1.1's lost path):
/// the guard's exit closes `$.v`, before any other begin, and asks for the
/// node-wide rebuild. A bracket that meets `$.v` answers the stopped window
/// before the rebuild's apply and the walking one while its walk runs; a path
/// write to `$.w` is admitted throughout. The walk's end reopens `$.v`, its
/// tree equal to the model. Nothing degrades (I10): `degraded_trips` reads 0.
/// The reds: an exit that leaves the loss to the next begin; a rebuild that
/// keeps the tree the loss left stale; a window that refuses the whole store.
#[test]
fn a_lost_bracket_closes_at_its_exit_and_reopens_when_its_rebuild_walks() {
    let mut ks = fixture();
    put(&mut ks, DB0, b"k", r#"{"v":1,"w":1}"#);
    let (v_path, w_path) = (compile(b"$.v").expect("a path"), compile(b"$.w").expect("a path"));
    ks.idx_bracket_enter(DB0).expect("the guard is free");
    let bracket = ks.idx_bracket_begin(DB0, &[b"k"], Some(&v_path)).expect("the pre-half admits");
    set_doc(&mut ks, DB0, b"k", r#"{"v":2,"w":1}"#);
    // The release shape of a token lost on some branch: no commit, no drop.
    std::mem::forget(bracket);
    ks.idx_bracket_exit(DB0);
    assert_eq!(ks.idx_degraded(DB0, IDX_V), Some(true), "the guard's exit closed the noted index");
    assert_eq!((closed(&ks, IDX_V), closed(&ks, IDX_W)), (1, 0), "the window is $.v's alone");
    assert_eq!(ks.idx_rebuild_request(DB0, IDX_V), Some(RebuildRequest::Asked), "Ready: asked");
    assert_eq!(ks.idx_rebuild_request(DB0, IDX_W), Some(RebuildRequest::None));
    assert_eq!(ks.idx_degraded(DB0, IDX_W), Some(false), "the pruned index serves");
    let before = (tree(&ks, DB0, IDX_V), tree(&ks, DB0, IDX_W));
    let stopped = attempt(&mut ks, DB0, b"j", None, r#"{"v":5,"w":5}"#);
    assert_eq!(stopped, Err(IdxMaintRefusal::RebuildWindowStopped), "no rebuild walks yet");
    assert!(ks.db_mut(0).get(b"j", T0).is_none(), "the refused write ran no body");
    assert_eq!((tree(&ks, DB0, IDX_V), tree(&ks, DB0, IDX_W)), before, "nothing changed");
    let kept_off = attempt(&mut ks, DB0, b"k", Some(&w_path), r#"{"v":2,"w":3}"#);
    assert_eq!(kept_off, Ok(()), "a write the prune keeps off the closed index is admitted");
    assert_eq!(tree(&ks, DB0, IDX_W), expected(&[(b"k", 3)]));
    // The rebuild's apply, as the fan will run it: the veto and the request
    // go, the window stays until the walk it starts ends.
    ks.idx_rebuild(IDX_V, 10).expect("Ready rebuilds");
    assert_eq!(ks.idx_rebuild_request(DB0, IDX_V), Some(RebuildRequest::None), "the apply");
    assert_eq!((ks.idx_degraded(DB0, IDX_V), closed(&ks, IDX_V)), (Some(false), 1));
    let walking = attempt(&mut ks, DB0, b"j", None, r#"{"v":5,"w":5}"#);
    assert_eq!(walking, Err(IdxMaintRefusal::RebuildWindowWalking), "its rebuild will walk");
    walk(&mut ks, BackfillBudget::default());
    assert_eq!(closed(&ks, IDX_V), 0, "the walk begun after the loss closed the window");
    let model = expected(&[(b"k", 2)]);
    assert_eq!(tree(&ks, DB0, IDX_V), model, "the walk begun after the loss left the model");
    put(&mut ks, DB0, b"j", r#"{"v":5,"w":5}"#);
    assert_eq!(tree(&ks, DB0, IDX_V), expected(&[(b"k", 2), (b"j", 5)]), "writes resume");
    let total = ks.idx_counters_total();
    assert_eq!((total.bracket_lost, total.window_refused), (1, 2));
    assert_eq!(total.degraded_trips, 0, "no live command degraded an index");
}

/// The backstop for an exit that did not look: a begin that finds its store's
/// mark still set loses that bracket first, closing its indexes, and is then
/// refused by the window it just opened; the span's exit asks the rebuilds.
#[test]
fn a_begin_over_a_mark_no_exit_cleared_loses_that_bracket_first() {
    let mut ks = fixture();
    put(&mut ks, DB0, b"k", r#"{"v":1,"w":1}"#);
    ks.idx_bracket_enter(DB0).expect("the guard is free");
    let lost = ks.idx_bracket_begin(DB0, &[b"k"], None).expect("the pre-half admits");
    set_doc(&mut ks, DB0, b"k", r#"{"v":2,"w":2}"#);
    std::mem::forget(lost);
    let refused = ks.idx_bracket_begin(DB0, &[b"j"], None);
    assert_eq!(refused.err(), Some(IdxMaintRefusal::RebuildWindowStopped), "the window refuses");
    assert_eq!(ks.idx_counters_total().bracket_lost, 1, "the begin found the mark");
    assert_eq!((closed(&ks, IDX_V), closed(&ks, IDX_W)), (1, 1));
    ks.idx_bracket_exit(DB0);
    for id in [IDX_V, IDX_W] {
        assert_eq!(ks.idx_rebuild_request(DB0, id), Some(RebuildRequest::Asked), "{id:?}");
    }
    assert_eq!(ks.idx_counters_total().bracket_lost, 1, "the exit lost nothing more");
    assert_eq!(ks.idx_counters_total().degraded_trips, 0, "no live command degraded an index");
}

/// A loss while the index's first walk is half done (RV-W1-33): the loss's
/// veto parks the walk at its next tick, so the walk reports nothing; the
/// index stays closed, asks for no rebuild (it is not `Ready`), refuses a
/// read, and a write that meets it answers the stopped window. The red: a
/// walk the loss found keeps walking, and its end reopens the index.
#[test]
fn a_loss_during_a_first_walk_parks_it_and_the_index_stays_closed() {
    let mut ks = Keyspace::new(StoreConfig::default());
    for n in 0..400i64 {
        set_doc(&mut ks, DB0, format!("d{n}").as_bytes(), &format!(r#"{{"v":{n}}}"#));
    }
    declare(&mut ks, DB0, IDX_V, "$.v");
    let slice = BackfillBudget { max_docs: 16, max_steps: 4096 };
    let first = ks.idx_backfill_tick(T0, slice);
    assert_eq!(first.active, 1, "VACUOUS: the first walk ended in one tick");
    assert!(first.docs_scanned > 0, "VACUOUS: the first tick walked nothing");
    ks.idx_bracket_enter(DB0).expect("the guard is free");
    let bracket = ks.idx_bracket_begin(DB0, &[b"d3"], None).expect("a walking index admits");
    set_doc(&mut ks, DB0, b"d3", r#"{"v":1000}"#);
    std::mem::forget(bracket);
    ks.idx_bracket_exit(DB0);
    assert_eq!(ks.idx_rebuild_request(DB0, IDX_V), Some(RebuildRequest::None), "not Ready");
    walk(&mut ks, slice);
    let phases: Vec<BackfillPhase> = ks.idx_backfill_progress().iter().map(|p| p.phase).collect();
    assert_eq!(phases, [BackfillPhase::Parked], "the veto parked the walk the loss found");
    assert_eq!(ks.idx_registry().cell_state(IDX_V), Some(IndexState::Backfilling), "no report");
    assert_eq!(ks.idx_degraded(DB0, IDX_V), Some(true), "a read is refused");
    assert_eq!(closed(&ks, IDX_V), 1);
    let refused = attempt(&mut ks, DB0, b"d5", None, r#"{"v":5}"#);
    assert_eq!(refused, Err(IdxMaintRefusal::RebuildWindowStopped), "the walk is parked");
    assert_eq!(ks.idx_counters_total().degraded_trips, 0, "no live command degraded an index");
}
