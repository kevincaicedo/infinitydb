//! Index maintenance's work and its prune's premise (ADR-0223 D6, D15, D17).
//!
//! A written key's post-image is measured at its admit under every converged
//! index of its store on one meter of B entries, a pruned one walked for its
//! count past T, then under the building index on what they left, and its
//! entries are summed over them against the bracket's caps: so every state an
//! index holds entries for can be removed again, and a `DEL` or a rewrite is
//! never refused. A state the converged indexes cannot hold is refused, and
//! nothing degrades; one the building index alone cannot hold is admitted and
//! parks it; a backfill that meets one parks its own build.
//!
//! The prune skips an index whose entries the mutation cannot change: an
//! index pruned for any other reason keeps a stale entry.
//!
//! Entries are counted by hand: 1 for each child `[*]` passes, a key search's
//! entries up to the key or all of them, an index's ordinal + 1.
#![allow(
    clippy::disallowed_methods,
    reason = "test target: each call starts its own entry meter, not cell code"
)]
#![cfg(feature = "doc")]

use std::cell::Cell;
use std::collections::BTreeSet;

use inf_doc::apply::{ApplyOp, apply};
use inf_doc::path::{EntryMeter, EvalLimits, compile};
use inf_doc::{CanonicalDoc, DocLimits, HEADER_LEN, JsonParser, Number, ScalarPatch, TapeDoc};
use inf_foundation::CellId;
use inf_foundation::time::Nanos;
use inf_store::{
    AttachState, BackfillBudget, CellStore, IdxMaintRefusal, IndexId, IndexKeyBuf, IndexKeyType,
    IndexScalar, IndexSpec, IndexState, KeyHasher, Keyspace, MaintLimits, NsId, OpError,
    OrderedCursor, ParkedBy, PathMutation, PkRef, StopCause, StoreConfig, WriteClass,
    index_key_encode,
};
use proptest::prelude::*;
use proptest::test_runner::{Config, RngAlgorithm, TestRng, TestRunner};

const NS: NsId = NsId(0);
const NOW: Nanos = Nanos(1_000_000_000);
const KEY: &[u8] = b"doc";

/// The maintenance meter's ceiling (ADR-0219 D15), spelled here: the rows are
/// sized against the published limit.
const ENTRIES_MAX: usize = 1 << 22;

/// The indexes a node holds, each on its own.
const INDEXES: usize = 64;

fn parse(json: &str) -> Vec<u8> {
    JsonParser::new().parse(json.as_bytes()).expect("fixture parses")
}

fn array(count: usize, element: &str) -> String {
    format!("[{}]", vec![element; count].join(","))
}

/// The header-less canonical fragment of `json`.
fn fragment(json: &str) -> Vec<u8> {
    parse(json)[HEADER_LEN..].to_vec()
}

/// Declares index `id` on `path`.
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

/// A keyspace with index `n + 1` on the `n`th path, each declared over an
/// empty store and walked by one tick before any write: a queued index
/// measures no write, so a row green only because its index waits is red here.
fn keyspace(paths: &[String]) -> Keyspace {
    let mut ks = Keyspace::new(StoreConfig::default());
    let ids = 1..=u32::try_from(paths.len()).expect("few indexes");
    for (id, path) in ids.clone().zip(paths) {
        declare(&mut ks, id, path);
    }
    ks.idx_backfill_tick(NOW, BackfillBudget::default());
    for id in ids {
        assert_eq!(phase(&ks, id), AttachState::Converged, "index {id} walked the empty store");
    }
    ks
}

/// The ids of a keyspace's indexes the cell has degraded.
fn degraded(ks: &Keyspace, indexes: usize) -> Vec<u32> {
    (1..=u32::try_from(indexes).expect("few indexes"))
        .filter(|&id| ks.idx_degraded(NS, IndexId(id)).expect("attached"))
        .collect()
}

/// One mutation of `KEY` in its bracket, as the plane runs it, the path
/// it gives the prune written with its class; the refusal when the
/// pre-half refuses it.
fn bracketed<R>(
    ks: &mut Keyspace,
    path: Option<(&str, WriteClass)>,
    mutate: impl FnOnce(&mut CellStore) -> R,
) -> Result<R, IdxMaintRefusal> {
    let mutation = path.map(|(path, class)| PathMutation {
        program: compile(path.as_bytes()).expect("path compiles"),
        class,
    });
    ks.idx_bracket_enter(NS).expect("the guard is free");
    let bracket = match ks.idx_bracket_begin(NS, &[KEY], mutation.as_ref()) {
        Ok(bracket) => bracket,
        Err(refusal) => {
            ks.idx_bracket_exit(NS);
            return Err(refusal);
        }
    };
    let result = mutate(ks.db_mut(0));
    ks.idx_bracket_commit(NS, bracket);
    ks.idx_bracket_exit(NS);
    Ok(result)
}

/// `JSON.SET KEY $ <idoc>`.
fn set_root(ks: &mut Keyspace, idoc: &[u8]) {
    set_root_answer(ks, idoc).expect("set");
}

/// `JSON.SET KEY $ <idoc>`, or its admit's refusal.
fn set_root_answer(ks: &mut Keyspace, idoc: &[u8]) -> Result<(), OpError> {
    let document = CanonicalDoc::validate(idoc).expect("canonical fixture");
    let root = Some(("$", WriteClass::Keeps));
    bracketed(ks, root, |store| store.json_set(KEY, &document, Default::default(), NOW).map(drop))
        .expect("a root write's pre-half admits it")
}

/// The path write `op` at `program`, its bracket given the command's `path`
/// and class, as the plane commits it. `false` when the op plans no edit.
/// The class is the one the plane's verb table gives the command that runs
/// `op`: a removal is `JSON.DEL`'s or `JSON.FORGET`'s, every other op keeps
/// what its path names. The plane's own property reads that table.
fn edit(ks: &mut Keyspace, path: &str, program: &str, op: &ApplyOp<'_>) -> bool {
    edit_answer(ks, path, program, op).expect("the path write is admitted")
}

