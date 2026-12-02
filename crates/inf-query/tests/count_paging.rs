#![allow(
    clippy::disallowed_types,
    reason = "test target: std containers in test code, outside cell code (ADR-0163 D2)"
)]
#![allow(
    clippy::disallowed_methods,
    reason = "test target: each call starts its own entry meter, not cell code"
)]
//! The S09 COUNT(*) paging AC (plan AC 2): page counts sum to
//! scan-derived truth under mutation load, per-page work is bounded by
//! the scan budget (counters asserted), and resume is exact — mid-key
//! included. The pager under test is the production `RangePager`
//! driving a real `IndexTree`; the residual is the production VM; only
//! doc custody (the pk-ref table) is a test fixture, standing where
//! S11's store resolution will.

use std::collections::{HashMap, HashSet};

use inf_doc::path::EntryMeter;
use inf_doc::{JsonParser, TapeDoc, path};
use inf_query::access::{AccessStep, RangeEdge};
use inf_query::page::{PageError, PageOutcome, PageResume, RangePager};
use inf_query::partiql::{CatalogView, CompiledStatement, compile};
use proptest::prelude::*;

use inf_store::{
    AliasView, IndexId, IndexKeyBuf, IndexKeyType, IndexScalar, IndexSpec, IndexState, IndexTree,
    InstanceIssuer, NsId, PkRef, index_key_encode,
};

struct OneIndex {
    spec: IndexSpec,
}

impl CatalogView for OneIndex {
    fn resolve_ns(&self, name: &[u8]) -> Option<NsId> {
        (name == b"ns").then_some(NsId(1))
    }

    fn index_by_name(&self, ns: NsId, name: &[u8]) -> Option<&IndexSpec> {
        (ns == NsId(1) && name == self.spec.name.as_slice()).then_some(&self.spec)
    }

    fn indexes(&self, ns: NsId) -> impl Iterator<Item = &IndexSpec> {
        (ns == NsId(1)).then_some(&self.spec).into_iter()
    }

    fn catalog_epoch(&self) -> u64 {
        1
    }
}

fn catalog(path_text: &str, key_type: IndexKeyType) -> OneIndex {
    OneIndex {
        spec: IndexSpec {
            id: IndexId(1),
            generation: 1,
            ns: NsId(1),
            name: b"idx".to_vec(),
            program: path::compile(path_text.as_bytes()).expect("path").as_bytes().to_vec(),
            key_type,
            state: IndexState::Ready,
        },
    }
}

fn i64_key(v: i64) -> Vec<u8> {
    let mut buf = IndexKeyBuf::new();
    index_key_encode(IndexKeyType::I64, IndexScalar::I64(v), &mut buf).expect("encodes");
    buf.as_bytes().to_vec()
}

fn pk_ref(pk: u64) -> PkRef {
    PkRef::from_key_hash(pk)
}

/// A fixture document store: pk ref → (idoc bytes, live). The S04
/// maintenance contract keeps tree entries and docs in step; here the
/// test plays both roles.
struct Docs {
    docs: HashMap<u64, Vec<u8>>,
}

impl Docs {
    fn insert(&mut self, tree: &mut IndexTree, pk: u64, price: i64, flag: bool) {
        let json = format!("{{\"price\": {price}, \"flag\": {flag}}}");
        let bytes = JsonParser::new().parse(json.as_bytes()).expect("doc parses");
        self.docs.insert(pk, bytes);
        assert!(tree.insert(&i64_key(price), pk_ref(pk)).expect("tree capacity"));
    }

    fn remove(&mut self, tree: &mut IndexTree, pk: u64, price: i64) {
        assert!(self.docs.remove(&pk).is_some());
        // The fixture has no record table: no ref has an alias.
        let unaliased = AliasView::unaliased_for_tests(pk_ref(pk));
        assert!(tree.remove(&i64_key(price), pk_ref(pk), &unaliased));
    }
}

