//! Index maintenance's work and its prune's premise (ADR-0227 D6, D15, D17).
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
    reason = "test target: each call starts its own entry meter, and a property's case count is \
              an environment knob, not cell code"
)]
#![cfg(feature = "doc")]

#[path = "../../../tests/crash-matrix/receipt.rs"]
mod receipt;

use std::cell::Cell;
use std::collections::BTreeSet;

use inf_doc::apply::{ApplyOp, apply};
use inf_doc::path::{EntryMeter, EvalLimits, compile};
use inf_doc::{CanonicalDoc, DocLimits, HEADER_LEN, JsonParser, Number, ScalarPatch, TapeDoc};
use inf_foundation::CellId;
use inf_foundation::time::Nanos;
use inf_store::{
    AttachState, BackfillBudget, BackfillTickStats, COLLISION_KEY_PREFIX, EvictBudget,
    EvictionPolicy, ExpireCond, ExpiryBudget, FIRST_NAMED_NS_ID, IdxLog, IdxMaintRefusal, IndexId,
    IndexKeyBuf, IndexKeyType, IndexScalar, IndexSpec, IndexState, InternalDeadline,
    JsonSetOptions, KeyHasher, Keyspace, MaintLimits, NsId, NsMode, NsSpec, OpError, OrderedCursor,
    ParkedBy, PathMutation, PkRef, PressureConfig, SCRATCH_RETAIN_ENTRIES, SetExpire, SetOptions,
    StopCause, StoreConfig, TrimAllowance, WheelNodesMax, WriteClass, index_key_encode,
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
/// The bracket's shipped entry cap.
const BRACKET_CAP_SHIPPED: usize = MaintLimits::SHIPPED.entries_max;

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
    declare_typed(ks, id, path, IndexKeyType::I64);
}

/// `declare` under `key_type`.
fn declare_typed(ks: &mut Keyspace, id: u32, path: &str, key_type: IndexKeyType) {
    ks.idx_create(IndexSpec {
        id: IndexId(id),
        generation: u64::from(id),
        ns: NS,
        name: format!("idx-{id}").into_bytes(),
        program: compile(path.as_bytes()).expect("path compiles").as_bytes().to_vec(),
        key_type,
        state: IndexState::Declared,
    })
    .expect("declare");
}

