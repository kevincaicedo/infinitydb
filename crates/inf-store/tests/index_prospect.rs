#![allow(
    clippy::disallowed_types,
    reason = "test target: std containers in test code, outside cell code (ADR-0163 D2)"
)]
//! The pre-apply index contract's pairing (ADR-0139 A1.1): a bracket is a
//! token, the store's open mark and the cell's guard. A begin inside an open
//! bracket, at any site, is refused `NoBracket` and leaves that bracket as it
//! was; a bracket whose commit never ran is found at its guard's exit, and the
//! indexes it took part in close there.
//!
//! The oracle is a hand-kept model `pk → value` per store: the expected tree
//! is `{(enc(value), hash(pk))}` over it. It shares the keyed hasher (the ref
//! is that hash) and `index_key_encode`, and nothing of `index_maint`.

#![cfg(feature = "doc")]

use std::collections::{BTreeMap, BTreeSet};

use inf_doc::path::compile;
use inf_doc::{CanonicalDoc, JsonParser};
use inf_foundation::time::Nanos;
use inf_store::{
    CopyResult, IdxMaintRefusal, IndexId, IndexKeyBuf, IndexKeyType, IndexScalar, IndexSpec,
    IndexState, JsonSetOptions, KeyHasher, Keyspace, NsId, OpError, OrderedCursor, PkRef,
    StoreConfig, index_key_encode,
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
    ks.idx_set_converged(ns, id, true);
}

/// `$.v` and `$.w` on db 0, `$.v` on db 1: one cell, two indexed stores.
fn fixture() -> Keyspace {
    let mut ks = Keyspace::new(StoreConfig::default());
    declare(&mut ks, DB0, IDX_V, "$.v");
    declare(&mut ks, DB0, IDX_W, "$.w");
    declare(&mut ks, DB1, IDX_FAR, "$.v");
    ks
}

fn set_doc(ks: &mut Keyspace, ns: NsId, key: &[u8], json: &str) {
    let idoc = JsonParser::new().parse(json.as_bytes()).expect("valid test JSON");
    let doc = CanonicalDoc::validate(&idoc).expect("canonical fixture");
    ks.db_mut(ns.0 as usize).json_set(key, &doc, JsonSetOptions::default(), T0).expect("set");
}

/// `JSON.SET key $ json` in its bracket, as the plane runs it.
fn put(ks: &mut Keyspace, ns: NsId, key: &[u8], json: &str) {
    ks.idx_bracket_enter(ns).expect("the guard is free");
    let bracket = ks.idx_bracket_begin(ns, &[key], None).expect("the pre-half admits");
    set_doc(ks, ns, key, json);
    ks.idx_bracket_commit(ns, bracket);
    ks.idx_bracket_exit(ns);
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

/// A bracket whose token is lost after its body wrote: the guard's exit finds
/// the mark still set, and the index the bracket took part in closes there
/// (degraded: it serves nothing that may be stale), while the index its prune
/// left out stays exact and serving. The mark is cleared, so the next bracket
/// opens and is admitted.
#[test]
fn a_lost_bracket_closes_its_indexes_at_the_guards_exit() {
    let mut ks = fixture();
    put(&mut ks, DB0, b"k", r#"{"v":1,"w":1}"#);
    let path = compile(b"$.v").expect("valid path");
    ks.idx_bracket_enter(DB0).expect("the guard is free");
    let bracket = ks.idx_bracket_begin(DB0, &[b"k"], Some(&path)).expect("the pre-half admits");
    set_doc(&mut ks, DB0, b"k", r#"{"v":2,"w":1}"#);
    // The release shape of a token lost on some branch: no commit, no drop.
    std::mem::forget(bracket);
    ks.idx_bracket_exit(DB0);
    assert_eq!(ks.idx_counters_total().bracket_lost, 1, "the exit found the mark");
    assert_eq!(ks.idx_degraded(DB0, IDX_V), Some(true), "the noted index closed");
    assert_eq!(ks.idx_degraded(DB0, IDX_W), Some(false), "the pruned index serves");
    assert_eq!(tree(&ks, DB0, IDX_W), expected(&[(b"k", 1)]));
    put(&mut ks, DB0, b"j", r#"{"v":5,"w":5}"#);
    assert_eq!(tree(&ks, DB0, IDX_W), expected(&[(b"k", 1), (b"j", 5)]), "the next one opens");
    assert_eq!(ks.idx_counters_total().bracket_lost, 1);
}

/// The backstop for an exit that did not look: a begin that finds its store's
/// mark still set loses that bracket first, then opens its own.
#[test]
fn a_begin_over_a_mark_no_exit_cleared_loses_that_bracket_first() {
    let mut ks = fixture();
    put(&mut ks, DB0, b"k", r#"{"v":1,"w":1}"#);
    ks.idx_bracket_enter(DB0).expect("the guard is free");
    let lost = ks.idx_bracket_begin(DB0, &[b"k"], None).expect("the pre-half admits");
    set_doc(&mut ks, DB0, b"k", r#"{"v":2,"w":2}"#);
    std::mem::forget(lost);
    let bracket = ks.idx_bracket_begin(DB0, &[b"j"], None).expect("the pre-half admits");
    assert_eq!(ks.idx_counters_total().bracket_lost, 1, "the begin found the mark");
    assert_eq!(ks.idx_degraded(DB0, IDX_V), Some(true));
    assert_eq!(ks.idx_degraded(DB0, IDX_W), Some(true));
    ks.idx_bracket_commit(DB0, bracket);
    ks.idx_bracket_exit(DB0);
    assert_eq!(ks.idx_counters_total().bracket_lost, 1, "the commit and exit lost nothing");
}