/// Drive one page: candidates from the pager, residual through the
/// production VM (the S11 shape), matches reported back.
fn run_page(
    tree: &IndexTree,
    docs: &Docs,
    compiled: &CompiledStatement,
    resume: Option<&PageResume>,
    scan_budget: u32,
    limit_remaining: Option<u32>,
    emitted: &mut Vec<u64>,
) -> PageOutcome {
    let AccessStep::IndexRange { lo, hi, .. } = &compiled.access.step else {
        panic!("count statements over a range compile to index ranges");
    };
    let mut pager =
        RangePager::new(lo, hi, resume, IndexKeyType::I64, scan_budget, limit_remaining)
            .expect("well-formed resume");
    while let Some((_, entry_ref)) = pager.next(tree) {
        let pk = entry_ref.to_raw();
        let doc = docs.docs.get(&pk).expect("fixture keeps docs and entries in step");
        let matched = match &compiled.vm {
            None => true,
            Some(vm) => {
                let tape = TapeDoc::from_bytes(doc).expect("valid idoc");
                let meter = &mut EntryMeter::new();
                vm.eval(tape.root(), 10_000, meter).expect("fuel suffices").verdict
            }
        };
        if matched {
            emitted.push(pk);
            pager.count_match();
        }
    }
    let outcome = pager.finish();
    assert!(outcome.scanned <= scan_budget, "a page never scans past its budget");
    outcome
}

/// COUNT over a multi-page range with a residual, mutating between
/// pages: stable documents count exactly once; scanned stays bounded;
/// the page sum equals the emitted set.
#[test]
fn count_pages_sum_to_truth_under_mutation() {
    let catalog = catalog("$.price", IndexKeyType::I64);
    let mut tree = IndexTree::for_tests(IndexKeyType::I64, InstanceIssuer::new().mint());
    let mut docs = Docs { docs: HashMap::new() };
    // Stable docs: prices 0..100, flag alternates — the residual keeps
    // the even pks. In-range stable matches: price in [10, 60) & flag.
    for pk in 0..100u64 {
        docs.insert(&mut tree, pk, pk as i64, pk % 2 == 0);
    }
    let stable_expected: HashSet<u64> =
        (0..100u64).filter(|pk| (10..60).contains(&(*pk as i64)) && pk % 2 == 0).collect();
    let compiled = compile(
        b"SELECT COUNT(*) FROM ns WHERE price >= 10 AND price < 60 AND flag = TRUE",
        &catalog,
    )
    .expect("compiles");
    assert!(compiled.vm.is_some(), "the flag conjunct rides the residual");

    let mut emitted: Vec<u64> = Vec::new();
    let mut total: u64 = 0;
    let mut resume: Option<PageResume> = None;
    let mut pages = 0;
    let mut churn_pk = 1000u64;
    loop {
        let outcome = run_page(&tree, &docs, &compiled, resume.as_ref(), 7, None, &mut emitted);
        total += u64::from(outcome.matched);
        pages += 1;
        assert!(pages <= 40, "paging terminates");
        if !outcome.more {
            break;
        }
        resume = outcome.resume;
        assert!(resume.is_some(), "a consumed page resumes after its last pair");
        // Mutation load between pages: churn docs behind, inside, and
        // past the range. Churned docs are exempt from exactness (per-
        // cell read-committed honesty); stable ones are not.
        docs.insert(&mut tree, churn_pk, 5, true); // behind the range
        docs.insert(&mut tree, churn_pk + 1, 55, true); // inside
        docs.insert(&mut tree, churn_pk + 2, 90, true); // past
        if churn_pk > 1000 {
            // Take back the previous round's in-range churn doc.
            docs.remove(&mut tree, churn_pk - 3 + 1, 55);
        }
        churn_pk += 3;
    }
    let emitted_set: HashSet<u64> = emitted.iter().copied().collect();
    assert_eq!(emitted_set.len(), emitted.len(), "no document is counted twice");
    assert_eq!(total as usize, emitted.len(), "page counts sum to the emitted documents");
    for pk in &stable_expected {
        assert!(emitted_set.contains(pk), "stable in-range doc {pk} was counted");
    }
    for pk in &emitted_set {
        if *pk < 100 {
            assert!(stable_expected.contains(pk), "stable out-of-range doc {pk} appeared");
        }
    }
}