/// A keyspace with index `n + 1` on the `n`th path, each declared over an
/// empty store and walked by one tick before any write: a queued index
/// measures no write, so a row green only because its index waits is red here.
fn keyspace(paths: &[String]) -> Keyspace {
    let mut ks = Keyspace::new(
        StoreConfig::default(),
        &inf_foundation::bounded::CapCensus::new(inf_foundation::CellId(0)).0,
    );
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
    mutate: impl FnOnce(&mut inf_store::StoreMut<'_>) -> R,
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
    let result = mutate(&mut ks.db_mut(0));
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
        let mut store = ks.db_mut(0);
        let read = store.json_get(KEY, NOW).expect("a read");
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
    let removals = ks.idx_counters_total().meter_removal_degraded;
    assert_eq!(removals, 0, "the DEL spent a holder's removal meter");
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

/// A key whose states the indexes measured together is deleted, never
/// refused and degrading nothing, in the meter's form (B and the removal
/// start at 1,024) and the caps' (an entry cap of 1,024): its holders' removal
/// meter and caps hold what their insert halves held (ADR-0227 D15). Two ways
/// a state would pass them unmeasured: disjoint updates of two arrays, the
/// first's index pruned from the second's and counted; and a later index's
/// walk beside a converged one. The `DEL` comes first, the rows after.
#[test]
fn a_key_the_indexes_measured_together_is_deleted() {
    let caps = MaintLimits { entries_max: 1_024, ..MaintLimits::SHIPPED };
    for limits in [MEASURED_LAST, caps] {
        let mut ks = two_arrays();
        ks.db_mut(0).maint_limits_for_test(limits);
        let first = append(&mut ks, "$.a", 600);
        let second = append(&mut ks, "$.b", 600);
        let leg = "the pruned updates' DEL";
        assert_eq!(del(&mut ks), Ok(true), "{leg}: a removal is never refused");
        let removals = ks.idx_counters_total().meter_removal_degraded;
        assert_eq!(removals, 0, "{leg} spent a holder's removal meter");
        assert!(degraded(&ks, 2).is_empty(), "{leg} degraded an index");
        assert_eq!(first, Ok(()), "one array under the limits");
        assert!(second.is_err(), "the update that passes them is refused");
        let mut ks = keyspace(&["$.a[*]".to_string()]);
        let json = format!(r#"{{"a":{},"b":{}}}"#, array(600, "0"), array(600, "1"));
        set_root(&mut ks, &parse(&json));
        ks.db_mut(0).maint_limits_for_test(limits);
        declare(&mut ks, 2, "$.b[*]");
        settle(&mut ks, &[1, 2], 16);
        let leg = "the later index's DEL";
        assert_eq!(del(&mut ks), Ok(true), "{leg}: a removal is never refused");
        let removals = ks.idx_counters_total().meter_removal_degraded;
        assert_eq!(removals, 0, "{leg} spent a holder's removal meter");
        assert_eq!(phase(&ks, 1), AttachState::Converged, "{leg} degraded the holder");
        assert_eq!(phase(&ks, 2), parked_by_own_measure(), "the later build parks");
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

/// `DEL` of `keys` in one bracket, or the refusal.
fn del_keys(ks: &mut Keyspace, keys: &[&[u8]]) -> Result<(), IdxMaintRefusal> {
    ks.idx_bracket_enter(NS).expect("the guard is free");
    let bracket = match ks.idx_bracket_begin(NS, keys, None) {
        Ok(bracket) => bracket,
        Err(refusal) => {
            ks.idx_bracket_exit(NS);
            return Err(refusal);
        }
    };
    for key in keys {
        ks.db_mut(0).del(key, NOW);
    }
    ks.idx_bracket_commit(NS, bracket);
    ks.idx_bracket_exit(NS);
    Ok(())
}

/// `MSET` of strings over `keys` in one bracket, or the refusal: each
/// overwrite of a document is a death the bracket covers.
fn mset_keys(ks: &mut Keyspace, keys: &[&[u8]]) -> Result<(), IdxMaintRefusal> {
    ks.idx_bracket_enter(NS).expect("the guard is free");
    let bracket = match ks.idx_bracket_begin(NS, keys, None) {
        Ok(bracket) => bracket,
        Err(refusal) => {
            ks.idx_bracket_exit(NS);
            return Err(refusal);
        }
    };
    for key in keys {
        ks.db_mut(0).set(key, b"x", SetOptions::default(), NOW).expect("set");
    }
    ks.idx_bracket_commit(NS, bracket);
    ks.idx_bracket_exit(NS);
    Ok(())
}

/// A write that removes every key of its set from the indexes: `DEL`, or
/// `MSET` of strings.
type Removal = fn(&mut Keyspace, &[&[u8]]) -> Result<(), IdxMaintRefusal>;

/// Step 1's two passes (ADR-0227 D15, D17): every key's holders first, then
/// the building index on what each key's meter left. Each key holds `h` `0`s
/// for the holder and `x` `1`s for the build, admitted under the shipped
/// caps; the entry cap is lowered to `cap` for the `remove`. The holders hold
/// the keys together, the build does not: the write is admitted, the build's
/// stop noted and parked, and the holder keeps none of the keys.
fn del_past_the_build(
    keys: &[&[u8]],
    (h, x, cap): (usize, usize, usize),
    remove: Removal,
    red: &str,
) {
    let mut ks = building_beside_holder();
    let json = format!(r#"{{"h":{},"x":{}}}"#, array(h, "0"), array(x, "1"));
    for key in keys {
        put(&mut ks, key, &json);
    }
    assert!(matches!(phase(&ks, 2), AttachState::Building(_)), "{red}: the build holds them");
    let lowered =
        MaintLimits { insert_entries_max: 1_024, entries_max: cap, ..MaintLimits::SHIPPED };
    ks.db_mut(0).maint_limits_for_test(lowered);
    assert_eq!(remove(&mut ks, keys), Ok(()), "{red}");
    assert_eq!(phase(&ks, 2), parked_by_own_measure(), "{red}: the build parks");
    assert_eq!(phase(&ks, 1), AttachState::Converged, "{red}: the holder serves");
    let hasher = KeyHasher::default();
    let refs: Vec<u64> =
        keys.iter().map(|key| PkRef::from_key_hash(hasher.hash(key)).to_raw()).collect();
    let kept = entries(&ks, 1).into_iter().filter(|(_, at)| refs.contains(at)).count();
    assert_eq!(kept, 0, "{red}: the holder keeps a removed key");
}

/// One key the build cannot hold, the holder can: the build's stop at step 1
/// is noted, never the write's refusal.
#[test]
fn a_del_past_the_building_index_is_admitted() {
    let red = "DEL refused for a never-converged build";
    del_past_the_build(&[b"k0"], (8, 600, 512), del_keys, red);
}

/// Two entries a key for the holder, two keys, at the entry cap: the holders
/// of both are measured before the build, which stops on the first key. One
/// pass, the first key's build entry would pass the cap at the second key's
/// holder, and a `DEL` of the two would be refused.
#[test]
fn a_two_key_del_measures_the_holders_first() {
    del_past_the_build(&[b"k0", b"k1"], (2, 1, 4), del_keys, "DEL of two keys refused");
}

/// The same with `MSET` of strings over the two documents: each overwrite is
/// a death the bracket covers, and step 1 is the same two passes.
#[test]
fn a_two_key_mset_measures_the_holders_first() {
    del_past_the_build(&[b"k0", b"k1"], (2, 1, 4), mset_keys, "MSET of two keys refused");
}

/// The build fits the first key and stops on the second: the note empties the
/// first key's building run with the rows it cuts, so no run names a row past
/// `old` (the close of step 1 asserts it).
#[test]
fn a_note_on_the_second_key_empties_the_first_run() {
    del_past_the_build(&[b"k0", b"k1"], (8, 600, 1_024), del_keys, "the note on the second key");
}

/// The published twin: the noted build parks at the write's commit. The
/// document then shrinks to one the build holds, so no walk parks it in the
/// note's place: a later write and ticks to rest never converge it.
#[test]
fn a_published_write_parks_the_index_its_admit_noted() {
    let mut ks = building_beside_holder();
    set_root(&mut ks, &parse(&format!(r#"{{"h":[0],"x":{}}}"#, array(1_100, "1"))));
    set_root(&mut ks, &parse(r#"{"h":[0],"x":[1]}"#));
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
        let red = if delete {
            "a deleted key's noted build went on"
        } else {
            "the build parked by a command that changed nothing"
        };
        assert_eq!(phase(&ks, 2), expected, "{red}");
        settle(&mut ks, &[1, 2], 64);
        if !delete {
            assert_eq!(phase(&ks, 2), AttachState::Converged, "the build went on");
            assert_eq!(entries(&ks, 2), rebuilt(&mut ks, "$.x[*]"), "equal to a fresh tree");
        }
    }
}

/// A bracket lost after its admit noted the build closes it too (ADR-0227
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
    assert!(matches!(phase(&ks, 1), AttachState::Vetoed(_)), "the holder it measured closes too");
}

/// `SET` (one key) and `MSET` (two) of strings over documents the build
/// holds, its stop noted at step 1 under a lowered entry cap: the overwrite
/// is a covered death, a change the bracket's end reads, so the build parks.
/// No admit publishes a string, so nothing else marks the change.
#[test]
fn a_string_over_a_noted_document_parks_the_build() {
    for keys in [&[&b"k0"[..]][..], &[b"k0", b"k1"]] {
        let mut ks = building_beside_holder();
        let json = format!(r#"{{"h":{},"x":{}}}"#, array(8, "0"), array(600, "1"));
        for key in keys {
            put(&mut ks, key, &json);
        }
        let lowered =
            MaintLimits { insert_entries_max: 1_024, entries_max: 512, ..MaintLimits::SHIPPED };
        ks.db_mut(0).maint_limits_for_test(lowered);
        ks.idx_bracket_enter(NS).expect("the guard is free");
        let bracket = ks.idx_bracket_begin(NS, keys, None).expect("admitted");
        for key in keys {
            ks.db_mut(0).set(key, b"x", SetOptions::default(), NOW).expect("set");
        }
        ks.idx_bracket_commit(NS, bracket);
        ks.idx_bracket_exit(NS);
        let red = "the build converged over a string's old entries";
        assert_eq!(phase(&ks, 2), parked_by_own_measure(), "{red}: {} keys", keys.len());
        assert_eq!(phase(&ks, 1), AttachState::Converged, "the holder serves");
    }
}

/// `put` with a deadline a millisecond after `NOW`: a volatile key.
fn put_volatile(ks: &mut Keyspace, key: &[u8], json: &str) {
    let idoc = parse(json);
    let document = CanonicalDoc::validate(&idoc).expect("canonical fixture");
    let expire = SetExpire::At(Nanos(NOW.0 + 1_000_000));
    let opts = JsonSetOptions { expire, ..JsonSetOptions::default() };
    ks.idx_bracket_enter(NS).expect("the guard is free");
    let bracket = ks.idx_bracket_begin(NS, &[key], None).expect("admitted");
    ks.db_mut(0).json_set(key, &document, opts, NOW).expect("set");
    ks.idx_bracket_commit(NS, bracket);
    ks.idx_bracket_exit(NS);
}

/// The write gate under a 1-byte limit: every volatile key evicted, and the
/// command's answer `-OOM`.
fn gate_evicts_volatile(ks: &mut Keyspace) {
    let pressure = |limit_bytes, policy| PressureConfig { limit_bytes, policy, samples: 5 };
    ks.set_pressure(pressure(1, EvictionPolicy::VolatileTtl));
    assert!(ks.free_for_write(NOW).is_err(), "a 1-byte limit answers -OOM");
    ks.set_pressure(pressure(0, EvictionPolicy::NoEviction));
}

/// `k1` and `dying` beside the building index, each holding 600 of its
/// `1`s, `dying` volatile; the entry cap lowered so the two keys' sum is
/// past it: a bracket over both notes the build at step 1, on their sum.
fn noted_beside(dying: &[u8], aliases: &[Vec<u8>]) -> Keyspace {
    let mut ks = building_beside_holder();
    let json = format!(r#"{{"h":[0],"x":{}}}"#, array(600, "1"));
    for alias in aliases {
        put(&mut ks, alias, r#"{"h":[0]}"#);
    }
    put_volatile(&mut ks, dying, &json);
    put(&mut ks, b"k1", &json);
    let lowered =
        MaintLimits { insert_entries_max: 1_024, entries_max: 1_000, ..MaintLimits::SHIPPED };
    ks.db_mut(0).maint_limits_for_test(lowered);
    ks
}

/// A bracket over `dying` and `k1` noting the build, the gate evicting
/// `dying`, then `body`.
fn gate_in_noted_bracket(
    ks: &mut Keyspace,
    dying: &[u8],
    body: impl FnOnce(&mut inf_store::StoreMut<'_>),
) {
    ks.idx_bracket_enter(NS).expect("the guard is free");
    let bracket = ks.idx_bracket_begin(NS, &[dying, b"k1"], None).expect("admitted");
    gate_evicts_volatile(ks);
    body(&mut ks.db_mut(0));
    ks.idx_bracket_commit(NS, bracket);
    ks.idx_bracket_exit(NS);
}

/// The gate's hook measures and removes a dying document's entries under a
/// noted build too (ADR-0227 D17): the command then ends `-OOM`, nothing
/// changed, the note is dropped and the build converges without them. Where
/// the hook's alias walk is `Over`, the noted build stops with the holder,
/// and a commit that stops it again keeps the first cause and one trip.
#[test]
fn the_gate_s_hook_reaches_a_noted_build() {
    let mut ks = noted_beside(b"k0", &[]);
    gate_in_noted_bracket(&mut ks, b"k0", |_| {});
    settle(&mut ks, &[1, 2], 64);
    assert_eq!(phase(&ks, 2), AttachState::Converged, "the note was dropped");
    let dead = PkRef::from_key_hash(KeyHasher::default().hash(b"k0")).to_raw();
    let stays = entries(&ks, 2).iter().any(|(_, at)| *at == dead);
    assert!(!stays, "the evicted key's entry stays in a noted build");
    let over = AttachState::Parked(ParkedBy::Stop(StopCause::Over));
    let aliases: Vec<Vec<u8>> = (b'b'..=b'j').map(|m| alias_key(25, m)).collect();
    for delete in [false, true] {
        let mut ks = noted_beside(&alias_key(25, b'a'), &aliases);
        gate_in_noted_bracket(&mut ks, &alias_key(25, b'a'), |store| {
            if delete {
                assert!(store.del(b"k1", NOW), "k1 is live");
            }
        });
        assert_eq!(ks.idx_counters_total().alias_walk_over, 1, "VACUOUS: the walk is Over");
        assert_eq!(phase(&ks, 2), over, "the hook's Over spared the noted build");
        assert!(matches!(phase(&ks, 1), AttachState::Vetoed(_)), "the holder stops with it");
        let trips = ks.idx_counters(NS, IndexId(2)).expect("attached").degraded_trips;
        assert_eq!(trips, 1, "idx_degraded_trips {trips} for one index (deleted: {delete})");
    }
}

/// `JSON.SET KEY $.x` over an expired document the body reaps, `$.y`'s
/// index pruned: the void prune's hook removes the pruned index's entries
/// alone, and the diff the other's, each found once (ADR-0227 D4).
#[test]
fn a_void_prune_hooks_the_pruned_index_alone() {
    let mut ks = keyspace(&["$.x".to_string(), "$.y".to_string()]);
    put_volatile(&mut ks, KEY, r#"{"x":1,"y":2}"#);
    let idoc = parse(r#"{"x":3,"y":2}"#);
    let document = CanonicalDoc::validate(&idoc).expect("canonical fixture");
    let later = Nanos(NOW.0 + 1_000_000_000);
    let path = Some(("$.x", WriteClass::Keeps));
    let replaced = bracketed(&mut ks, path, |store| store.json_replace(KEY, &document, later));
    assert_eq!(replaced, Ok(Ok(false)), "the body reaps the expired document");
    assert_eq!(ks.idx_counters_total().prune_void, 1, "VACUOUS: the prune was voided");
    assert!(entries(&ks, 1).is_empty() && entries(&ks, 2).is_empty(), "the dead key's entries");
}

/// A pruned index's count walks its value and pushes nothing, so what the
/// value skips is no maintenance event (ADR-0227 D15): on a path of one value
/// as on a wildcard, only the write that measured the index counts its skip.
#[test]
fn a_counted_walk_notes_no_skip() {
    let mut ks = keyspace(&["$.x".to_string(), "$.y[*]".to_string()]);
    set_root(&mut ks, &parse(r#"{"x":"text","y":["text"],"z":1}"#));
    let measured = ks.idx_counters_total();
    assert_eq!(measured.skipped_sparse, 2, "VACUOUS: each value is a text under an i64 index");
    // T is half of B: at 1 every document owes its counts, and this one's walks fit B at 32.
    ks.db_mut(0).maint_limits_for_test(at_b(32));
    assert!(edit(&mut ks, "$.z", "$.z", &ApplyOp::SetReplace { fragment: &fragment("2") }));
    let counted = ks.idx_counters_total();
    assert_eq!(counted.prune_counted, 2, "VACUOUS: both pruned indexes are counted");
    assert_eq!(counted.skipped_sparse, 2, "a counted walk noted a skip");
}

/// A matched string's text is charged on its state's meter beside the search
/// that found it (ADR-0227 D15): 640 bytes are 10 blocks past the 1 entry
/// `$.x` passes, and past the 2 of `$.y[*]`. One entry less refuses the write.
#[test]
fn a_matched_text_is_charged_on_the_states_meter() {
    let text = "s".repeat(640);
    let rows = [
        ("$.x", format!(r#"{{"x":"{text}"}}"#), 11),
        ("$.y[*]", format!(r#"{{"y":["{text}"]}}"#), 12),
    ];
    for (path, json, charged) in rows {
        let mut ks = keyspace(&[]);
        declare_typed(&mut ks, 1, path, IndexKeyType::Utf8);
        ks.idx_backfill_tick(NOW, BackfillBudget::default());
        assert_eq!(phase(&ks, 1), AttachState::Converged, "VACUOUS: {path} holds");
        ks.db_mut(0).maint_limits_for_test(at_b(charged - 1));
        let answer = set_root_answer(&mut ks, &parse(&json));
        assert_refused(&mut ks, answer, 1, 1);
        ks.db_mut(0).maint_limits_for_test(at_b(charged));
        assert_eq!(set_root_answer(&mut ks, &parse(&json)), Ok(()), "{path}: the state fits B");
    }
}

/// A removal start lowered to 1,000 under one index on `$.h[*]`: `a` and
/// its alias `b` each charge about 602, so one fits and the two together
/// do not. Each member's evaluation is its own removal half: deleting `a`,
/// in a bracket or at the gate, marks `b`'s entries held and degrades
/// nothing (ADR-0227 D9, D15).
#[test]
fn an_alias_member_measures_on_its_own_meter() {
    let doc = format!(r#"{{"h":{}}}"#, array(600, "0"));
    let lowered = MaintLimits { removal_entries_max: 1_000, ..MaintLimits::SHIPPED };
    let (a, b) = (alias_key(23, b'a'), alias_key(23, b'b'));
    for gate in [false, true] {
        let mut ks = keyspace(&["$.h[*]".to_string()]);
        if gate {
            put_volatile(&mut ks, &a, &doc);
        } else {
            put(&mut ks, &a, &doc);
        }
        put(&mut ks, &b, &doc);
        ks.db_mut(0).maint_limits_for_test(lowered);
        if gate {
            gate_evicts_volatile(&mut ks);
        } else {
            assert_eq!(del_keys(&mut ks, &[&a]), Ok(()), "a removal is never refused");
        }
        let red = "an alias member's diff walk shared the key's meter";
        assert_eq!(degraded(&ks, 1), Vec::<u32>::new(), "{red} (gate: {gate})");
        assert_eq!(ks.idx_counters_total().alias_kept, 1, "VACUOUS: b holds the entry");
        assert_eq!(ks.idx_counters_total().meter_removal_degraded, 0);
    }
}

/// A removal start lowered below a stored document's charge, the one row
/// where a holder's removal can stop: a rewrite's step 1 sweeps, the
/// bracket opens and the write applies, counted (ADR-0227 D15, D12).
#[test]
fn a_spent_removal_meter_sweeps_and_the_write_applies() {
    let mut ks = keyspace(&["$.h[*]".to_string()]);
    set_root(&mut ks, &parse(&format!(r#"{{"h":{}}}"#, array(600, "0"))));
    let lowered = MaintLimits { removal_entries_max: 500, ..MaintLimits::SHIPPED };
    ks.db_mut(0).maint_limits_for_test(lowered);
    let idoc = parse(r#"{"h":[1]}"#);
    let document = CanonicalDoc::validate(&idoc).expect("canonical fixture");
    let root = Some(("$", WriteClass::Keeps));
    let answer = bracketed(&mut ks, root, |store| {
        store.json_set(KEY, &document, Default::default(), NOW).map(drop)
    });
    assert_eq!(answer, Ok(Ok(())), "a removal meter's spend refused the write");
    assert_eq!(degraded(&ks, 1), [1], "the participating set is swept");
    assert_eq!(ks.idx_counters_total().meter_removal_degraded, 1);
    let frozen = ks.db_mut(0).json_freeze(KEY, NOW).expect("a document").expect("live");
    assert_eq!(&frozen[..], &parse(r#"{"h":[1]}"#)[..], "the write applied");
}

/// The same pre-image past a match cap lowered under it (a test-support
/// setter; a shipped store has none): the holder's step 1 meets the cap, not
/// its meter, and the rewrite is refused `EntryFlood`, nothing changed
/// (ADR-0227 D14, D15). Only the meter's spend sweeps.
#[test]
fn a_pre_image_past_a_lowered_match_cap_is_refused() {
    let mut ks = keyspace(&["$.h[*]".to_string()]);
    let stored = parse(&format!(r#"{{"h":{}}}"#, array(600, "0")));
    set_root(&mut ks, &stored);
    let tree = entries(&ks, 1);
    ks.db_mut(0).doc_max_path_matches_for_test(500);
    let idoc = parse(r#"{"h":[1]}"#);
    let document = CanonicalDoc::validate(&idoc).expect("canonical fixture");
    let root = Some(("$", WriteClass::Keeps));
    let answer = bracketed(&mut ks, root, |store| {
        store.json_set(KEY, &document, Default::default(), NOW).map(drop)
    });
    let red = "a pre-image past the match cap was not refused";
    assert_eq!(answer, Err(IdxMaintRefusal::EntryFlood), "{red}");
    assert!(degraded(&ks, 1).is_empty(), "the refusal swept the participating set");
    assert_eq!(ks.idx_counters_total().meter_removal_degraded, 0, "counted as a meter's spend");
    assert_eq!(entries(&ks, 1), tree, "the tree changed");
    let frozen = ks.db_mut(0).json_freeze(KEY, NOW).expect("a document").expect("live");
    assert_eq!(&frozen[..], &stored[..], "the document changed");
}

/// B and the removal start lowered together, as both ship at the ceiling.
const MEASURED_LAST: MaintLimits =
    MaintLimits { insert_entries_max: 1_024, removal_entries_max: 1_024, ..MaintLimits::SHIPPED };

/// Index 1 on `$.h[*]` over `d0`, `d1` and `KEY` = `stored`; index 2 on
/// `$.x[*]` declared after, one document into its walk or still queued; then
/// `limits`.
fn later_index(stored: &str, walking: bool, limits: MaintLimits) -> Keyspace {
    let mut ks = keyspace(&["$.h[*]".to_string()]);
    for key in [&b"d0"[..], b"d1"] {
        put(&mut ks, key, r#"{"h":[0]}"#);
    }
    put(&mut ks, KEY, stored);
    declare(&mut ks, 2, "$.x[*]");
    if walking {
        ks.idx_backfill_tick(NOW, SLICE);
        assert!(matches!(phase(&ks, 2), AttachState::Building(_)), "VACUOUS: index 2 walks");
    }
    ks.db_mut(0).maint_limits_for_test(limits);
    ks
}

/// A later index's stop is its own (ADR-0227 D15, D17): the holder is
/// measured first, keeps the key and degrades for nothing; the building
/// index parks, a queued one is not measured. The legs: a state the two
/// cannot hold together written over one they can, a same-state rewrite of
/// such a state, and the caps' `DEL`.
#[test]
fn a_later_index_is_measured_last_and_stops_alone() {
    let both = format!(r#"{{"h":{},"x":{}}}"#, array(600, "0"), array(600, "1"));
    let caps = format!(r#"{{"h":{},"x":{}}}"#, array(8, "0"), array(600, "1"));
    let capped = MaintLimits { entries_max: 512, ..MEASURED_LAST };
    let legs = [
        ("a state past the build", r#"{"h":[0],"x":[1]}"#, both.as_str(), MEASURED_LAST),
        ("a same-state rewrite", both.as_str(), both.as_str(), MEASURED_LAST),
        ("the caps' DEL", caps.as_str(), "", capped),
    ];
    let red = "the later build's stop was its";
    for walking in [true, false] {
        for (leg, stored, written, limits) in legs {
            let mut ks = later_index(stored, walking, limits);
            let answer = if written.is_empty() {
                del(&mut ks).map(drop).map_err(OpError::IndexMaintenance)
            } else {
                set_root_answer(&mut ks, &parse(written))
            };
            assert_eq!(answer, Ok(()), "{leg}: the write refused: {red}");
            let vetoed = "holder vetoed by a building index's stop";
            assert_eq!(phase(&ks, 1), AttachState::Converged, "{leg}: {vetoed}");
            assert!(degraded(&ks, 1).is_empty(), "{leg}: holder degraded: {red}");
            assert_eq!(ks.idx_counters_total().meter_removal_degraded, 0, "{leg}: {red}");
            let kept =
                if written.is_empty() { BTreeSet::new() } else { rebuilt(&mut ks, "$.h[*]") };
            assert_eq!(key_entries(&ks, 1), kept, "{leg}: the holder keeps the key");
            let later = if walking { parked_by_own_measure() } else { AttachState::Queued };
            assert_eq!(phase(&ks, 2), later, "{leg}: the building one parks, a queued one waits");
        }
    }
}

/// The gate evicts a written key the building index's walk has passed, and
/// the command's `SET` writes the same value after: the hook takes the dead
/// document's entries from both trees, and the forget marks both of the key's
/// runs, so the build's tree takes the key's entries anew and its walk ends
/// equal to a fresh tree (ADR-0227 D4).
#[test]
fn the_gate_s_eviction_of_a_written_key_forgets_both_runs() {
    let json = r#"{"h":[0],"x":[1]}"#;
    let mut ks = keyspace(&["$.h[*]".to_string()]);
    put_volatile(&mut ks, KEY, json);
    // Two documents behind `KEY` in its home group: the walk passes it first.
    let (hasher, groups) = (KeyHasher::default(), group_count(&mut ks));
    let at = hasher.hash(KEY);
    let behind: Vec<Vec<u8>> = keys_in_group("d", 64, groups, at & (groups - 1))
        .into_iter()
        .filter(|key| hasher.hash(key) > at)
        .take(2)
        .collect();
    for key in &behind {
        put(&mut ks, key, json);
    }
    declare(&mut ks, 2, "$.x[*]");
    ks.idx_backfill_tick(NOW, ONE_DOC);
    assert!(!key_entries(&ks, 2).is_empty(), "VACUOUS: the walk passed the key");
    assert!(matches!(phase(&ks, 2), AttachState::Building(_)), "VACUOUS: the build walks on");
    let idoc = parse(json);
    let document = CanonicalDoc::validate(&idoc).expect("canonical fixture");
    ks.idx_bracket_enter(NS).expect("the guard is free");
    let bracket = ks.idx_bracket_begin(NS, &[KEY], None).expect("admitted");
    gate_evicts_volatile(&mut ks);
    assert!(!ks.db_mut(0).exists(KEY, NOW), "VACUOUS: the gate evicted the written key");
    ks.db_mut(0).json_set(KEY, &document, Default::default(), NOW).expect("set");
    ks.idx_bracket_commit(NS, bracket);
    ks.idx_bracket_exit(NS);
    settle(&mut ks, &[1, 2], 16);
    assert_eq!(phase(&ks, 2), AttachState::Converged, "the walk ends");
    let red = "tree ≠ fresh: the evicted key's entry stays";
    let docs: Vec<(Vec<u8>, i64)> =
        behind.into_iter().chain([KEY.to_vec()]).map(|k| (k, 1)).collect();
    assert_eq!(entries(&ks, 2), expected(&docs), "{red}");
    assert_eq!(key_entries(&ks, 1), rebuilt(&mut ks, "$.h[*]"), "the holder's: {red}");
}

/// `k0` and `k1` each holding 600 of the building index's `1`s, the entry cap
/// lowered under their sum: a bracket over both notes the build at step 1.
fn two_past_the_build() -> Keyspace {
    let mut ks = building_beside_holder();
    for key in [&b"k0"[..], b"k1"] {
        put(&mut ks, key, &format!(r#"{{"h":[0],"x":{}}}"#, array(600, "1")));
    }
    let lowered =
        MaintLimits { insert_entries_max: 1_024, entries_max: 1_000, ..MaintLimits::SHIPPED };
    ks.db_mut(0).maint_limits_for_test(lowered);
    ks
}

/// Commands over two keys past the building index that change no document,
/// a `RENAMENX` answering 0, a gate's `-OOM` and a refused admit: their
/// commit halves evaluate the noted index nowhere, so the build goes on and
/// converges. A `RENAME` of the same keys publishes, and the build parks
/// (ADR-0227 D17).
#[test]
fn a_command_that_changes_nothing_leaves_its_noted_build() {
    let pressure = |limit_bytes| PressureConfig {
        limit_bytes,
        policy: EvictionPolicy::NoEviction,
        samples: 5,
    };
    use inf_foundation::fault::{self, FaultSpec};
    use inf_store::fault::IDX_RESERVE_REFUSE;
    // A new entry under the holder, so the admit reserves and the fault fires.
    let refused = parse(r#"{"h":[5],"x":[1]}"#);
    let refused = CanonicalDoc::validate(&refused).expect("canonical fixture");
    #[derive(Copy, Clone, Debug, PartialEq, Eq)]
    enum Leg {
        RenameNxAnswersZero,
        GateOom,
        RefusedAdmit,
        Rename,
    }
    for leg in [Leg::RenameNxAnswersZero, Leg::GateOom, Leg::RefusedAdmit, Leg::Rename] {
        let mut ks = two_past_the_build();
        ks.idx_bracket_enter(NS).expect("the guard is free");
        let bracket = ks.idx_bracket_begin(NS, &[b"k0", b"k1"], None).expect("admitted");
        match leg {
            Leg::RenameNxAnswersZero => assert!(ks.db_mut(0).exists(b"k1", NOW), "the target"),
            Leg::GateOom => {
                ks.set_pressure(pressure(1));
                assert!(ks.free_for_write(NOW).is_err(), "a 1-byte limit answers -OOM");
                ks.set_pressure(pressure(0));
            }
            Leg::RefusedAdmit => {
                fault::arm(IDX_RESERVE_REFUSE, FaultSpec::Always);
                let set = ks.db_mut(0).json_set(b"k0", &refused, Default::default(), NOW);
                fault::disarm(IDX_RESERVE_REFUSE);
                let refusal = Err(OpError::IndexMaintenance(IdxMaintRefusal::ReserveMemory));
                assert_eq!(set.map(drop), refusal, "the admit refused");
            }
            Leg::Rename => assert_eq!(ks.db_mut(0).rename(b"k0", b"k1", NOW), Ok(true)),
        }
        ks.idx_bracket_commit(NS, bracket);
        ks.idx_bracket_exit(NS);
        if leg == Leg::Rename {
            assert_eq!(phase(&ks, 2), parked_by_own_measure(), "the published twin parks");
            continue;
        }
        let red = "the build parked by a command that changed nothing";
        assert!(matches!(phase(&ks, 2), AttachState::Building(_)), "{leg:?}: {red}");
        let lowered = MaintLimits { insert_entries_max: 1_024, ..MaintLimits::SHIPPED };
        ks.db_mut(0).maint_limits_for_test(lowered);
        settle(&mut ks, &[1, 2], 64);
        assert_eq!(phase(&ks, 2), AttachState::Converged, "{leg:?}: the build went on");
        let docs = [(b"k0".to_vec(), 1), (b"k1".to_vec(), 1)];
        assert_eq!(entries(&ks, 2), expected(&docs), "{leg:?}: equal to a fresh tree");
    }
}

/// `EXPIRE` and `PERSIST` of a document the building index cannot hold beside
/// the holder change no document: noted at step 1, the build goes on, and
/// walked to its end equals a fresh tree; the `DEL` after parks it. A key the
/// holder took before B was lowered takes both (ADR-0227 D15, D17).
#[test]
fn expire_and_persist_leave_every_index() {
    let deadline = Some(InternalDeadline::At(LATER));
    for delete in [false, true] {
        let mut ks = building_beside_holder();
        put(&mut ks, b"k0", &format!(r#"{{"h":{},"x":{}}}"#, array(8, "0"), array(600, "1")));
        let lowered =
            MaintLimits { insert_entries_max: 1_024, entries_max: 512, ..MaintLimits::SHIPPED };
        ks.db_mut(0).maint_limits_for_test(lowered);
        for at in [deadline, None] {
            ks.idx_bracket_enter(NS).expect("the guard is free");
            let bracket = ks.idx_bracket_begin(NS, &[b"k0"], None).expect("admitted");
            assert!(ks.db_mut(0).expire(b"k0", at, ExpireCond::Always, NOW), "applied");
            ks.idx_bracket_commit(NS, bracket);
            ks.idx_bracket_exit(NS);
            let red = "EXPIRE parked the build";
            assert!(matches!(phase(&ks, 2), AttachState::Building(_)), "{red} ({at:?})");
        }
        if delete {
            assert_eq!(del_keys(&mut ks, &[b"k0"]), Ok(()), "the DEL is admitted");
            assert_eq!(phase(&ks, 2), parked_by_own_measure(), "the DEL after parks it");
            continue;
        }
        let lowered = MaintLimits { insert_entries_max: 1_024, ..MaintLimits::SHIPPED };
        ks.db_mut(0).maint_limits_for_test(lowered);
        settle(&mut ks, &[1, 2], 64);
        assert_eq!(phase(&ks, 2), AttachState::Converged, "the build went on");
        assert_eq!(entries(&ks, 2), expected(&[(b"k0".to_vec(), 1)]), "equal to a fresh tree");
    }
    let mut ks = keyspace(&["$.h[*]".to_string()]);
    set_root(&mut ks, &parse(&format!(r#"{{"h":{}}}"#, array(600, "0"))));
    let lowered = MaintLimits { insert_entries_max: 512, ..MaintLimits::SHIPPED };
    ks.db_mut(0).maint_limits_for_test(lowered);
    for at in [deadline, None] {
        let answer =
            bracketed(&mut ks, None, |store| store.expire(KEY, at, ExpireCond::Always, NOW));
        assert_eq!(answer, Ok(true), "EXPIRE refused under a lowered B ({at:?})");
    }
    assert!(degraded(&ks, 1).is_empty(), "nothing degrades");
    assert_eq!(key_entries(&ks, 1), rebuilt(&mut ks, "$.h[*]"), "the holder keeps the key");
}

/// The building index's shortage is its own stop (ADR-0227 D5, D17): its tree
/// refused at a `SET`'s admit, or its scratch at a `DEL`'s step 1, the write
/// is admitted and the build parks for it. In each the fault can reach no
/// other index: the holder's tree gains nothing, and holds nothing of the key.
#[test]
fn a_building_index_s_shortage_refuses_no_write() {
    use inf_foundation::fault::{self, FaultSpec};
    use inf_store::fault::{IDX_RESERVE_REFUSE, IDX_SCRATCH_REFUSE};
    let short = AttachState::Parked(ParkedBy::Stop(StopCause::Shortage));
    let red = "the write refused for a building index's shortage";
    let mut ks = building_beside_holder();
    set_root(&mut ks, &parse(r#"{"h":[0],"x":[1]}"#));
    let idoc = parse(r#"{"h":[0],"x":[2]}"#);
    let document = CanonicalDoc::validate(&idoc).expect("canonical fixture");
    let root = Some(("$", WriteClass::Keeps));
    fault::arm(IDX_RESERVE_REFUSE, FaultSpec::Always);
    let answer = bracketed(&mut ks, root, |store| {
        store.json_set(KEY, &document, Default::default(), NOW).map(drop)
    });
    let fired = fault::fired(IDX_RESERVE_REFUSE);
    fault::disarm(IDX_RESERVE_REFUSE);
    assert!(fired >= 1, "VACUOUS: the building tree's reservation was refused");
    assert_eq!(answer, Ok(Ok(())), "SET: {red}");
    assert_eq!(phase(&ks, 2), short, "SET: the build parks for its shortage");
    assert_eq!(key_entries(&ks, 1), rebuilt(&mut ks, "$.h[*]"), "the holder keeps the key");
    let mut ks = building_beside_holder();
    put(&mut ks, KEY, &format!(r#"{{"x":{}}}"#, array(600, "1")));
    fault::arm(IDX_SCRATCH_REFUSE, FaultSpec::Always);
    let answer = del(&mut ks);
    let fired = fault::fired(IDX_SCRATCH_REFUSE);
    fault::disarm(IDX_SCRATCH_REFUSE);
    assert!(fired >= 1, "VACUOUS: the build's scratch was refused");
    assert_eq!(answer, Ok(true), "DEL: {red}");
    assert_eq!(phase(&ks, 2), short, "DEL: the build parks for its shortage");
}

/// The building index's share of the commit half's scratch, reserved at step 1
/// apart from the holders' (ADR-0227 D10, D17): refused, its stop is noted. A
/// `SET` and a `DEL` of a key it holds entries of are admitted and park the
/// build for its shortage; an `EXPIRE` changes no document, and the build goes
/// on to a fresh tree. In each the holder's tree is exact and nothing degrades.
/// The key holds one entry past what a bracket's entry set retains, so its
/// share is an allocation, the one place the point fires.
#[test]
fn a_building_index_s_refused_new_side_is_noted() {
    use inf_foundation::fault::{self, FaultSpec};
    #[derive(Copy, Clone, Debug, PartialEq, Eq)]
    enum Leg {
        Set,
        Del,
        Expire,
    }
    let short = AttachState::Parked(ParkedBy::Stop(StopCause::Shortage));
    let red = "the write refused for a building index's shortage";
    let idoc = parse(r#"{"h":[0],"x":[2]}"#);
    let document = CanonicalDoc::validate(&idoc).expect("canonical fixture");
    let deadline = Some(InternalDeadline::At(LATER));
    let stored = format!(r#"{{"h":[0],"x":{}}}"#, array(SCRATCH_RETAIN_ENTRIES, "1"));
    for leg in [Leg::Set, Leg::Del, Leg::Expire] {
        let mut ks = building_beside_holder();
        ks.db_mut(0).maint_limits_for_test(MaintLimits::SHIPPED);
        put(&mut ks, KEY, &stored);
        fault::arm(inf_store::fault::IDX_NEW_SIDE_BUILD_REFUSE, FaultSpec::Always);
        let answer = bracketed(&mut ks, None, |store| match leg {
            Leg::Set => store.json_set(KEY, &document, Default::default(), NOW).map(|_| true),
            Leg::Del => Ok(store.del(KEY, NOW)),
            Leg::Expire => Ok(store.expire(KEY, deadline, ExpireCond::Always, NOW)),
        });
        let fired = fault::fired(inf_store::fault::IDX_NEW_SIDE_BUILD_REFUSE);
        fault::disarm(inf_store::fault::IDX_NEW_SIDE_BUILD_REFUSE);
        assert!(fired >= 1, "VACUOUS: {leg:?}: the build's share was never refused");
        assert_eq!(answer, Ok(Ok(true)), "{leg:?}: {red}");
        assert!(degraded(&ks, 1).is_empty(), "{leg:?}: the holder degraded");
        if leg == Leg::Del {
            assert!(key_entries(&ks, 1).is_empty(), "the holder keeps the deleted key");
        } else {
            assert_eq!(key_entries(&ks, 1), rebuilt(&mut ks, "$.h[*]"), "{leg:?}: the holder");
        }
        if leg != Leg::Expire {
            assert_eq!(phase(&ks, 2), short, "{leg:?}: the build parks for its shortage");
            ks.assert_no_removal_degraded();
            continue;
        }
        let parked = "EXPIRE parked the build for a share it never needed";
        assert!(matches!(phase(&ks, 2), AttachState::Building(_)), "{parked}");
        settle(&mut ks, &[1, 2], 64);
        assert_eq!(phase(&ks, 2), AttachState::Converged, "the build went on");
        assert_eq!(entries(&ks, 2), expected(&[(KEY.to_vec(), 1)]), "equal to a fresh tree");
        ks.assert_no_removal_degraded();
    }
    receipt::verified("idx_new_side_build_refuse", "build-shortage-noted");
}

/// A share the bracket's retained entry set already covers allocates nothing,
/// so nothing refuses it (ADR-0227 D10): armed, the point never fires, and a
/// `DEL` of a key the build holds an entry of leaves the build going.
#[test]
fn a_building_index_s_owned_new_side_is_never_refused() {
    use inf_foundation::fault::{self, FaultSpec};
    use inf_store::fault::IDX_NEW_SIDE_BUILD_REFUSE;
    let mut ks = building_beside_holder();
    put(&mut ks, KEY, r#"{"h":[0],"x":[1]}"#);
    fault::arm(IDX_NEW_SIDE_BUILD_REFUSE, FaultSpec::Always);
    let answer = del(&mut ks);
    let fired = fault::fired(IDX_NEW_SIDE_BUILD_REFUSE);
    fault::disarm(IDX_NEW_SIDE_BUILD_REFUSE);
    assert_eq!(answer, Ok(true), "the DEL was refused");
    assert_eq!(fired, 0, "a share the bracket owned was refused");
    assert!(matches!(phase(&ks, 2), AttachState::Building(_)), "the build parked");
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

/// Indexes 1 and 2 on `$.v[*]`, 1 converged and 2 walking, `KEY` =
/// `{"v":[0 × 600]}` written under the build, so each holds its 600 entries;
/// then B lowered to 512 and the entry cap to the two states and one more: the
/// holder's rows and its gain fit, the build's on top pass it.
fn patched_under_the_build() -> Keyspace {
    let mut ks = keyspace(&["$.v[*]".to_string()]);
    put(&mut ks, b"d0", r#"{"v":[0]}"#);
    put(&mut ks, b"d1", r#"{"v":[0]}"#);
    declare(&mut ks, 2, "$.v[*]");
    ks.idx_backfill_tick(NOW, SLICE);
    assert!(matches!(phase(&ks, 2), AttachState::Building(_)), "VACUOUS: index 2 walks");
    set_root(&mut ks, &parse(&format!(r#"{{"v":{}}}"#, array(600, "0"))));
    let lowered =
        MaintLimits { insert_entries_max: 512, entries_max: 1_201, ..MaintLimits::SHIPPED };
    ks.db_mut(0).maint_limits_for_test(lowered);
    ks
}

/// `JSON.NUMINCRBY KEY $.v[0] 1` as the plane runs it, in one bracket: in
/// place, or, the probe declined, the general lane's image. `true` when in
/// place.
fn incremented_as_the_plane(ks: &mut Keyspace) -> Result<bool, OpError> {
    incremented_at(ks, "$.v[0]")
}

/// `incremented_as_the_plane` at `path`.
fn incremented_at(ks: &mut Keyspace, at: &str) -> Result<bool, OpError> {
    let program = compile(at.as_bytes()).expect("path compiles");
    let incr = ApplyOp::NumIncrBy(Number::I64(1));
    let path = Some((at, WriteClass::Keeps));
    let answer = bracketed(ks, path, |store| {
        match store.json_patch_scalar(KEY, &program, &incr, NOW)? {
            Some(ScalarPatch::Number(_)) => return Ok(true),
            Some(ScalarPatch::Unsupported(_)) => {}
            other => panic!("a live number probed: {other:?}"),
        }
        let frozen = store.json_freeze(KEY, NOW)?.expect("live");
        let doc = TapeDoc::from_validated_bytes(&frozen);
        let limits = (&EvalLimits::default(), DocLimits::FORMAT);
        let outcome = apply(&doc, &program, &incr, limits.0, limits.1, &mut EntryMeter::new());
        let document = outcome.expect("a number").document.expect("an image");
        store.json_replace(KEY, &document, NOW).map(|_| false)
    });
    answer.expect("the patch's pre-half admits it")
}

/// W17: the in-place bound holds the build's rows apart (ADR-0227 D10, D17).
/// The holder's rows and its gain fit the entry cap; the build's on top pass
/// it, so the build is noted and the patch stays in place: one admit, never
/// the general lane's, where the lowered B refuses the holder.
#[test]
fn a_patch_is_not_declined_for_the_build() {
    let mut ks = patched_under_the_build();
    let calls = ks.idx_counters_total().admit_calls;
    let patch = incremented_as_the_plane(&mut ks);
    let red = "a patch declined for the build's rows";
    let admits = ks.idx_counters_total().admit_calls - calls;
    assert_eq!(patch, Ok(true), "{red}: admit_calls {admits}");
    assert_eq!(admits, 1, "{red}");
    assert_eq!(phase(&ks, 2), parked_by_own_measure(), "{red}: the build parks");
    assert_eq!(key_entries(&ks, 1), rebuilt(&mut ks, "$.v[*]"), "{red}: the holder keeps it");
}

/// One bracket over `keys`, `body` its command, as the plane runs one; the
/// refusal when the pre-half refuses it.
fn bracketed_keys<R>(
    ks: &mut Keyspace,
    keys: &[&[u8]],
    body: impl FnOnce(&mut inf_store::StoreMut<'_>) -> R,
) -> Result<R, IdxMaintRefusal> {
    ks.idx_bracket_enter(NS).expect("the guard is free");
    let bracket = match ks.idx_bracket_begin(NS, keys, None) {
        Ok(bracket) => bracket,
        Err(refusal) => {
            ks.idx_bracket_exit(NS);
            return Err(refusal);
        }
    };
    let result = body(&mut ks.db_mut(0));
    ks.idx_bracket_commit(NS, bracket);
    ks.idx_bracket_exit(NS);
    Ok(result)
}

/// `JSON.SET key $ json` for each pair, in one bracket over their keys.
fn set_all(ks: &mut Keyspace, docs: &[(&[u8], String)]) -> Result<(), OpError> {
    let keys: Vec<&[u8]> = docs.iter().map(|(key, _)| *key).collect();
    let answer = bracketed_keys(ks, &keys, |store| {
        for (key, json) in docs {
            let idoc = parse(json);
            let document = CanonicalDoc::validate(&idoc).expect("canonical fixture");
            store.json_set(key, &document, Default::default(), NOW)?;
        }
        Ok(())
    });
    answer.expect("the pre-half admits new keys")
}

/// `building_beside_holder` with the entry cap lowered to `entries_max`.
fn capped_beside_holder(entries_max: usize) -> Keyspace {
    let mut ks = building_beside_holder();
    let lowered = MaintLimits { insert_entries_max: 1_024, entries_max, ..MaintLimits::SHIPPED };
    ks.db_mut(0).maint_limits_for_test(lowered);
    ks
}

/// W20 (ADR-0227 D10, D15): two documents in one bracket, the build's rows of
/// the first at the cap less the holder's one. The second key's holder is
/// measured on the holders' sum alone, so it is not refused; the build, on
/// both sums, stops there, and its note kills the first key's staged rows.
#[test]
fn two_staged_keys_keep_the_holders_sum_apart() {
    let mut ks = capped_beside_holder(600);
    let first = format!(r#"{{"h":[0],"x":{}}}"#, array(599, "1"));
    let second = r#"{"h":[0],"x":[1]}"#.to_string();
    let answer = set_all(&mut ks, &[(KEY, first), (b"k1", second)]);
    let red = "the second key refused for the build's rows of the first";
    assert_eq!(answer, Ok(()), "{red}");
    assert_eq!(phase(&ks, 2), parked_by_own_measure(), "{red}: the build parks");
    assert_eq!(key_entries(&ks, 1), rebuilt(&mut ks, "$.h[*]"), "the holder holds the key");
    assert!(degraded(&ks, 1).is_empty(), "the holder degraded");
}

/// W25 (I23): two keys whose build rows fit the entry cap by themselves and
/// pass it with the holders': the build is noted at the admit that passes it,
/// and the two sums never pass the cap together.
#[test]
fn two_shares_stay_inside_the_cap() {
    let mut ks = capped_beside_holder(500);
    let json = format!(r#"{{"h":{},"x":{}}}"#, array(150, "0"), array(150, "1"));
    let answer = set_all(&mut ks, &[(KEY, json.clone()), (b"k1", json)]);
    let red = "the two shares pass the entry cap";
    assert_eq!(answer, Ok(()), "{red}");
    assert_eq!(phase(&ks, 2), parked_by_own_measure(), "{red}: the build parks");
    assert_eq!(key_entries(&ks, 1), rebuilt(&mut ks, "$.h[*]"), "the holder holds the key");
}

/// I23 (ADR-0227 D10, D15): three keys whose build rows fit the cap with the
/// holders': each admit's build sum stands on every earlier key's rows, so
/// all three are admitted and the build walks on. The left-out assert
/// recounts that sum from `new` at each admit's close.
#[test]
fn three_keys_stage_the_build_on_one_running_sum() {
    let mut ks = capped_beside_holder(500);
    let json = format!(r#"{{"h":[0],"x":{}}}"#, array(100, "1"));
    let keys: [&[u8]; 3] = [KEY, b"k1", b"k2"];
    let docs: Vec<(&[u8], String)> = keys.map(|k| (k, json.clone())).into();
    assert_eq!(set_all(&mut ks, &docs), Ok(()), "a key refused under the cap");
    let walks = matches!(phase(&ks, 2), AttachState::Building(_));
    assert!(walks, "the build parked under the cap");
    assert!(degraded(&ks, 1).is_empty(), "the holder degraded");
}

/// R40 (ADR-0227 D17; I7, I20): a key the build holds rewritten past its B
/// alone, beside a first key it staged rows for: the note at step 4 cuts the
/// build's `old` rows, its runs and its staged rows of both keys.
#[test]
fn a_step4_note_cuts_every_key() {
    let mut ks = capped_beside_holder(BRACKET_CAP_SHIPPED);
    put(&mut ks, KEY, r#"{"h":[0],"x":[1,2]}"#);
    let past = format!(r#"{{"h":[0],"x":{}}}"#, array(1_100, "1"));
    let fits = r#"{"h":[0],"x":[3]}"#.to_string();
    let answer = set_all(&mut ks, &[(b"k1", fits), (KEY, past)]);
    let red = "a noted index holds a row";
    assert_eq!(answer, Ok(()), "{red}");
    assert_eq!(phase(&ks, 2), parked_by_own_measure(), "{red}: the build parks");
    assert_eq!(key_entries(&ks, 1), rebuilt(&mut ks, "$.h[*]"), "the holder holds the key");
}

/// R39 (ADR-0227 D10, D17): the build's share of the scratch refused at step
/// 4, in `prospect` and in place: each write admitted, the build parked for
/// its shortage, the holder whole. Armed past the capacity the bracket owns,
/// the point fires in each. A lone move's build rows are the capacity step 1
/// already owns for its pre-images, so no move leg can need more.
#[test]
fn a_refused_build_share_is_noted_at_every_admit() {
    use inf_foundation::fault::{self, FaultSpec};
    #[derive(Copy, Clone, Debug, PartialEq, Eq)]
    enum Leg {
        Prospect,
        InPlace,
    }
    let short = AttachState::Parked(ParkedBy::Stop(StopCause::Shortage));
    let red = "the write refused for the build's scratch";
    let point = inf_store::fault::IDX_ADMIT_BUILD_REFUSE;
    let wide = SCRATCH_RETAIN_ENTRIES;
    for leg in [Leg::Prospect, Leg::InPlace] {
        let mut ks = capped_beside_holder(BRACKET_CAP_SHIPPED);
        ks.db_mut(0).maint_limits_for_test(MaintLimits::SHIPPED);
        put(&mut ks, KEY, &format!(r#"{{"h":[0],"x":{}}}"#, array(wide, "1")));
        fault::arm(inf_store::fault::IDX_ADMIT_BUILD_REFUSE, FaultSpec::Always);
        let answer = match leg {
            Leg::Prospect => {
                let json = format!(r#"{{"h":[0],"x":{}}}"#, array(2 * wide, "2"));
                set_all(&mut ks, &[(KEY, json)]).map(|()| true)
            }
            Leg::InPlace => incremented_at(&mut ks, "$.x[0]"),
        };
        let fired = fault::fired(point);
        fault::disarm(point);
        assert!(fired >= 1, "VACUOUS: {leg:?}: the build's share was never refused");
        assert_eq!(answer, Ok(true), "{leg:?}: {red}");
        assert_eq!(phase(&ks, 2), short, "{leg:?}: the build parks for its shortage");
        assert!(degraded(&ks, 1).is_empty(), "{leg:?}: the holder degraded");
        ks.assert_no_removal_degraded();
    }
    receipt::verified("idx_admit_build_refuse", "admit-build-shortage-noted");
}

/// Index 2 on `$.x[*]` installed first, so at ordinal 0, walking, never kept;
/// index 1 on `$.h[*]` at ordinal 1, converged: the lower id walks first
/// (ADR-0227 D16), so the builder's ordinal is below the holder's.
fn building_below_holder() -> Keyspace {
    let mut ks = Keyspace::new(
        StoreConfig::default(),
        &inf_foundation::bounded::CapCensus::new(inf_foundation::CellId(0)).0,
    );
    for key in [&b"d0"[..], b"d1", b"d2"] {
        put(&mut ks, key, r#"{"h":[0]}"#);
    }
    declare(&mut ks, 2, "$.x[*]");
    declare(&mut ks, 1, "$.h[*]");
    for _ in 0..16 {
        if matches!(phase(&ks, 2), AttachState::Building(_)) {
            break;
        }
        ks.idx_backfill_tick(NOW, SLICE);
    }
    assert_eq!(phase(&ks, 1), AttachState::Converged, "VACUOUS: index 1 holds");
    assert!(matches!(phase(&ks, 2), AttachState::Building(_)), "VACUOUS: index 2 walks");
    ks
}

/// W23 (ADR-0227 D17; I22): one key written under a builder whose ordinal is
/// below the holder's, the builder's tree refused at the admit's trees. The
/// key's stage is sorted by ordinal there, so the builder's rows come first;
/// the note kills them by ordinal, and the holder's rows after them live: the
/// holder's tree holds the key after the commit, and the build parks for its
/// shortage.
#[test]
fn a_note_spares_a_holder_of_a_higher_ordinal() {
    use inf_foundation::fault::{self, FaultSpec};
    use inf_store::fault::IDX_RESERVE_REFUSE;
    let mut ks = building_below_holder();
    fault::arm(IDX_RESERVE_REFUSE, FaultSpec::Nth(1));
    let answer = set_all(&mut ks, &[(KEY, r#"{"h":[7],"x":[1,2]}"#.to_string())]);
    let fired = fault::fired(IDX_RESERVE_REFUSE);
    fault::disarm(IDX_RESERVE_REFUSE);
    assert_eq!(fired, 1, "VACUOUS: the builder's tree was refused once");
    assert_eq!(answer, Ok(()), "the write refused for the builder's tree");
    let short = AttachState::Parked(ParkedBy::Stop(StopCause::Shortage));
    assert_eq!(phase(&ks, 2), short, "the build parks for its shortage");
    let red = "a holder's staged row died with the note";
    assert_eq!(key_entries(&ks, 1), rebuilt(&mut ks, "$.h[*]"), "{red}");
    assert!(!key_entries(&ks, 1).is_empty(), "{red}: the holder holds nothing of the key");
}

/// W19 (ADR-0227 D17; I7): `RENAME a KEY` where the build cannot hold `a`'s
/// pre-image, past the lowered entry cap with the holder's row: step 1 notes
/// it and cuts its run of `a`, so the move stages the holder's rows alone and
/// reads no range past `old`. The build parks, as a key changed; the holder
/// holds the target.
#[test]
fn a_move_after_a_note_stages_no_build_row() {
    let mut ks = building_beside_holder();
    put(&mut ks, b"a", &format!(r#"{{"h":[0],"x":{}}}"#, array(600, "1")));
    let lowered =
        MaintLimits { insert_entries_max: 1_024, entries_max: 500, ..MaintLimits::SHIPPED };
    ks.db_mut(0).maint_limits_for_test(lowered);
    let answer = bracketed_keys(&mut ks, &[b"a", KEY], |store| store.rename(b"a", KEY, NOW));
    assert_eq!(answer, Ok(Ok(true)), "the move refused for the noted build's rows");
    assert_eq!(phase(&ks, 2), parked_by_own_measure(), "the noted build parks");
    let red = "the target's stage holds a row of the noted build";
    assert_eq!(key_entries(&ks, 1), rebuilt(&mut ks, "$.h[*]"), "{red}: the holder");
    let target = PkRef::from_key_hash(KeyHasher::default().hash(KEY)).to_raw();
    assert!(!entries(&ks, 2).iter().any(|(_, at)| *at == target), "{red}");
}

/// `building_beside_holder`'s store, or with `kept` the kept builder's, with
/// `s`, a document of build rows
/// alone, and a volatile member of a colliding family whose other nine
/// members hold the holder's rows: the gate's eviction of it walks an alias
/// group past its bound, so its hook is `Over`.
fn hook_over_beside_a_move(kept: bool) -> Keyspace {
    let mut ks = if kept { kept_building_beside_holder() } else { building_beside_holder() };
    for member in b'b'..=b'j' {
        put(&mut ks, &alias_key(25, member), r#"{"h":[0]}"#);
    }
    put_volatile(&mut ks, &alias_key(25, b'a'), r#"{"h":[0],"x":[9]}"#);
    put(&mut ks, b"s", r#"{"x":[1,2,3]}"#);
    ks
}

/// W21 (ADR-0227 D9, D17): a `RENAME s t` whose gate evicts a third key and
/// whose hook is `Over` parks the bracket's builder, which leaves the bracket
/// in the same call: its rows of `s` are cut, so the move stages none and
/// asks its tree for nothing, and the tree's refusal, armed, never fires. The
/// `RENAME` is admitted; the build stays parked by the hook's cause.
#[test]
fn a_hook_parked_build_leaves_the_bracket() {
    use inf_foundation::fault::{self, FaultSpec};
    use inf_store::fault::IDX_RESERVE_REFUSE;
    let mut ks = hook_over_beside_a_move(false);
    let red = "`RENAME` refused for a parked build's tree";
    ks.idx_bracket_enter(NS).expect("the guard is free");
    let bracket = ks.idx_bracket_begin(NS, &[b"s", b"t"], None).expect("admitted");
    gate_evicts_volatile(&mut ks);
    fault::arm(IDX_RESERVE_REFUSE, FaultSpec::Always);
    let answer = ks.db_mut(0).rename(b"s", b"t", NOW);
    let fired = fault::fired(IDX_RESERVE_REFUSE);
    fault::disarm(IDX_RESERVE_REFUSE);
    ks.idx_bracket_commit(NS, bracket);
    ks.idx_bracket_exit(NS);
    assert_eq!(ks.idx_counters_total().alias_walk_over, 1, "VACUOUS: the hook's walk is Over");
    assert_eq!(answer, Ok(true), "{red}");
    assert_eq!(fired, 0, "{red}: the parked build's tree was asked");
    let over = AttachState::Parked(ParkedBy::Stop(StopCause::Over));
    assert_eq!(phase(&ks, 2), over, "the hook's park");
    let trips = ks.idx_counters(NS, IndexId(2)).expect("attached").degraded_trips;
    assert_eq!(trips, 1, "the bracket's end stopped the parked build again");
}

/// Index 1 on `$.h[*]` and index 2 on `$.x[*]` converged, then index 2
/// rebuilt (ADR-0216 D5) and one document into its walk of two: a kept
/// builder beside a holder (ADR-0227 D18).
fn kept_building_beside_holder() -> Keyspace {
    let mut ks = keyspace(&["$.h[*]".to_string(), "$.x[*]".to_string()]);
    for key in [&b"d0"[..], b"d1"] {
        put(&mut ks, key, r#"{"h":[0]}"#);
    }
    ks.idx_set_catalog_state(IndexId(2), IndexState::Ready).expect("edge");
    ks.idx_rebuild(IndexId(2), 3).expect("a ready index rebuilds");
    ks.idx_backfill_tick(NOW, SLICE);
    assert!(matches!(phase(&ks, 2), AttachState::Building(_)), "VACUOUS: index 2 walks again");
    ks
}

/// The kept builder's stop at `prospect` refuses the write (ADR-0227 D18):
/// a state it cannot hold under a lowered B. A never-kept one is noted.
fn assert_builder_kept(ks: &mut Keyspace) {
    let lowered = MaintLimits { insert_entries_max: 1_024, ..MaintLimits::SHIPPED };
    ks.db_mut(0).maint_limits_for_test(lowered);
    let past = format!(r#"{{"h":[0],"x":{}}}"#, array(1_100, "1"));
    let answer = set_all(ks, &[(b"k9", past)]);
    let flood = Err(OpError::IndexMaintenance(IdxMaintRefusal::EntryFlood));
    assert_eq!(answer, flood, "VACUOUS: the builder is not read as kept");
    ks.db_mut(0).maint_limits_for_test(MaintLimits::SHIPPED);
}

/// W24 (ADR-0227 D15, D18; I21): a `RENAME s KEY` under a kept builder stages
/// its rows of `s` with the holders', so the commit moves its entries to the
/// target at once; its walk then ends with a tree equal to a rebuild's.
#[test]
fn a_kept_builder_is_staged_with_the_holders() {
    let mut ks = kept_building_beside_holder();
    assert_builder_kept(&mut ks);
    put(&mut ks, b"s", r#"{"x":[1,2,3]}"#);
    let answer = bracketed_keys(&mut ks, &[b"s", KEY], |store| store.rename(b"s", KEY, NOW));
    assert_eq!(answer, Ok(Ok(true)), "the move refused under a kept builder");
    let red = "a kept builder's entries missing at a `RENAME`'s target";
    assert_eq!(key_entries(&ks, 2).len(), 3, "{red}");
    settle(&mut ks, &[1, 2], 64);
    assert_eq!(phase(&ks, 2), AttachState::Converged, "the walk ends");
    assert_eq!(key_entries(&ks, 2), rebuilt(&mut ks, "$.x[*]"), "{red}: at the walk's end");
}

/// W24 (ADR-0227 D17, D18; I21): `DEL a KEY` where the kept builder cannot
/// hold `KEY`'s stored state, its own key's stop under a lowered removal
/// start: noted at step 1, its rows and runs of both keys cut, the `DEL`
/// admitted and the build parked by its own measure.
#[test]
fn a_kept_builders_note_cuts_its_runs() {
    let mut ks = kept_building_beside_holder();
    put(&mut ks, b"a", r#"{"h":[0],"x":[1]}"#);
    put(&mut ks, KEY, &format!(r#"{{"h":[0],"x":{}}}"#, array(600, "1")));
    let lowered = MaintLimits { removal_entries_max: 100, ..MaintLimits::SHIPPED };
    ks.db_mut(0).maint_limits_for_test(lowered);
    let answer =
        bracketed_keys(&mut ks, &[b"a", KEY], |store| (store.del(b"a", NOW), store.del(KEY, NOW)));
    let red = "a kept builder left the bracket and holds a row";
    assert_eq!(answer, Ok((true, true)), "{red}: the `DEL` refused");
    assert_eq!(phase(&ks, 2), parked_by_own_measure(), "the noted build parks");
    assert!(degraded(&ks, 1).is_empty(), "the holder degraded");
    assert!(key_entries(&ks, 1).is_empty(), "the holder keeps the deleted key");
}

/// W24 (ADR-0227 D9, D17; I21, I24): the gate's hook `Over` parks a kept
/// builder inside a `RENAME`'s bracket: its rows are cut in the same call,
/// so the move stages none of them, and the `RENAME` is admitted.
#[test]
fn a_hook_parked_kept_builder_leaves_the_bracket() {
    let mut ks = hook_over_beside_a_move(true);
    ks.idx_bracket_enter(NS).expect("the guard is free");
    let bracket = ks.idx_bracket_begin(NS, &[b"s", b"t"], None).expect("admitted");
    gate_evicts_volatile(&mut ks);
    let answer = ks.db_mut(0).rename(b"s", b"t", NOW);
    ks.idx_bracket_commit(NS, bracket);
    ks.idx_bracket_exit(NS);
    assert_eq!(ks.idx_counters_total().alias_walk_over, 1, "VACUOUS: the hook's walk is Over");
    assert_eq!(answer, Ok(true), "the move refused under a parked kept builder");
    let over = AttachState::Parked(ParkedBy::Stop(StopCause::Over));
    assert_eq!(phase(&ks, 2), over, "the hook's park");
}

/// I24 (ADR-0227 D12, D13, D18): a kept builder an `Over` parked keeps its
/// participating bit and is never noted, so a bracket lost after the hook
/// closes it: the loss stops it again, `Over` standing, and owes its rebuild.
#[test]
fn an_over_parked_kept_builder_is_lost_with_its_bracket() {
    let mut ks = hook_over_beside_a_move(true);
    ks.idx_bracket_enter(NS).expect("the guard is free");
    let bracket = ks.idx_bracket_begin(NS, &[b"s", b"t"], None).expect("admitted");
    gate_evicts_volatile(&mut ks);
    assert_eq!(ks.db_mut(0).rename(b"s", b"t", NOW), Ok(true), "the move admitted");
    std::mem::forget(bracket);
    ks.idx_bracket_exit(NS);
    assert_eq!(ks.idx_counters_total().alias_walk_over, 1, "VACUOUS: the hook's walk is Over");
    let over = AttachState::Parked(ParkedBy::Stop(StopCause::Over));
    assert_eq!(phase(&ks, 2), over, "the loss keeps the hook's cause");
    let lost = ks.idx_counters(NS, IndexId(2)).expect("attached").lost_rebuilding;
    assert_eq!(lost, 1, "the kept builder left the lost set: its `lost_rebuild` unset");
}

/// I24 (ADR-0227 D17, D18): the gate's hook parks a kept builder for its
/// death scratch's shortage. A shortage leaves *kept*, so the builder keeps
/// its participating bit, unnoted, and the bracket's own write of a state it
/// cannot hold, under a lowered B, is refused (`KeptCounted`).
#[test]
fn a_hook_shortage_keeps_the_kept_builder_counted() {
    use inf_foundation::fault::{self, FaultSpec};
    use inf_store::fault::IDX_SCRATCH_REFUSE;
    let mut ks = kept_building_beside_holder();
    // No `$.h` entry: the holder's death scratch grows nothing, the builder's does.
    put_volatile(&mut ks, b"v", r#"{"x":[9]}"#);
    let lowered = MaintLimits { insert_entries_max: 1_024, ..MaintLimits::SHIPPED };
    ks.db_mut(0).maint_limits_for_test(lowered);
    let idoc = parse(&format!(r#"{{"h":[0],"x":{}}}"#, array(1_100, "1")));
    let past = CanonicalDoc::validate(&idoc).expect("canonical fixture");
    ks.idx_bracket_enter(NS).expect("the guard is free");
    let bracket = ks.idx_bracket_begin(NS, &[b"k9"], None).expect("admitted");
    fault::arm(IDX_SCRATCH_REFUSE, FaultSpec::Always);
    gate_evicts_volatile(&mut ks);
    let fired = fault::fired(IDX_SCRATCH_REFUSE);
    fault::disarm(IDX_SCRATCH_REFUSE);
    let answer = ks.db_mut(0).json_set(b"k9", &past, Default::default(), NOW).map(|_| ());
    ks.idx_bracket_commit(NS, bracket);
    ks.idx_bracket_exit(NS);
    assert!(fired >= 1, "VACUOUS: no scratch growth was refused");
    let short = AttachState::Parked(ParkedBy::Stop(StopCause::Shortage));
    assert_eq!(phase(&ks, 2), short, "VACUOUS: the hook parked the kept builder short");
    assert_eq!(phase(&ks, 1), AttachState::Converged, "VACUOUS: the holder's scratch refused");
    let red = "a write the kept builder cannot hold admitted after the hook's shortage";
    let flood = Err(OpError::IndexMaintenance(IdxMaintRefusal::EntryFlood));
    assert_eq!(answer, flood, "{red}");
    ks.db_mut(0).maint_limits_for_test(MaintLimits::SHIPPED);
    assert_builder_kept(&mut ks);
}

/// ADR-0227 D12, D17, D18: the gate's hook sweeps a kept builder, the holder
/// before it having spent the hook's meter under a lowered removal start. The
/// sweep is no measure of the builder's own, so it keeps *kept* and its
/// participating bit, unnoted, and the bracket's own write of a state it
/// cannot hold, under a lowered B, is refused (`KeptCounted`).
#[test]
fn a_hook_sweep_keeps_the_kept_builder_counted() {
    let mut ks = kept_building_beside_holder();
    // 1,100 `$.h` matches spend the hook's meter at the holder, before the builder.
    put_volatile(&mut ks, b"v", &format!(r#"{{"h":{},"x":[9]}}"#, array(1_100, "0")));
    let lowered = MaintLimits {
        insert_entries_max: 1_024,
        removal_entries_max: 1_024,
        ..MaintLimits::SHIPPED
    };
    ks.db_mut(0).maint_limits_for_test(lowered);
    let idoc = parse(&format!(r#"{{"h":[0],"x":{}}}"#, array(1_100, "1")));
    let past = CanonicalDoc::validate(&idoc).expect("canonical fixture");
    ks.idx_bracket_enter(NS).expect("the guard is free");
    let bracket = ks.idx_bracket_begin(NS, &[b"k9"], None).expect("admitted");
    gate_evicts_volatile(&mut ks);
    let answer = ks.db_mut(0).json_set(b"k9", &past, Default::default(), NOW).map(|_| ());
    ks.idx_bracket_commit(NS, bracket);
    ks.idx_bracket_exit(NS);
    let swept = AttachState::Parked(ParkedBy::Stop(StopCause::Sweep));
    assert_eq!(phase(&ks, 2), swept, "VACUOUS: the hook swept the kept builder");
    assert!(
        matches!(phase(&ks, 1), AttachState::Vetoed(_)),
        "VACUOUS: the holder spent the hook's meter"
    );
    let red = "a write the kept builder cannot hold admitted after the hook's sweep";
    assert_eq!(answer, flood(), "{red}");
    ks.db_mut(0).maint_limits_for_test(MaintLimits::SHIPPED);
    assert_builder_kept(&mut ks);
}

/// ADR-0227 D18: the gate's hook vetoes a holder for its death scratch's
/// shortage, no measure of its own, so the holder stays kept: a later write
/// of a state it cannot hold, under a lowered B, is refused (`KeptCounted`).
#[test]
fn a_hook_shortage_leaves_a_holder_kept() {
    use inf_foundation::fault::{self, FaultSpec};
    use inf_store::fault::IDX_SCRATCH_REFUSE;
    let mut ks = keyspace(&["$.h[*]".to_string()]);
    put(&mut ks, b"d0", r#"{"h":[0]}"#);
    put_volatile(&mut ks, b"v", r#"{"h":[9]}"#);
    ks.idx_bracket_enter(NS).expect("the guard is free");
    let bracket = ks.idx_bracket_begin(NS, &[b"k9"], None).expect("admitted");
    fault::arm(IDX_SCRATCH_REFUSE, FaultSpec::Always);
    gate_evicts_volatile(&mut ks);
    let fired = fault::fired(IDX_SCRATCH_REFUSE);
    fault::disarm(IDX_SCRATCH_REFUSE);
    ks.idx_bracket_commit(NS, bracket);
    ks.idx_bracket_exit(NS);
    assert!(fired >= 1, "VACUOUS: no scratch growth was refused");
    assert!(matches!(phase(&ks, 1), AttachState::Vetoed(_)), "VACUOUS: the hook vetoed the holder");
    let lowered = MaintLimits { insert_entries_max: 1_024, ..MaintLimits::SHIPPED };
    ks.db_mut(0).maint_limits_for_test(lowered);
    let past = format!(r#"{{"h":{}}}"#, array(1_100, "1"));
    let red = "a write the vetoed holder cannot hold admitted: its shortage took *kept*";
    let flood = Err(OpError::IndexMaintenance(IdxMaintRefusal::EntryFlood));
    assert_eq!(set_all(&mut ks, &[(b"k9", past)]), flood, "{red}");
}

/// W22 (ADR-0227 D15, D18), a move under a build: a served index rebuilt
/// waits kept and queued behind a walking build, and a document the two
/// cannot hold together under a lowered B is renamed to a key the walk has
/// passed. The move counts the moved state for the build, the kept one
/// first: the build's stop is its note, so it parks at the `RENAME`'s commit,
/// and the served index converges. Uncounted, the build would take the
/// document by the diff and converge, and the served index's walk park at it.
#[test]
fn a_move_under_a_build_keeps_the_served_index() {
    let mut ks = keyspace(&["$.h[*]".to_string()]);
    for key in [&b"d0"[..], b"d1"] {
        put(&mut ks, key, r#"{"h":[0],"x":[0]}"#);
    }
    put(&mut ks, b"s", &format!(r#"{{"h":{},"x":{}}}"#, array(600, "1"), array(600, "2")));
    declare(&mut ks, 2, "$.x[*]");
    let hasher = KeyHasher::default();
    let held = |ks: &Keyspace, key: &[u8]| {
        let at = PkRef::from_key_hash(hasher.hash(key)).to_raw();
        entries(ks, 2).iter().any(|(_, entry)| *entry == at)
    };
    let mut passed = None;
    for _ in 0..3 {
        ks.idx_backfill_tick(NOW, SLICE);
        passed = [&b"d0"[..], b"d1"].into_iter().find(|key| held(&ks, key));
        if passed.is_some() {
            break;
        }
    }
    let passed = passed.expect("VACUOUS: the walk passed a document");
    assert!(matches!(phase(&ks, 2), AttachState::Building(_)), "VACUOUS: index 2 walks");
    ks.idx_set_catalog_state(IndexId(1), IndexState::Ready).expect("edge");
    ks.idx_rebuild(IndexId(1), 3).expect("a ready index rebuilds");
    assert_eq!(phase(&ks, 1), AttachState::Queued, "VACUOUS: the served index waits");
    ks.db_mut(0).maint_limits_for_test(at_b(MOVE_B));
    let moved = renamed(&mut ks, (b"s", passed), NOW);
    assert_eq!(moved.answer, Ok(Ok(true)), "the move refused");
    settle(&mut ks, &[1, 2], 64);
    let red = "a `RENAME` parked a served index";
    assert_eq!(phase(&ks, 1), AttachState::Converged, "{red}");
    assert_eq!(phase(&ks, 2), parked_by_own_measure(), "{red}: the build converged");
    assert_eq!(moved.counted, 2, "the move's count: the kept index and the build");
}

/// B in the move rows, lowered under a document a served index holds.
const MOVE_B: u64 = 1_024;

/// The shipped limits with B lowered to `b`: T is ⌊b / 2⌋ (ADR-0227 D15).
fn at_b(b: u64) -> MaintLimits {
    MaintLimits { insert_entries_max: b, ..MaintLimits::SHIPPED }
}

/// What `$.<k>[*]` charges a document whose `rank`th key (from 1, in the
/// canonical order) is `k`, an array of `elements`: the key search passes
/// `rank` entries, `[*]` one an element (ADR-0217 D6).
fn searched(rank: u64, elements: u64) -> u64 {
    rank + elements
}

/// A document of `count` zeros under each of `keys`, in order.
fn zeros(keys: &[(&str, usize)]) -> String {
    let fields: Vec<String> =
        keys.iter().map(|(key, count)| format!(r#""{key}":{}"#, array(*count, "0"))).collect();
    format!("{{{}}}", fields.join(","))
}

/// Every path the move rows index, one `0` each: `d0` and `d1` give a build
/// a row to pass and hold under every B.
const PASSED_DOC: &str = r#"{"a":[0],"b":[0],"c":[0],"d":[0],"e":[0],"x":[0],"y":[0]}"#;

/// The build `id` ticked a group at a time until it holds `d0` or `d1`,
/// walking still: the key behind its walk.
fn walked_past(ks: &mut Keyspace, id: u32) -> &'static [u8] {
    let hasher = KeyHasher::default();
    let held = |ks: &Keyspace, key: &[u8]| {
        let at = PkRef::from_key_hash(hasher.hash(key)).to_raw();
        entries(ks, id).iter().any(|(_, entry)| *entry == at)
    };
    for _ in 0..64 {
        ks.idx_backfill_tick(NOW, SLICE);
        if let Some(key) = [&b"d0"[..], b"d1"].into_iter().find(|key| held(ks, key)) {
            let walks = matches!(phase(ks, id), AttachState::Building(_));
            assert!(walks, "VACUOUS: index {id}'s walk ended before the move");
            return key;
        }
    }
    panic!("VACUOUS: index {id}'s walk passed neither `d0` nor `d1`");
}

/// Indexes 1 to n − 1 on `paths` but the last converged over an empty store;
/// `d0`, `d1` and `s` (`moved`) put; index n on the last path declared, a
/// first build, and walked past `d0` or `d1`; then each of `waits` served
/// and rebuilt, queued and kept (ADR-0227 D18). The key the walk passed.
fn behind_a_build(paths: &[&str], moved: &str, waits: &[u32]) -> (Keyspace, &'static [u8]) {
    let (served, build) = paths.split_at(paths.len() - 1);
    let mut ks = keyspace(&served.iter().map(|path| path.to_string()).collect::<Vec<_>>());
    put(&mut ks, b"d0", PASSED_DOC);
    put(&mut ks, b"d1", PASSED_DOC);
    put(&mut ks, b"s", moved);
    let id = u32::try_from(paths.len()).expect("few indexes");
    declare(&mut ks, id, build[0]);
    let passed = walked_past(&mut ks, id);
    for &id in waits {
        ks.idx_set_catalog_state(IndexId(id), IndexState::Ready).expect("edge");
        ks.idx_rebuild(IndexId(id), 100 + u64::from(id)).expect("a ready index rebuilds");
        assert_eq!(phase(&ks, id), AttachState::Queued, "VACUOUS: index {id} waits");
    }
    (ks, passed)
}

/// What one `RENAME` took: its answer, the indexes its count walked
/// (`idx_prune_counted`) and the admits it made.
struct Moved {
    answer: Result<Result<bool, OpError>, IdxMaintRefusal>,
    counted: u64,
    admits: u64,
}

/// `RENAME source target` at `now` in a bracket over both keys.
fn renamed(ks: &mut Keyspace, (source, target): (&[u8], &[u8]), now: Nanos) -> Moved {
    let before = ks.idx_counters_total();
    let answer = bracketed_keys(ks, &[source, target], |store| store.rename(source, target, now));
    let after = ks.idx_counters_total();
    let counted = after.prune_counted - before.prune_counted;
    Moved { answer, counted, admits: after.admit_calls - before.admit_calls }
}

/// W27, W35, W36 (ADR-0227 D15, the move's rule 5 and T): no count where n × b
/// is at most T, where the bracket's builder is kept, where the gate's hook
/// parked it, or where the `RENAME` reaches no admit. Past T in the second
/// and third legs, so only the builder's test leaves them uncounted.
#[test]
fn a_move_under_t_or_a_kept_build_counts_nothing() {
    let red = "a move counted under T";
    // Four holders and a build over 1 KiB: n × b = 5 KiB, under T at 64 KiB.
    let doc = zeros(&[("a", 200), ("b", 200), ("c", 200), ("d", 200), ("e", 200)]);
    let b = parse(&doc).len();
    assert!((1_000..1_100).contains(&b), "VACUOUS: a 1 KiB document: {b} B");
    let (mut ks, passed) =
        behind_a_build(&["$.a[*]", "$.b[*]", "$.c[*]", "$.d[*]", "$.e[*]"], &doc, &[]);
    let moved = renamed(&mut ks, (b"s", passed), NOW);
    assert_eq!((moved.answer, moved.admits), (Ok(Ok(true)), 1), "VACUOUS: the move admitted");
    assert_eq!(moved.counted, 0, "{red}");
    // A kept builder takes no count (rule 5): past T at B lowered.
    let mut ks = kept_building_beside_holder();
    let doc = zeros(&[("h", 300), ("x", 300)]);
    put(&mut ks, b"s", &doc);
    ks.db_mut(0).maint_limits_for_test(at_b(MOVE_B));
    assert!(2 * parse(&doc).len() as u64 > MOVE_B / 2, "VACUOUS: n × b past T");
    let moved = renamed(&mut ks, (b"s", KEY), NOW);
    assert_eq!((moved.answer, moved.admits), (Ok(Ok(true)), 1), "VACUOUS: the move admitted");
    assert_eq!(moved.counted, 0, "{red}: over a kept builder");
    // W35: the gate's hook parked the builder before the admit.
    let mut ks = hook_over_beside_a_move(false);
    let doc = format!(r#"{{"x":{}}}"#, array(400, "1"));
    put(&mut ks, b"s", &doc);
    ks.db_mut(0).maint_limits_for_test(at_b(MOVE_B));
    assert!(2 * parse(&doc).len() as u64 > MOVE_B / 2, "VACUOUS: n × b past T");
    let before = ks.idx_counters_total();
    ks.idx_bracket_enter(NS).expect("the guard is free");
    let bracket = ks.idx_bracket_begin(NS, &[b"s", b"t"], None).expect("admitted");
    gate_evicts_volatile(&mut ks);
    let answer = ks.db_mut(0).rename(b"s", b"t", NOW);
    ks.idx_bracket_commit(NS, bracket);
    ks.idx_bracket_exit(NS);
    let after = ks.idx_counters_total();
    assert_eq!(after.alias_walk_over, 1, "VACUOUS: the hook's walk is Over");
    let admits = after.admit_calls - before.admit_calls;
    assert_eq!((answer, admits), (Ok(true), 1), "VACUOUS: the move admitted");
    assert_eq!(after.prune_counted, before.prune_counted, "{red}: the hook parked the build");
    // W36: `RENAME a a`, an expired source and a string source reach no admit.
    let mut ks = building_beside_holder();
    put(&mut ks, b"s", r#"{"h":[0],"x":[1]}"#);
    put(&mut ks, b"e", r#"{"h":[0],"x":[1]}"#);
    expire_soon(&mut ks, b"e");
    put_string(&mut ks, b"str");
    let legs: [(&[u8], &[u8], Nanos, bool); 3] =
        [(b"s", b"s", NOW, true), (b"e", b"t", LATER, false), (b"str", b"t", NOW, true)];
    for (source, target, now, answer) in legs {
        let moved = renamed(&mut ks, (source, target), now);
        assert_eq!(moved.answer, Ok(Ok(answer)), "VACUOUS: {source:?}'s `RENAME`");
        assert_eq!((moved.admits, moved.counted), (0, 0), "{red}: {source:?} reached an admit");
    }
}

/// W28 (ADR-0227 D15 rules 3 and 4, D18), the model's `sharelow2 (4, 1)`: a
/// served index an `Over` vetoed waits kept, B lowered below a document it
/// holds, a first build walking. The `RENAME` of it behind the walk counts the
/// kept one past B and leaves it out: admitted, the build goes on and
/// converges, and the kept one keeps its bit.
#[test]
fn a_kept_stop_in_a_move_leaves_the_build_walking() {
    let mut ks = keyspace(&["$.x[*]".to_string()]);
    vetoed_by_an_over(&mut ks);
    put(&mut ks, b"d0", PASSED_DOC);
    put(&mut ks, b"d1", PASSED_DOC);
    put(&mut ks, b"s", &format!(r#"{{"x":{},"y":[1,2,3]}}"#, array(1_100, "0")));
    declare(&mut ks, 2, "$.y[*]");
    let passed = walked_past(&mut ks, 2);
    assert!(
        matches!(phase(&ks, 1), AttachState::Vetoed(_)),
        "VACUOUS: the served index waits vetoed"
    );
    assert!(searched(1, 1_100) > MOVE_B, "VACUOUS: the kept index holds `s` past B");
    ks.db_mut(0).maint_limits_for_test(at_b(MOVE_B));
    let moved = renamed(&mut ks, (b"s", passed), NOW);
    assert!(moved.counted > 0, "VACUOUS: the move counted nothing");
    assert_eq!(moved.answer, Ok(Ok(true)), "the move refused");
    settle(&mut ks, &[2], 64);
    let red = "the build parked for a document the held cannot hold";
    assert_eq!(phase(&ks, 2), AttachState::Converged, "{red}");
    assert_eq!(kept_struck(&ks, 1), 0, "the vetoed index lost its bit");
    assert_eq!(set_all(&mut ks, &[(b"u", past_b())]), flood(), "the vetoed index is not kept");
    assert_eq!(moved.counted, 2, "the count: the kept index and the build");
}

/// W29 (ADR-0227 D15 rule 3), the model's `rvdeep2 (3, 1)`: a holder holds a
/// document past B lowered after its write, and the build holds it beside the
/// holder under the ceiling, so step 1 notes nothing. The holder's stop ends
/// the move's count: nothing refused, nothing noted, and the build goes on.
#[test]
fn a_holder_past_b_ends_the_move_count() {
    let doc = format!(r#"{{"x":{},"y":[1,2,3]}}"#, array(1_100, "0"));
    let (mut ks, passed) = behind_a_build(&["$.x[*]", "$.y[*]"], &doc, &[]);
    let (holder, build) = (searched(1, 1_100), searched(2, 3));
    assert!(holder > MOVE_B, "VACUOUS: the holder's charges pass B");
    assert!(holder + build <= ENTRIES_MAX as u64, "VACUOUS: step 1 notes the build");
    ks.db_mut(0).maint_limits_for_test(at_b(MOVE_B));
    let moved = renamed(&mut ks, (b"s", passed), NOW);
    assert!(moved.counted > 0, "VACUOUS: the move counted nothing");
    assert_eq!(moved.answer, Ok(Ok(true)), "the move refused");
    settle(&mut ks, &[2], 64);
    let red = "the build parked for a document the held cannot hold";
    assert_eq!(phase(&ks, 2), AttachState::Converged, "{red}");
    assert_eq!(phase(&ks, 1), AttachState::Converged, "the holder stopped");
    assert_eq!(moved.counted, 1, "the holder's stop ended the count");
}

/// W30 (ADR-0227 D15 rule 4), the model's `rv3 (2, 2, 3)`: two served indexes
/// rebuilt wait, each holds the document alone and not together under B, and
/// the first build holds it beside neither. The count leaves out the second
/// and notes the build beside the first: it parks at the `RENAME`'s commit,
/// and the first served index's walk converges.
#[test]
fn a_move_the_build_cannot_hold_beside_any_kept_parks_it() {
    let doc = zeros(&[("a", 600), ("b", 600), ("c", 600)]);
    let (mut ks, passed) = behind_a_build(&["$.a[*]", "$.b[*]", "$.c[*]"], &doc, &[1, 2]);
    let (first, second, build) = (searched(1, 600), searched(2, 600), searched(3, 600));
    assert!(first.max(second).max(build) <= MOVE_B, "VACUOUS: each holds it alone");
    assert!(first + second > MOVE_B, "VACUOUS: the two served indexes hold it together");
    assert!(first.min(second) + build > MOVE_B, "VACUOUS: the build holds it beside one");
    ks.db_mut(0).maint_limits_for_test(at_b(MOVE_B));
    let moved = renamed(&mut ks, (b"s", passed), NOW);
    assert_eq!(moved.answer, Ok(Ok(true)), "the move refused");
    let red = "the build converged over a document no served index holds beside it";
    assert_eq!(phase(&ks, 3), parked_by_own_measure(), "{red}");
    assert_eq!(moved.counted, 3, "the count: each served index and the build");
    settle(&mut ks, &[1, 2], 64);
    assert_eq!(phase(&ks, 1), AttachState::Converged, "the first served walk parked");
}

/// W31, W37 (ADR-0227 D15 rule 4; I26, I27), the model's `rv3 (2, 2, 1)` behind
/// a holder: a holder of h ≥ B / 2, two served indexes waiting that cannot hold
/// the document beside it together, a build that holds it beside the holder
/// and either. The count skips the second: the meter and the sums go back, no
/// bit is taken, and the build goes on; a write the holder and the skipped
/// one cannot hold is still refused. The sum leg: B at the ceiling and the
/// entry cap lowered, the skipped one stops on the entries' sum after part of
/// its yield, which the skip takes back.
#[test]
fn a_skipped_kept_index_spends_nothing_and_keeps_its_bit() {
    let paths = ["$.a[*]", "$.b[*]", "$.c[*]", "$.d[*]"];
    let doc = zeros(&[("a", 599), ("b", 228), ("c", 227), ("d", 96)]);
    let (mut ks, passed) = behind_a_build(&paths, &doc, &[2, 3]);
    let (h, first, second) = (searched(1, 599), searched(2, 228), searched(3, 227));
    let build = searched(4, 96);
    assert!(2 * h >= MOVE_B, "VACUOUS: h ≥ B / 2");
    assert!(h + first + second > MOVE_B, "VACUOUS: the served indexes hold it together");
    assert!(h + first.max(second) + build <= MOVE_B, "VACUOUS: the build holds it beside one");
    ks.db_mut(0).maint_limits_for_test(at_b(MOVE_B));
    let moved = renamed(&mut ks, (b"s", passed), NOW);
    assert!(moved.counted > 0, "VACUOUS: the move counted nothing");
    assert_eq!(moved.answer, Ok(Ok(true)), "the move refused");
    let red = "the build parked for a document it holds beside the rest";
    assert!(matches!(phase(&ks, 4), AttachState::Building(_)), "{red}");
    assert_eq!(moved.counted, 4, "the count began again");
    let u = zeros(&[("a", 599), ("c", 600)]);
    let red = "a write the skipped index cannot hold admitted";
    assert_eq!(set_all(&mut ks, &[(b"u", u)]), flood(), "{red}");
    // The sum leg: entries 400 + 300 + 400 past the cap, 400 + 300 + 200 under it.
    let doc = zeros(&[("a", 400), ("b", 300), ("c", 400), ("d", 200)]);
    let (mut ks, passed) = behind_a_build(&paths, &doc, &[2, 3]);
    let capped = MaintLimits { entries_max: 1_024, ..MaintLimits::SHIPPED };
    assert!(400 + 300 + 400 > capped.entries_max, "VACUOUS: the served indexes' entries");
    assert!(400 + 300 < capped.entries_max, "VACUOUS: the skipped index yields a part");
    assert!(400 + 300 + 200 <= capped.entries_max, "VACUOUS: the build's entries beside one");
    // Step 1 measures the old states under the holder and the build, `s`'s
    // and the target's (one row each); the stage holds `s`'s rows at the
    // target. Neither may stop the build: only the skip is judged.
    assert!(400 + 200 + 2 <= capped.entries_max, "VACUOUS: step 1's sums under the cap");
    assert!(400 + 200 <= capped.entries_max, "VACUOUS: the stage's bound under the cap");
    assert!(4 * parse(&doc).len() > capped.entries_max, "VACUOUS: n × b past T");
    ks.db_mut(0).maint_limits_for_test(capped);
    let moved = renamed(&mut ks, (b"s", passed), NOW);
    assert!(moved.counted > 0, "VACUOUS: the sum leg counted nothing");
    assert_eq!(moved.answer, Ok(Ok(true)), "the sum leg's move refused");
    let red = "a skipped index's partial entries noted the build";
    assert!(matches!(phase(&ks, 4), AttachState::Building(_)), "{red}");
}

/// W32 (ADR-0227 D15 rule 4; I27), s = 2: a holder, three served indexes
/// waiting of which two stop beside it, a build that holds the document beside
/// the third. Both skips spend within B + 2 × (B − h), and the count walks
/// each index once.
#[test]
fn two_skips_spend_within_their_line() {
    let paths = ["$.a[*]", "$.b[*]", "$.c[*]", "$.d[*]", "$.e[*]"];
    let doc = zeros(&[("a", 100), ("b", 950), ("c", 950), ("d", 100), ("e", 100)]);
    let (mut ks, passed) = behind_a_build(&paths, &doc, &[2, 3, 4]);
    let (h, first, second) = (searched(1, 100), searched(2, 950), searched(3, 950));
    let (third, build) = (searched(4, 100), searched(5, 100));
    assert!(h + first.min(second) > MOVE_B, "VACUOUS: two stop beside the holder");
    // A recount pays the holder three times: under B, so I27's assert is quiet.
    assert!(3 * h + third + build <= MOVE_B, "VACUOUS: the recount's line");
    ks.db_mut(0).maint_limits_for_test(at_b(MOVE_B));
    let moved = renamed(&mut ks, (b"s", passed), NOW);
    assert!(moved.counted > 0, "VACUOUS: the move counted nothing");
    assert_eq!(moved.answer, Ok(Ok(true)), "the move refused");
    let red = "the build parked for a document it holds beside the rest";
    assert!(matches!(phase(&ks, 5), AttachState::Building(_)), "{red}");
    assert_eq!(moved.counted, 5, "the count began again");
}

/// W33 (ADR-0227 D15 rule 1), the model's `q5 (1, 2, 1) deep`: a served index
/// rebuilt waits at an ordinal below a holder's. Counted first, it would spend
/// the holder's share and the holder's stop would end the count; the holders
/// come first, so the kept one is left out and the build, which the holder
/// cannot hold the document beside, parks.
#[test]
fn a_move_counts_the_holders_before_the_kept() {
    let doc = zeros(&[("a", 100), ("b", 998), ("c", 100)]);
    let (mut ks, passed) = behind_a_build(&["$.a[*]", "$.b[*]", "$.c[*]"], &doc, &[1]);
    let (kept, holder, build) = (searched(1, 100), searched(2, 998), searched(3, 100));
    assert!(holder <= MOVE_B, "VACUOUS: the holder holds it at B");
    assert!(kept + holder > MOVE_B, "VACUOUS: the kept one spends the holder's share");
    assert!(holder + build > MOVE_B, "VACUOUS: the build beside the holder");
    ks.db_mut(0).maint_limits_for_test(at_b(MOVE_B));
    let moved = renamed(&mut ks, (b"s", passed), NOW);
    assert_eq!(moved.answer, Ok(Ok(true)), "the move refused");
    let red = "a kept index spent the holder's share";
    assert_eq!(phase(&ks, 3), parked_by_own_measure(), "{red}");
    assert_eq!(moved.counted, 3, "the count: the holder, the kept index and the build");
}

/// W34 (ADR-0227 D15 rule 1): the holder and the build hold the document
/// together under the ceiling and not under B. The count's meter is the
/// namespace's B: the build parks at the `RENAME`'s commit, as its own walk
/// would park at the document.
#[test]
fn a_move_counts_at_the_namespace_b() {
    let doc = zeros(&[("a", 100), ("b", 1_000)]);
    let (mut ks, passed) = behind_a_build(&["$.a[*]", "$.b[*]"], &doc, &[]);
    let (holder, build) = (searched(1, 100), searched(2, 1_000));
    assert!(holder + build > MOVE_B, "VACUOUS: past B together");
    assert!(holder + build <= ENTRIES_MAX as u64, "VACUOUS: under the ceiling together");
    ks.db_mut(0).maint_limits_for_test(at_b(MOVE_B));
    let moved = renamed(&mut ks, (b"s", passed), NOW);
    assert_eq!(moved.answer, Ok(Ok(true)), "the move refused");
    let red = "the build converged over a document it and the holder hold past B";
    assert_eq!(phase(&ks, 2), parked_by_own_measure(), "{red}");
    assert_eq!(moved.counted, 2, "the count: the holder and the build");
}

// ---- backfill ---------------------------------------------------------------

/// A store holding `json`, then index 1 on `first` built to `Ready`, then
/// index 2 on `second` ticked until its build can only have ended.
fn built_in_turn(json: &str, first: &str, second: &str) -> Keyspace {
    let mut ks = Keyspace::new(
        StoreConfig::default(),
        &inf_foundation::bounded::CapCensus::new(inf_foundation::CellId(0)).0,
    );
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
    assert_eq!(
        degraded(ks, 2),
        [2],
        "the walking index measured alone: the second build converged"
    );
    assert_ne!(ks.idx_registry().cell_state(IndexId(2)), Some(IndexState::Ready), "it parks");
    assert_eq!(ks.idx_registry().cell_state(IndexId(1)), Some(IndexState::Ready));
    assert_eq!(del(ks), Ok(true), "a removal is never refused");
}

/// A key costing one index the ceiling less one, and a second index whose
/// walk costs two: the walk counts the first, and its build parks.
#[test]
fn a_later_index_that_passes_the_ceiling_parks_its_own_build() {
    let mut ks = built_in_turn(&array(ENTRIES_MAX - 1, "0"), "$[*].zz", "$[1]");
    assert_second_parked(&mut ks);
}

/// The caps' form: 40,000 entries in the first index, 40,000 in the second.
#[test]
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

/// The premise property's cases: 8,192 unless `INF_PREMISE_CASES` sets more
/// (400,000 for the prune's evidence, the nightly 10⁶); fewer is refused, as
/// its engagement floor is calibrated at the default. The runner draws each
/// case in turn from one fixed ChaCha stream, so a longer run is the default's
/// cases and then more.
fn premise_cases() -> u32 {
    const CASES: u32 = 8192;
    std::env::var("INF_PREMISE_CASES").map_or(CASES, |count| {
        let cases: u32 =
            count.parse().unwrap_or_else(|_| panic!("INF_PREMISE_CASES is a count, not {count:?}"));
        assert!(cases >= CASES, "INF_PREMISE_CASES={cases} is below the default {CASES}");
        cases
    })
}

/// The premise: for a generated document, write and index, an index the prune
/// skips holds the entries a rebuild derives from the post-image.
#[test]
fn a_pruned_index_equals_a_rebuild_over_generated_writes() {
    let pruned_writes = Cell::new(0u32);
    let cases = premise_cases();
    let config = Config { cases, failure_persistence: None, ..Config::default() };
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
    println!("premise: {cases} cases, {engaged} writes pruned the index");
    assert!(engaged >= 128, "VACUOUS: {engaged} generated writes pruned the index");
}

// ---- a store's indexes as one state each, built in turn (ADR-0227 table 2, D16) ----

/// One document a slice: the walk spans ticks.
const SLICE: BackfillBudget = BackfillBudget { max_docs: 1, max_steps: 1 };

/// `docs` documents `d<n>` = `{"a":[n],"b":n}` written before `ids` are
/// declared over `$.a[*]` and `$.b`, alternately.
fn in_turn(docs: u64, ids: &[u32], max_matches: u32) -> Keyspace {
    let cfg = StoreConfig { doc_max_path_matches: max_matches, ..StoreConfig::default() };
    let mut ks =
        Keyspace::new(cfg, &inf_foundation::bounded::CapCensus::new(inf_foundation::CellId(0)).0);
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

/// The store of `ns`: a numbered database, or a named store created first.
fn store_mut(ks: &mut Keyspace, ns: u32) -> inf_store::StoreMut<'_> {
    match ns {
        ns if ns < FIRST_NAMED_NS_ID => ks.db_mut(ns as usize),
        ns => ks.ns_store_mut(NsId(ns)).expect("a named store created first"),
    }
}

/// `put` in database `db`, or the named store `db`.
fn put_in(ks: &mut Keyspace, db: u32, key: &[u8], json: &str) {
    let idoc = parse(json);
    let document = CanonicalDoc::validate(&idoc).expect("canonical fixture");
    ks.idx_bracket_enter(NsId(db)).expect("the guard is free");
    let bracket = ks.idx_bracket_begin(NsId(db), &[key], None).expect("admitted");
    store_mut(ks, db).json_set(key, &document, Default::default(), NOW).expect("set");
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

/// One store's 64 walks each begin in turn and end in one tick (ADR-0227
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

/// A tick keeps a store's turn from one pick to the next only until a slice
/// of that store, which resets it for every job of the store (ADR-0227 D16).
/// Index 1 walks, and the rotation puts index 2's job first, so the tick's
/// first pick reads the store's turn at index 2's job and then slices index
/// 1's walk to its end. The next pick reads index 2's turn again: read afresh,
/// index 2 begins and ends in that tick; read stale, it waits a tick.
#[test]
fn a_stores_next_walk_begins_in_the_tick_its_last_ends() {
    let mut ks = in_turn(4, &[1, 2], 1024);
    ks.idx_backfill_tick(NOW, SLICE);
    assert!(matches!(phase(&ks, 1), AttachState::Building(_)), "VACUOUS: index 1 walks");
    assert_eq!(phase(&ks, 2), AttachState::Queued, "VACUOUS: index 2 waits");
    let order: Vec<IndexId> = ks.idx_backfill_progress().iter().map(|row| row.id).collect();
    assert_eq!(order, [IndexId(2), IndexId(1)], "VACUOUS: index 2's job is not first");
    let budget = BackfillBudget { max_docs: 1 << 20, max_steps: 1 << 20 };
    let tick = ks.idx_backfill_tick(NOW, budget);
    assert_eq!(
        (phase(&ks, 1), phase(&ks, 2), tick.completed),
        (AttachState::Converged, AttachState::Converged, 2),
        "the store's next walk waited past the tick its last ended"
    );
    assert_eq!(entries(&ks, 2), expected(&in_turn_docs(4)));
}

/// 64 stores, the 16 numbered and 48 named, each of `docs` documents `{"b":n}`
/// and one job: index `n + 1` on store `n`'s `$.b`, declared after the writes.
fn one_job_a_store(docs: u64) -> Keyspace {
    let census = inf_foundation::bounded::CapCensus::new(CellId(0)).0;
    let mut ks = Keyspace::new(
        StoreConfig::default(),
        &inf_foundation::bounded::CapCensus::new(inf_foundation::CellId(0)).0,
    );
    for n in 0..u32::try_from(INDEXES).expect("few") {
        if n >= FIRST_NAMED_NS_ID {
            let name = format!("s{n}").into_bytes();
            let spec = NsSpec {
                id: NsId(n),
                name,
                mode: NsMode::Memory,
                fsync: None,
                policy: None,
                maxmemory: None,
                tier: None,
                path_entries_max: None,
            };
            ks.ns_create(spec, &census).expect("a named store");
        }
        let mut store = match n {
            n if n < FIRST_NAMED_NS_ID => ks.db_mut(n as usize),
            n => ks.ns_store_mut(NsId(n)).expect("created"),
        };
        for (key, b) in in_turn_docs(docs) {
            let idoc = parse(&format!(r#"{{"b":{b}}}"#));
            let document = CanonicalDoc::validate(&idoc).expect("canonical fixture");
            store.json_set(&key, &document, Default::default(), NOW).expect("set");
        }
        ks.idx_create(IndexSpec {
            id: IndexId(n + 1),
            generation: u64::from(n + 1),
            ns: NsId(n),
            name: format!("idx-{n}").into_bytes(),
            program: compile(b"$.b").expect("path compiles").as_bytes().to_vec(),
            key_type: IndexKeyType::I64,
            state: IndexState::Declared,
        })
        .expect("declare");
    }
    ks
}

/// A tick of a document or a group slices one store's walk, so it picks once
/// (ADR-0227 D16): a store's turn is worked out once a slice, not once a job
/// the pick passes. 64 stores' walks, each begun at its turn, stay open over
/// the ticks; the picks of those ticks are the ticks.
#[test]
fn a_tick_of_64_stores_picks_once_a_slice() {
    const TICKS: u32 = 256;
    let mut ks = one_job_a_store(64);
    let mut picks = 0;
    for _ in 0..TICKS {
        let tick = ks.idx_backfill_tick(NOW, SLICE);
        assert_eq!(tick.completed, 0, "VACUOUS: a walk ended, so a tick found no slice");
        assert_eq!(tick.active, u32::try_from(INDEXES).expect("few"), "a job left");
        picks += tick.picks;
    }
    let walking = (0..u32::try_from(INDEXES).expect("few"))
        .filter(|&n| {
            matches!(ks.idx_phase(NsId(n), IndexId(n + 1)), Some(AttachState::Building(_)))
        })
        .count();
    assert_eq!(walking, INDEXES, "VACUOUS: a store's walk never began");
    assert_eq!(picks, TICKS, "the pick's count is the ticks");
}

/// A tick's `parked` and `active` are read after its slices (ADR-0227 D16):
/// a park between ticks and one in the tick's slice each count in that tick's
/// `parked`, a walk that ends in its slice leaves `active`, and the next tick
/// counts neither again. A mark parks index 1's walk of database 0 between
/// ticks; in the next tick index 2's walk of database 1 parks at a document
/// past the match cap, and index 3's walk of database 2 ends.
#[test]
fn a_ticks_parks_and_owed_walks_are_counted_after_its_slices() {
    let mut ks = Keyspace::new(
        StoreConfig { doc_max_path_matches: 4, ..StoreConfig::default() },
        &inf_foundation::bounded::CapCensus::new(inf_foundation::CellId(0)).0,
    );
    for n in 0..4 {
        put_in(&mut ks, 0, format!("d{n}").as_bytes(), &format!(r#"{{"b":{n}}}"#));
    }
    put_in(&mut ks, 1, b"flood", r#"{"a":[1,2,3,4,5,6]}"#);
    put_in(&mut ks, 2, b"d0", r#"{"b":0}"#);
    declare_in(&mut ks, 0, 1, "$.b");
    ks.idx_backfill_tick(NOW, SLICE);
    assert!(matches!(phase(&ks, 1), AttachState::Building(_)), "VACUOUS: index 1 walks");
    assert!(mark(&mut ks, 1, 3), "VACUOUS: the walking index 1 parks by a mark");
    declare_in(&mut ks, 1, 2, "$.a[*]");
    declare_in(&mut ks, 2, 3, "$.b");
    let budget = BackfillBudget { max_docs: 1 << 20, max_steps: 1 << 20 };
    let tick = ks.idx_backfill_tick(NOW, budget);
    let flooded = ks.idx_phase(NsId(1), IndexId(2));
    assert!(matches!(flooded, Some(AttachState::Parked(_))), "VACUOUS: index 2 parks: {flooded:?}");
    let ended = ks.idx_phase(NsId(2), IndexId(3));
    assert_eq!(ended, Some(AttachState::Converged), "VACUOUS: index 3's walk ends");
    assert_eq!(tick.completed, 1, "VACUOUS: no walk ended in the tick");
    assert_eq!(tick.parked, 2, "the park between ticks and the park in the slice, one tick");
    assert_eq!(tick.active, 0, "a walk that parked or ended in its slice is counted owed");
    let next = ks.idx_backfill_tick(NOW, budget);
    assert_eq!((next.parked, next.active), (0, 0), "a park counted again in the next tick");
}

#[test]
fn the_turn_takes_the_kept_before_a_lower_id() {
    let mut ks = in_turn(4, &[1, 2], 1024);
    settle(&mut ks, &[1, 2], 64);
    assert!(mark(&mut ks, 1, 1), "index 1's kept bit cleared by its mark");
    for id in [1, 2] {
        let generation = ks.idx_registry().get_by_id(IndexId(id)).expect("declared").generation;
        ks.idx_set_catalog_state(IndexId(id), IndexState::Ready).expect("ready");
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
    let by_mark = AttachState::Parked(ParkedBy::Mark(CellId(2)));
    assert_eq!(phase(&ks, 1), by_mark, "a loss's park the mark replaces");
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
    let mut ks = Keyspace::new(
        StoreConfig::default(),
        &inf_foundation::bounded::CapCensus::new(inf_foundation::CellId(0)).0,
    );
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

// ---- the walk: D15's order, the budget and the position (ADR-0227 D15, D20) ----

/// The indexes' limits the walk rows lower: B, the caps and T at 512.
const LOWERED: MaintLimits = MaintLimits {
    insert_entries_max: 1_024,
    entries_max: 1_024,
    key_bytes_max: 8_192,
    ..MaintLimits::SHIPPED
};

/// A tick that ends only where the walk's units, or the walk, do.
const UNITS_ONLY: BackfillBudget = BackfillBudget { max_docs: 1 << 20, max_steps: 1 << 20 };

/// A tick of one document, and as many groups as it takes to meet one.
const ONE_DOC: BackfillBudget = BackfillBudget { max_docs: 1, max_steps: 1 << 20 };

const LATER: Nanos = Nanos(NOW.0 + 1_000_000_000);

/// `count` keys `<prefix><n>` whose home group in a table of `groups` groups
/// is `group`.
fn keys_in_group(prefix: &str, count: usize, groups: u64, group: u64) -> Vec<Vec<u8>> {
    let hasher = KeyHasher::default();
    (0u32..)
        .map(|n| format!("{prefix}{n}").into_bytes())
        .filter(|key| hasher.hash(key) & (groups - 1) == group)
        .take(count)
        .collect()
}

/// The store's home groups.
fn group_count(ks: &mut Keyspace) -> u64 {
    (ks.db_mut(0).index_capacity() / 16) as u64
}

/// A key of the colliding family `tag`: every member shares its full hash.
fn alias_key(tag: u64, member: u8) -> Vec<u8> {
    let mut out = COLLISION_KEY_PREFIX.to_vec();
    out.extend_from_slice(&tag.wrapping_mul(0x9E37_79B9_7F4A_7C15).to_le_bytes());
    out.extend_from_slice(&tag.to_le_bytes());
    out.extend_from_slice(&[member; 16]);
    out
}

/// `SET key x` in its bracket: a record no index holds.
fn put_string(ks: &mut Keyspace, key: &[u8]) {
    ks.idx_bracket_enter(NS).expect("the guard is free");
    let bracket = ks.idx_bracket_begin(NS, &[key], None).expect("admitted");
    ks.db_mut(0).set(key, b"x", SetOptions::default(), NOW).expect("set");
    ks.idx_bracket_commit(NS, bracket);
    ks.idx_bracket_exit(NS);
}

/// `key` expires a millisecond after `NOW`: dead at `LATER`.
fn expire_soon(ks: &mut Keyspace, key: &[u8]) {
    let at = Some(InternalDeadline::At(Nanos(NOW.0 + 1_000_000)));
    ks.idx_bracket_enter(NS).expect("the guard is free");
    let bracket = ks.idx_bracket_begin(NS, &[key], None).expect("admitted");
    assert!(ks.db_mut(0).expire(key, at, ExpireCond::Always, NOW), "a live key");
    ks.idx_bracket_commit(NS, bracket);
    ks.idx_bracket_exit(NS);
}

/// Ticks at `now` with `budget` until index 1 neither waits nor walks, at
/// most `ticks`; the ticks taken.
fn walk_out(ks: &mut Keyspace, budget: BackfillBudget, now: Nanos, ticks: usize) -> usize {
    for tick in 1..=ticks {
        ks.idx_backfill_tick(now, budget);
        if !matches!(phase(ks, 1), AttachState::Queued | AttachState::Building(_)) {
            return tick;
        }
    }
    ticks + 1
}

/// `rv4`: one document under two indexes, one of which cannot hold it by
/// the meter or by its match cap, built in either order. The hopeless index
/// parks alone: a neighbour that holds nothing is not counted, and the one
/// that fits converges (ADR-0227 D15, D16).
#[test]
fn the_hopeless_index_parks_alone() {
    // The meter's form passes B with no entry; the match form passes its cap.
    for (hopeless, max_matches) in [("$.x[*].zz", 4_096), ("$.m[*]", 512)] {
        for hopeless_id in [1, 2] {
            let cfg = StoreConfig { doc_max_path_matches: max_matches, ..StoreConfig::default() };
            let mut ks = Keyspace::new(
                cfg,
                &inf_foundation::bounded::CapCensus::new(inf_foundation::CellId(0)).0,
            );
            let json = format!(r#"{{"x":{},"m":{},"y":7}}"#, array(1_100, "0"), array(600, "1"));
            set_root(&mut ks, &parse(&json));
            ks.db_mut(0).maint_limits_for_test(LOWERED);
            for id in [1, 2] {
                declare(&mut ks, id, if id == hopeless_id { hopeless } else { "$.y" });
            }
            settle(&mut ks, &[1, 2], 16);
            let fits = 3 - hopeless_id;
            let red = "the build that fits parks at its neighbour's count";
            assert_eq!(
                phase(&ks, fits),
                AttachState::Converged,
                "{hopeless}, {hopeless_id}: {red}"
            );
            assert_eq!(phase(&ks, hopeless_id), parked_by_own_measure(), "{hopeless}: it parks");
            assert_eq!(
                entries(&ks, fits),
                rebuilt(&mut ks, "$.y"),
                "the one that fits holds the key"
            );
        }
    }
}

/// A match cap of 0 refuses a first match and no walk without one, on a
/// path of one value as on a wildcard: the two are read by different walks
/// and stop at one place.
#[test]
fn a_match_cap_of_zero_stops_at_the_first_match_of_either_walk() {
    let mut ks = in_turn(1, &[1, 2], 0);
    declare(&mut ks, 3, "$.absent");
    declare(&mut ks, 4, "$.absent[*]");
    settle(&mut ks, &[1, 2, 3, 4], 32);
    for id in [1, 2] {
        assert_eq!(phase(&ks, id), parked_by_own_measure(), "index {id}: a match past the cap");
    }
    for id in [3, 4] {
        assert_eq!(phase(&ks, id), AttachState::Converged, "index {id}: no match, no stop");
    }
}

/// The caps' form of a walk: a holder's sixty 8-byte keys and the walking
/// index's sixty pass a key-bytes cap of 800 together, so the walk parks and
/// the holder keeps the key.
#[test]
fn a_walk_sums_a_holders_key_bytes() {
    let mut ks = keyspace(&["$.a[*]".to_string()]);
    ks.db_mut(0).maint_limits_for_test(MaintLimits { key_bytes_max: 800, ..MaintLimits::SHIPPED });
    let json = format!(r#"{{"a":{},"b":{}}}"#, array(60, "0"), array(60, "1"));
    set_root(&mut ks, &parse(&json));
    declare(&mut ks, 2, "$.b[*]");
    settle(&mut ks, &[1, 2], 16);
    let red = "a counted index's key bytes left a walk's sum";
    assert_eq!(phase(&ks, 2), parked_by_own_measure(), "{red}");
    assert_eq!(phase(&ks, 1), AttachState::Converged, "the holder serves");
    assert_eq!(key_entries(&ks, 1), rebuilt(&mut ks, "$.a[*]"), "the holder keeps the key");
}

/// A building index pruned from a write and noted at its admit, the bracket
/// then lost by the test-support drop: the loss parks the noted build too
/// (D13's lost set), owing the cell's restart, and restarted by the tick, it
/// walks again and parks at that document, which the converged one and it
/// cannot hold together. The holder's replica read `Ready`, so its rebuild is
/// asked; the test's restart stands in for it.
#[test]
fn a_lost_bracket_s_noted_build_walks_again_and_parks_at_its_document() {
    let mut ks = building_beside_holder();
    set_root(&mut ks, &parse(&format!(r#"{{"h":[0],"x":{}}}"#, array(600, "1"))));
    let grown = parse(&format!(r#"{{"h":{},"x":{}}}"#, array(600, "0"), array(600, "1")));
    let document = CanonicalDoc::validate(&grown).expect("canonical fixture");
    let mutation =
        PathMutation { program: compile(b"$.h").expect("compiles"), class: WriteClass::Keeps };
    ks.idx_bracket_enter(NS).expect("the guard is free");
    let bracket = ks.idx_bracket_begin(NS, &[KEY], Some(&mutation)).expect("admitted");
    let replaced = ks.db_mut(0).json_replace(KEY, &document, NOW).expect("the holder admits it");
    assert!(replaced, "the document is live");
    std::mem::forget(bracket);
    ks.idx_bracket_exit(NS);
    let red = "the pruned building index converged over an unseen loss";
    assert_eq!(phase(&ks, 2), AttachState::Parked(ParkedBy::Stop(StopCause::Loss)), "{red}");
    let owed = ks.idx_rebuild_request(NS, IndexId(2));
    assert_eq!(owed, Some(inf_store::RebuildRequest::Restart), "the walk owes the restart");
    ks.idx_restart(NS, IndexId(1));
    settle(&mut ks, &[1, 2], 64);
    assert_eq!(phase(&ks, 1), AttachState::Converged, "the holder walks again first");
    assert_eq!(phase(&ks, 2), parked_by_own_measure(), "the build parks at that document");
}

/// The last document a walk meets is expired, and past the building index's
/// match cap, or past the hook's removal meter under a lowered start: its
/// reap's hook parks the walk, and the walk never ends `Ready` (ADR-0227 D20
/// rule 3, D15).
#[test]
fn a_walk_its_reap_parked_is_never_published() {
    for by_meter in [true, false] {
        let doc_max_path_matches = if by_meter { 1_024 } else { 4 };
        let mut ks = Keyspace::new(
            StoreConfig { doc_max_path_matches, ..StoreConfig::default() },
            &inf_foundation::bounded::CapCensus::new(inf_foundation::CellId(0)).0,
        );
        set_root(&mut ks, &parse(r#"{"a":[0,1,2,3,4,5,6,7]}"#));
        expire_soon(&mut ks, KEY);
        if by_meter {
            let lowered = MaintLimits { removal_entries_max: 4, ..MaintLimits::SHIPPED };
            ks.db_mut(0).maint_limits_for_test(lowered);
        }
        declare(&mut ks, 1, "$.a[*]");
        let stats = ks.idx_backfill_tick(LATER, BackfillBudget::default());
        assert_eq!(stats.reaped, 1, "VACUOUS: the document is reaped");
        let red = "the reap's hook parks the walk";
        assert_eq!(phase(&ks, 1), parked_by_own_measure(), "{red} (by the meter: {by_meter})");
        let state = ks.idx_registry().cell_state(IndexId(1));
        assert_ne!(state, Some(IndexState::Ready), "a parked index published `Ready`");
    }
}

/// `count` documents `<prefix><n>` = `{"v":[<elements>]}`.
fn put_docs(ks: &mut Keyspace, prefix: &str, count: usize, elements: &str) {
    for n in 0..count {
        put(ks, format!("{prefix}{n}").as_bytes(), &format!(r#"{{"v":[{elements}]}}"#));
    }
}

/// Three documents each past a tick's units (200 entries of 21 units, a
/// budget of 4,096), and a fourth expired: a tick walks one or reaps one,
/// whose hook offers the building index its 200 entries, and spends under its
/// budget and one unit's (ADR-0227 D20 rule 1).
#[test]
fn a_tick_spends_its_units_and_one_more() {
    let mut ks = Keyspace::new(
        StoreConfig::default(),
        &inf_foundation::bounded::CapCensus::new(inf_foundation::CellId(0)).0,
    );
    let elements = (0..200).map(|n| n.to_string()).collect::<Vec<_>>().join(",");
    put_docs(&mut ks, "d", 4, &elements);
    expire_soon(&mut ks, b"d3");
    declare(&mut ks, 1, "$.v[*]");
    ks.db_mut(0)
        .maint_limits_for_test(MaintLimits { walk_tick_units: 4_096, ..MaintLimits::SHIPPED });
    let mut reaped = 0;
    for tick in 0..4 {
        let stats = ks.idx_backfill_tick(LATER, UNITS_ONLY);
        let red = "a tick spent past its budget and one unit";
        assert_eq!(stats.docs_scanned + stats.reaped, 1, "tick {tick}: {red}: {stats:?}");
        // A unit is 200 entries of 21 units and its ≈ 200 charges.
        assert!(stats.cut && stats.charges < 4_096 + 4_500, "tick {tick}: {red}: {stats:?}");
        reaped += stats.reaped;
    }
    assert_eq!(reaped, 1, "VACUOUS: the expired document is reaped in its own tick");
    assert!(walk_out(&mut ks, UNITS_ONLY, LATER, 2) <= 1, "the groups after the last unit");
    assert_eq!(ks.idx_backfill_info().walk_ticks_cut, 4, "idx_walk_ticks_cut counts the four");
}

/// 64 documents of 4,096 numbers, index 2 converged over them, every one
/// expired before index 1's walk: each reap's hook removes index 2's entries
/// and offers index 1 its own, none in its tree. Every entry offered weighs,
/// found or not (ADR-0227 D20 rule 1), so a tick of 2²² reaps at most 24
/// (2²² / (4,096 × 2 × 22)); weighing the found alone, 45.
#[test]
fn a_reap_weighs_the_entries_it_offers() {
    let mut ks = Keyspace::new(
        StoreConfig::default(),
        &inf_foundation::bounded::CapCensus::new(inf_foundation::CellId(0)).0,
    );
    let elements = (0..4_096).map(|n| n.to_string()).collect::<Vec<_>>().join(",");
    put_docs(&mut ks, "d", 64, &elements);
    declare(&mut ks, 2, "$.v[*]");
    for _ in 0..4 {
        ks.idx_backfill_tick(NOW, UNITS_ONLY);
    }
    assert_eq!(phase(&ks, 2), AttachState::Converged, "VACUOUS: index 2 holds the documents");
    for n in 0..64 {
        expire_soon(&mut ks, format!("d{n}").as_bytes());
    }
    declare(&mut ks, 1, "$.v[*]");
    let removes = ks.idx_counters(NS, IndexId(2)).expect("attached").maint_removes;
    let stats = ks.idx_backfill_tick(LATER, UNITS_ONLY);
    let reaped = stats.reaped;
    assert!(reaped <= 24, "{reaped} expired such reaped in one tick: {stats:?}");
    assert!(stats.cut && reaped >= 1, "VACUOUS: the units ended a tick of reaps: {stats:?}");
    let removed = ks.idx_counters(NS, IndexId(2)).expect("attached").maint_removes - removes;
    assert!(removed >= 4_096, "VACUOUS: the reaps found index 2's entries: {removed}");
    assert_eq!(stats.entries_inserted, 0, "VACUOUS: index 1's tree holds none of them");
}

/// 64 documents of 4,096 numbers under `$.v[*]`: each entry offered weighs
/// 21 units, so a tick of 2²² walks at most 47 (2²² / (4,096 × 22)).
#[test]
fn a_tick_weighs_the_entries_it_offers() {
    let mut ks = Keyspace::new(
        StoreConfig::default(),
        &inf_foundation::bounded::CapCensus::new(inf_foundation::CellId(0)).0,
    );
    let elements = (0..4_096).map(|n| n.to_string()).collect::<Vec<_>>().join(",");
    put_docs(&mut ks, "d", 64, &elements);
    declare(&mut ks, 1, "$.v[*]");
    let stats: BackfillTickStats = ks.idx_backfill_tick(NOW, UNITS_ONLY);
    assert!(stats.docs_scanned <= 47, "64 documents of 4,096 numbers in one tick: {stats:?}");
    assert!(stats.cut, "the units ended it");
    assert!(walk_out(&mut ks, UNITS_ONLY, NOW, 4) <= 2, "the walk ends in two more ticks");
}

/// 64 documents, one walked, then all rewritten to 4,096 copies of one
/// number under the build: the 63 ahead offer what their writes put in the
/// tree. Each is weighed, found and inserts nothing: ≤ 47 a tick.
#[test]
fn a_tick_weighs_an_entry_its_tree_holds() {
    let mut ks = Keyspace::new(
        StoreConfig::default(),
        &inf_foundation::bounded::CapCensus::new(inf_foundation::CellId(0)).0,
    );
    put_docs(&mut ks, "d", 64, "");
    declare(&mut ks, 1, "$.v[*]");
    assert_eq!(ks.idx_backfill_tick(NOW, ONE_DOC).docs_scanned, 1, "VACUOUS: a tick of one");
    put_docs(&mut ks, "d", 64, &vec!["7"; 4_096].join(","));
    let stats = ks.idx_backfill_tick(NOW, UNITS_ONLY);
    let red = "63 documents the tree already holds in one tick";
    assert!(stats.docs_scanned <= 47, "{red}: {stats:?}");
    assert_eq!(stats.entries_inserted, 0, "VACUOUS: the writes put every entry in the tree");
}

/// A group of three documents each past a tick's units, the table doubled
/// between ticks: the position is a hash, so the walk goes on where it was
/// and ends in at most four ticks (ADR-0227 D20 rule 2).
#[test]
fn a_group_past_the_budget_ends() {
    let mut ks = Keyspace::new(
        StoreConfig::default(),
        &inf_foundation::bounded::CapCensus::new(inf_foundation::CellId(0)).0,
    );
    let groups = group_count(&mut ks);
    // The cursor's last group: the walk ends in the tick of its last unit.
    let elements = (0..200).map(|n| n.to_string()).collect::<Vec<_>>().join(",");
    for key in keys_in_group("g", 3, groups, groups - 1) {
        put(&mut ks, &key, &format!(r#"{{"v":[{elements}]}}"#));
    }
    declare(&mut ks, 1, "$.v[*]");
    ks.db_mut(0)
        .maint_limits_for_test(MaintLimits { walk_tick_units: 4_096, ..MaintLimits::SHIPPED });
    assert_eq!(ks.idx_backfill_tick(NOW, UNITS_ONLY).docs_scanned, 1, "VACUOUS: one a tick");
    for n in 0..120 {
        put_string(&mut ks, format!("s{n}").as_bytes());
    }
    assert!(group_count(&mut ks) > groups, "VACUOUS: the table doubled");
    let ticks = 1 + walk_out(&mut ks, UNITS_ONLY, NOW, 16);
    assert!(ticks <= 4, "a group past the budget never ends: {ticks} ticks");
    assert_eq!(phase(&ks, 1), AttachState::Converged);
}

/// `{"a":[n],"b":n}` under each key of `keys`, in that order; the oracle's
/// documents.
fn put_numbered(ks: &mut Keyspace, keys: &[Vec<u8>]) -> Vec<(Vec<u8>, i64)> {
    let docs: Vec<(Vec<u8>, i64)> =
        keys.iter().enumerate().map(|(n, key)| (key.clone(), n as i64)).collect();
    for (key, n) in &docs {
        put(ks, key, &format!(r#"{{"a":[{n}],"b":{n}}}"#));
    }
    docs
}

/// Two documents of one group, a tick of one document: the walk resumes past
/// the first's hash, whichever lies in the earlier slot, and converges whole.
#[test]
fn a_tick_ended_inside_a_group_resumes_by_hash() {
    for reversed in [false, true] {
        let mut ks = Keyspace::new(
            StoreConfig::default(),
            &inf_foundation::bounded::CapCensus::new(inf_foundation::CellId(0)).0,
        );
        let groups = group_count(&mut ks);
        let mut keys = keys_in_group("u", 2, groups, 3);
        if reversed {
            keys.reverse();
        }
        let docs = put_numbered(&mut ks, &keys);
        declare(&mut ks, 1, "$.a[*]");
        walk_out(&mut ks, ONE_DOC, NOW, 32);
        assert_eq!(phase(&ks, 1), AttachState::Converged);
        assert_eq!(
            entries(&ks, 1),
            expected(&docs),
            "reversed {reversed}: the converged tree lacks a key"
        );
    }
}

/// Two keys of one hash (`collision-oracle`), a tick of one document, then a
/// `RENAME` of the first onto a third of the hash: the two are one unit,
/// passed whole, and the walk converges with both (ADR-0227 D20 rule 2).
#[test]
fn two_keys_of_a_hash_pass_as_one_unit() {
    let mut ks = Keyspace::new(
        StoreConfig::default(),
        &inf_foundation::bounded::CapCensus::new(inf_foundation::CellId(0)).0,
    );
    let (a, b, c) = (alias_key(7, 1), alias_key(7, 2), alias_key(7, 3));
    let docs = put_numbered(&mut ks, &[a.clone(), b.clone()]);
    declare(&mut ks, 1, "$.a[*]");
    let first = ks.idx_backfill_tick(NOW, ONE_DOC);
    assert!(first.docs_scanned >= 1, "VACUOUS: the walk met the unit: {first:?}");
    ks.idx_bracket_enter(NS).expect("the guard is free");
    let bracket = ks.idx_bracket_begin(NS, &[&a[..], &c[..]], None).expect("admitted");
    assert_eq!(ks.db_mut(0).rename(&a, &c, NOW), Ok(true), "the rename");
    ks.idx_bracket_commit(NS, bracket);
    ks.idx_bracket_exit(NS);
    walk_out(&mut ks, ONE_DOC, NOW, 32);
    assert_eq!(phase(&ks, 1), AttachState::Converged);
    assert_eq!(entries(&ks, 1), expected(&docs), "the converged tree lacks a key");
}

/// The same two, one expired, in either order: the reap ends no unit, so the
/// live one is walked whatever the order.
#[test]
fn a_unit_whose_member_is_reaped_walks_its_live_one() {
    for expired in [1, 2] {
        let mut ks = Keyspace::new(
            StoreConfig::default(),
            &inf_foundation::bounded::CapCensus::new(inf_foundation::CellId(0)).0,
        );
        let (a, b) = (alias_key(9, 1), alias_key(9, 2));
        let docs = put_numbered(&mut ks, &[a.clone(), b.clone()]);
        let (dead, live) = if expired == 1 { (&a, &docs[1]) } else { (&b, &docs[0]) };
        expire_soon(&mut ks, dead);
        declare(&mut ks, 1, "$.a[*]");
        walk_out(&mut ks, ONE_DOC, LATER, 32);
        assert_eq!(phase(&ks, 1), AttachState::Converged);
        let want = expected(std::slice::from_ref(live));
        assert_eq!(entries(&ks, 1), want, "expired {expired}: the converged tree lacks a key");
    }
}

/// A table grown to 256 groups, a walk cut inside group 128, then `FLUSHALL`
/// and keys written in all 8 groups of the fresh table: the position is
/// read masked, and the walk converges over what the writes made.
#[test]
fn a_flush_under_a_walk_masks_its_position() {
    let mut ks = Keyspace::new(
        StoreConfig::default(),
        &inf_foundation::bounded::CapCensus::new(inf_foundation::CellId(0)).0,
    );
    for n in 0..2_000 {
        put_string(&mut ks, format!("s{n}").as_bytes());
    }
    let big = group_count(&mut ks);
    assert!(big >= 256, "VACUOUS: the table grew to {big} groups");
    put_numbered(&mut ks, &keys_in_group("w", 2, big, big / 2));
    declare(&mut ks, 1, "$.a[*]");
    let cut = ks.idx_backfill_tick(NOW, ONE_DOC);
    assert_eq!(cut.docs_scanned, 1, "VACUOUS: the walk is cut inside the group");
    ks.flush_all(NOW);
    let small = group_count(&mut ks);
    assert!(small <= 8, "VACUOUS: the flush's table is smaller");
    let keys: Vec<Vec<u8>> = (0..small).flat_map(|g| keys_in_group("f", 2, small, g)).collect();
    let docs = put_numbered(&mut ks, &keys);
    walk_out(&mut ks, ONE_DOC, NOW, 64);
    assert_eq!(phase(&ks, 1), AttachState::Converged, "index past the table");
    assert_eq!(entries(&ks, 1), expected(&docs), "the walk's tree is the writes'");
}

// ---- the kept: counted at step 4 and in a walk, struck (ADR-0227 D18) ------

/// B and the caps lowered, the tick's units at B: 1,100 numbers pass what
/// one index can hold.
const KEPT_LOWERED: MaintLimits = MaintLimits { walk_tick_units: 1_024, ..LOWERED };

/// How a served index is left waiting, kept.
#[derive(Copy, Clone, Debug)]
enum Waits {
    /// A `REBUILD`: queued.
    Rebuilt,
    /// Its commit's trip: the sweep vetoes it.
    Swept,
    /// A hook's `Over`: the hook vetoes it.
    Over,
}

/// `JSON.SET key $ json` under the commit's trip: the sweep vetoes every
/// participating index (ADR-0227 D12), and the write stands.
fn put_tripped(ks: &mut Keyspace, key: &[u8], json: &str) {
    use inf_foundation::fault::{self, FaultSpec};
    use inf_store::fault::IDX_APPLY_TRIP;
    fault::arm(IDX_APPLY_TRIP, FaultSpec::Always);
    put(ks, key, json);
    fault::disarm(IDX_APPLY_TRIP);
}

/// Index 1 on `$.x[*]` served over `d`'s 1,100 numbers, left waiting by
/// `how`, kept; then B lowered.
fn kept_waiting(how: Waits) -> Keyspace {
    let mut ks = keyspace(&["$.x[*]".to_string()]);
    put(&mut ks, b"d", &format!(r#"{{"x":{}}}"#, array(1_100, "0")));
    match how {
        Waits::Rebuilt => {
            ks.idx_set_catalog_state(IndexId(1), IndexState::Ready).expect("edge");
            ks.idx_rebuild(IndexId(1), 3).expect("a ready index rebuilds");
        }
        Waits::Swept => put_tripped(&mut ks, b"t", r#"{"x":[1]}"#),
        Waits::Over => vetoed_by_an_over(&mut ks),
    }
    ks.db_mut(0).maint_limits_for_test(KEPT_LOWERED);
    ks
}

/// Nine members of a colliding family hold index 1's rows; the gate evicts
/// the tenth, volatile, in a bracket over `t`: its hook walks the group past
/// its bound, `Over`, and vetoes the converged index (ADR-0227 D9).
fn vetoed_by_an_over(ks: &mut Keyspace) {
    for member in b'b'..=b'j' {
        put(ks, &alias_key(25, member), r#"{"x":[0]}"#);
    }
    put_volatile(ks, &alias_key(25, b'a'), r#"{"x":[9]}"#);
    ks.idx_bracket_enter(NS).expect("the guard is free");
    let bracket = ks.idx_bracket_begin(NS, &[b"t"], None).expect("admitted");
    gate_evicts_volatile(ks);
    ks.idx_bracket_commit(NS, bracket);
    ks.idx_bracket_exit(NS);
    assert_eq!(ks.idx_counters_total().alias_walk_over, 1, "VACUOUS: the hook's walk is Over");
}

fn flood() -> Result<(), OpError> {
    Err(OpError::IndexMaintenance(IdxMaintRefusal::EntryFlood))
}

/// 1,100 numbers under `$.x[*]`: past B for index 1 alone.
fn past_b() -> String {
    format!(r#"{{"x":{}}}"#, array(1_100, "1"))
}

/// Rows 13 and 15 (ADR-0227 D18): a served index left waiting, rebuilt or
/// swept by its commit's trip, keeps its bit, so step 4 counts it: a write it
/// cannot hold is refused though no holder stands. Admitted, its walk would
/// park at it.
#[test]
fn a_write_the_waiting_kept_cannot_hold_is_refused() {
    for (how, red) in [
        (Waits::Rebuilt, "a served index parked by an accepted write, after a `REBUILD`"),
        (Waits::Swept, "a swept served index's write was admitted"),
    ] {
        let mut ks = kept_waiting(how);
        let waits = phase(&ks, 1);
        let left = matches!(waits, AttachState::Queued | AttachState::Vetoed(_));
        assert!(left, "VACUOUS: {how:?} leaves it {waits:?}");
        assert_eq!(set_all(&mut ks, &[(b"u", past_b())]), flood(), "{red}");
        let small = r#"{"x":[1]}"#.to_string();
        assert_eq!(set_all(&mut ks, &[(b"u", small)]), Ok(()), "{how:?}: a write it holds");
    }
}

/// Row 15 (ADR-0227 D12, D18): an `Over` is no measure of a served index's
/// own, so the hook's `Over` leaves it vetoed and kept: step 4 counts it, and
/// a write it cannot hold is refused though no holder stands.
#[test]
fn an_over_vetoed_served_index_keeps_its_bit() {
    let mut ks = kept_waiting(Waits::Over);
    assert!(matches!(phase(&ks, 1), AttachState::Vetoed(_)), "VACUOUS: the hook's Over vetoes it");
    let red = "an Over-vetoed served index's write was admitted";
    assert_eq!(set_all(&mut ks, &[(b"u", past_b())]), flood(), "{red}");
    let small = r#"{"x":[1]}"#.to_string();
    assert_eq!(set_all(&mut ks, &[(b"u", small)]), Ok(()), "a write it holds");
}

/// Index 1 swept, waiting and kept over `d`'s 1,100 numbers in the walk's
/// first group, B lowered; index 2 on `$.y[*]` declared and ticked one
/// document: its walk meets `d` first, which index 1 cannot hold under B,
/// and strikes index 1 (ADR-0227 D18). With `parks`, a document `p` index 2
/// cannot hold waits in a later group. The key `d` and the first tick's
/// charges.
fn struck_by_a_walk(parks: bool) -> (Keyspace, Vec<u8>, u64) {
    let mut ks = keyspace(&["$.x[*]".to_string()]);
    let groups = group_count(&mut ks);
    let d = keys_in_group("d", 1, groups, 0).remove(0);
    let doc = format!(r#"{{"x":{},"y":{}}}"#, array(1_100, "0"), array(600, "7"));
    put(&mut ks, &d, &doc);
    if parks {
        let p = keys_in_group("p", 1, groups, groups / 2).remove(0);
        put(&mut ks, &p, &format!(r#"{{"y":{}}}"#, array(1_100, "1")));
    }
    let t = keys_in_group("t", 1, groups, groups - 1).remove(0);
    put_tripped(&mut ks, &t, r#"{"x":[1]}"#);
    assert!(
        matches!(phase(&ks, 1), AttachState::Vetoed(_)),
        "VACUOUS: the trip sweeps the served index"
    );
    ks.db_mut(0).maint_limits_for_test(KEPT_LOWERED);
    declare(&mut ks, 2, "$.y[*]");
    let first = ks.idx_backfill_tick(NOW, ONE_DOC);
    assert_eq!(first.docs_scanned, 1, "VACUOUS: the walk meets `d` first");
    let walks = matches!(phase(&ks, 2), AttachState::Building(_));
    assert!(walks, "the other index's walk parked at the kept one's stop");
    (ks, d, first.charges)
}

fn kept_struck(ks: &Keyspace, id: u32) -> u64 {
    ks.idx_counters(NS, IndexId(id)).expect("attached").kept_struck
}

/// Rows 16 and 17 (ADR-0227 D18): a walk that meets a document a kept index
/// cannot hold strikes it, its slice ending with the document unpassed and
/// charged once; the next slice walks it again without the struck one. Until
/// the walk ends the struck one is counted at step 4; at its end it loses its
/// bit, and the walking index converges with the document's entries.
#[test]
fn a_walk_strikes_the_kept_it_cannot_hold_and_walks_the_document_again() {
    let (mut ks, d, first) = struck_by_a_walk(false);
    let red = "a write the struck one cannot hold was admitted before its walk ended";
    assert_eq!(set_all(&mut ks, &[(b"u", past_b())]), flood(), "{red}");
    assert!(first <= 1_280, "a slice charged 2 × B for a document: {first}");
    let docs = ks.idx_backfill_tick(NOW, ONE_DOC).docs_scanned;
    assert_eq!(docs, 1, "VACUOUS: the document in two slices");
    settle(&mut ks, &[2], 16);
    assert_eq!(phase(&ks, 2), AttachState::Converged, "the other index's walk parked");
    let at = PkRef::from_key_hash(KeyHasher::default().hash(&d)).to_raw();
    let held = entries(&ks, 2).iter().any(|(_, entry)| *entry == at);
    assert!(held, "the walk converged without the struck document");
    assert_eq!(kept_struck(&ks, 1), 1, "VACUOUS: the walk's end took the struck bit");
    assert!(ks.idx_backfill_info().walk_ticks_cut >= 1, "VACUOUS: the strike spent the tick");
    assert_eq!(set_all(&mut ks, &[(b"u", past_b())]), Ok(()), "the bit outlived its walk");
}

/// Rows 17 and 17b (ADR-0227 D18): a walk that strikes and then parks takes
/// no bit, so the struck one is still counted; a later walk of the same
/// index, over documents both hold, ends and takes none either.
#[test]
fn a_parked_walk_leaves_its_strike_and_a_later_walk_takes_none() {
    let (mut ks, d, _) = struck_by_a_walk(true);
    settle(&mut ks, &[2], 16);
    assert_eq!(phase(&ks, 2), parked_by_own_measure(), "VACUOUS: the walk parks at `p`");
    let red = "a write the struck one cannot hold was admitted: its walk parked";
    assert_eq!(set_all(&mut ks, &[(b"u", past_b())]), flood(), "{red}");
    let groups = group_count(&mut ks);
    let p = keys_in_group("p", 1, groups, groups / 2).remove(0);
    assert_eq!(del_keys(&mut ks, &[&d, &p]), Ok(()), "a `DEL` measures no kept index");
    ks.idx_set_catalog_state(IndexId(2), IndexState::Ready).expect("edge");
    ks.idx_rebuild(IndexId(2), 5).expect("a ready index rebuilds");
    settle(&mut ks, &[2], 16);
    assert_eq!(phase(&ks, 2), AttachState::Converged, "VACUOUS: the later walk ends");
    assert_eq!(kept_struck(&ks, 1), 0, "a struck bit taken by a later walk");
}

/// Row 17b (ADR-0227 D18): where a walk parks its mask goes and no bit does,
/// so a later walk of the same index, over the document the struck one
/// cannot hold, strikes it again and at its end takes the bit.
#[test]
fn a_later_walk_strikes_again_where_a_parked_walk_struck() {
    let (mut ks, _, _) = struck_by_a_walk(true);
    settle(&mut ks, &[2], 16);
    assert_eq!(phase(&ks, 2), parked_by_own_measure(), "VACUOUS: the walk parks at `p`");
    assert_eq!(kept_struck(&ks, 1), 0, "a parked walk took the struck bit");
    let groups = group_count(&mut ks);
    let p = keys_in_group("p", 1, groups, groups / 2).remove(0);
    assert_eq!(del_keys(&mut ks, &[&p]), Ok(()), "a `DEL` measures no kept index");
    ks.idx_set_catalog_state(IndexId(2), IndexState::Ready).expect("edge");
    ks.idx_rebuild(IndexId(2), 5).expect("a ready index rebuilds");
    settle(&mut ks, &[2], 16);
    assert_eq!(phase(&ks, 2), AttachState::Converged, "VACUOUS: the later walk ends");
    let red = "a later walk passed the document a parked walk's strike named";
    assert_eq!(kept_struck(&ks, 1), 1, "{red}: no bit taken");
    assert_eq!(set_all(&mut ks, &[(b"u", past_b())]), Ok(()), "{red}: the bit kept");
}

/// Row 35 (ADR-0227 D21 rule 1, D18): a mark parks the struck copy and takes
/// its bit; the walk that struck it then ends and counts no bit.
#[test]
fn a_mark_takes_a_struck_bit_and_the_walk_counts_none() {
    let (mut ks, _, _) = struck_by_a_walk(false);
    assert!(mark(&mut ks, 1, 2), "VACUOUS: the mark parks the struck copy");
    settle(&mut ks, &[2], 16);
    assert_eq!(phase(&ks, 2), AttachState::Converged, "VACUOUS: the walk ends");
    assert_eq!(kept_struck(&ks, 1), 0, "`idx_kept_struck` 1 for a bit a mark cleared");
}

/// Row 16 (ADR-0227 D18): two kept indexes that one document cannot hold
/// together, each rebuilt. The walking one is measured before the other
/// kept, so it converges and strikes the other: of two, the one whose walk
/// ends first stays, and the other's own walk parks at the document.
#[test]
fn a_kept_walker_is_measured_before_the_kept_it_strikes() {
    let mut ks = keyspace(&["$.x[*]".to_string(), "$.y[*]".to_string()]);
    put(&mut ks, b"d", &format!(r#"{{"x":{},"y":{}}}"#, array(600, "0"), array(600, "1")));
    for id in [1, 2] {
        ks.idx_set_catalog_state(IndexId(id), IndexState::Ready).expect("edge");
        ks.idx_rebuild(IndexId(id), u64::from(10 + id)).expect("a ready index rebuilds");
    }
    ks.db_mut(0).maint_limits_for_test(KEPT_LOWERED);
    settle(&mut ks, &[1, 2], 32);
    let red = "the kept walker parked: measured after the kept it struck";
    assert_eq!(phase(&ks, 1), AttachState::Converged, "{red}");
    assert_eq!(phase(&ks, 2), parked_by_own_measure(), "the struck one's own walk parks");
    assert_eq!(kept_struck(&ks, 2), 1, "VACUOUS: the walk struck the other kept one");
}

/// Row 14 (ADR-0227 D18): a kept builder has no part in a removal. Its own
/// key's stop at step 1, a spent removal meter or a cap's sum over one key,
/// notes it: one key's `DEL` stands, the holder whole, and the build parks.
#[test]
fn a_kept_builders_own_key_stop_refuses_no_del() {
    let meter = MaintLimits { removal_entries_max: 100, ..MaintLimits::SHIPPED };
    let cap = MaintLimits { entries_max: 300, ..MaintLimits::SHIPPED };
    for (form, lowered) in [("meter", meter), ("cap", cap)] {
        let mut ks = kept_building_beside_holder();
        put(&mut ks, KEY, &format!(r#"{{"h":[0],"x":{}}}"#, array(600, "1")));
        ks.db_mut(0).maint_limits_for_test(lowered);
        let red = "one key's `DEL` refused, or the holder degraded";
        let own = "`DEL a` refused: the stop is its own key's";
        assert_eq!(del(&mut ks), Ok(true), "{form}: {red}; {own}");
        assert!(degraded(&ks, 1).is_empty(), "{form}: {red}");
        assert_eq!(phase(&ks, 2), parked_by_own_measure(), "{form}: the noted kept build parks");
    }
}

/// Row 14 (ADR-0227 D18): a kept builder's stop on a cap's sum over two keys
/// is the bracket's, as a holder's would be: their `DEL` is refused, and the
/// build walks on.
#[test]
fn a_kept_builders_sum_over_two_keys_refuses_their_del() {
    let mut ks = kept_building_beside_holder();
    for key in [&b"a"[..], b"b"] {
        put(&mut ks, key, &format!(r#"{{"h":[0],"x":{}}}"#, array(200, "1")));
    }
    let cap = MaintLimits { entries_max: 300, ..MaintLimits::SHIPPED };
    ks.db_mut(0).maint_limits_for_test(cap);
    let red = "`DEL a b` admitted where a holder refuses it";
    assert_eq!(del_keys(&mut ks, &[b"a", b"b"]), Err(IdxMaintRefusal::EntryFlood), "{red}");
    assert!(matches!(phase(&ks, 2), AttachState::Building(_)), "the refused `DEL` parked it");
}

/// I24 (ADR-0227 D12, D18): a kept builder an `Over` parked is never noted
/// and keeps its bit, so step 4 counts it: in its bracket and after, a write
/// it cannot hold is refused.
#[test]
fn step_4_counts_an_over_parked_kept_builder() {
    let mut ks = hook_over_beside_a_move(true);
    ks.db_mut(0).maint_limits_for_test(KEPT_LOWERED);
    let idoc = parse(&past_b());
    let document = CanonicalDoc::validate(&idoc).expect("canonical fixture");
    ks.idx_bracket_enter(NS).expect("the guard is free");
    let bracket = ks.idx_bracket_begin(NS, &[b"s", b"k9"], None).expect("admitted");
    gate_evicts_volatile(&mut ks);
    let answer = ks.db_mut(0).json_set(b"k9", &document, Default::default(), NOW).map(|_| ());
    ks.idx_bracket_commit(NS, bracket);
    ks.idx_bracket_exit(NS);
    assert_eq!(ks.idx_counters_total().alias_walk_over, 1, "VACUOUS: the hook's walk is Over");
    let over = AttachState::Parked(ParkedBy::Stop(StopCause::Over));
    assert_eq!(phase(&ks, 2), over, "VACUOUS: the hook's park");
    let red = "a write the Over-parked kept builder cannot hold was admitted";
    assert_eq!(answer, flood(), "{red}, in its bracket");
    assert_eq!(set_all(&mut ks, &[(b"k9", past_b())]), flood(), "{red}, after it");
}

/// Index `id` on `path` in database `db`, declared: queued until a tick.
fn declare_in(ks: &mut Keyspace, db: u32, id: u32, path: &str) {
    ks.idx_create(IndexSpec {
        id: IndexId(id),
        generation: u64::from(id),
        ns: NsId(db),
        name: format!("idx-{id}").into_bytes(),
        program: compile(path.as_bytes()).expect("path compiles").as_bytes().to_vec(),
        key_type: IndexKeyType::I64,
        state: IndexState::Declared,
    })
    .expect("declare");
}

/// Index `id` on `path` in database `db`, declared over its empty store and
/// walked by one tick: converged before any write.
fn declare_converged(ks: &mut Keyspace, db: u32, id: u32, path: &str) {
    declare_in(ks, db, id, path);
    ks.idx_backfill_tick(NOW, UNITS_ONLY);
    let phase = ks.idx_phase(NsId(db), IndexId(id)).expect("attached");
    assert_eq!(phase, AttachState::Converged, "VACUOUS: the index holds every write");
}

/// `count` documents of 64 numbers in database `db`, each expiring a
/// millisecond after `NOW`.
fn put_expiring(ks: &mut Keyspace, db: u32, count: usize) {
    put_expiring_by(ks, db, count, |_| 1);
}

/// `count` documents of 64 numbers in database `db`, the `n`-th expiring
/// `after_ms(n)` milliseconds after `NOW`.
fn put_expiring_by(ks: &mut Keyspace, db: u32, count: usize, after_ms: impl Fn(u64) -> u64) {
    let elements = (0..64).map(|n| n.to_string()).collect::<Vec<_>>().join(",");
    for n in 0..count {
        let after_ns = after_ms(n as u64) * 1_000_000;
        let at = Some(InternalDeadline::At(Nanos(NOW.0 + after_ns)));
        let key = format!("e{n}").into_bytes();
        put_in(ks, db, &key, &format!(r#"{{"v":[{elements}]}}"#));
        ks.idx_bracket_enter(NsId(db)).expect("the guard is free");
        let bracket = ks.idx_bracket_begin(NsId(db), &[&key], None).expect("admitted");
        let applied = store_mut(ks, db).expire(&key, at, ExpireCond::Always, NOW);
        assert!(applied, "a live key");
        ks.idx_bracket_commit(NsId(db), bracket);
        ks.idx_bracket_exit(NsId(db));
    }
}

/// One death's charges under `$.v[*]`: a tick's run over one expired
/// document of [`put_expiring`]'s shape, in a store of its own.
fn one_death_charges() -> u64 {
    let mut ks = Keyspace::new(
        StoreConfig::default(),
        &inf_foundation::bounded::CapCensus::new(inf_foundation::CellId(0)).0,
    );
    declare_converged(&mut ks, 0, 1, "$.v[*]");
    put_expiring(&mut ks, 0, 1);
    let mut run = ks.death_run();
    let stats = ks.expire_tick(LATER, ExpiryBudget::UNBOUNDED, &mut run);
    assert_eq!(stats.reaped + stats.swept, 1, "VACUOUS: the document died");
    assert!(run.spent() > 64, "VACUOUS: its hook walked its 64 numbers: {}", run.spent());
    run.spent()
}

/// Deaths each half a run's budget (ADR-0227 D15): the gate's run stops at
/// its second, and answers `-OOM`; a MAINTAIN tick's run reaps two, and the
/// next tick goes on. Both cuts are counted.
#[test]
fn a_run_of_deaths_stops_at_its_budget() {
    let charges = one_death_charges();
    let mut ks = Keyspace::new(
        StoreConfig::default(),
        &inf_foundation::bounded::CapCensus::new(inf_foundation::CellId(0)).0,
    );
    declare_converged(&mut ks, 0, 1, "$.v[*]");
    put_expiring(&mut ks, 0, 600);
    ks.death_run_for_test(2 * charges);
    let pressure = |limit_bytes, policy| PressureConfig { limit_bytes, policy, samples: 5 };
    ks.set_pressure(pressure(1, EvictionPolicy::AllKeysRandom));
    let before = ks.db_mut(0).len();
    assert!(ks.free_for_write(NOW).is_err(), "a gate its run cut answers -OOM");
    let deaths = before - ks.db_mut(0).len();
    assert!(deaths <= 2, "{deaths} deaths under a half budget");
    assert_eq!(deaths, 2, "VACUOUS: the gate evicts until its run is spent");
    assert_eq!(ks.death_runs_cut(), 1, "idx_death_runs_cut counts the gate's run");
    ks.set_pressure(pressure(0, EvictionPolicy::NoEviction));
    let mut run = ks.death_run();
    let stats = ks.expire_tick(LATER, ExpiryBudget::UNBOUNDED, &mut run);
    let deaths = stats.reaped + stats.swept;
    assert!(deaths <= 2, "{deaths} deaths under a half budget in a tick");
    assert!(run.spent() < 2 * 2 * charges, "a run spends under twice its budget");
    ks.death_run_end(run);
    assert_eq!(ks.death_runs_cut(), 2, "idx_death_runs_cut counts the tick's run");
    let mut run = ks.death_run();
    let next = ks.expire_tick(LATER, ExpiryBudget::UNBOUNDED, &mut run);
    assert_eq!(next.reaped + next.swept, 2, "the next tick goes on");
}

/// A run spent on its last needed death stopped nothing early, so it is not
/// counted cut (ADR-0227 D15's gate that stops early): a gate one death takes
/// under its limit, at one death's charges, counts none, and one still over
/// its limit counts one; a tick at two deaths' charges over two expired
/// documents counts none, and over three, one left, counts one.
#[test]
fn a_run_spent_on_its_last_needed_death_is_not_cut() {
    let charges = one_death_charges();
    for (exact, cut) in [(true, 0), (false, 1)] {
        let mut ks = Keyspace::new(
            StoreConfig::default(),
            &inf_foundation::bounded::CapCensus::new(inf_foundation::CellId(0)).0,
        );
        declare_converged(&mut ks, 0, 1, "$.v[*]");
        put_expiring(&mut ks, 0, 4);
        ks.death_run_for_test(charges);
        let limit_bytes = if exact { ks.pool_used_bytes() - 1 } else { 1 };
        let policy = EvictionPolicy::AllKeysRandom;
        ks.set_pressure(PressureConfig { limit_bytes, policy, samples: 5 });
        let before = ks.db_mut(0).len();
        let answer = ks.free_for_write(NOW);
        assert_eq!(before - ks.db_mut(0).len(), 1, "VACUOUS: one death spends the gate's run");
        assert_eq!(answer.is_ok(), exact, "VACUOUS: the gate's limit after its death");
        assert_eq!(ks.death_runs_cut(), cut, "a gate's run cut where its limit is passed");
    }
    for (expiring, cut) in [(2, 0), (3, 1)] {
        let mut ks = Keyspace::new(
            StoreConfig::default(),
            &inf_foundation::bounded::CapCensus::new(inf_foundation::CellId(0)).0,
        );
        declare_converged(&mut ks, 0, 1, "$.v[*]");
        put_expiring(&mut ks, 0, expiring);
        ks.death_run_for_test(2 * charges);
        let mut run = ks.death_run();
        let stats = ks.expire_tick(LATER, ExpiryBudget::UNBOUNDED, &mut run);
        assert_eq!(stats.reaped, 2, "VACUOUS: two deaths, {expiring} expiring");
        assert!(run.is_spent(), "VACUOUS: the second death spends the tick's run");
        ks.death_run_end(run);
        assert_eq!(ks.death_runs_cut(), cut, "a tick's run cut where {expiring} were expiring");
    }
}

/// Eviction is work left only where a policy evicts (ADR-0227 D15): a tick's
/// run spent on its last due death, expiry caught up, over the node's low
/// watermark under `noeviction`, or a namespace's own under a `noeviction`
/// namespace, stopped nothing early, so it is not counted cut. The evicting
/// twin of each over the same pool, a live key left, counts one.
#[test]
fn a_run_over_a_watermark_no_policy_evicts_toward_is_not_cut() {
    let charges = one_death_charges();
    let census = inf_foundation::bounded::CapCensus::new(CellId(0)).0;
    for (node, evicting, cut) in
        [(true, false, 0), (true, true, 1), (false, false, 0), (false, true, 1)]
    {
        let mut ks = Keyspace::new(
            StoreConfig::default(),
            &inf_foundation::bounded::CapCensus::new(inf_foundation::CellId(0)).0,
        );
        let db = if node { 0 } else { FIRST_NAMED_NS_ID };
        let policy =
            if evicting { EvictionPolicy::AllKeysRandom } else { EvictionPolicy::NoEviction };
        if !node {
            let spec = NsSpec {
                id: NsId(db),
                name: b"cache".to_vec(),
                mode: NsMode::Memory,
                fsync: None,
                policy: Some(policy),
                maxmemory: Some(1),
                tier: None,
                path_entries_max: None,
            };
            ks.ns_create(spec, &census).expect("a named store");
        }
        declare_converged(&mut ks, db, 1, "$.v[*]");
        put_expiring(&mut ks, db, 2);
        put_in(&mut ks, db, b"live", r#"{"v":[1]}"#);
        ks.death_run_for_test(2 * charges);
        let limit_bytes = if node { 1 } else { 0 };
        let node_policy = if node { policy } else { EvictionPolicy::NoEviction };
        ks.set_pressure(PressureConfig { limit_bytes, policy: node_policy, samples: 5 });
        let mut run = ks.death_run();
        let stats = ks.expire_tick(LATER, ExpiryBudget::UNBOUNDED, &mut run);
        assert_eq!(stats.reaped, 2, "VACUOUS: two deaths");
        assert!(run.is_spent(), "VACUOUS: the second death spends the tick's run");
        ks.evict_tick(LATER, EvictBudget::default(), &mut TrimAllowance::tick(), &mut run);
        ks.death_run_end(run);
        let at = if node { "the node" } else { "a namespace" };
        let red = format!("a run cut over {at}'s watermark, evicting {evicting}");
        assert_eq!(ks.death_runs_cut(), cut, "{red}");
    }
}

/// A run is cut only where a loop it stopped had a candidate left (ADR-0227
/// D15): over a watermark under `volatile-lru` with no volatile key left, the
/// tick's run spent on its last due death and a gate's spent on its one
/// volatile key's stopped nothing early, so neither is counted cut. Each
/// `allkeys-lru` twin over the same keys, one key left, counts one.
#[test]
fn a_run_over_a_watermark_with_no_candidate_left_is_not_cut() {
    let charges = one_death_charges();
    let census = inf_foundation::bounded::CapCensus::new(CellId(0)).0;
    let elements = (0..64).map(|n| n.to_string()).collect::<Vec<_>>().join(",");
    let live = format!(r#"{{"v":[{elements}]}}"#);
    for (node, volatile) in [(true, true), (true, false), (false, true), (false, false)] {
        let mut ks = Keyspace::new(
            StoreConfig::default(),
            &inf_foundation::bounded::CapCensus::new(inf_foundation::CellId(0)).0,
        );
        let db = if node { 0 } else { FIRST_NAMED_NS_ID };
        let policy =
            if volatile { EvictionPolicy::VolatileLru } else { EvictionPolicy::AllKeysLru };
        if !node {
            let spec = NsSpec {
                id: NsId(db),
                name: b"cache".to_vec(),
                mode: NsMode::Memory,
                fsync: None,
                policy: Some(policy),
                maxmemory: Some(1),
                tier: None,
                path_entries_max: None,
            };
            ks.ns_create(spec, &census).expect("a named store");
        }
        declare_converged(&mut ks, db, 1, "$.v[*]");
        put_expiring(&mut ks, db, 2);
        put_in(&mut ks, db, b"live", &live);
        ks.death_run_for_test(2 * charges);
        let limit_bytes = if node { 1 } else { 0 };
        let node_policy = if node { policy } else { EvictionPolicy::NoEviction };
        ks.set_pressure(PressureConfig { limit_bytes, policy: node_policy, samples: 5 });
        let mut run = ks.death_run();
        let stats = ks.expire_tick(LATER, ExpiryBudget::UNBOUNDED, &mut run);
        assert_eq!(stats.reaped, 2, "VACUOUS: two deaths");
        assert!(run.is_spent(), "VACUOUS: the second death spends the tick's run");
        let budget = EvictBudget::default();
        ks.evict_tick(LATER, budget, &mut TrimAllowance::tick(), &mut run);
        ks.death_run_end(run);
        let at = if node { "the node" } else { "a namespace" };
        let red = format!("a tick's run cut over {at}'s watermark under {policy:?}");
        assert_eq!(ks.death_runs_cut(), u64::from(!volatile), "{red}");
    }
    for volatile in [true, false] {
        let mut ks = Keyspace::new(
            StoreConfig::default(),
            &inf_foundation::bounded::CapCensus::new(inf_foundation::CellId(0)).0,
        );
        declare_converged(&mut ks, 0, 1, "$.v[*]");
        put_expiring(&mut ks, 0, 1);
        put_in(&mut ks, 0, b"live", &live);
        ks.death_run_for_test(charges);
        let policy =
            if volatile { EvictionPolicy::VolatileLru } else { EvictionPolicy::AllKeysLru };
        ks.set_pressure(PressureConfig { limit_bytes: 1, policy, samples: 5 });
        assert!(ks.free_for_write(NOW).is_err(), "VACUOUS: the gate stays over its limit");
        assert_eq!(ks.db_mut(0).len(), 1, "VACUOUS: one death spends the gate's run");
        let red = format!("a gate's run cut with no victim left under {policy:?}");
        assert_eq!(ks.death_runs_cut(), u64::from(!volatile), "{red}");
    }
}

/// The wheel reads the run at a slot's end too (ADR-0227 D15): one document a
/// millisecond, each slot's one fire is its last, and the slot whose fire
/// spent the run cuts the tick, so a tick at two deaths' charges reaps two and
/// the next goes on. A slot answered drained would let the tick fire every due
/// slot on its spent run.
#[test]
fn a_slot_whose_last_fire_spent_the_run_cuts_the_tick() {
    let charges = one_death_charges();
    let mut ks = Keyspace::new(
        StoreConfig::default(),
        &inf_foundation::bounded::CapCensus::new(inf_foundation::CellId(0)).0,
    );
    declare_converged(&mut ks, 0, 1, "$.v[*]");
    put_expiring_by(&mut ks, 0, 6, |n| n + 1);
    ks.death_run_for_test(2 * charges);
    let mut run = ks.death_run();
    let stats = ks.expire_tick(LATER, ExpiryBudget::UNBOUNDED, &mut run);
    assert_eq!(stats.swept, 0, "VACUOUS: the wheel holds every deadline");
    assert!(stats.reaped <= 2, "{} deaths, one a slot, under two deaths' charges", stats.reaped);
    assert_eq!(stats.reaped, 2, "VACUOUS: the run is spent at its second death");
    ks.death_run_end(run);
    let mut run = ks.death_run();
    let next = ks.expire_tick(LATER, ExpiryBudget::UNBOUNDED, &mut run);
    assert_eq!(next.reaped, 2, "the next tick goes on");
}

/// An eviction window reaps the expired records it meets, then evicts its
/// victim, and the run is read before each (ADR-0227 D15): a gate at two
/// deaths' charges makes two deaths, both reaps, and no victim dies after the
/// reap that spent its run. Two expired documents in the window spend it at
/// the list's end, before the victim; six spend it inside the list. A sampled
/// policy given more samples than live documents walks the whole table, so
/// the window meets every expired one.
#[test]
fn a_reap_in_the_eviction_window_that_spends_the_run_is_its_last_death() {
    let charges = one_death_charges();
    for expired in [2, 6] {
        let mut ks = Keyspace::new(
            StoreConfig::default(),
            &inf_foundation::bounded::CapCensus::new(inf_foundation::CellId(0)).0,
        );
        declare_converged(&mut ks, 0, 1, "$.v[*]");
        put_expiring(&mut ks, 0, expired);
        let live: Vec<Vec<u8>> = (0..4).map(|n| format!("l{n}").into_bytes()).collect();
        for key in &live {
            put_in(&mut ks, 0, key, r#"{"v":[1,2]}"#);
        }
        ks.death_run_for_test(2 * charges);
        let policy = EvictionPolicy::AllKeysLfu;
        ks.set_pressure(PressureConfig { limit_bytes: 1, policy, samples: 5 });
        let before = ks.db_mut(0).len();
        assert!(ks.free_for_write(LATER).is_err(), "a gate its run cut answers -OOM");
        let deaths = before - ks.db_mut(0).len();
        assert!(deaths <= 2, "{deaths} deaths under two deaths' charges, {expired} expired");
        let held = live.iter().filter(|key| ks.db_mut(0).exists(key, LATER)).count();
        assert_eq!(held, live.len(), "a victim died after a reap spent the run ({expired})");
        assert_eq!(deaths, 2, "VACUOUS: the window's reaps spent the run ({expired})");
    }
}

/// One run a tick across two databases, the wheel, the sweep and eviction
/// (ADR-0227 D15): a wheel of four nodes leaves most deadlines to the sweep,
/// and the tick's eviction gets what its expiry left, nothing.
#[test]
fn a_run_of_deaths_is_one_budget_a_tick() {
    let charges = one_death_charges();
    let wheel_nodes_max = WheelNodesMax::new(4).expect("under the width bound");
    let mut ks = Keyspace::new(
        StoreConfig { wheel_nodes_max, ..StoreConfig::default() },
        &inf_foundation::bounded::CapCensus::new(inf_foundation::CellId(0)).0,
    );
    for db in 0..2 {
        declare_converged(&mut ks, db, db + 1, "$.v[*]");
        put_expiring(&mut ks, db, 40);
    }
    ks.death_run_for_test(2 * charges);
    let pressure =
        PressureConfig { limit_bytes: 1, policy: EvictionPolicy::AllKeysRandom, samples: 5 };
    ks.set_pressure(pressure);
    let mut run = ks.death_run();
    ks.expire_tick(LATER, ExpiryBudget::UNBOUNDED, &mut run);
    let evicted =
        ks.evict_tick(LATER, EvictBudget::default(), &mut TrimAllowance::tick(), &mut run);
    assert!(run.spent() < 2 * 2 * charges, "a budget a loop: 2 × 2²² exceeded");
    assert_eq!(evicted.evicted, 0, "the eviction got what the expiry left");
    ks.death_run_end(run);
    let mut swept = 0;
    for _ in 0..200 {
        let mut run = ks.death_run();
        swept += ks.expire_tick(LATER, ExpiryBudget::UNBOUNDED, &mut run).swept;
        ks.death_run_end(run);
    }
    assert!(swept > 0, "VACUOUS: the sweep reaped under a run");
    assert_eq!(ks.db_mut(1).len() + ks.db_mut(0).len(), 0, "every run went on");
}

/// Two copies of one generation on two cells, each its own keyspace: cell
/// A's walk parks by its own measure (a key-bytes cap of 800 the holder's
/// sixty keys and its sixty pass together), its bit clear, so its tick's step
/// (4) reports the stop mark `(slot, generation)`. Cell B, whose walk would
/// converge, reads the mark at step (1) before its pick: its copy parks by
/// the mark, never walks, unkept, and stays parked (ADR-0227 D21 rules 1 to
/// 3, and its falsifier 14). A third copy that has read `Ready` is
/// spared, never read against the board. Planted, the stop reports nothing
/// and B converges (`inf_canary_ddl_stop_reports_nothing`, falsifier 14's
/// control).
#[test]
fn a_stop_mark_parks_every_copy_of_its_generation_that_never_read_ready() {
    let json = format!(r#"{{"a":{},"b":{}}}"#, array(60, "0"), array(60, "1"));
    let cell = |capped: bool| {
        let mut ks = keyspace(&["$.a[*]".to_string()]);
        if capped {
            let limits = MaintLimits { key_bytes_max: 800, ..MaintLimits::SHIPPED };
            ks.db_mut(0).maint_limits_for_test(limits);
        }
        set_root(&mut ks, &parse(&json));
        declare(&mut ks, 2, "$.b[*]");
        ks
    };
    let mut a = cell(true);
    settle(&mut a, &[1, 2], 16);
    assert_eq!(phase(&a, 2), parked_by_own_measure(), "VACUOUS: cell A's walk did not stop");
    let ranks = a.idx_slot_ranks();
    let marks: Vec<(usize, u64)> = a.idx_stop_reports(&ranks).collect();
    let slot = ranks.slot(IndexId(2)).expect("a slot");
    let board = |s: usize, generation: u64| marks.contains(&(s, generation)).then_some(CellId(0));
    let mut b = cell(false);
    b.idx_marks_read(&b.idx_slot_ranks(), board);
    settle(&mut b, &[1, 2], 16);
    let by_mark = AttachState::Parked(ParkedBy::Mark(CellId(0)));
    assert_eq!(phase(&b, 2), by_mark, "every copy that never read Ready is parked by the mark");
    assert_eq!(entries(&b, 2), BTreeSet::new(), "the parked copy never walked");
    assert_eq!(b.idx_counters_total().stop_parked, 1);
    assert_eq!(marks, [(slot, 2)], "a copy that stopped on its own marks its generation");
    assert!(
        b.idx_stop_reports(&b.idx_slot_ranks()).next().is_none(),
        "a mark's park marks nothing"
    );
    let mut served = cell(false);
    settle(&mut served, &[1, 2], 16);
    served.idx_set_catalog_state(IndexId(2), IndexState::Ready).expect("the flip");
    // The bit is read before the board: a copy that has read `Ready` costs
    // no board read, every pass, in the steady state.
    let board_reads = std::cell::Cell::new(0u32);
    let counted = |s: usize, generation: u64| {
        board_reads.set(board_reads.get() + u32::from(s == slot));
        board(s, generation)
    };
    for _ in 0..3 {
        served.idx_marks_read(&served.idx_slot_ranks(), counted);
    }
    assert_eq!(phase(&served, 2), AttachState::Converged, "a copy that read Ready is spared");
    assert_eq!(board_reads.get(), 0, "a copy that read Ready is never read against the board");
    let stale = |s: usize, generation: u64| (s == slot && generation == 1).then_some(CellId(0));
    let mut other = cell(false);
    other.idx_marks_read(&other.idx_slot_ranks(), stale);
    settle(&mut other, &[1, 2], 16);
    assert_eq!(phase(&other, 2), AttachState::Converged, "a mark of another generation: nothing");
}

/// The word waits for the log (ADR-0227 D21 rule 5, I17): a walk that ends
/// while the cell's last staged seq is past its watermark reports no word
/// until the watermark reaches the walk's end, and the gauge counts it. A
/// cell that has staged nothing waits nothing. Planted, the word is reported
/// before the sync (`inf_canary_ddl_word_before_sync`; D18's residue 2, rule 6).
#[test]
fn a_converged_copys_word_waits_for_its_log_through_the_walks_end() {
    let mut ks = keyspace(&["$.a[*]".to_string()]);
    set_root(&mut ks, &parse(r#"{"a":[1],"b":[2]}"#));
    ks.idx_note_log(IdxLog { staged: 40, durable: 31 });
    declare(&mut ks, 2, "$.b[*]");
    settle(&mut ks, &[1, 2], 16);
    assert_eq!(phase(&ks, 2), AttachState::Converged, "VACUOUS: the walk did not converge");
    let ranks = ks.idx_slot_ranks();
    let slot = ranks.slot(IndexId(2)).expect("a slot");
    let reported = |ks: &Keyspace| ks.idx_ready_reports(&ranks).any(|(s, _)| s == slot);
    assert!(!reported(&ks), "no word before the log is durable through the walk's end");
    assert_eq!(ks.idx_words_waiting_log(), 1);
    ks.idx_note_log(IdxLog { staged: 44, durable: 39 });
    assert!(!reported(&ks), "a sync short of the walk's end publishes nothing");
    ks.idx_note_log(IdxLog { staged: 44, durable: 40 });
    assert!(reported(&ks), "the word once the log covers the walk's end");
    assert_eq!(ks.idx_words_waiting_log(), 0);
}

/// A degrade of a converged copy (ADR-0216 D6): its word leaves the board at
/// the veto, and it asks the node-wide rebuild a loss on a `Ready` replica
/// asks, counted once. Planted, it asks nothing and the vetoed copy waits for
/// an operator (`inf_canary_ddl_degrade_asks_nothing`), or it keeps its word
/// (`inf_canary_ddl_word_kept_on_veto`).
#[test]
fn a_degrade_of_a_converged_copy_asks_the_rebuild_and_withdraws_its_word() {
    let mut ks = in_turn(4, &[1], 1024);
    settle(&mut ks, &[1], 64);
    assert_eq!(phase(&ks, 1), AttachState::Converged, "VACUOUS: the walk converges");
    let ranks = ks.idx_slot_ranks();
    let slot = ranks.slot(IndexId(1)).expect("a slot");
    let word = |ks: &Keyspace| ks.idx_ready_reports(&ranks).any(|(s, _)| s == slot);
    assert!(word(&ks), "VACUOUS: the converged copy's word stands");
    put_tripped(&mut ks, b"t", r#"{"a":[9],"b":9}"#);
    assert!(
        matches!(phase(&ks, 1), AttachState::Vetoed(_)),
        "VACUOUS: the trip vetoes the converged copy"
    );
    assert!(!word(&ks), "the word leaves the board at the veto");
    let asked = ks.idx_rebuild_request(NS, IndexId(1));
    let red = "a degrade of a converged tree asks the rebuild";
    assert_eq!(asked, Some(inf_store::RebuildRequest::Asked), "{red}");
    assert_eq!(ks.idx_counters_total().rebuild_requests, 1, "asked once");
}

/// A stop mark's park (ADR-0227 D21 rules 1, 3; D18): it takes the copy's
/// *kept* and drops its request, an asked rebuild (a degrade's) and a
/// restart owed (a loss's) alike, so no parked copy walks again before a
/// `REBUILD`. Planted, the park keeps *kept*
/// (`inf_canary_ddl_fan_keeps_kept`), the asked rebuild
/// (`inf_canary_ddl_fan_keeps_asked`) or the restart
/// (`inf_canary_ddl_fan_keeps_restart`).
#[test]
fn a_mark_takes_kept_and_every_request_of_the_copy_it_parks() {
    use inf_store::RebuildRequest;
    let request = |ks: &Keyspace| ks.idx_rebuild_request(NS, IndexId(1));
    let mut ks = in_turn(4, &[1], 1024);
    settle(&mut ks, &[1], 64);
    put_tripped(&mut ks, b"t", r#"{"a":[9],"b":9}"#);
    assert_eq!(request(&ks), Some(RebuildRequest::Asked), "VACUOUS: the degrade asks");
    assert_eq!(ks.idx_kept(NS, IndexId(1)), Some(true), "VACUOUS: the swept copy is kept");
    assert!(mark(&mut ks, 1, 2));
    assert_eq!(phase(&ks, 1), AttachState::Parked(ParkedBy::Mark(CellId(2))));
    assert_eq!(ks.idx_kept(NS, IndexId(1)), Some(false), "the mark's park takes kept");
    assert_eq!(request(&ks), Some(RebuildRequest::None), "the mark drops the asked rebuild");
    let mut ks = in_turn(4, &[1], 1024);
    ks.idx_backfill_tick(NOW, SLICE);
    lose(&mut ks, b"d0");
    assert_eq!(request(&ks), Some(RebuildRequest::Restart), "VACUOUS: the loss owes the restart");
    assert!(mark(&mut ks, 1, 2));
    assert_eq!(request(&ks), Some(RebuildRequest::None), "the mark drops the restart owed");
    ks.idx_backfill_tick(NOW, SLICE);
    let by_mark = AttachState::Parked(ParkedBy::Mark(CellId(2)));
    assert_eq!(phase(&ks, 1), by_mark, "a copy the mark parked walks again");
}

/// A copy that has read `Ready` stops alone (ADR-0227 D21 rule 2; OD-A1-4
/// (c)): a `REBUILD`'s apply leaves its bit, and the rebuilt walk's stop on its
/// own measure reports no mark. Planted, the apply clears the bit
/// (`inf_canary_ddl_rebuild_clears_served`), or the reporter ignores it
/// (`inf_canary_ddl_reporter_ignores_bit`).
#[test]
fn a_copy_that_read_ready_stops_alone_and_marks_nothing() {
    let json = format!(r#"{{"a":{},"b":{}}}"#, array(60, "0"), array(60, "1"));
    let mut ks = keyspace(&["$.a[*]".to_string()]);
    set_root(&mut ks, &parse(&json));
    declare(&mut ks, 2, "$.b[*]");
    settle(&mut ks, &[1, 2], 16);
    assert_eq!(phase(&ks, 2), AttachState::Converged, "VACUOUS: the first walk converges");
    ks.idx_set_catalog_state(IndexId(2), IndexState::Ready).expect("the flip");
    ks.idx_rebuild(IndexId(2), 3).expect("a ready index rebuilds");
    let served = ks.idx_registry().served(IndexId(2));
    assert_eq!(served, Some(true), "a REBUILD's apply leaves the bit");
    let limits = MaintLimits { key_bytes_max: 800, ..MaintLimits::SHIPPED };
    ks.db_mut(0).maint_limits_for_test(limits);
    settle(&mut ks, &[1, 2], 16);
    assert_eq!(phase(&ks, 2), parked_by_own_measure(), "VACUOUS: the rebuilt walk stops");
    let marks = ks.idx_stop_reports(&ks.idx_slot_ranks()).count();
    assert_eq!(marks, 0, "a copy that has read Ready marks nothing");
    assert_eq!(ks.idx_stop_mark(NS, IndexId(2)), None, "LIST reads no mark");
}
