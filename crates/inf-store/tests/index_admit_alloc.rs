//! I4 of the pre-apply index contract (ADR-0139 D5, "No allocation after
//! publication"): once an admit's record is written, the commit-half's tree
//! ops draw only what the admit reserved, so they make no allocator call.
//!
//! The window opens when the publishing funnel returns and closes after the
//! commit-half's last tree op. The record write lies before it, and with it
//! A1.3's deviation (an arena-form old document's `free_ref`), which is no
//! tree op. The first row's trees own nothing before the bracket, so a
//! commit-half that drew without its reservation would grow a pool inside the
//! window; the admit's chunk count shows that the reservation engaged. The
//! control: an in-place stage's commit-half evaluates its post-image, and
//! `path::eval` allocates its match set there (ADR-0139 D10's deviation), so
//! the counter is live in this window. Counts are per thread.

#![cfg(feature = "doc")]

use inf_alloc::CountingAllocator;
use inf_doc::path::compile;
use inf_doc::{ApplyOp, CanonicalDoc, JsonParser, Number, ScalarPatch};
use inf_foundation::time::Nanos;
use inf_store::{
    BackfillBudget, IndexId, IndexKeyType, IndexSpec, IndexState, JsonSetOptions, Keyspace, NsId,
    StoreConfig,
};

#[global_allocator]
static ALLOC: CountingAllocator = CountingAllocator::new();

const NS: NsId = NsId(0);
const IDX_N: IndexId = IndexId(1);
const IDX_S: IndexId = IndexId(2);
const T0: Nanos = Nanos(1_000_000_000);
/// Entries a row's document holds in each index: past one leaf chunk's worth.
const ENTRIES: i64 = 600;

/// `$.n[*]` as `I64` (a `Fixed8` tree) and `$.s[*]` as `Utf8` (a `VarKey`
/// tree, whose suffixes draw heap blocks), on db 0, walked.
fn fixture() -> Keyspace {
    let mut ks = Keyspace::new(
        StoreConfig::default(),
        &inf_foundation::bounded::CapCensus::new(inf_foundation::CellId(0)).0,
    );
    for (id, path, key_type) in
        [(IDX_N, "$.n[*]", IndexKeyType::I64), (IDX_S, "$.s[*]", IndexKeyType::Utf8)]
    {
        ks.idx_create(IndexSpec {
            id,
            generation: u64::from(id.0),
            ns: NS,
            name: format!("idx-{}", id.0).into_bytes(),
            program: compile(path.as_bytes()).expect("valid path").as_bytes().to_vec(),
            key_type,
            state: IndexState::Declared,
        })
        .expect("declare");
    }
    ks.db_mut(0);
    for _ in 0..1_000 {
        if ks.idx_backfill_tick(T0, BackfillBudget::default()).active == 0 {
            return ks;
        }
    }
    panic!("a walk outlived its tick bound");
}