/// Mid-key resume: a multi-valued equality range holds many refs under
/// one key; page boundaries inside the key must not skip or duplicate
/// (the `OrderedCursor::resume_after` contract).
#[test]
fn resume_is_exact_mid_key() {
    let catalog = catalog("$.tags[*]", IndexKeyType::I64);
    let mut tree = IndexTree::for_tests(IndexKeyType::I64, InstanceIssuer::new().mint());
    let mut docs = Docs { docs: HashMap::new() };
    // Ten docs share the indexed value 7 (plus neighbors on both sides
    // that the equality range must exclude).
    for pk in 0..10u64 {
        let json = format!("{{\"tags\": [7], \"pk\": {pk}}}");
        let bytes = JsonParser::new().parse(json.as_bytes()).expect("doc parses");
        docs.docs.insert(pk, bytes);
        assert!(tree.insert(&i64_key(7), pk_ref(pk)).expect("capacity"));
    }
    assert!(tree.insert(&i64_key(6), pk_ref(96)).expect("capacity"));
    assert!(tree.insert(&i64_key(8), pk_ref(98)).expect("capacity"));
    docs.docs.insert(96, JsonParser::new().parse(b"{\"tags\": [6]}").expect("doc"));
    docs.docs.insert(98, JsonParser::new().parse(b"{\"tags\": [8]}").expect("doc"));

    let compiled = compile(b"SELECT * FROM ns WHERE tags[*] = 7", &catalog).expect("compiles");
    let mut emitted: Vec<u64> = Vec::new();
    let mut resume: Option<PageResume> = None;
    let mut pages = 0;
    loop {
        let outcome = run_page(&tree, &docs, &compiled, resume.as_ref(), 3, None, &mut emitted);
        pages += 1;
        if !outcome.more {
            break;
        }
        resume = outcome.resume;
    }
    // 3+3+3+1: the fourth page consumes the last ref and discovers the
    // upper bound in the same page (the bound probe charges no scan).
    assert_eq!(pages, 4, "10 refs at one key over budget-3 pages");
    assert_eq!(emitted, (0..10).collect::<Vec<u64>>(), "every ref once, in ref order");
}

/// Statement LIMIT is a total cap across pages; reaching it completes
/// the statement even though the range has more entries.
#[test]
fn limit_caps_the_total_across_pages() {
    let catalog = catalog("$.price", IndexKeyType::I64);
    let mut tree = IndexTree::for_tests(IndexKeyType::I64, InstanceIssuer::new().mint());
    let mut docs = Docs { docs: HashMap::new() };
    for pk in 0..20u64 {
        docs.insert(&mut tree, pk, pk as i64, true);
    }
    let compiled =
        compile(b"SELECT * FROM ns WHERE price >= 0 LIMIT 5", &catalog).expect("compiles");
    assert_eq!(compiled.access.limit, Some(5));
    let mut emitted: Vec<u64> = Vec::new();
    let mut limit_remaining = compiled.access.limit;
    let mut resume: Option<PageResume> = None;
    let mut total = 0u32;
    loop {
        let outcome =
            run_page(&tree, &docs, &compiled, resume.as_ref(), 3, limit_remaining, &mut emitted);
        total += outcome.matched;
        if !outcome.more {
            break;
        }
        resume = outcome.resume;
        limit_remaining = limit_remaining.map(|l| l - outcome.matched);
    }
    assert_eq!(total, 5, "LIMIT bounds the statement, not the page");
    assert_eq!(emitted, vec![0, 1, 2, 3, 4]);
}

