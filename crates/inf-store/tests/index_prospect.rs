#![allow(
    clippy::disallowed_types,
    reason = "test target: std containers in test code, outside cell code (ADR-0163 D2)"
)]
//! The pre-apply index contract's pairing (ADR-0227 D13): a bracket is a
//! token, the store's open mark and the cell's guard. A begin inside an open
//! bracket, at any site, is refused `NoBracket` and leaves that bracket as it
//! was; a bracket whose commit never ran is found at its guard's exit, and the
//! indexes it took part in close there, until a walk begun after the loss
//! ends. No live command degrades an index on this path: it is refused.
//!
//! Each document funnel admits its key in the open bracket before it writes
//! (ADR-0227 D5): a post-image over a cap is refused there, a stage whose
//! record is not written applies nothing, and replay degrades rather than
//! refuse.
//!
//! The oracle is a hand-kept model `pk → value` per store: the expected tree
//! is `{(enc(value), hash(pk))}` over it. It shares the keyed hasher (the ref
//! is that hash) and `index_key_encode`, and nothing of `index_maint`.

#![cfg(feature = "doc")]

use std::collections::{BTreeMap, BTreeSet};

use inf_doc::path::compile;
use inf_doc::{ApplyOp, CanonicalDoc, JsonParser, Number, ScalarPatch};
use inf_foundation::fault::{self, FaultSpec};
use inf_foundation::time::Nanos;
use inf_store::fault::IDX_BACKING_REFUSE;
use inf_store::limits::WRITE_SET_KEYS_MAX;
use inf_store::{
    ArenaConfig, BRACKET_ENTRY_CAP, BackfillBudget, BackfillPhase, CopyResult, IdxMaintRefusal,
    IndexId, IndexKeyBuf, IndexKeyType, IndexReplay, IndexScalar, IndexSpec, IndexState,
    JsonSetOptions, KeyHasher, Keyspace, NoSpill, NsId, OpError, OrderedCursor, OrderedMapMemory,
    PathMutation, PkRef, RebuildRecheck, RebuildRequest, RebuildUnapplied, SetExpire, SetOptions,
    StoreConfig, WallAnchor, WriteClass, index_key_encode,
};

const DB0: NsId = NsId(0);
const DB1: NsId = NsId(1);
const IDX_V: IndexId = IndexId(1);
const IDX_W: IndexId = IndexId(2);
const IDX_FAR: IndexId = IndexId(3);
const IDX_A: IndexId = IndexId(4);
const T0: Nanos = Nanos(1_000_000_000);

#[path = "../../../tests/crash-matrix/receipt.rs"]
mod receipt;

fn declare(ks: &mut Keyspace, ns: NsId, id: IndexId, path: &str) {
    declare_typed(ks, ns, id, path, IndexKeyType::I64);
}