/// A document of `values` in both arrays, each string past a node's bytes.
fn doc(values: core::ops::Range<i64>) -> Vec<u8> {
    let numbers: Vec<String> = values.clone().map(|v| v.to_string()).collect();
    let strings: Vec<String> =
        values.map(|v| format!("\"s-{v:06}-a string past a node's bytes\"")).collect();
    let json = format!(r#"{{"n":[{}],"s":[{}]}}"#, numbers.join(","), strings.join(","));
    JsonParser::new().parse(json.as_bytes()).expect("valid test JSON")
}

fn json_set(store: &mut inf_store::StoreMut<'_>, key: &[u8], idoc: &[u8]) {
    let doc = CanonicalDoc::validate(idoc).expect("canonical fixture");
    store.json_set(key, &doc, JsonSetOptions::default(), T0).expect("admitted");
}

/// `body` in a bracket over `keys`, as the plane runs it: the allocator calls
/// this thread made from the body's return to the commit-half's end.
fn after_publication(
    ks: &mut Keyspace,
    keys: &[&[u8]],
    body: impl FnOnce(&mut inf_store::StoreMut<'_>),
) -> u64 {
    ks.idx_bracket_enter(NS).expect("the guard is free");
    let bracket = ks.idx_bracket_begin(NS, keys, None).expect("the pre-half admits");
    body(&mut ks.db_mut(0));
    let before = ALLOC.thread_allocations();
    ks.idx_bracket_commit(NS, bracket);
    let calls = ALLOC.thread_allocations() - before;
    ks.idx_bracket_exit(NS);
    calls
}

fn entries(ks: &Keyspace, id: IndexId) -> u64 {
    ks.idx_tree(NS, id).expect("attached").len()
}

#[test]
fn after_publication_the_trees_allocate_nothing() {
    let mut ks = fixture();
    let reserved = ks.idx_counters_total().reserve_chunks;
    let fresh = after_publication(&mut ks, &[b"doc"], |s| json_set(s, b"doc", &doc(0..ENTRIES)));
    assert_eq!(fresh, 0, "a new key's image: the commit-half called the allocator");
    let taken = ks.idx_counters_total().reserve_chunks - reserved;
    assert!(taken > 0, "VACUOUS: the admit took no chunk, so a draw outside it could not grow");
    let overwrite = doc(ENTRIES..2 * ENTRIES);
    let over = after_publication(&mut ks, &[b"doc"], |s| json_set(s, b"doc", &overwrite));
    assert_eq!(over, 0, "an image over a tape-form document: the commit-half called the allocator");
    let moved = after_publication(&mut ks, &[b"doc", b"moved"], |s| {
        assert_eq!(s.rename(b"doc", b"moved", T0), Ok(true), "the move publishes");
    });
    assert_eq!(moved, 0, "a move's image: the commit-half called the allocator");
    assert_eq!(ks.idx_backing().reserve_short, 0, "an owned draw found nothing");
    for id in [IDX_N, IDX_S] {
        assert_eq!(entries(&ks, id), ENTRIES as u64, "index {} holds the moved image", id.0);
    }
    assert_eq!(ks.idx_counters_total().degraded_trips, 0, "no index degraded");

    let first = compile(b"$.n[0]").expect("a path");
    let incr = ApplyOp::NumIncrBy(Number::I64(1));
    let control = after_publication(&mut ks, &[b"moved"], |s| {
        let patched = s.json_patch_scalar(b"moved", &first, &incr, T0);
        assert!(matches!(patched, Ok(Some(ScalarPatch::Number(_)))), "{patched:?}");
    });
    assert!(control > 0, "the control is live: an in-place stage's commit-half evaluates");
}

/// The planted admit tax's tally: the settles it ran, in its build; else none.
fn taxed(ks: &Keyspace) -> u64 {
    #[cfg(inf_canary_admit_tax)]
    return ks.idx_counters_total().admit_taxed;
    #[cfg(not(inf_canary_admit_tax))]
    {
        let _ = ks;
        0
    }
}

/// One indexed `JSON.SET` settles one admit, where the planted admit tax
/// (`inf_canary_admit_tax`) runs: its tally is the plant's reachability,
/// absent in every other build, and red under the plant, where it reads the
/// write. The admit count is the engagement.
#[test]
fn an_indexed_write_settles_its_admit_untaxed() {
    let mut ks = fixture();
    let (admits, taxed_before) = (ks.idx_counters_total().admit_calls, taxed(&ks));
    after_publication(&mut ks, &[b"doc"], |s| json_set(s, b"doc", &doc(0..1)));
    assert_eq!(ks.idx_counters_total().admit_calls, admits + 1, "VACUOUS: no admit settled");
    assert_eq!(taxed(&ks) - taxed_before, 0, "the planted admit tax ran in the settle");
}

/// The skip (ADR-0227 D5, I15): a one-entry write into a tree whose standing
/// chunk owns its need opens no reservation, so nothing is taken and the
/// close gives nothing back, and its commit half still calls no allocator.
/// The first write into the empty trees owns nothing and is held, tier 1:
/// the witness that the fit test reads what the tree owns. Planted, the skip
/// is taken without its fit test: the first write's draws find nothing owned.
#[test]
fn a_one_entry_write_into_a_standing_chunk_opens_no_share() {
    let mut ks = fixture();
    let before = ks.idx_counters_total();
    let first = after_publication(&mut ks, &[b"doc"], |s| json_set(s, b"doc", &doc(0..1)));
    assert_eq!(ks.idx_backing().reserve_short, 0, "the first write drew what it did not own");
    assert_eq!(first, 0, "the first write: the commit-half called the allocator");
    let held = ks.idx_counters_total();
    assert_eq!(held.reserve_skipped, before.reserve_skipped, "an empty tree owns nothing");
    assert!(held.reserve_chunks > before.reserve_chunks, "VACUOUS: the first write took no chunk");
    let second = after_publication(&mut ks, &[b"doc2"], |s| json_set(s, b"doc2", &doc(1..2)));
    assert_eq!(second, 0, "the skipped write: the commit-half called the allocator");
    let skipped = ks.idx_counters_total();
    assert_eq!(skipped.reserve_skipped, held.reserve_skipped + 2, "both trees skip");
    assert_eq!(skipped.reserve_chunks, held.reserve_chunks, "the skip takes nothing");
    assert_eq!(ks.idx_backing().reserve_short, 0, "a skipped draw found nothing owned");
    for id in [IDX_N, IDX_S] {
        assert_eq!(entries(&ks, id), 2, "index {} holds both writes", id.0);
        assert!(!ks.idx_tree(NS, id).expect("attached").holds_reservation(), "a share outlived");
    }
}