/// Early suspension (the S11 byte-budget shape): stop driving the pager
/// mid-page, resume from the outcome, lose nothing.
#[test]
fn suspension_resumes_without_loss() {
    let catalog = catalog("$.price", IndexKeyType::I64);
    let mut tree = IndexTree::for_tests(IndexKeyType::I64, InstanceIssuer::new().mint());
    let mut docs = Docs { docs: HashMap::new() };
    for pk in 0..10u64 {
        docs.insert(&mut tree, pk, pk as i64, true);
    }
    let compiled = compile(b"SELECT * FROM ns WHERE price >= 0", &catalog).expect("compiles");
    let AccessStep::IndexRange { lo, hi, .. } = &compiled.access.step else { unreachable!() };
    // Take two candidates, then suspend mid-page.
    let mut pager = RangePager::new(lo, hi, None, IndexKeyType::I64, 100, None).expect("no resume");
    let mut emitted: Vec<u64> = Vec::new();
    for _ in 0..2 {
        let (_, pk) = pager.next(&tree).expect("candidates remain");
        emitted.push(pk.to_raw());
        pager.count_match();
    }
    let suspended = pager.finish();
    assert!(suspended.more);
    assert_eq!(suspended.scanned, 2);
    let resume = suspended.resume.expect("a consumed page resumes");
    let outcome = run_page(&tree, &docs, &compiled, Some(&resume), 100, None, &mut emitted);
    assert!(!outcome.more);
    assert_eq!(emitted, (0..10).collect::<Vec<u64>>());
}

/// The pager's counters are total (ADR-0144 D3): a page reports at most
/// one match per candidate it scanned, so an over-reporting caller can
/// neither push `matched` past `scanned` nor wrap the LIMIT countdown
/// below zero into an unbounded statement.
#[test]
fn match_reports_beyond_the_scanned_count_are_dropped() {
    let catalog = catalog("$.price", IndexKeyType::I64);
    let mut tree = IndexTree::for_tests(IndexKeyType::I64, InstanceIssuer::new().mint());
    let mut docs = Docs { docs: HashMap::new() };
    for pk in 0..4u64 {
        docs.insert(&mut tree, pk, pk as i64, true);
    }
    let compiled = compile(b"SELECT * FROM ns WHERE price >= 0", &catalog).expect("compiles");
    let AccessStep::IndexRange { lo, hi, .. } = &compiled.access.step else { unreachable!() };

    // No candidate yet: nothing to report.
    let mut pager =
        RangePager::new(lo, hi, None, IndexKeyType::I64, 100, Some(2)).expect("no resume");
    pager.count_match();
    let outcome = pager.finish();
    assert_eq!((outcome.matched, outcome.scanned, outcome.more), (0, 0, true));

    // One candidate, three reports: one match, and LIMIT 2 still has one left.
    let mut pager =
        RangePager::new(lo, hi, None, IndexKeyType::I64, 100, Some(2)).expect("no resume");
    pager.next(&tree).expect("a candidate");
    for _ in 0..3 {
        pager.count_match();
    }
    pager.next(&tree).expect("LIMIT 2 admits a second candidate");
    pager.count_match();
    pager.count_match();
    assert!(pager.next(&tree).is_none(), "LIMIT reached: the page is done");
    let outcome = pager.finish();
    assert_eq!((outcome.matched, outcome.scanned, outcome.more), (2, 2, false));

    // LIMIT 1, two candidates scanned before either is reported: the second
    // report has no LIMIT left to spend and is dropped — `matched` never
    // passes the LIMIT (a saturating countdown let it reach 2).
    let mut pager =
        RangePager::new(lo, hi, None, IndexKeyType::I64, 100, Some(1)).expect("no resume");
    pager.next(&tree).expect("first candidate");
    pager.next(&tree).expect("second candidate");
    pager.count_match();
    pager.count_match();
    let outcome = pager.finish();
    assert_eq!((outcome.matched, outcome.scanned, outcome.more), (1, 2, false));
}

