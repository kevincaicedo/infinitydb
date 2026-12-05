//! Index maintenance's work and its prune's premise (ADR-0219 D6, D15).
//!
//! A written key's post-image is evaluated under every live index of its
//! store on one meter of 2²² entries, a pruned index walked for its count,
//! and its entries are summed over those indexes against the bracket's caps:
//! so every state an index holds entries for can be removed again, and a
//! `DEL` or a rewrite is never refused. A state past either degrades the
//! indexes it was walked under, the write standing; a backfill that meets one
//! parks its own build.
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
use inf_doc::{CanonicalDoc, DocLimits, HEADER_LEN, JsonParser, TapeDoc};
use inf_foundation::CellId;
use inf_foundation::time::Nanos;
use inf_store::{
    AttachState, BackfillBudget, CellStore, IdxMaintRefusal, IndexId, IndexKeyBuf, IndexKeyType,
    IndexScalar, IndexSpec, IndexState, KeyHasher, Keyspace, NsId, OrderedCursor, ParkedBy,
    PathMutation, PkRef, StopCause, StoreConfig, WriteClass, index_key_encode,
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
    let document = CanonicalDoc::validate(idoc).expect("canonical fixture");
    let root = Some(("$", WriteClass::Keeps));
    bracketed(ks, root, |store| store.json_set(KEY, &document, Default::default(), NOW))
        .expect("a root write is never refused")
        .expect("set");
}

/// The path write `op` at `program`, its bracket given the command's `path`
/// and class, as the plane commits it. `false` when the op plans no edit.
/// The class is the one the plane's verb table gives the command that runs
/// `op`: a removal is `JSON.DEL`'s or `JSON.FORGET`'s, every other op keeps
/// what its path names. The plane's own property reads that table.
fn edit(ks: &mut Keyspace, path: &str, program: &str, op: &ApplyOp<'_>) -> bool {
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
        return false;
    };
    let Some(document) = outcome.document else { return false };
    let class = if matches!(op, ApplyOp::Del) { WriteClass::Removes } else { WriteClass::Keeps };
    let replaced =
        bracketed(ks, Some((path, class)), |store| store.json_replace(KEY, &document, NOW))
            .expect("the path write is admitted")
            .expect("replace");
    assert!(replaced, "the document is live");
    true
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

/// One element past it, the write stands and every index it was evaluated
/// under degrades: one meter a key, not one an evaluation.
#[test]
#[ignore = "each index evaluates a written key under a budget of its own, which nothing bounds; \
            red until a key's post-image spends one meter across its indexes"]
fn a_key_past_the_ceiling_degrades_the_indexes_it_was_walked_under() {
    let rows = [(INDEXES, ENTRIES_MAX / INDEXES + 1), (1, ENTRIES_MAX + 1), (INDEXES, ENTRIES_MAX)];
    for (indexes, zeros) in rows {
        let mut ks = star_indexes(indexes);
        set_root(&mut ks, &parse(&array(zeros, "0")));
        assert!(ks.db_mut(0).json_get(KEY, NOW).expect("a document").is_some(), "the write stands");
        let all: Vec<u32> = (1..=u32::try_from(indexes).expect("few indexes")).collect();
        assert_eq!(degraded(&ks, indexes), all, "{indexes} indexes over {zeros} elements");
        assert_eq!(del(&mut ks), Ok(true), "a removal is never refused");
    }
}

// ---- a pruned index counts --------------------------------------------------

/// Two subtrees grown by disjoint updates to just under the ceiling each: the
/// second update prunes the first's index, whose walk is counted, so the sum
/// is past the ceiling and the key stays deletable.
#[test]
#[ignore = "a pruned index is not evaluated, so disjoint updates grow a key's total past the \
            ceiling unseen; red until a pruned index is walked for its count"]
fn disjoint_updates_past_the_ceiling_together_degrade() {
    let mut ks = keyspace(&["$.a[*].zz".to_string(), "$.b[*].zz".to_string()]);
    set_root(&mut ks, &parse(r#"{"a":[],"b":[]}"#));
    let grown = fragment(&array(ENTRIES_MAX - 16, "0"));
    let op = ApplyOp::SetReplace { fragment: &grown };
    assert!(edit(&mut ks, "$.a", "$.a", &op));
    assert!(degraded(&ks, 2).is_empty(), "one subtree under the ceiling is maintained");
    assert!(edit(&mut ks, "$.b", "$.b", &op));
    assert_eq!(degraded(&ks, 2), [1, 2], "two are past it together");
    assert_eq!(del(&mut ks), Ok(true), "a removal is never refused");
}

/// Sixty-four indexes on absent root keys, each searching the whole root: the
/// member that takes the root to 2¹⁶ entries meets the ceiling exactly, the
/// next one passes it.
#[test]
#[ignore = "a create prunes every index of another member, so each member it adds lengthens their \
            searches unseen; red until a pruned index is walked for its count"]
fn creates_that_lengthen_pruned_searches_past_the_ceiling_degrade() {
    let paths: Vec<String> = (1..=INDEXES).map(|n| format!("$.q{n}")).collect();
    let mut ks = keyspace(&paths);
    let members: Vec<String> =
        (0..ENTRIES_MAX / INDEXES - 1).map(|n| format!(r#""m{n}":null"#)).collect();
    set_root(&mut ks, &parse(&format!("{{{}}}", members.join(","))));
    let null = fragment("null");
    let create = |ks: &mut Keyspace, name: &str| {
        let op = ApplyOp::SetMember { key: name.as_bytes(), fragment: &null };
        edit(ks, &format!("$.{name}"), "$", &op)
    };
    assert!(create(&mut ks, "last"));
    assert!(degraded(&ks, INDEXES).is_empty(), "64 searches of 2¹⁶ entries meet the ceiling");
    assert!(create(&mut ks, "past"));
    let all: Vec<u32> = (1..=u32::try_from(INDEXES).expect("few")).collect();
    assert_eq!(degraded(&ks, INDEXES), all, "64 of 2¹⁶ + 1 pass it");
    assert_eq!(del(&mut ks), Ok(true), "a removal is never refused");
}

/// `$.a[*]` and `$.b[*]`, each array grown by one append to the counts given.
fn appended(a: usize, b: usize) -> Keyspace {
    let mut ks = keyspace(&["$.a[*]".to_string(), "$.b[*]".to_string()]);
    set_root(&mut ks, &parse(r#"{"a":[0],"b":[0]}"#));
    for (path, count) in [("$.a", a), ("$.b", b)] {
        let zeros = fragment(&array(count - 1, "0"));
        assert!(edit(&mut ks, path, path, &ApplyOp::ArrAppend { elements: &zeros }));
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

/// 40,000 and 40,000 pass it: the append that crosses degrades both indexes,
/// and neither the key's `DEL` nor a root rewrite is refused.
#[test]
#[ignore = "the entry cap counts the participating indexes alone, so disjoint appends grow a key \
            past it and its DEL is refused; red until a pruned index's entries are counted"]
fn disjoint_appends_past_the_entry_cap_together_leave_the_key_deletable() {
    let mut ks = appended(40_000, 40_000);
    assert_eq!(del(&mut ks), Ok(true), "the key's DEL is refused");
    let mut ks = appended(40_000, 40_000);
    set_root(&mut ks, &parse("{}"));
    let ks = appended(40_000, 40_000);
    assert_eq!(degraded(&ks, 2), [1, 2], "the append past the cap degrades both");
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