/// `edit`'s write, or its admit's refusal.
fn edit_answer(
    ks: &mut Keyspace,
    path: &str,
    program: &str,
    op: &ApplyOp<'_>,
) -> Result<bool, OpError> {
    let frozen = ks.db_mut(0).json_freeze(KEY, NOW).expect("a document").expect("live");
    let doc = TapeDoc::from_validated_bytes(&frozen);
    let program = compile(program.as_bytes()).expect("path compiles");
    let Ok(outcome) = apply(
        &doc,
        &program,
        op,
        &EvalLimits::default(),
        DocLimits::FORMAT,
        &mut EntryMeter::new(),
    ) else {
        return Ok(false);
    };
    let Some(document) = outcome.document else { return Ok(false) };
    let class = if matches!(op, ApplyOp::Del) { WriteClass::Removes } else { WriteClass::Keeps };
    let replaced =
        bracketed(ks, Some((path, class)), |store| store.json_replace(KEY, &document, NOW))
            .expect("the path write's pre-half admits it")?;
    assert!(replaced, "the document is live");
    Ok(true)
}

/// `DEL KEY`, or the refusal.
fn del(ks: &mut Keyspace) -> Result<bool, IdxMaintRefusal> {
    bracketed(ks, None, |store| store.del(KEY, NOW))
}

fn entries(ks: &Keyspace, id: u32) -> BTreeSet<(Vec<u8>, u64)> {
    let mut out = BTreeSet::new();
    let tree = ks.idx_tree(NS, IndexId(id)).expect("attached");
    let mut cursor = OrderedCursor::from_start();
    while let Some((key, entry)) = tree.cursor_next(&mut cursor) {
        out.insert((key.to_vec(), entry.to_raw()));
    }
    out
}

/// What a keyspace indexing the live document afresh holds for `path`.
fn rebuilt(ks: &mut Keyspace, path: &str) -> BTreeSet<(Vec<u8>, u64)> {
    let frozen = ks.db_mut(0).json_freeze(KEY, NOW).expect("a document").expect("live");
    entries_of(path, &frozen)
}

fn entries_of(path: &str, idoc: &[u8]) -> BTreeSet<(Vec<u8>, u64)> {
    let mut fresh = keyspace(&[path.to_string()]);
    set_root(&mut fresh, idoc);
    entries(&fresh, 1)
}

// ---- the insert half's meter ------------------------------------------------

/// `indexes` indexes on `$[*].zz`, each passing every element of a root array.
fn star_indexes(indexes: usize) -> Keyspace {
    keyspace(&vec!["$[*].zz".to_string(); indexes])
}

/// At the ceiling exactly, 64 indexes × 2¹⁶ elements and one index × 2²², a
/// write, its rewrite and its `DEL` are maintained and nothing degrades.
#[test]
fn a_key_at_the_ceiling_is_maintained_rewritten_and_deleted() {
    for (indexes, zeros) in [(INDEXES, ENTRIES_MAX / INDEXES), (1, ENTRIES_MAX)] {
        let mut ks = star_indexes(indexes);
        let document = parse(&array(zeros, "0"));
        set_root(&mut ks, &document);
        set_root(&mut ks, &document);
        assert_eq!(del(&mut ks), Ok(true), "{indexes} indexes over {zeros}");
        assert!(degraded(&ks, indexes).is_empty(), "{indexes} indexes over {zeros}");
    }
}

/// `answer` is the admit's `EntryFlood`: nothing degraded, the key absent and
/// the refusal counted.
fn assert_refused(ks: &mut Keyspace, answer: Result<(), OpError>, indexes: usize, refused: u64) {
    let flood = Err(OpError::IndexMaintenance(IdxMaintRefusal::EntryFlood));
    assert_eq!(answer, flood, "the write past the meter or a cap is refused");
    assert!(degraded(ks, indexes).is_empty(), "nothing degrades");
    assert_eq!(ks.idx_counters_total().meter_refused, refused, "the refusal is counted");
}

/// One element past it, the write is refused at its admit and nothing
/// degrades: one meter a key, not one an evaluation.
#[test]
fn a_key_past_the_ceiling_is_refused_and_nothing_degrades() {
    let rows = [(INDEXES, ENTRIES_MAX / INDEXES + 1), (1, ENTRIES_MAX + 1), (INDEXES, ENTRIES_MAX)];
    for (indexes, zeros) in rows {
        let mut ks = star_indexes(indexes);
        let answer = set_root_answer(&mut ks, &parse(&array(zeros, "0")));
        assert_refused(&mut ks, answer, indexes, 1);
        let read = ks.db_mut(0).json_get(KEY, NOW).expect("a read");
        assert!(read.is_none(), "the key stays absent");
        assert_eq!(del(&mut ks), Ok(false), "a removal is never refused");
    }
}

// ---- a pruned index counts --------------------------------------------------