/// The scan budget at its edges: a page of budget 1 scans exactly one
/// entry, and the largest budget does not disturb the count.
#[test]
fn scan_budget_edges_are_exact() {
    let catalog = catalog("$.price", IndexKeyType::I64);
    let mut tree = IndexTree::for_tests(IndexKeyType::I64, InstanceIssuer::new().mint());
    let mut docs = Docs { docs: HashMap::new() };
    for pk in 0..3u64 {
        docs.insert(&mut tree, pk, pk as i64, true);
    }
    let compiled = compile(b"SELECT * FROM ns WHERE price >= 0", &catalog).expect("compiles");
    for (budget, scanned, more) in [(1u32, 1u32, true), (2, 2, true), (3, 3, true), (4, 3, false)] {
        let outcome = run_page(&tree, &docs, &compiled, None, budget, None, &mut Vec::new());
        assert_eq!((outcome.scanned, outcome.more), (scanned, more), "budget {budget}");
    }
    let outcome = run_page(&tree, &docs, &compiled, None, u32::MAX, None, &mut Vec::new());
    assert_eq!((outcome.scanned, outcome.matched, outcome.more), (3, 3, false));
}

// ---------------------------------------------------------------------
// The lower edge on the resume path (review 2026-08-30, F-L09-03). A
// cursor is client input: S11's binding checks (CRC, version, shape,
// {index id, generation}) are all satisfied by a resume pair taken from
// a *different statement over the same index*, so the pager itself
// must keep every served key inside the compiled range.
// ---------------------------------------------------------------------

/// A resume pair well below `lo` (the first statement's cursor replayed
/// against `price > 1000`) must not serve the rows between them.
#[test]
fn resume_below_the_lower_edge_serves_nothing_out_of_range() {
    let catalog = catalog("$.price", IndexKeyType::I64);
    let mut tree = IndexTree::for_tests(IndexKeyType::I64, InstanceIssuer::new().mint());
    let mut docs = Docs { docs: HashMap::new() };
    for pk in 0..1200u64 {
        docs.insert(&mut tree, pk, pk as i64, true);
    }
    let compiled = compile(b"SELECT * FROM ns WHERE price > 1000", &catalog).expect("compiles");
    let AccessStep::IndexRange { lo, hi, .. } = &compiled.access.step else { unreachable!() };
    assert!(compiled.access.residual.is_none(), "the conjunct folds into the range");
    let forged = PageResume { key: i64_key(5), entry_ref: pk_ref(5) };
    let mut pager = RangePager::new(lo, hi, Some(&forged), IndexKeyType::I64, 10_000, None)
        .expect("an 8-byte resume key");
    let mut served: Vec<u64> = Vec::new();
    while let Some((key, pk)) = pager.next(&tree) {
        let pk = pk.to_raw();
        assert!(lo.admits_from_below(key), "served pk {pk} below the lower edge (price > 1000)");
        served.push(pk);
    }
    assert_eq!(served, (1001..1200).collect::<Vec<u64>>());
}

fn edge_strategy() -> impl Strategy<Value = RangeEdge> {
    prop_oneof![
        Just(RangeEdge::Unbounded),
        (-24i64..24).prop_map(|v| RangeEdge::Included(i64_key(v))),
        (-24i64..24).prop_map(|v| RangeEdge::Excluded(i64_key(v))),
    ]
}