fn declare_typed(ks: &mut Keyspace, ns: NsId, id: IndexId, path: &str, key_type: IndexKeyType) {
    let program = compile(path.as_bytes()).expect("valid path").as_bytes().to_vec();
    ks.idx_create(IndexSpec {
        id,
        generation: u64::from(id.0),
        ns,
        name: format!("idx-{}", id.0).into_bytes(),
        program,
        key_type,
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
    let mut ks = Keyspace::new(
        StoreConfig::default(),
        &inf_foundation::bounded::CapCensus::new(inf_foundation::CellId(0)).0,
    );
    declare(&mut ks, DB0, IDX_V, "$.v");
    declare(&mut ks, DB0, IDX_W, "$.w");
    declare(&mut ks, DB1, IDX_FAR, "$.v");
    walk(&mut ks, BackfillBudget::default());
    for id in [IDX_V, IDX_W, IDX_FAR] {
        ks.idx_set_catalog_state(id, IndexState::Ready).expect("walked");
    }
    ks
}

fn canonical(json: &str) -> Vec<u8> {
    JsonParser::new().parse(json.as_bytes()).expect("valid test JSON")
}

/// `body` on `ns`'s store in a bracket over `keys`, as the plane runs it.
fn bracketed<R>(
    ks: &mut Keyspace,
    ns: NsId,
    keys: &[&[u8]],
    body: impl FnOnce(&mut inf_store::StoreMut<'_>) -> R,
) -> R {
    ks.idx_bracket_enter(ns).expect("the guard is free");
    let bracket = ks.idx_bracket_begin(ns, keys, None).expect("the pre-half admits");
    let out = body(&mut ks.db_mut(ns.0 as usize));
    ks.idx_bracket_commit(ns, bracket);
    ks.idx_bracket_exit(ns);
    out
}

/// A root `JSON.SET` of `json` on `store`.
fn json_set(store: &mut inf_store::StoreMut<'_>, key: &[u8], json: &str) -> Result<(), OpError> {
    let idoc = canonical(json);
    let doc = CanonicalDoc::validate(&idoc).expect("canonical fixture");
    store.json_set(key, &doc, JsonSetOptions::default(), T0).map(drop)
}

/// The document at `key` on db 0: its canonical bytes and its version.
fn image(ks: &mut Keyspace, key: &[u8]) -> (Vec<u8>, u32) {
    let mut store = ks.db_mut(0);
    let version = store.json_get(key, T0).expect("a document").expect("present").version;
    (store.json_freeze(key, T0).expect("a document").expect("present"), version)
}

/// `$.a[*]` on db 0, walked and `Ready`.
fn wide_fixture() -> Keyspace {
    let mut ks = Keyspace::new(
        StoreConfig::default(),
        &inf_foundation::bounded::CapCensus::new(inf_foundation::CellId(0)).0,
    );
    declare(&mut ks, DB0, IDX_A, "$.a[*]");
    walk(&mut ks, BackfillBudget::default());
    ks.idx_set_catalog_state(IDX_A, IndexState::Ready).expect("walked");
    ks
}

fn array_doc(values: impl Iterator<Item = i64>) -> String {
    let joined: Vec<String> = values.map(|v| v.to_string()).collect();
    format!(r#"{{"a":[{}]}}"#, joined.join(","))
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
    path: Option<&PathMutation>,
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

/// The model's tree over keys holding several values: `{(enc(v), hash(pk))}`.
fn expected_many(rows: &[(&[u8], &[i64])]) -> BTreeSet<(Vec<u8>, PkRef)> {
    let mut buf = IndexKeyBuf::new();
    let mut out = BTreeSet::new();
    for &(pk, values) in rows {
        for &v in values {
            index_key_encode(IndexKeyType::I64, IndexScalar::I64(v), &mut buf).expect("i64");
            out.insert((
                buf.as_bytes().to_vec(),
                PkRef::from_key_hash(KeyHasher::default().hash(pk)),
            ));
        }
    }
    out
}

/// A begin inside an open bracket, on its own store or on another of the
/// cell's, answers `NoBracket` and runs nothing; the open bracket's scratch
/// is not wiped, so its commit leaves the trees equal to the model. The red:
/// a begin that wipes the open bracket and opens its own.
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
/// `Ready` indexes, its prune leaving `$.w` out (ADR-0227 D13's lost path):
/// the guard's exit closes `$.v`, before any other begin, and asks for the
/// node-wide rebuild. A bracket that meets `$.v` answers the window as one
/// whose rebuild runs by itself, asked before the apply (the cell's own
/// program runs it) and walking after; a path
/// write to `$.w` is admitted throughout. The walk's end reopens `$.v`, its
/// tree equal to the model. Nothing degrades (I10): `degraded_trips` reads 0.
/// The reds: an exit that leaves the loss to the next begin; a rebuild that
/// keeps the tree the loss left stale; a window that refuses the whole store.
#[test]
fn a_lost_bracket_closes_at_its_exit_and_reopens_when_its_rebuild_walks() {
    let mut ks = fixture();
    put(&mut ks, DB0, b"k", r#"{"v":1,"w":1}"#);
    let in_place = |text: &[u8]| PathMutation {
        program: compile(text).expect("a path"),
        class: WriteClass::Keeps,
    };
    let (v_path, w_path) = (in_place(b"$.v"), in_place(b"$.w"));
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
    let asked = attempt(&mut ks, DB0, b"j", None, r#"{"v":5,"w":5}"#);
    let busy = Err(IdxMaintRefusal::RebuildWindowWalking);
    assert_eq!(asked, busy, "an asked rebuild runs by itself: the cell's program");
    assert!(ks.db_mut(0).get(b"j", T0).is_none(), "the refused write ran no body");
    assert_eq!((tree(&ks, DB0, IDX_V), tree(&ks, DB0, IDX_W)), before, "nothing changed");
    let kept_off = attempt(&mut ks, DB0, b"k", Some(&w_path), r#"{"v":2,"w":3}"#);
    assert_eq!(kept_off, Ok(()), "a write the prune keeps off the closed index is admitted");
    assert_eq!(tree(&ks, DB0, IDX_W), expected(&[(b"k", 3)]));
    // The rebuild's apply, as the fan will run it: the veto and the request
    // go, the window stays until the walk it starts ends.
    ks.idx_rebuild(IDX_V, 10).expect("Ready rebuilds");
    let request = ks.idx_rebuild_request(DB0, IDX_V);
    assert_eq!(request, Some(RebuildRequest::None), "the apply clears the request");
    let window = (ks.idx_degraded(DB0, IDX_V), closed(&ks, IDX_V));
    assert_eq!(window, (Some(false), 1), "the apply lowers the veto and leaves the window");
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

/// A loss on a `Ready` replica, on both of a store's indexes: the guard's
/// exit asks both rebuilds. Answers the keyspace.
fn two_asked() -> Keyspace {
    let mut ks = fixture();
    put(&mut ks, DB0, b"k", r#"{"v":1,"w":1}"#);
    ks.idx_bracket_enter(DB0).expect("the guard is free");
    let lost = ks.idx_bracket_begin(DB0, &[b"k"], None).expect("the pre-half admits");
    set_doc(&mut ks, DB0, b"k", r#"{"v":2,"w":2}"#);
    std::mem::forget(lost);
    ks.idx_bracket_exit(DB0);
    for id in [IDX_V, IDX_W] {
        let asked = ks.idx_rebuild_request(DB0, id);
        assert_eq!(asked, Some(RebuildRequest::Asked), "VACUOUS: {id:?} asked");
    }
    ks
}

/// The cell's own program's request (ADR-0216 D6): step (2) moves the first
/// asked request `InFlight`, counted an attempt, and the rotation goes on
/// past it; a refused end asks again, and the next start is the other
/// index; a spent counter sticks it, answering the limit, and no attempt
/// follows; a `REBUILD`'s apply clears a stuck request. The reds: a spent
/// counter that asks again (attempts follow it); a stuck request answering
/// `CapacityBusy` as if it returned by itself; an in-flight one the limit.
#[test]
fn a_cells_own_request_runs_in_flight_and_ends_by_its_program() {
    let mut ks = two_asked();
    assert!(ks.idx_rebuild_any_asked(), "step (2) reads an asked request");
    assert_eq!(ks.idx_rebuild_gauges(), (0, 2), "two waiting");
    let first = ks.idx_rebuild_begin(None).expect("an asked request starts");
    assert_eq!((first.ns, first.id), (DB0, IDX_V), "the lowest id first");
    assert_eq!(ks.idx_rebuild_request(DB0, IDX_V), Some(RebuildRequest::InFlight));
    let busy = attempt(&mut ks, DB0, b"j", None, r#"{"v":5,"w":5}"#);
    let walking = Err(IdxMaintRefusal::RebuildWindowWalking);
    assert_eq!(busy, walking, "an in-flight rebuild runs by itself");
    assert!(ks.idx_rebuild_recheck(first, RebuildRecheck::Ticket), "it stands at its ticket");
    ks.idx_rebuild_end(first, RebuildUnapplied::Refused);
    assert_eq!(ks.idx_rebuild_request(DB0, IDX_V), Some(RebuildRequest::Asked), "asked again");
    let second = ks.idx_rebuild_begin(Some(first.id)).expect("the rotation goes on");
    assert_eq!(second.id, IDX_W, "past the refused request");
    ks.idx_rebuild_end(second, RebuildUnapplied::Spent);
    let stuck = Some(RebuildRequest::Stuck);
    assert_eq!(ks.idx_rebuild_request(DB0, IDX_W), stuck, "a spent counter asks nothing more");
    let third = ks.idx_rebuild_begin(Some(second.id)).expect("the rotation wraps");
    assert_eq!(third.id, IDX_V, "wrapped to the asked one");
    ks.idx_rebuild_end(third, RebuildUnapplied::Spent);
    assert_eq!(ks.idx_rebuild_gauges(), (2, 0), "two stuck, none waiting");
    assert!(!ks.idx_rebuild_any_asked(), "a spent counter asks nothing more");
    assert_eq!(ks.idx_rebuild_begin(Some(third.id)), None, "a spent counter asks nothing more");
    let stuck = attempt(&mut ks, DB0, b"j", None, r#"{"v":5,"w":5}"#);
    let limit = Err(IdxMaintRefusal::RebuildWindowStopped);
    assert_eq!(stuck, limit, "a stuck request answers the limit");
    let total = ks.idx_counters_total();
    let counts = (total.rebuild_attempts, total.rebuild_request_refused);
    assert_eq!(counts, (3, 1), "three started, one refused");
    assert_eq!(total.rebuild_request_overtaken, 0);
    ks.idx_rebuild(IDX_V, 10).expect("an operator's REBUILD applies");
    assert_eq!(ks.idx_rebuild_request(DB0, IDX_V), Some(RebuildRequest::None), "it clears Stuck");
}

/// A request that moved while its program ran (ADR-0216 D6; the model's
/// `request_overtaken`): a `REBUILD`'s apply clears it after step (2)
/// started the program, so the recheck under the ticket and the one at the
/// send both fail, and the end counts it overtaken and writes nothing; a
/// stale refusal writes nothing either. The reds: a program that skips the
/// recheck under the ticket, or at the send, would run a second rebuild.
#[test]
fn a_moved_request_fails_the_programs_rechecks() {
    let mut ks = two_asked();
    let start = ks.idx_rebuild_begin(None).expect("an asked request starts");
    ks.idx_rebuild(IDX_V, 10).expect("a client's REBUILD overtakes it");
    let moved = ks.idx_rebuild_request(DB0, IDX_V);
    assert_eq!(moved, Some(RebuildRequest::None), "VACUOUS: the apply cleared it");
    let ticket = ks.idx_rebuild_recheck(start, RebuildRecheck::Ticket);
    assert!(!ticket, "the ticket's recheck sees the request moved");
    let send = ks.idx_rebuild_recheck(start, RebuildRecheck::Send);
    assert!(!send, "the send's recheck sees the request moved");
    ks.idx_rebuild_end(start, RebuildUnapplied::Overtaken);
    ks.idx_rebuild_end(start, RebuildUnapplied::Refused);
    let after = ks.idx_rebuild_request(DB0, IDX_V);
    assert_eq!(after, Some(RebuildRequest::None), "a stale end writes nothing");
    let total = ks.idx_counters_total();
    assert_eq!(total.rebuild_request_overtaken, 2, "both ends counted overtaken");
    assert_eq!(total.rebuild_request_refused, 0, "a stale refusal is no refusal");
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
    // Inside the span the request is owed, which the exit settles: stopped.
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

/// A loss while the index's first walk is half done (ADR-0227 D14's restated
/// rows; ADR-0216 D5): the guard's exit parks the walk, which
/// reports nothing, and owes this cell's restart, its replica not `Ready`.
/// Until the next tick a write that meets the index answers the walking
/// window (`CapacityBusy`), the store unchanged; the tick queues it at its
/// generation, a walk begun after the loss converges and reopens it, its tree
/// the model, and the write is admitted. Planted, the restart never runs and
/// the index stays closed (`inf_canary_ddl_restart_never_starts`), or a
/// restart owed answers the stopped window (`..._restart_answers_limit`).
#[test]
fn a_loss_during_a_first_walk_restarts_the_cells_walk_which_reopens_it() {
    let mut ks = Keyspace::new(
        StoreConfig::default(),
        &inf_foundation::bounded::CapCensus::new(inf_foundation::CellId(0)).0,
    );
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
    let phases: Vec<BackfillPhase> = ks.idx_backfill_progress().iter().map(|p| p.phase).collect();
    assert_eq!(phases, [BackfillPhase::Parked], "the veto parked the walk the loss found");
    let owed = ks.idx_rebuild_request(DB0, IDX_V);
    assert_eq!(owed, Some(RebuildRequest::Restart), "a walk the loss parked owes the restart");
    assert_eq!(ks.idx_degraded(DB0, IDX_V), Some(true), "a read is refused");
    assert_eq!(closed(&ks, IDX_V), 1);
    let busy = attempt(&mut ks, DB0, b"d5", None, r#"{"v":5}"#);
    assert_eq!(busy, Err(IdxMaintRefusal::RebuildWindowWalking), "its restart will walk");
    assert_eq!(ks.idx_registry().cell_state(IDX_V), Some(IndexState::Backfilling), "no report");
    walk(&mut ks, slice);
    assert_eq!(closed(&ks, IDX_V), 0, "a walk begun after the loss ended and reopened it");
    let restarts = ks.idx_counters_total().cell_restarts;
    assert_eq!(restarts, 1, "the tick restarted the cell's walk once");
    assert_eq!(ks.idx_registry().cell_state(IDX_V), Some(IndexState::Ready), "it converged");
    let mut rows: Vec<(Vec<u8>, i64)> =
        (0..400i64).map(|n| (format!("d{n}").into_bytes(), n)).collect();
    rows[3].1 = 1000;
    let rows: Vec<(&[u8], i64)> = rows.iter().map(|(k, v)| (k.as_slice(), *v)).collect();
    assert_eq!(tree(&ks, DB0, IDX_V), expected(&rows), "the restarted walk left the model");
    assert_eq!(attempt(&mut ks, DB0, b"d5", None, r#"{"v":5}"#), Ok(()), "the write is admitted");
    assert_eq!(ks.idx_counters_total().degraded_trips, 0, "no live command degraded an index");
}

/// A loss on a copy converged here before the fleet's flip (ADR-0216 D5's
/// row: `Converged` with the replica not `Ready`): the settle reads this
/// cell's replica, not its cell machine, so the cell restarts its own walk,
/// the machine back to `Backfilling` at the same generation, and asks no
/// rebuild; once the flip has reached the cell the same loss asks one.
/// Planted, the settle reads the cell machine and asks the node-wide rebuild
/// (`inf_canary_ddl_loss_reads_cell_scope`).
#[test]
fn a_loss_on_a_copy_converged_before_the_flip_restarts_its_own_walk() {
    let mut ks = Keyspace::new(
        StoreConfig::default(),
        &inf_foundation::bounded::CapCensus::new(inf_foundation::CellId(0)).0,
    );
    for n in 0..8i64 {
        set_doc(&mut ks, DB0, format!("d{n}").as_bytes(), &format!(r#"{{"v":{n}}}"#));
    }
    declare(&mut ks, DB0, IDX_V, "$.v");
    walk(&mut ks, BackfillBudget::default());
    let generation = |ks: &Keyspace| ks.idx_registry().get_by_id(IDX_V).expect("live").generation;
    let born = generation(&ks);
    let cell = |ks: &Keyspace| ks.idx_registry().cell_state(IDX_V);
    assert_eq!(cell(&ks), Some(IndexState::Ready), "VACUOUS: the walk converged here");
    let catalog = ks.idx_registry().get_by_id(IDX_V).expect("live").state;
    assert_eq!(catalog, IndexState::Backfilling, "VACUOUS: the fleet has not flipped");
    let lose = |ks: &mut Keyspace, json: &str| {
        ks.idx_bracket_enter(DB0).expect("the guard is free");
        let bracket = ks.idx_bracket_begin(DB0, &[b"d3"], None).expect("the pre-half admits");
        set_doc(ks, DB0, b"d3", json);
        std::mem::forget(bracket);
        ks.idx_bracket_exit(DB0);
    };
    lose(&mut ks, r#"{"v":1000}"#);
    let owed = ks.idx_rebuild_request(DB0, IDX_V);
    assert_eq!(owed, Some(RebuildRequest::Restart), "converged before the flip: a restart");
    assert_eq!(ks.idx_degraded(DB0, IDX_V), Some(true), "the loss vetoed the converged copy");
    let first = ks.idx_backfill_tick(T0, BackfillBudget { max_docs: 1, max_steps: 4096 });
    assert_eq!(first.restarts, 1, "the tick restarted the cell's own walk");
    assert_eq!(cell(&ks), Some(IndexState::Backfilling), "the restart took the machine back");
    walk(&mut ks, BackfillBudget::default());
    assert_eq!((closed(&ks, IDX_V), generation(&ks)), (0, born), "reopened, no generation moved");
    assert_eq!(cell(&ks), Some(IndexState::Ready), "the restarted walk converged");
    let mut rows: Vec<(Vec<u8>, i64)> =
        (0..8i64).map(|n| (format!("d{n}").into_bytes(), n)).collect();
    rows[3].1 = 1000;
    let rows: Vec<(&[u8], i64)> = rows.iter().map(|(k, v)| (k.as_slice(), *v)).collect();
    assert_eq!(tree(&ks, DB0, IDX_V), expected(&rows), "the restarted walk left the model");
    // The flip reaches the cell: the next loss asks the node-wide rebuild.
    ks.idx_set_catalog_state(IDX_V, IndexState::Ready).expect("walked");
    lose(&mut ks, r#"{"v":2000}"#);
    let asked = ks.idx_rebuild_request(DB0, IDX_V);
    assert_eq!(asked, Some(RebuildRequest::Asked), "a replica Ready asks the rebuild");
    assert_eq!(ks.idx_counters_total().cell_restarts, 1, "the flipped loss restarted nothing");
}

/// A document write with no bracket open, or in a bracket that did not note
/// its key, is a defect of the plane: each funnel answers `NoBracket` before
/// anything is evaluated, and the document, its version and the trees are as
/// before (ADR-0227 D13, I1). The red: an admit that does not read the
/// store's mark, which writes and leaves the tree stale.
#[test]
fn a_document_write_no_bracket_noted_is_refused_and_changes_nothing() {
    let mut ks = fixture();
    put(&mut ks, DB0, b"k", r#"{"v":1,"w":1}"#);
    let before = image(&mut ks, b"k");
    let v = compile(b"$.v").expect("a path");
    let incr = ApplyOp::NumIncrBy(Number::I64(1));
    let mut store = ks.db_mut(0);
    let refused = [
        json_set(&mut store, b"k", r#"{"v":2,"w":2}"#),
        store.json_patch_scalar(b"k", &v, &incr, T0).map(drop),
        store.rename(b"k", b"j", T0).map(drop),
    ];
    let elsewhere = bracketed(&mut ks, DB0, &[b"other"], |s| json_set(s, b"k", r#"{"v":3}"#));
    for outcome in refused.into_iter().chain([elsewhere]) {
        assert_eq!(outcome, Err(OpError::IndexMaintenance(IdxMaintRefusal::NoBracket)));
    }
    assert_eq!(image(&mut ks, b"k"), before, "the document is as before");
    assert!(ks.db_mut(0).get(b"j", T0).is_none(), "the refused rename moved nothing");
    assert_eq!(tree(&ks, DB0, IDX_V), expected(&[(b"k", 1)]));
    assert_eq!(ks.idx_counters_total().degraded_trips, 0, "no live command degraded an index");
}

/// A bracket's write set holds at most `WRITE_SET_KEYS_MAX` keys, so an
/// admit's word names each slot: a write over that many keys admits, and its
/// document commits; one key more is refused `WriteSetKeys` at the begin,
/// nothing changed, nothing degraded, the guard free after it. The red: a
/// write set that notes the key past its cap admits the write.
#[test]
fn a_write_set_at_its_cap_admits_and_one_key_past_it_is_refused() {
    let mut ks = fixture();
    let names: Vec<Vec<u8>> =
        (0..=WRITE_SET_KEYS_MAX).map(|n| format!("k{n}").into_bytes()).collect();
    let keys: Vec<&[u8]> = names.iter().map(Vec::as_slice).collect();
    let last = keys[WRITE_SET_KEYS_MAX - 1];
    let at_cap = &keys[..WRITE_SET_KEYS_MAX];
    let admitted = bracketed(&mut ks, DB0, at_cap, |s| json_set(s, last, r#"{"v":1,"w":1}"#));
    assert_eq!(admitted, Ok(()), "a write set at its cap admits");
    ks.idx_bracket_enter(DB0).expect("the guard is free");
    let begun = ks.idx_bracket_begin(DB0, &keys, None);
    let past = begun.map(|bracket| ks.idx_bracket_commit(DB0, bracket));
    ks.idx_bracket_exit(DB0);
    assert_eq!(past, Err(IdxMaintRefusal::WriteSetKeys), "a key past the cap is refused");
    assert_eq!(tree(&ks, DB0, IDX_V), expected(&[(last, 1)]), "the refusal changed nothing");
    assert_eq!(ks.idx_degraded(DB0, IDX_V), Some(false), "a refusal degrades nothing");
    assert_eq!(ks.idx_counters_total().bracket_lost, 0, "a refused begin loses no bracket");
    put(&mut ks, DB0, last, r#"{"v":2,"w":2}"#);
    assert_eq!(tree(&ks, DB0, IDX_V), expected(&[(last, 2)]), "the next write admits");
}

/// A document overwritten by a value that is not a document, or deleted,
/// with no bracket open leaves its entries through its hook (ADR-0227
/// D4's overwrite row): after a `SET` over one document and a `DEL` of
/// another, both trees equal the model. A `SET` the arena refuses keeps the
/// document and its entries; one a bracket covers leaves them through the
/// diff, and runs no hook. The red: an overwrite that runs no hook, as
/// before this row, which leaves the old document's entries behind.
#[test]
fn an_overwrite_or_a_death_with_no_bracket_runs_the_old_documents_hook() {
    let arena = ArenaConfig { chunk_size: 64 << 10, max_resident: Some(256 << 10) };
    let mut ks = Keyspace::new(
        StoreConfig { arena, ..Default::default() },
        &inf_foundation::bounded::CapCensus::new(inf_foundation::CellId(0)).0,
    );
    declare(&mut ks, DB0, IDX_V, "$.v");
    declare(&mut ks, DB0, IDX_W, "$.w");
    walk(&mut ks, BackfillBudget::default());
    for (key, v) in [(&b"over"[..], 1), (b"gone", 2), (b"kept", 3), (b"covered", 4)] {
        put(&mut ks, DB0, key, &format!(r#"{{"v":{v},"w":{v}}}"#));
    }
    let kept = image(&mut ks, b"kept");
    let mut store = ks.db_mut(0);
    let set = |s: &mut inf_store::StoreMut<'_>, key: &[u8], value: &[u8]| {
        s.set(key, value, SetOptions::default(), T0).map(drop)
    };
    assert_eq!(set(&mut store, b"over", b"plain"), Ok(()));
    assert!(store.del(b"gone", T0), "the DEL ran");
    let past_the_arena = vec![b'x'; 512 << 10];
    assert_eq!(set(&mut store, b"kept", &past_the_arena), Err(OpError::OutOfMemory));
    let hooked = ks.idx_counters_total().cover_overwrite;
    let covered = bracketed(&mut ks, DB0, &[b"covered"], |s| set(s, b"covered", b"plain"));
    assert_eq!(covered, Ok(()));
    assert_eq!(image(&mut ks, b"kept"), kept, "the refused SET left the document");
    for id in [IDX_V, IDX_W] {
        let want = expected(&[(b"kept", 3)]);
        assert_eq!(tree(&ks, DB0, id), want, "{id:?} after the overwrite and the death");
    }
    assert_eq!(hooked, 1, "the SET's hook ran; the refused SET's did not");
    let counters = ks.idx_counters_total();
    assert_eq!(counters.cover_overwrite, 1, "the covered SET left its entries through the diff");
    assert_eq!(counters.degraded_trips, 0, "no index degraded");
}

/// The flood boundary (ADR-0227 D5, I10): a document at 65,536 matches is
/// admitted; a root `JSON.SET` to 65,537, and the general lane's publication
/// of the same post-image (`json_replace`, the store's half of `ARRAPPEND`
/// and `MERGE`), are refused `EntryFlood` at the admit. The document's bytes,
/// its version and the tree are as before, and nothing degrades. The red: a
/// post-image left to the commit-half, which floods there and degrades.
#[test]
fn a_post_image_over_the_cap_is_refused_at_its_admit() {
    let mut ks = wide_fixture();
    let cap = BRACKET_ENTRY_CAP as i64;
    put(&mut ks, DB0, b"wide", &array_doc(0..cap));
    let values: Vec<i64> = (0..cap).collect();
    let model = expected_many(&[(b"wide", &values)]);
    assert_eq!(tree(&ks, DB0, IDX_A), model, "exactly at the cap is admitted");
    let before = image(&mut ks, b"wide");
    let over = canonical(&array_doc(0..=cap));
    let doc = CanonicalDoc::validate(&over).expect("canonical fixture");
    let root_set = bracketed(&mut ks, DB0, &[b"wide"], |s| {
        s.json_set(b"wide", &doc, JsonSetOptions::default(), T0).map(drop)
    });
    let replaced = bracketed(&mut ks, DB0, &[b"wide"], |s| s.json_replace(b"wide", &doc, T0));
    let flood = Err(OpError::IndexMaintenance(IdxMaintRefusal::EntryFlood));
    assert_eq!(root_set, flood, "a live flood is refused at its admit");
    assert_eq!(replaced.map(drop), flood, "a live flood is refused at its admit");
    assert_eq!(image(&mut ks, b"wide"), before, "the document is as before");
    assert_eq!(tree(&ks, DB0, IDX_A), model, "the tree is as before");
    assert_eq!(ks.idx_degraded(DB0, IDX_A), Some(false));
    assert_eq!(ks.idx_counters_total().degraded_trips, 0, "no live command degraded an index");
}

/// The in-place lane at the cap (ADR-0227 D5): a same-width `NUMINCRBY` on
/// a document at 65,536 entries could add one, so its admit declines and the
/// probe answers `Unsupported` with no byte changed; the general lane's exact
/// admit then publishes the post-image. Under the cap the lane patches in
/// place, and the commit-half's evaluation leaves the tree equal to the model.
#[test]
fn the_in_place_lane_declines_at_the_cap_and_the_general_lane_decides() {
    let mut ks = wide_fixture();
    let cap = BRACKET_ENTRY_CAP as i64;
    put(&mut ks, DB0, b"wide", &array_doc(0..cap));
    put(&mut ks, DB0, b"narrow", &array_doc(0..4));
    let first = compile(b"$.a[0]").expect("a path");
    let incr = ApplyOp::NumIncrBy(Number::I64(1));
    let before = image(&mut ks, b"wide");
    let declined =
        bracketed(&mut ks, DB0, &[b"wide"], |s| s.json_patch_scalar(b"wide", &first, &incr, T0));
    assert!(matches!(declined, Ok(Some(ScalarPatch::Unsupported(_)))), "{declined:?}");
    assert_eq!(image(&mut ks, b"wide"), before, "the declined probe changed no byte");
    let mut values: Vec<i64> = (0..cap).collect();
    values[0] = 1;
    let post = canonical(&array_doc(values.iter().copied()));
    let doc = CanonicalDoc::validate(&post).expect("canonical fixture");
    let replaced = bracketed(&mut ks, DB0, &[b"wide"], |s| s.json_replace(b"wide", &doc, T0));
    assert_eq!(replaced, Ok(true), "the general lane decides exactly");
    let patched = bracketed(&mut ks, DB0, &[b"narrow"], |s| {
        s.json_patch_scalar(b"narrow", &first, &incr, T0)
    });
    assert!(matches!(patched, Ok(Some(ScalarPatch::Number(_)))), "{patched:?}");
    let rows: [(&[u8], &[i64]); 2] = [(b"wide", &values), (b"narrow", &[1, 1, 2, 3])];
    assert_eq!(tree(&ks, DB0, IDX_A), expected_many(&rows));
    assert_eq!(ks.idx_counters_total().degraded_trips, 0, "no live command degraded an index");
}

/// An admit whose record is not written (ADR-0227 D5, I8): a `JSON.SET`
/// whose document arena refuses the image after its admit, and a `RENAME`
/// whose record arena refuses the target's record after its move admit.
/// Each stage is dropped at the commit-half, `staged_at_close` counts it, and
/// the tree equals the model. A second admit of one key in a bracket discards
/// the first's stage: one stage applies, not two. The red: a stage applied
/// though its record was not written.
#[test]
fn a_stage_whose_record_is_not_written_applies_nothing() {
    let arena = ArenaConfig { chunk_size: 64 << 10, max_resident: Some(256 << 10) };
    let doc_arena = ArenaConfig { chunk_size: 64 << 10, max_resident: Some(64 << 10) };
    let mut ks = Keyspace::new(
        StoreConfig { arena, doc_arena, ..Default::default() },
        &inf_foundation::bounded::CapCensus::new(inf_foundation::CellId(0)).0,
    );
    declare(&mut ks, DB0, IDX_V, "$.v");
    walk(&mut ks, BackfillBudget::default());
    put(&mut ks, DB0, b"k", r#"{"v":1}"#);
    put(&mut ks, DB0, b"src", r#"{"v":7}"#);
    // Two admits of one key: an image after an image, an in-place patch after it.
    let v = compile(b"$.v").expect("a path");
    let incr = ApplyOp::NumIncrBy(Number::I64(1));
    let twice = bracketed(&mut ks, DB0, &[b"k"], |s| {
        json_set(s, b"k", r#"{"v":2}"#)?;
        json_set(s, b"k", r#"{"v":4}"#)?;
        s.json_patch_scalar(b"k", &v, &incr, T0)
    });
    assert!(matches!(twice, Ok(Some(ScalarPatch::Number(_)))), "{twice:?}");
    assert_eq!(ks.idx_counters_total().stages_discarded, 2, "a second admit discards the first");
    assert_eq!(tree(&ks, DB0, IDX_V), expected(&[(b"k", 5), (b"src", 7)]));
    let big = format!(r#"{{"v":9,"pad":"{}"}}"#, "x".repeat(96 << 10));
    let refused = bracketed(&mut ks, DB0, &[b"k"], |s| json_set(s, b"k", &big));
    assert_eq!(refused, Err(OpError::OutOfMemory), "the document arena refused the image");
    let mut pads = 0u32;
    while ks
        .db_mut(0)
        .set(format!("pad{pads:06}").as_bytes(), b"x", SetOptions::default(), T0)
        .is_ok()
    {
        pads += 1;
        assert!(pads < 1 << 20, "the record arena never filled");
    }
    let target: &[u8] = b"a-target-key-longer-than-any-pad-record-so-it-cannot-fit";
    let moved = bracketed(&mut ks, DB0, &[b"src", target], |s| s.rename(b"src", target, T0));
    assert_eq!(moved, Err(OpError::OutOfMemory), "the record arena refused the target");
    let model = expected(&[(b"k", 5), (b"src", 7)]);
    assert_eq!(tree(&ks, DB0, IDX_V), model, "an unpublished stage applies nothing");
    let closed = ks.idx_counters_total().staged_at_close;
    assert!(closed >= 3, "VACUOUS: {closed} stages reached the commit-half unpublished");
    assert_eq!(ks.idx_counters_total().degraded_trips, 0, "no live command degraded an index");
}

/// The admit sits after every resolve (ADR-0227 D5, I8): a `RENAME` whose
/// source has expired, onto a live target, and a `RENAME` of a key onto
/// itself return before their write and make no admit. The expired source's
/// entry leaves through its death; none lands under the target's ref. The
/// red: the move admit made before the resolves.
#[test]
fn a_rename_that_returns_before_its_write_makes_no_admit() {
    let mut ks = fixture();
    let deadline = Nanos(T0.0 + 1_000_000_000);
    let expiring = JsonSetOptions { expire: SetExpire::At(deadline), ..Default::default() };
    let idoc = canonical(r#"{"v":1,"w":1}"#);
    let doc = CanonicalDoc::validate(&idoc).expect("canonical fixture");
    let set = bracketed(&mut ks, DB0, &[b"src"], |s| s.json_set(b"src", &doc, expiring, T0));
    set.expect("set");
    put(&mut ks, DB0, b"dst", r#"{"v":2,"w":2}"#);
    let later = Nanos(deadline.0 + 1_000_000_000);
    let before = ks.idx_counters_total().admit_calls;
    let moved = bracketed(&mut ks, DB0, &[b"src", b"dst"], |s| s.rename(b"src", b"dst", later));
    assert_eq!(moved, Ok(false), "an expired source is no key");
    let same = bracketed(&mut ks, DB0, &[b"dst"], |s| s.rename(b"dst", b"dst", later));
    assert_eq!(same, Ok(true), "a rename onto itself");
    let made = ks.idx_counters_total().admit_calls - before;
    assert_eq!(made, 0, "no admit before the write's resolves");
    assert_eq!(tree(&ks, DB0, IDX_V), expected(&[(b"dst", 2)]), "nothing of the dead source");
    // Control: a rename that writes makes its admit, and the tree follows it.
    let renamed = bracketed(&mut ks, DB0, &[b"dst", b"far"], |s| s.rename(b"dst", b"far", later));
    assert_eq!(renamed, Ok(true));
    assert_eq!(ks.idx_counters_total().admit_calls - before, 1, "the control's admit counted");
    assert_eq!(tree(&ks, DB0, IDX_V), expected(&[(b"far", 2)]), "the move's stage applied");
}

/// Recovery never refuses (ADR-0227 D5's replay arm, I10): a replayed record
/// whose post-image floods degrades every live index, and the record
/// applies. With no phase armed no bracket is open: the record applies
/// and nothing is maintained or degraded.
#[test]
fn a_replayed_flood_degrades_every_live_index_and_the_record_applies() {
    let idoc = canonical(r#"{"v":1,"a":[1,2,3,4,5]}"#);
    for dial in [IndexReplay::Tail, IndexReplay::Off] {
        let mut ks = replayed_flood(dial);
        let mut store = ks.ns_store_mut(NsId(16)).expect("created");
        assert_eq!(store.json_freeze(b"k", T0), Ok(Some(idoc.clone())), "the record applies");
        for id in [IDX_V, IDX_A] {
            let degraded = ks.idx_degraded(NsId(16), id);
            assert_eq!(degraded, Some(dial == IndexReplay::Tail), "{id:?} under the dial {dial:?}");
        }
        let trips = ks.idx_counters_total().degraded_trips;
        assert_eq!(trips, if dial == IndexReplay::Tail { 2 } else { 0 }, "{dial:?}");
    }
}

/// A durable namespace with `$.v` and `$.a[*]` converged over it, the
/// store's phase at `dial`, and a replayed record whose `$.a[*]` matches pass
/// the store's match cap of 4: recovery applies it, never refusing.
fn replayed_flood(dial: IndexReplay) -> Keyspace {
    use inf_log::{DocLineage, RecordView};
    let ns = NsId(16);
    let anchor = WallAnchor { internal_ms: 0, unix_ms: 0 };
    let census = inf_foundation::bounded::CapCensus::new(inf_foundation::CellId(0)).0;
    let idoc = canonical(r#"{"v":1,"a":[1,2,3,4,5]}"#);
    let config = StoreConfig { doc_max_path_matches: 4, ..StoreConfig::default() };
    let mut ks = Keyspace::new(config, &census);
    let spec = inf_store::NsSpec {
        id: ns,
        name: b"ledger".to_vec(),
        mode: inf_store::NsMode::Durable,
        fsync: Some(inf_store::FsyncClass::Always),
        policy: None,
        maxmemory: None,
        tier: None,
        path_entries_max: None,
    };
    ks.ns_create(spec, &census).expect("create a durable namespace");
    for (id, path) in [(IDX_V, "$.v"), (IDX_A, "$.a[*]")] {
        let program = compile(path.as_bytes()).expect("valid path").as_bytes().to_vec();
        let name = format!("idx-{}", id.0).into_bytes();
        let (generation, key_type, state) =
            (u64::from(id.0), IndexKeyType::I64, IndexState::Declared);
        let spec = IndexSpec { id, generation, ns, name, program, key_type, state };
        ks.idx_create(spec).expect("declare");
    }
    // Holders of the replay: converged over the empty store.
    ks.ns_store_mut(ns).expect("created");
    for id in [IDX_V, IDX_A] {
        ks.idx_set_converged(ns, id);
    }
    ks.idx_set_replay_for_tests(ns, dial);
    let rec =
        RecordView::DocFull { ns, key: b"k", lineage: DocLineage::FIRST, version: 1, idoc: &idoc };
    inf_store::drive_record(&mut ks, &rec, T0, anchor, &mut NoSpill, u64::MAX)
        .expect("recovery never refuses");
    ks
}

/// `body` on db 0 in a bracket over `keys`, `point` armed `spec` from the
/// begin to the commit: the answer and the times it fired.
fn armed<R>(
    ks: &mut Keyspace,
    keys: &[&[u8]],
    (point, spec): (&'static str, FaultSpec),
    body: impl FnOnce(&mut inf_store::StoreMut<'_>) -> R,
) -> (R, u64) {
    ks.idx_bracket_enter(DB0).expect("the guard is free");
    let bracket = ks.idx_bracket_begin(DB0, keys, None).expect("the pre-half admits");
    fault::arm(point, spec);
    let out = body(&mut ks.db_mut(0));
    let fired = fault::fired(point);
    fault::disarm(point);
    ks.idx_bracket_commit(DB0, bracket);
    ks.idx_bracket_exit(DB0);
    (out, fired)
}

/// Every admit's refusal leaves through one arm, counted there on the live
/// lane (ADR-0227 D8, D19): `idx_prospect_refused` moves once for each of
/// four refusals, the meter's, the bound's flood, the held scratch's growth
/// and a tree's reservation, and not at all for a replayed record the
/// admit cannot refuse, whose indexes degrade instead.
#[test]
fn every_admit_refusal_is_counted_once() {
    use inf_store::fault::{IDX_RESERVE_REFUSE, IDX_SCRATCH_REFUSE};
    use inf_store::{MaintLimits, SCRATCH_RETAIN_ENTRIES};
    let red = "`idx_prospect_refused` unequal to the refused admits";
    let flood = Err(OpError::IndexMaintenance(IdxMaintRefusal::EntryFlood));
    let memory = Err(OpError::IndexMaintenance(IdxMaintRefusal::ReserveMemory));
    // The meter: 100 elements under a B of 64.
    let mut ks = wide_fixture();
    let lowered_b = MaintLimits { insert_entries_max: 64, ..MaintLimits::SHIPPED };
    ks.db_mut(0).maint_limits_for_test(lowered_b);
    let answer = bracketed(&mut ks, DB0, &[b"k"], |s| json_set(s, b"k", &array_doc(0..100)));
    assert_eq!(answer, flood, "VACUOUS: the meter refused nothing");
    let counters = ks.idx_counters_total();
    assert_eq!(counters.meter_refused, 1, "VACUOUS: not the meter's refusal");
    assert_eq!(counters.prospect_refused, 1, "{red}: the meter's");
    // The bound: a key's 600 old entries and another's 600 new past a cap of
    // 1,000, which step 1 and each key's own measure fit.
    let mut ks = wide_fixture();
    put(&mut ks, DB0, b"k1", &array_doc(0..600));
    let capped = MaintLimits { entries_max: 1_000, ..MaintLimits::SHIPPED };
    ks.db_mut(0).maint_limits_for_test(capped);
    let answer =
        bracketed(&mut ks, DB0, &[b"k1", b"k2"], |s| json_set(s, b"k2", &array_doc(600..1_200)));
    assert_eq!(answer, flood, "VACUOUS: the bound refused nothing");
    let counters = ks.idx_counters_total();
    assert_eq!(counters.meter_refused, 0, "VACUOUS: not the bound's refusal");
    assert_eq!(counters.prospect_refused, 1, "{red}: the bound's");
    // The held scratch's growth: past what the bracket owns, refused.
    let mut ks = wide_fixture();
    let wide = array_doc(0..2 * SCRATCH_RETAIN_ENTRIES as i64);
    let held = (IDX_SCRATCH_REFUSE, FaultSpec::Always);
    let (answer, fired) = armed(&mut ks, &[b"k"], held, |s| json_set(s, b"k", &wide));
    assert!(fired >= 1, "VACUOUS: the held scratch never grew");
    assert_eq!(answer, memory, "VACUOUS: the held growth refused nothing");
    assert_eq!(ks.idx_counters_total().prospect_refused, 1, "{red}: the held growth's");
    // A tree's reservation.
    let mut ks = wide_fixture();
    let tree = (IDX_RESERVE_REFUSE, FaultSpec::Nth(1));
    let (answer, fired) = armed(&mut ks, &[b"k"], tree, |s| json_set(s, b"k", r#"{"a":[1]}"#));
    assert_eq!(fired, 1, "VACUOUS: the tree was never asked");
    assert!(answer.is_err(), "VACUOUS: the tree's refusal admitted");
    let counters = ks.idx_counters_total();
    assert_eq!(counters.reserve_refused, 1, "VACUOUS: not the tree's refusal");
    assert_eq!(counters.prospect_refused, 1, "{red}: the tree's");
    // A replay's: its flood degrades the indexes, and no refusal is counted.
    let ks = replayed_flood(IndexReplay::Tail);
    assert_eq!(ks.idx_degraded(NsId(16), IDX_A), Some(true), "VACUOUS: the replay's flood");
    assert_eq!(ks.idx_counters_total().prospect_refused, 0, "{red}: a replay's");
}

/// Whether the empty tree of db 0's index `id` holds no more than a refused
/// admit may leave: no chunk and no head, and a pool that was granted before
/// the one that refused keeps its first table, of four headers.
fn holds_tables_alone(ks: &Keyspace, id: IndexId) -> bool {
    let tree = ks.idx_tree(DB0, id).expect("attached");
    let OrderedMapMemory { leaf_bytes, internal_bytes, heap_bytes, slack_bytes, entries } =
        tree.memory();
    (tree.chunks(), slack_bytes, entries) == (0, 0, 0)
        && [leaf_bytes, internal_bytes].iter().all(|bytes| [0, 4 * 24].contains(bytes))
        && [0, 4 * 40].contains(&heap_bytes)
}

/// An admit refused at any try of its reservation (ADR-0227 D5, I3): the
/// allocator refuses the k-th chunk, table or head of a first write into an
/// `I64` and a `Utf8` tree, swept over every k until the write is admitted.
/// Each refusal answers `Reserve` with the document absent and every chunk and
/// head back; the write asked again is admitted, and its tree equals the
/// model. The red: a refusal that keeps what an earlier tree or pool took.
#[test]
fn a_refused_admit_gives_back_what_it_took_at_every_try() {
    let json = r#"{"v":7,"s":"a string past a node's bytes"}"#;
    let mut refused = 0;
    for k in 1..=64u64 {
        let mut ks = Keyspace::new(
            StoreConfig::default(),
            &inf_foundation::bounded::CapCensus::new(inf_foundation::CellId(0)).0,
        );
        declare(&mut ks, DB0, IDX_V, "$.v");
        declare_typed(&mut ks, DB0, IDX_W, "$.s", IndexKeyType::Utf8);
        walk(&mut ks, BackfillBudget::default());
        fault::arm(IDX_BACKING_REFUSE, FaultSpec::Nth(k));
        let written = bracketed(&mut ks, DB0, &[b"k"], |s| json_set(s, b"k", json));
        fault::disarm(IDX_BACKING_REFUSE);
        if let Err(refusal) = written {
            let reserve = OpError::IndexMaintenance(IdxMaintRefusal::ReserveMemory);
            assert_eq!(refusal, reserve, "try {k}");
            for id in [IDX_V, IDX_W] {
                assert!(holds_tables_alone(&ks, id), "try {k}: what the admit took is back");
            }
            assert!(ks.db_mut(0).json_get(b"k", T0).expect("no type error").is_none());
            assert_eq!(ks.idx_counters_total().reserve_refused, 1);
            refused += 1;
            put(&mut ks, DB0, b"k", json);
        }
        assert_eq!(tree(&ks, DB0, IDX_V), expected(&[(b"k", 7)]));
        assert_eq!(ks.idx_backing().reserve_short, 0, "the admitted write drew what it owned");
        if written.is_ok() {
            break;
        }
    }
    // The heap's heads, and a table and a chunk for it and for each tree's two
    // node pools.
    assert_eq!(refused, 11, "VACUOUS: a try of the reservation was not refused");
}

/// A write that inserts nothing is never refused for capacity (ADR-0227 D5,
/// I6): with every allocation refused, a `DEL` and a `JSON.SET` that shrinks
/// a document are admitted and the tree equals the model. The control: under
/// the same refusal, a write whose inserts need a chunk is refused.
#[test]
fn a_write_that_inserts_nothing_is_never_refused_for_capacity() {
    let mut ks = wide_fixture();
    put(&mut ks, DB0, b"big", &array_doc(0..64));
    put(&mut ks, DB0, b"small", &array_doc(0..4));
    fault::arm(IDX_BACKING_REFUSE, FaultSpec::Always);
    let grows = bracketed(&mut ks, DB0, &[b"new"], |s| json_set(s, b"new", &array_doc(0..512)));
    let deleted = bracketed(&mut ks, DB0, &[b"big"], |s| s.del(b"big", T0));
    let shrunk = bracketed(&mut ks, DB0, &[b"small"], |s| json_set(s, b"small", &array_doc(0..2)));
    let fired = fault::fired(IDX_BACKING_REFUSE);
    fault::disarm(IDX_BACKING_REFUSE);
    let reserve = OpError::IndexMaintenance(IdxMaintRefusal::ReserveMemory);
    assert_eq!(grows, Err(reserve), "the control: an insert that needs a chunk is refused");
    assert!(fired > 0, "VACUOUS: no allocation was refused");
    assert!(deleted, "the DEL ran");
    assert_eq!(shrunk, Ok(()), "a shrinking write is admitted");
    assert_eq!(tree(&ks, DB0, IDX_A), expected_many(&[(b"small", &[0, 1])]));
    assert_eq!(ks.idx_counters_total().degraded_trips, 0, "no index degraded");
}

/// A close keeps the chunk the next write needs and nothing more (ADR-0227
/// D5's release, I3, falsifier 1's first suspect): over one-entry writes of
/// new keys, every chunk a reservation took is a chunk the trees still hold,
/// so no bracket takes a chunk and frees it, and no owned draw found nothing.
#[test]
fn one_entry_writes_take_a_chunk_only_as_the_tree_grows() {
    let mut ks = fixture();
    for i in 0..2_000i64 {
        put(&mut ks, DB0, format!("k{i:05}").as_bytes(), &format!(r#"{{"v":{i},"w":{i}}}"#));
    }
    let held: u64 =
        [IDX_V, IDX_W].iter().map(|&id| ks.idx_tree(DB0, id).expect("a tree").chunks()).sum();
    let taken = ks.idx_counters_total().reserve_chunks;
    assert!(taken > 0, "VACUOUS: no reservation took a chunk");
    assert!(taken <= held, "{taken} chunks taken, {held} held: a bracket freed what it took");
    assert_eq!(ks.idx_backing().reserve_short, 0, "an owned draw found nothing");
}

/// A `CREATE`'s validate leg changes nothing but its reservation, so a
/// program another cell refuses leaves this cell as it was once the release
/// leg drops it (ADR-0216 D3 step 2); a refused leg reserves nothing
/// (`idx_validate_refuse`). Planted, the leg applies
/// (`inf_canary_ddl_refused_applies`).
#[test]
fn a_released_create_leaves_the_cell_as_it_was() {
    let mut ks = Keyspace::new(
        StoreConfig::default(),
        &inf_foundation::bounded::CapCensus::new(inf_foundation::CellId(0)).0,
    );
    let spec = IndexSpec {
        id: IDX_V,
        generation: 1,
        ns: DB0,
        name: b"by-v".to_vec(),
        program: compile(b"$.v").expect("a path").as_bytes().to_vec(),
        key_type: IndexKeyType::I64,
        state: IndexState::Declared,
    };
    let reserved = ks.idx_create_validate(spec.clone()).expect("the leg validates");
    drop(reserved);
    let declared = ks.idx_registry().get_by_id(IDX_V).is_some();
    assert!(!declared, "a released validate leg declared nothing");
    assert!(ks.idx_degraded(DB0, IDX_V).is_none(), "a released validate leg attached nothing");
    fault::arm(inf_store::fault::IDX_VALIDATE_REFUSE, FaultSpec::Nth(1));
    let refused = ks.idx_create_validate(spec).map(|_| ());
    fault::disarm_all();
    assert_eq!(refused, Err(inf_store::IndexError::Reserve), "the fault point refuses the leg");
    assert!(ks.idx_registry().get_by_id(IDX_V).is_none(), "a refused leg changed nothing");
    receipt::verified("idx_validate_refuse", "validate-refusal-leaves-no-trace");
}