/// Two subtrees grown by disjoint updates to just under the ceiling each: the
/// second update prunes the first's index, whose walk is counted, so the sum
/// is past the ceiling and the update is refused; the key stays deletable.
#[test]
fn disjoint_updates_past_the_ceiling_together_are_refused() {
    let mut ks = keyspace(&["$.a[*].zz".to_string(), "$.b[*].zz".to_string()]);
    set_root(&mut ks, &parse(r#"{"a":[],"b":[]}"#));
    let grown = fragment(&array(ENTRIES_MAX - 16, "0"));
    let op = ApplyOp::SetReplace { fragment: &grown };
    assert!(edit(&mut ks, "$.a", "$.a", &op));
    assert!(degraded(&ks, 2).is_empty(), "one subtree under the ceiling is maintained");
    let answer = edit_answer(&mut ks, "$.b", "$.b", &op).map(drop);
    assert_refused(&mut ks, answer, 2, 1);
    assert_eq!(del(&mut ks), Ok(true), "a removal is never refused");
}

/// Sixty-four indexes on absent root keys, each searching the whole root: the
/// member that takes the root to 2¹⁶ entries meets the ceiling exactly, the
/// next one passes it and is refused.
#[test]
fn creates_that_lengthen_pruned_searches_past_the_ceiling_are_refused() {
    let paths: Vec<String> = (1..=INDEXES).map(|n| format!("$.q{n}")).collect();
    let mut ks = keyspace(&paths);
    let members: Vec<String> =
        (0..ENTRIES_MAX / INDEXES - 1).map(|n| format!(r#""m{n}":null"#)).collect();
    set_root(&mut ks, &parse(&format!("{{{}}}", members.join(","))));
    let null = fragment("null");
    let create = |ks: &mut Keyspace, name: &str| {
        let op = ApplyOp::SetMember { key: name.as_bytes(), fragment: &null };
        edit_answer(ks, &format!("$.{name}"), "$", &op).map(drop)
    };
    assert_eq!(create(&mut ks, "last"), Ok(()), "64 searches of 2¹⁶ entries meet the ceiling");
    let answer = create(&mut ks, "past");
    assert_refused(&mut ks, answer, INDEXES, 1);
    assert_eq!(del(&mut ks), Ok(true), "a removal is never refused");
}

/// `$.a[*]` and `$.b[*]` over `{"a":[0],"b":[0]}`.
fn two_arrays() -> Keyspace {
    let mut ks = keyspace(&["$.a[*]".to_string(), "$.b[*]".to_string()]);
    set_root(&mut ks, &parse(r#"{"a":[0],"b":[0]}"#));
    ks
}

/// `path`'s array grown by one append to `count` elements, or the refusal.
fn append(ks: &mut Keyspace, path: &str, count: usize) -> Result<(), OpError> {
    let zeros = fragment(&array(count - 1, "0"));
    edit_answer(ks, path, path, &ApplyOp::ArrAppend { elements: &zeros }).map(drop)
}

/// `$.a[*]` and `$.b[*]`, each array grown by one append to the counts given.
fn appended(a: usize, b: usize) -> Keyspace {
    let mut ks = two_arrays();
    for (path, count) in [("$.a", a), ("$.b", b)] {
        append(&mut ks, path, count).expect("the append is admitted");
    }
    ks
}

/// The entry cap holds a key's sum over its indexes: 40,000 and 25,536 meet
/// 65,536 exactly, and the key is deleted.
#[test]
fn disjoint_appends_at_the_entry_cap_together_are_maintained_and_deleted() {
    let mut ks = appended(40_000, 25_536);
    assert!(degraded(&ks, 2).is_empty());
    assert_eq!(del(&mut ks), Ok(true));
}

/// 40,000 and 40,000 pass it: the append that crosses is refused, counted
/// with the pruned index's entries, and neither the key's `DEL` nor a root
/// rewrite is refused.
#[test]
fn disjoint_appends_past_the_entry_cap_together_are_refused() {
    for rewrite in [false, true] {
        let mut ks = two_arrays();
        append(&mut ks, "$.a", 40_000).expect("one array under the cap");
        let answer = append(&mut ks, "$.b", 40_000);
        // Its witness: uncounted, the append is admitted and the key's DEL floods.
        assert_refused(&mut ks, answer, 2, 1);
        if rewrite {
            set_root(&mut ks, &parse("{}"));
        } else {
            assert_eq!(del(&mut ks), Ok(true), "the caps row's DEL is admitted");
        }
    }
}

/// The key bytes a counted index's entries encode join the sum: two arrays of
/// sixty under a key-bytes cap of 100 eight-byte keys.
#[test]
fn a_counted_index_sums_its_key_bytes() {
    let mut ks = two_arrays();
    let lowered = MaintLimits { key_bytes_max: 800, ..MaintLimits::SHIPPED };
    ks.db_mut(0).maint_limits_for_test(lowered);
    append(&mut ks, "$.a", 60).expect("480 B and one key under 800 B");
    let answer = append(&mut ks, "$.b", 60);
    assert!(answer.is_err(), "a counted index's key bytes left the sum");
    assert_refused(&mut ks, answer, 2, 1);
}

// ---- the building index's stop is its own -----------------------------------

/// `id`'s entries for `KEY` alone.
fn key_entries(ks: &Keyspace, id: u32) -> BTreeSet<(Vec<u8>, u64)> {
    let key_ref = PkRef::from_key_hash(KeyHasher::default().hash(KEY)).to_raw();
    entries(ks, id).into_iter().filter(|(_, at)| *at == key_ref).collect()
}

/// Index 1 on `$.h[*]` converged, index 2 on `$.x[*]` one document into its
/// walk of two that hold nothing for it, and B lowered to 1,024.
fn building_beside_holder() -> Keyspace {
    let mut ks = keyspace(&["$.h[*]".to_string()]);
    for key in [&b"d0"[..], b"d1"] {
        put(&mut ks, key, r#"{"h":[0]}"#);
    }
    declare(&mut ks, 2, "$.x[*]");
    ks.idx_backfill_tick(NOW, SLICE);
    assert!(matches!(phase(&ks, 2), AttachState::Building(_)), "index 2 walks");
    let lowered = MaintLimits { insert_entries_max: 1_024, ..MaintLimits::SHIPPED };
    ks.db_mut(0).maint_limits_for_test(lowered);
    ks
}

fn parked_by_own_measure() -> AttachState {
    AttachState::Parked(ParkedBy::Stop(StopCause::OwnMeasure))
}

/// A state the converged index holds and the building one cannot, alone or
/// on what the converged left: admitted, the holder keeps it and the build
/// parks by its own measure. Shrunk and built again, the index equals a fresh
/// one.
#[test]
fn a_state_past_the_building_index_parks_it_and_the_holder_keeps_it() {
    let legs = [
        (8, 1_100, "the build converges over a state past its meter"),
        (600, 600, "2 × B spent on one state"),
    ];
    for (h, x, red) in legs {
        let mut ks = building_beside_holder();
        let json = format!(r#"{{"h":{},"x":{}}}"#, array(h, "0"), array(x, "1"));
        set_root(&mut ks, &parse(&json));
        assert_eq!(phase(&ks, 2), parked_by_own_measure(), "{red}");
        assert_eq!(phase(&ks, 1), AttachState::Converged, "{red}: the holder serves");
        assert_eq!(key_entries(&ks, 1), rebuilt(&mut ks, "$.h[*]"), "the holder keeps the key");
        assert!(degraded(&ks, 1).is_empty(), "no holder degrades");
        set_root(&mut ks, &parse(r#"{"h":[0],"x":[1]}"#));
        // The catalog never read it `Ready`: dropped and declared again.
        ks.idx_drop_finish(IndexId(2)).expect("a parked index drops");
        declare(&mut ks, 3, "$.x[*]");
        settle(&mut ks, &[1, 3], 64);
        assert_eq!(phase(&ks, 3), AttachState::Converged, "the new build converges");
        assert_eq!(entries(&ks, 3), rebuilt(&mut ks, "$.x[*]"), "equal to a fresh tree");
    }
}

/// The published twin: the noted build parks at the write's commit, and ticks
/// to rest never converge it.
#[test]
fn a_published_write_parks_the_index_its_admit_noted() {
    let mut ks = building_beside_holder();
    set_root(&mut ks, &parse(&format!(r#"{{"h":[0],"x":{}}}"#, array(1_100, "1"))));
    settle(&mut ks, &[1, 2], 64);
    let red = "the build converged: its stop was not parked";
    assert_eq!(phase(&ks, 2), parked_by_own_measure(), "{red}");
}

/// The bracket's end reads the note: a refused admit changes nothing and the
/// build goes on; the same with the key deleted after it in the bracket, a
/// covered death, parks it.
#[test]
fn a_noted_build_parks_only_where_a_key_changed() {
    use inf_foundation::fault::{self, FaultSpec};
    use inf_store::fault::IDX_RESERVE_REFUSE;
    // A new entry under the holder, so its admit reserves, and the fault fires.
    let past = parse(&format!(r#"{{"h":[5],"x":{}}}"#, array(1_100, "1")));
    let document = CanonicalDoc::validate(&past).expect("canonical fixture");
    for delete in [false, true] {
        let mut ks = building_beside_holder();
        set_root(&mut ks, &parse(r#"{"h":[0],"x":[1]}"#));
        let walking = phase(&ks, 2);
        let answer = bracketed(&mut ks, None, |store| {
            fault::arm(IDX_RESERVE_REFUSE, FaultSpec::Always);
            let set = store.json_set(KEY, &document, Default::default(), NOW).map(drop);
            fault::disarm(IDX_RESERVE_REFUSE);
            let deleted = delete.then(|| store.del(KEY, NOW));
            (set, deleted)
        });
        let (set, _) = answer.expect("the pre-half admits it");
        let refusal = Err(OpError::IndexMaintenance(IdxMaintRefusal::ReserveMemory));
        assert_eq!(set, refusal, "the admit refused");
        let expected = if delete { parked_by_own_measure() } else { walking };
        assert_eq!(phase(&ks, 2), expected, "deleted: {delete}");
        settle(&mut ks, &[1, 2], 64);
        if !delete {
            assert_eq!(phase(&ks, 2), AttachState::Converged, "the build went on");
            assert_eq!(entries(&ks, 2), rebuilt(&mut ks, "$.x[*]"), "equal to a fresh tree");
        }
    }
}

/// A bracket lost after its admit noted the build closes it too (ADR-0223
/// D13's lost set): its entries for the key may be stale.
#[test]
fn a_lost_bracket_closes_the_index_its_admit_noted() {
    let mut ks = building_beside_holder();
    let past = parse(&format!(r#"{{"h":[0],"x":{}}}"#, array(1_100, "1")));
    let document = CanonicalDoc::validate(&past).expect("canonical fixture");
    ks.idx_bracket_enter(NS).expect("the guard is free");
    let bracket = ks.idx_bracket_begin(NS, &[KEY], None).expect("admitted");
    ks.db_mut(0).json_set(KEY, &document, Default::default(), NOW).expect("set");
    std::mem::forget(bracket);
    ks.idx_bracket_exit(NS);
    assert_eq!(phase(&ks, 2), AttachState::Parked(ParkedBy::Stop(StopCause::Loss)));
    assert_eq!(phase(&ks, 1), AttachState::Vetoed, "the holder it measured closes too");
}

// ---- the in-place lane ------------------------------------------------------

/// `{"v":[0 × 600],"w":[1 × 600],"n":1}` under index 1 on `$.v[*]`, converged,
/// and, with `building`, index 2 on `$.w[*]` walking; then B lowered to 512.
fn patched(building: bool) -> Keyspace {
    let mut ks = keyspace(&["$.v[*]".to_string()]);
    put(&mut ks, b"d0", r#"{"v":[0],"w":[1],"n":1}"#);
    put(&mut ks, b"d1", r#"{"v":[0],"w":[1],"n":1}"#);
    let json = format!(r#"{{"v":{},"w":{},"n":1}}"#, array(600, "0"), array(600, "1"));
    set_root(&mut ks, &parse(&json));
    if building {
        declare(&mut ks, 2, "$.w[*]");
        ks.idx_backfill_tick(NOW, SLICE);
        assert!(matches!(phase(&ks, 2), AttachState::Building(_)), "index 2 walks");
    }
    // Under the shipped caps a building index cannot stop in place below
    // 2²² charges: the entry cap lowered stands in for that.
    let entries_max = if building { 1_000 } else { MaintLimits::SHIPPED.entries_max };
    let lowered = MaintLimits { insert_entries_max: 512, entries_max, ..MaintLimits::SHIPPED };
    ks.db_mut(0).maint_limits_for_test(lowered);
    ks
}

/// `JSON.NUMINCRBY KEY $.n 1` on the in-place lane.
fn incremented(ks: &mut Keyspace) -> Result<Option<ScalarPatch>, OpError> {
    let program = compile(b"$.n").expect("path compiles");
    let incr = ApplyOp::NumIncrBy(Number::I64(1));
    let path = Some(("$.n", WriteClass::Keeps));
    bracketed(ks, path, |store| store.json_patch_scalar(KEY, &program, &incr, NOW))
        .expect("the patch's pre-half admits it")
}

/// A key admitted before B was lowered: patched in place, measured on the
/// ceiling, admitted; rewritten to the same value, measured at B, refused.
#[test]
fn a_patch_in_place_is_measured_on_the_ceiling() {
    let mut ks = patched(false);
    let patch = incremented(&mut ks);
    let red = "`NUMINCRBY` refused under a lowered B";
    assert!(matches!(patch, Ok(Some(ScalarPatch::Number(_)))), "{red}: {patch:?}");
    let frozen = ks.db_mut(0).json_freeze(KEY, NOW).expect("a document").expect("live");
    let answer = set_root_answer(&mut ks, &frozen);
    assert_refused(&mut ks, answer, 1, 1);
}

/// The same with an index walking that the patched state passes: its stop
/// in place is noted, never declined to B, and the patch parks it.
#[test]
fn a_building_index_stop_in_place_is_noted() {
    let mut ks = patched(true);
    let patch = incremented(&mut ks);
    let red = "a patch refused for a never-kept build";
    assert!(matches!(patch, Ok(Some(ScalarPatch::Number(_)))), "{red}: {patch:?}");
    assert_eq!(phase(&ks, 2), parked_by_own_measure(), "the patch parks the build");
    assert_eq!(key_entries(&ks, 1), rebuilt(&mut ks, "$.v[*]"), "the holder keeps the key");
}

// ---- backfill ---------------------------------------------------------------

/// A store holding `json`, then index 1 on `first` built to `Ready`, then
/// index 2 on `second` ticked until its build can only have ended.
fn built_in_turn(json: &str, first: &str, second: &str) -> Keyspace {
    let mut ks = Keyspace::new(StoreConfig::default());
    set_root(&mut ks, &parse(json));
    for (id, path) in [(1, first), (2, second)] {
        declare(&mut ks, id, path);
        for _ in 0..32 {
            ks.idx_backfill_tick(NOW, BackfillBudget::default());
        }
        if id == 1 {
            let state = ks.idx_registry().cell_state(IndexId(1));
            assert_eq!(state, Some(IndexState::Ready), "the first build");
        }
    }
    ks
}

/// The second build measured the key with the first index included, parked
/// itself and left the first index serving.
fn assert_second_parked(ks: &mut Keyspace) {
    assert_eq!(degraded(ks, 2), [2], "the second build's own index alone degrades");
    assert_ne!(ks.idx_registry().cell_state(IndexId(2)), Some(IndexState::Ready), "it parks");
    assert_eq!(ks.idx_registry().cell_state(IndexId(1)), Some(IndexState::Ready));
    assert_eq!(del(ks), Ok(true), "a removal is never refused");
}

/// A key costing one index the ceiling less one, and a second index whose
/// walk costs two.
#[test]
#[ignore = "a backfill evaluates a key under the building index alone, so a later index takes the \
            key past the ceiling unseen; red until the store's other indexes are counted with it"]
fn a_later_index_that_passes_the_ceiling_parks_its_own_build() {
    let mut ks = built_in_turn(&array(ENTRIES_MAX - 1, "0"), "$[*].zz", "$[1]");
    assert_second_parked(&mut ks);
}

/// The caps' form: 40,000 entries in the first index, 40,000 in the second.
#[test]
#[ignore = "a backfill holds its caps on the building index alone, so a later index takes a key's \
            entries past the cap unseen; red until the store's other indexes are counted with it"]
fn a_later_index_that_passes_the_entry_cap_parks_its_own_build() {
    let zeros = array(40_000, "0");
    let mut ks = built_in_turn(&format!(r#"{{"a":{zeros},"b":{zeros}}}"#), "$.a[*]", "$.b[*]");
    assert_second_parked(&mut ks);
}

// ---- the prune's premise ----------------------------------------------------

/// Index 1 on `path` over `json`, the write, and the tree against a rebuild.
/// The entries before and after must differ, or the row is vacuous.
fn assert_not_pruned(json: &str, path: &str, write: &str, op: &ApplyOp<'_>) {
    let mut ks = keyspace(&[path.to_string()]);
    set_root(&mut ks, &parse(json));
    let stale = entries(&ks, 1);
    assert!(edit(&mut ks, write, write, op));
    let fresh = rebuilt(&mut ks, path);
    assert_ne!(stale, fresh, "VACUOUS: the write changes no entry");
    assert_eq!(entries(&ks, 1), fresh, "{path} behind a write at {write}");
}

/// `[-1]` and `[5]` name one element of six.
#[test]
fn a_write_at_a_negative_index_maintains_the_element_it_names() {
    let json = r#"[{"x":0},{"x":1},{"x":2},{"x":3},{"x":4},{"x":5}]"#;
    let seven = fragment("7");
    assert_not_pruned(json, "$[5].x", "$[-1].x", &ApplyOp::SetReplace { fragment: &seven });
}

/// `JSON.DEL k $.a[3]` moves `a[6]` to `a[5]`.
#[test]
fn a_removal_maintains_the_elements_it_shifts() {
    assert_not_pruned(r#"{"a":[0,1,2,3,4,5,6]}"#, "$.a[5]", "$.a[3]", &ApplyOp::Del);
}

/// A path of one to three steps over the names and ordinals the documents
/// hold, negative ordinals and wildcards included.
fn arb_path() -> impl Strategy<Value = String> {
    let step = prop_oneof![
        4 => prop_oneof![Just("a"), Just("b")].prop_map(|name| format!(".{name}")),
        1 => Just("[*]".to_string()),
        4 => (-3i64..6).prop_map(|index| format!("[{index}]")),
    ];
    proptest::collection::vec(step, 1..4).prop_map(|steps| format!("${}", steps.concat()))
}

/// JSON text of nested objects and arrays over small integers.
fn arb_json() -> impl Strategy<Value = String> {
    let leaf = (0i64..8).prop_map(|n| n.to_string());
    leaf.prop_recursive(3, 64, 6, |inner| container(inner.boxed()))
}

/// A document a path of [`arb_path`] can enter: a container of containers.
fn arb_document() -> impl Strategy<Value = String> {
    container(container(arb_json().boxed()).boxed())
}

fn container(inner: BoxedStrategy<String>) -> impl Strategy<Value = String> {
    prop_oneof![
        proptest::collection::vec(inner.clone(), 1..7)
            .prop_map(|items| format!("[{}]", items.join(","))),
        (inner.clone(), inner).prop_map(|(a, b)| format!(r#"{{"a":{a},"b":{b}}}"#)),
    ]
}

/// A verb that gives its path to the prune.
#[derive(Clone, Debug)]
enum Verb {
    Set(String),
    Create(String),
    Del,
    Clear,
    Incr,
    Append(String),
    Insert(i64, String),
    Pop(i64),
    Trim(i64, i64),
    Merge(String),
}

fn arb_verb() -> impl Strategy<Value = Verb> {
    prop_oneof![
        arb_json().prop_map(Verb::Set),
        arb_json().prop_map(Verb::Create),
        Just(Verb::Del),
        Just(Verb::Clear),
        Just(Verb::Incr),
        arb_json().prop_map(Verb::Append),
        (-3i64..4, arb_json()).prop_map(|(index, value)| Verb::Insert(index, value)),
        (-3i64..4).prop_map(Verb::Pop),
        (-3i64..4, -3i64..4).prop_map(|(start, stop)| Verb::Trim(start, stop)),
        arb_json().prop_map(Verb::Merge),
    ]
}

/// Runs `verb` at `path` as its command does; `false` when it changes
/// nothing. A create is `JSON.SET`'s at a last member; no other path creates.
fn run_verb(ks: &mut Keyspace, path: &str, verb: &Verb) -> bool {
    match verb {
        Verb::Set(value) => {
            edit(ks, path, path, &ApplyOp::SetReplace { fragment: &fragment(value) })
        }
        Verb::Create(_) if path.ends_with(']') => false,
        Verb::Create(value) => {
            let (parent, name) = path.rsplit_once('.').expect("a path of a member");
            let (key, value) = (name.as_bytes(), fragment(value));
            edit(ks, path, parent, &ApplyOp::SetMember { key, fragment: &value })
        }
        Verb::Del => edit(ks, path, path, &ApplyOp::Del),
        Verb::Clear => edit(ks, path, path, &ApplyOp::Clear),
        Verb::Incr => {
            let one = inf_doc::apply::Number::I64(1);
            edit(ks, path, path, &ApplyOp::NumIncrBy(one))
        }
        Verb::Append(value) => {
            let elements = fragment(&format!("[{value}]"));
            edit(ks, path, path, &ApplyOp::ArrAppend { elements: &elements })
        }
        Verb::Insert(index, value) => {
            let elements = fragment(&format!("[{value}]"));
            edit(ks, path, path, &ApplyOp::ArrInsert { index: *index, elements: &elements })
        }
        Verb::Pop(index) => edit(ks, path, path, &ApplyOp::ArrPop { index: *index }),
        Verb::Trim(start, stop) => {
            edit(ks, path, path, &ApplyOp::ArrTrim { start: *start, stop: *stop })
        }
        Verb::Merge(value) => edit(ks, path, path, &ApplyOp::Merge { patch: &fragment(value) }),
    }
}

/// The premise: for a generated document, write and index, an index the prune
/// skips holds the entries a rebuild derives from the post-image.
#[test]
fn a_pruned_index_equals_a_rebuild_over_generated_writes() {
    let pruned_writes = Cell::new(0u32);
    let config = Config { cases: 8192, failure_persistence: None, ..Config::default() };
    let rng = TestRng::deterministic_rng(RngAlgorithm::ChaCha);
    let mut runner = TestRunner::new_with_rng(config, rng);
    let case = (arb_document(), arb_path(), arb_path(), arb_verb());
    runner
        .run(&case, |(json, index, path, verb)| {
            let mut ks = keyspace(std::slice::from_ref(&index));
            set_root(&mut ks, &parse(&json));
            if run_verb(&mut ks, &path, &verb) {
                let prunes = ks.idx_counters(NS, IndexId(1)).expect("attached").maint_prunes;
                pruned_writes.set(pruned_writes.get() + u32::from(prunes > 0));
                let state = if prunes > 0 { "pruned" } else { "evaluated" };
                let (held, fresh) = (entries(&ks, 1), rebuilt(&mut ks, &index));
                prop_assert_eq!(
                    held,
                    fresh,
                    "{} index ≠ a rebuild: {} after {:?} at {}",
                    state,
                    index,
                    verb,
                    path
                );
            }
            Ok(())
        })
        .expect("the prune's premise");
    let engaged = pruned_writes.get();
    assert!(engaged >= 128, "VACUOUS: {engaged} generated writes pruned the index");
}

// ---- a store's indexes as one state each, built in turn (ADR-0223 table 2, D16) ----

/// One document a slice: the walk spans ticks.
const SLICE: BackfillBudget = BackfillBudget { max_docs: 1, max_steps: 1 };

/// `docs` documents `d<n>` = `{"a":[n],"b":n}` written before `ids` are
/// declared over `$.a[*]` and `$.b`, alternately.
fn in_turn(docs: u64, ids: &[u32], max_matches: u32) -> Keyspace {
    let cfg = StoreConfig { doc_max_path_matches: max_matches, ..StoreConfig::default() };
    let mut ks = Keyspace::new(cfg);
    for (key, n) in in_turn_docs(docs) {
        put(&mut ks, &key, &format!(r#"{{"a":[{n}],"b":{n}}}"#));
    }
    for &id in ids {
        declare(&mut ks, id, if id % 2 == 1 { "$.a[*]" } else { "$.b" });
    }
    ks
}

/// The documents `in_turn` writes, as `(key, n)`.
fn in_turn_docs(docs: u64) -> Vec<(Vec<u8>, i64)> {
    (0..docs).map(|n| (format!("d{n}").into_bytes(), i64::try_from(n).expect("few"))).collect()
}

/// The in-turn rows' oracle, from the documents alone: `{"a":[n],"b":n}`
/// under `key` is one entry `(n, key)` of either path. Its own arithmetic, no
/// tree and no walk.
fn expected(docs: &[(Vec<u8>, i64)]) -> BTreeSet<(Vec<u8>, u64)> {
    let mut buf = IndexKeyBuf::new();
    let hasher = KeyHasher::default();
    let entry = |(key, n): &(Vec<u8>, i64)| {
        index_key_encode(IndexKeyType::I64, IndexScalar::I64(*n), &mut buf).expect("an i64 key");
        (buf.as_bytes().to_vec(), PkRef::from_key_hash(hasher.hash(key)).to_raw())
    };
    docs.iter().map(entry).collect()
}

/// `JSON.SET key $ json` in its bracket.
fn put(ks: &mut Keyspace, key: &[u8], json: &str) {
    put_in(ks, 0, key, json);
}

/// `put` in database `db`.
fn put_in(ks: &mut Keyspace, db: u32, key: &[u8], json: &str) {
    let idoc = parse(json);
    let document = CanonicalDoc::validate(&idoc).expect("canonical fixture");
    ks.idx_bracket_enter(NsId(db)).expect("the guard is free");
    let bracket = ks.idx_bracket_begin(NsId(db), &[key], None).expect("admitted");
    ks.db_mut(db as usize).json_set(key, &document, Default::default(), NOW).expect("set");
    ks.idx_bracket_commit(NsId(db), bracket);
    ks.idx_bracket_exit(NsId(db));
}

/// A bracket over `key` that ends without its commit: its guard's exit loses it.
fn lose(ks: &mut Keyspace, key: &[u8]) {
    ks.idx_bracket_enter(NS).expect("the guard is free");
    let bracket = ks.idx_bracket_begin(NS, &[key], None).expect("admitted");
    std::mem::forget(bracket);
    ks.idx_bracket_exit(NS);
}

fn phase(ks: &Keyspace, id: u32) -> AttachState {
    ks.idx_phase(NS, IndexId(id)).expect("attached")
}

fn building(ks: &Keyspace, ids: &[u32]) -> usize {
    ids.iter().filter(|&&id| matches!(phase(ks, id), AttachState::Building(_))).count()
}

/// Ticks a slice at a time until no job walks or waits, at most `ticks`.
fn settle(ks: &mut Keyspace, ids: &[u32], ticks: usize) {
    for _ in 0..ticks {
        ks.idx_backfill_tick(NOW, SLICE);
        assert!(building(ks, ids) <= 1, "two indexes of one store building");
        let waiting = ids
            .iter()
            .any(|&id| matches!(phase(ks, id), AttachState::Queued | AttachState::Building(_)));
        if !waiting {
            return;
        }
    }
}

fn mark(ks: &mut Keyspace, id: u32, cell: u16) -> bool {
    let generation = ks.idx_registry().get_by_id(IndexId(id)).expect("declared").generation;
    ks.idx_park_by_mark((NS, IndexId(id), generation), CellId(cell))
}

#[test]
fn a_queued_index_is_measured_by_no_write() {
    let mut ks = in_turn(4, &[1, 2], 1024);
    ks.idx_backfill_tick(NOW, SLICE);
    assert!(matches!(phase(&ks, 1), AttachState::Building(_)), "VACUOUS: index 1 walks");
    assert_eq!(phase(&ks, 2), AttachState::Queued, "VACUOUS: index 2 waits");
    put(&mut ks, b"fresh", r#"{"a":[7],"b":7}"#);
    let counters = ks.idx_counters(NS, IndexId(2)).expect("attached");
    assert_eq!(
        (entries(&ks, 2).len(), counters.maint_inserts),
        (0, 0),
        "queued index 2 measured / holds entries"
    );
    settle(&mut ks, &[1, 2], 64);
    let mut docs = in_turn_docs(4);
    docs.push((b"fresh".to_vec(), 7));
    assert_eq!(entries(&ks, 2), expected(&docs), "the walk takes what the write did not");
}

#[test]
fn a_store_builds_one_index_at_a_time() {
    let mut ks = in_turn(4, &[1, 2], 1024);
    settle(&mut ks, &[1, 2], 64);
    assert_eq!((phase(&ks, 1), phase(&ks, 2)), (AttachState::Converged, AttachState::Converged));
    assert_eq!(entries(&ks, 1), expected(&in_turn_docs(4)));
    assert_eq!(entries(&ks, 2), expected(&in_turn_docs(4)));
}

/// One store's 64 walks each begin in turn and end in one tick (ADR-0223
/// D16): the tick's pick works out the store's turn once a slice, so 64 ends
/// cost 64 passes of the store's entries (`benches/index_maint.rs` times it).
#[test]
fn a_store_ends_its_64_walks_in_one_tick() {
    let ids: Vec<u32> = (1..=u32::try_from(INDEXES).expect("few")).collect();
    let mut ks = in_turn(4, &ids, 1024);
    let budget = BackfillBudget { max_docs: 1 << 20, max_steps: 1 << 20 };
    let tick = ks.idx_backfill_tick(NOW, budget);
    assert_eq!(tick.completed, u32::try_from(INDEXES).expect("few"), "a walk ended past the tick");
    for &id in &ids {
        assert_eq!(phase(&ks, id), AttachState::Converged, "index {id}");
    }
    assert_eq!(entries(&ks, 63), expected(&in_turn_docs(4)));
    assert_eq!(entries(&ks, 64), expected(&in_turn_docs(4)));
}

#[test]
fn the_turn_takes_the_kept_before_a_lower_id() {
    let mut ks = in_turn(4, &[1, 2], 1024);
    settle(&mut ks, &[1, 2], 64);
    assert!(mark(&mut ks, 1, 1), "index 1's kept bit cleared by its mark");
    for id in [1, 2] {
        let generation = ks.idx_registry().get_by_id(IndexId(id)).expect("declared").generation;
        ks.idx_registry_mut().set_catalog_state(IndexId(id), IndexState::Ready).expect("ready");
        ks.idx_rebuild(IndexId(id), generation + 10).expect("a ready index rebuilds");
    }
    ks.idx_backfill_tick(NOW, SLICE);
    assert_eq!(phase(&ks, 1), AttachState::Queued, "a kept or closed one waited behind a lower id");
    assert!(matches!(phase(&ks, 2), AttachState::Building(_)), "the kept index 2 walks first");
}

#[test]
fn a_parked_build_gives_up_its_turn() {
    let mut ks = in_turn(4, &[1, 2], 1024);
    ks.idx_backfill_tick(NOW, SLICE);
    assert!(mark(&mut ks, 1, 1), "VACUOUS: the walking index 1 parks by a mark");
    settle(&mut ks, &[1, 2], 64);
    assert_eq!(
        phase(&ks, 2),
        AttachState::Converged,
        "the next build never began behind a parked one"
    );
}

#[test]
fn a_mark_parks_a_walk_before_its_next_slice() {
    let mut ks = in_turn(4, &[1], 1024);
    ks.idx_backfill_tick(NOW, SLICE);
    assert!(matches!(phase(&ks, 1), AttachState::Building(_)), "VACUOUS: index 1 walks");
    assert!(mark(&mut ks, 1, 3));
    let tick = ks.idx_backfill_tick(NOW, SLICE);
    assert_eq!(tick.docs_scanned, 0, "a slice walked after its copy's park by a mark");
    assert_eq!(phase(&ks, 1), AttachState::Parked(ParkedBy::Mark(CellId(3))));
    assert!(entries(&ks, 1).is_empty(), "the mark empties the tree");
}

#[test]
fn a_mark_replaces_a_loss_alone() {
    // A stop of its own stands: the third document has three `a`s, past the cap.
    let mut ks = in_turn(2, &[1], 2);
    put(&mut ks, b"wide", r#"{"a":[1,2,3],"b":0}"#);
    settle(&mut ks, &[1], 64);
    let own = AttachState::Parked(ParkedBy::Stop(StopCause::OwnMeasure));
    assert_eq!(phase(&ks, 1), own, "VACUOUS: the walk stops on its own measure");
    assert!(mark(&mut ks, 1, 2));
    assert_eq!(phase(&ks, 1), own, "`Parked(Stop(OwnMeasure))` read as `Mark`");
    // A loss's park the mark replaces.
    let mut ks = in_turn(4, &[1], 1024);
    ks.idx_backfill_tick(NOW, SLICE);
    lose(&mut ks, b"d0");
    let loss = AttachState::Parked(ParkedBy::Stop(StopCause::Loss));
    assert_eq!(phase(&ks, 1), loss, "VACUOUS: the loss parks the walk");
    assert!(mark(&mut ks, 1, 2));
    assert_eq!(phase(&ks, 1), AttachState::Parked(ParkedBy::Mark(CellId(2))));
    // Two marks of one generation: the first stands.
    assert!(mark(&mut ks, 1, 1));
    assert_eq!(phase(&ks, 1), AttachState::Parked(ParkedBy::Mark(CellId(2))));
}

#[test]
fn a_restart_queues_a_loss_at_its_generation() {
    let mut ks = in_turn(4, &[1], 1024);
    ks.idx_backfill_tick(NOW, SLICE);
    lose(&mut ks, b"d0");
    let loss = AttachState::Parked(ParkedBy::Stop(StopCause::Loss));
    assert_eq!(phase(&ks, 1), loss, "VACUOUS: the loss parks the walk");
    ks.idx_restart(NS, IndexId(1));
    assert_eq!(phase(&ks, 1), AttachState::Queued);
    settle(&mut ks, &[1], 64);
    assert_eq!(phase(&ks, 1), AttachState::Converged);
    let generation = ks.idx_registry().get_by_id(IndexId(1)).expect("declared").generation;
    let rows = ks.idx_sidecar_candidates(NS);
    assert_eq!(rows.first().map(|row| row.1), Some(generation), "the restart moved the generation");
    assert_eq!(entries(&ks, 1), expected(&in_turn_docs(4)));
}

/// A store materialized after its index reads `Ready` installs the index
/// queued; the next tick owes it a walk, which takes the write the queued
/// index did not measure and converges, the cell staying `Ready`.
#[test]
fn a_store_materialized_after_its_index_is_ready_walks_it() {
    let (db, id) = (NsId(3), IndexId(1));
    let mut ks = Keyspace::new(StoreConfig::default());
    ks.idx_create(IndexSpec {
        id,
        generation: 1,
        ns: db,
        name: b"late".to_vec(),
        program: compile(b"$.b").expect("path compiles").as_bytes().to_vec(),
        key_type: IndexKeyType::I64,
        state: IndexState::Ready,
    })
    .expect("declare");
    assert_eq!(ks.idx_phase(db, id), None, "VACUOUS: the store is not materialized");
    put_in(&mut ks, db.0, b"d0", r#"{"a":[0],"b":0}"#);
    assert_eq!(ks.idx_phase(db, id), Some(AttachState::Queued), "installed at materialization");
    ks.idx_backfill_tick(NOW, BackfillBudget::default());
    assert_eq!(ks.idx_phase(db, id), Some(AttachState::Converged), "a queued copy left unwalked");
    let tree = ks.idx_tree(db, id).expect("attached");
    let mut cursor = OrderedCursor::from_start();
    let mut held = BTreeSet::new();
    while let Some((key, entry)) = tree.cursor_next(&mut cursor) {
        held.insert((key.to_vec(), entry.to_raw()));
    }
    assert_eq!(held, expected(&in_turn_docs(1)), "the walk takes what the write did not");
    assert_eq!(ks.idx_registry().cell_state(id), Some(IndexState::Ready));
}