proptest! {
    #![proptest_config(ProptestConfig { cases: 512, ..ProptestConfig::default() })]

    /// Every page over `[lo, hi]` from any resume pair — the statement's
    /// own or a forged one anywhere in key space — serves exactly the
    /// in-range pairs strictly after the resume pair, in tree order.
    #[test]
    fn resume_pairs_never_widen_the_range(
        entries in prop::collection::btree_set((-20i64..20, 0u64..4), 0..48),
        lo in edge_strategy(),
        hi in edge_strategy(),
        resume in prop::option::of((-24i64..24, 0u64..6)),
    ) {
        let mut tree = IndexTree::for_tests(IndexKeyType::I64, InstanceIssuer::new().mint());
        for &(v, pk) in &entries {
            prop_assert!(tree.insert(&i64_key(v), pk_ref(pk)).expect("capacity"));
        }
        let resume = resume.map(|(v, pk)| PageResume { key: i64_key(v), entry_ref: pk_ref(pk) });
        let expected: Vec<(Vec<u8>, u64)> = entries
            .iter()
            .map(|&(v, pk)| (i64_key(v), pk))
            .filter(|(key, _)| lo.admits_from_below(key) && hi.admits_from_above(key))
            .filter(|pair| {
                resume.as_ref().is_none_or(|r| *pair > (r.key.clone(), r.entry_ref.to_raw()))
            })
            .collect();
        let mut pager =
            RangePager::new(&lo, &hi, resume.as_ref(), IndexKeyType::I64, 10_000, None)
                .expect("8-byte resume keys");
        let mut served: Vec<(Vec<u8>, u64)> = Vec::new();
        while let Some((key, pk)) = pager.next(&tree) {
            served.push((key.to_vec(), pk.to_raw()));
        }
        prop_assert_eq!(served, expected, "lo={:?} hi={:?} resume={:?}", lo, hi, resume);
    }
}

// F-L08-03 (the length half): a resume key is client input, and a
// mis-sized one used to reach `make_probe`'s release `assert!` on the
// first `next` — a cell fail-stop from a truncated cursor token. The
// pager now refuses it typed at construction, by the rule the access
// program's edges already obey (`Fixed8` = 8 bytes, `Utf8` = 1..=cap).
#[test]
fn a_mis_sized_resume_key_is_a_typed_error_not_a_panic() {
    let mut tree = IndexTree::for_tests(IndexKeyType::I64, InstanceIssuer::new().mint());
    for pk in 0..64u64 {
        assert!(tree.insert(&i64_key(pk as i64), pk_ref(pk)).expect("capacity"));
    }
    let lo = RangeEdge::Unbounded;
    let hi = RangeEdge::Unbounded;
    for bad in [0usize, 7, 9, 1025] {
        let forged = PageResume { key: vec![0u8; bad], entry_ref: pk_ref(0) };
        let refused = RangePager::new(&lo, &hi, Some(&forged), IndexKeyType::I64, 8, None);
        assert!(matches!(refused, Err(PageError::BadResumeKey)), "{bad}-byte key on I64");
    }
    // The Utf8 rule is the edge rule: empty and over-cap refused, the
    // cap itself accepted.
    let utf8 = IndexTree::for_tests(IndexKeyType::Utf8, InstanceIssuer::new().mint());
    for (len, ok) in [(0usize, false), (1, true), (1024, true), (1025, false)] {
        let forged = PageResume { key: vec![b'x'; len], entry_ref: pk_ref(0) };
        let built = RangePager::new(&lo, &hi, Some(&forged), IndexKeyType::Utf8, 8, None);
        assert_eq!(built.is_ok(), ok, "{len}-byte key on Utf8");
        if let Ok(mut pager) = built {
            assert_eq!(pager.next(&utf8), None, "empty tree serves nothing");
        }
    }
    let well_formed = PageResume { key: i64_key(3), entry_ref: pk_ref(3) };
    let mut pager = RangePager::new(&lo, &hi, Some(&well_formed), IndexKeyType::I64, 8, None)
        .expect("8 bytes on I64");
    let next = pager.next(&tree).map(|(_, pk)| pk.to_raw());
    assert_eq!(next, Some(4), "resumes strictly after the pair");
}
