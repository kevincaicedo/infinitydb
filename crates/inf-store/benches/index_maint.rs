#![allow(
    clippy::disallowed_methods,
    reason = "bench target: the wall clock is the instrument, not cell code"
)]
//! M4.5-S04 budget bench (§4.1): maintenance ≤ 600 ns per (entry
//! remove + insert) pair at 10M entries, plus the prune A/B (pruned
//! vs unpruned rows — the §4.1 budget↔gate arithmetic made an
//! artifact).
//!
//! Method (the `index_key` steady-state precedent — medians over ROUNDS,
//! checksum against dead-code elimination):
//!
//! - `json_set_zero_index` — the same mutation on a namespace with no
//!   indexes: the baseline the pair cost is differenced against, and
//!   the degenerate-case row (one cached branch).
//! - `json_set_one_index_10m` — a root `JSON.SET` alternating one f64
//!   value against an index tree pre-filled to 10M entries: every
//!   iteration is exactly one (remove + insert) pair through the whole
//!   hook (peek, eval, encode, reserve, diff, two tree ops). The
//!   **pair row is the difference** of these two.
//! - `bracket_4idx_unpruned` / `bracket_4idx_pruned` — the bracket
//!   around a no-op mutation with four indexes declared: unpruned pays
//!   both evaluations per index; the pruned row (a provably-disjoint
//!   `$.other` mutation path) pays one decoded-step comparison per
//!   index. Their ratio is the prune's contribution (plan §4.1: the
//!   S04 A/B reports both so the gate number is an artifact, not
//!   folklore).
//!
//! - `turn_one_store_64_end` — one tick in which the 64 walks of one store
//!   over an empty namespace each begin in turn and end, against
//!   `turn_one_store_64_sync`, the same 64 jobs ticked with no budget (the
//!   tick's sync alone). Their difference bounds what the picks cost (the
//!   store's turn worked out a slice, ADR-0223 D16) with the 64 walks.
//!
//! - `walk_4idx_1k`, `walk_64idx_1k`, `walk_64idx_2k` — the walk of the last
//!   of 4 or 64 indexes over 2,000 documents of at most 1 or 2 KiB, the
//!   others converged: median ns a document and the counts a document
//!   (ADR-0223 D15's skip: 0 at n × b ≤ T, 63 at 64 × 2 KiB; else `VACUOUS`).
//! - `walk_utf8_250` — A1's weight (ADR-0223 A1 rule 1): a walk over documents of
//!   4,096 strings of 250 B sharing a 234 B prefix, median ns a unit, beside
//!   `walk_s05_corpus`, S05's documents, its control. Rejected at ≥ 31 ns.
//!
//! Run: `taskset -c 4 cargo bench -p inf-store --bench index_maint`; the
//! argument `turn` runs the turn rows alone, `walk` the walk rows.
//! Artifact: 3 replicates recorded under `.artifacts/m4.5/s04/`.

use std::hint::black_box;
use std::time::Instant;

use inf_doc::path::compile;
use inf_doc::{CanonicalDoc, JsonParser};
use inf_foundation::time::Nanos;
use inf_store::{
    AttachState, BackfillBudget, IndexId, IndexKeyType, IndexSpec, IndexState, Keyspace, NsId,
    PathMutation, PkRef, StoreConfig, WriteClass,
};

const ROUNDS: usize = 15;
const OPS_PER_ROUND: usize = 200_000;
const TREE_FILL: u64 = 10_000_000;
/// One tick a round: a round's walks end, so each round builds a keyspace.
const TURN_ROUNDS: usize = 201;
/// A tick that ends every walk of the store; one that only syncs.
const TURN_BUDGET: BackfillBudget = BackfillBudget { max_docs: 1 << 20, max_steps: 1 << 20 };
const TURN_SYNC: BackfillBudget = BackfillBudget { max_docs: 0, max_steps: 0 };

fn median(mut xs: Vec<f64>) -> f64 {
    xs.sort_by(|a, b| a.partial_cmp(b).expect("no NaN rounds"));
    xs[xs.len() / 2]
}

fn parse(json: &str) -> Vec<u8> {
    JsonParser::new().parse(json.as_bytes()).expect("valid bench JSON")
}

fn declare_queued(ks: &mut Keyspace, ns: NsId, id: u32, path: &str, key_type: IndexKeyType) {
    let program = compile(path.as_bytes()).expect("valid path").as_bytes().to_vec();
    ks.idx_create(IndexSpec {
        id: IndexId(id),
        generation: u64::from(id),
        ns,
        name: format!("idx-{id}").into_bytes(),
        program,
        key_type,
        state: IndexState::Declared,
    })
    .expect("declare");
}

fn declare(ks: &mut Keyspace, ns: NsId, id: u32, path: &str, key_type: IndexKeyType) {
    declare_queued(ks, ns, id, path, key_type);
    // Walked over the empty store before any write: a queued index measures
    // no write, so a sweep over one would time the unindexed path.
    ks.idx_backfill_tick(Nanos(1_000_000_000), BackfillBudget::default());
    assert_eq!(ks.idx_phase(ns, IndexId(id)), Some(AttachState::Converged), "index {id}");
}

/// Median ns per bracketed `JSON.SET` alternating two documents.
fn sweep_set(label: &str, ks: &mut Keyspace, ns: NsId, indexed: bool) -> f64 {
    let key = b"bench:hot";
    let bytes_a = parse(r#"{"price":1234.5,"pad":"xxxxxxxxxxxxxxxx"}"#);
    let bytes_b = parse(r#"{"price":6789.5,"pad":"xxxxxxxxxxxxxxxx"}"#);
    // Receipts built once, outside the timed rounds.
    let doc_a = CanonicalDoc::validate(&bytes_a).expect("canonical fixture");
    let doc_b = CanonicalDoc::validate(&bytes_b).expect("canonical fixture");
    let now = Nanos(1_000_000_000);
    let mut rounds = Vec::with_capacity(ROUNDS);
    let mut checksum = 0u64;
    for round in 0..=ROUNDS {
        let started = (round != 0).then(Instant::now);
        for i in 0..OPS_PER_ROUND {
            let doc = if i % 2 == 0 { &doc_a } else { &doc_b };
            let bracket = indexed.then(|| {
                ks.idx_bracket_enter(ns).expect("the guard is free");
                ks.idx_bracket_begin(ns, &[key], None).expect("headroom")
            });
            ks.db_mut(ns.0 as usize)
                .json_set(key, black_box(doc), Default::default(), now)
                .expect("set");
            if let Some(bracket) = bracket {
                ks.idx_bracket_commit(ns, bracket);
                ks.idx_bracket_exit(ns);
            }
            checksum = checksum.wrapping_add(i as u64);
        }
        if let Some(started) = started {
            rounds.push(started.elapsed().as_nanos() as f64 / OPS_PER_ROUND as f64);
        }
    }
    black_box(checksum);
    report_samples(label, &rounds);
    let ns_op = median(rounds);
    println!("row={label} ops={OPS_PER_ROUND} ns_per_op={ns_op:.1}");
    ns_op
}

/// Median ns per bracket around a no-op mutation (pure hook overhead).
fn sweep_bracket(label: &str, ks: &mut Keyspace, ns: NsId, path: Option<&str>) -> f64 {
    let key = b"bench:hot";
    // Every path these rows write changes what it names in place.
    let program = path.map(|p| PathMutation {
        program: compile(p.as_bytes()).expect("valid path"),
        class: WriteClass::Keeps,
    });
    let mut rounds = Vec::with_capacity(ROUNDS);
    for round in 0..=ROUNDS {
        let started = (round != 0).then(Instant::now);
        for _ in 0..OPS_PER_ROUND {
            ks.idx_bracket_enter(ns).expect("the guard is free");
            let bracket =
                ks.idx_bracket_begin(ns, &[key], black_box(program.as_ref())).expect("headroom");
            ks.idx_bracket_commit(ns, bracket);
            ks.idx_bracket_exit(ns);
        }
        if let Some(started) = started {
            rounds.push(started.elapsed().as_nanos() as f64 / OPS_PER_ROUND as f64);
        }
    }
    report_samples(label, &rounds);
    let ns_op = median(rounds);
    println!("row={label} ops={OPS_PER_ROUND} ns_per_op={ns_op:.1}");
    ns_op
}

/// Median ns of one tick over 64 indexes of one store, each round a fresh
/// keyspace whose store exists and whose 64 jobs one tick with no budget made.
fn sweep_turn(label: &str, budget: BackfillBudget, ends: u32) -> f64 {
    let ns = NsId(0);
    let now = Nanos(1_000_000_000);
    let mut rounds = Vec::with_capacity(TURN_ROUNDS);
    for round in 0..=TURN_ROUNDS {
        let mut ks = Keyspace::new(StoreConfig::default());
        // The store exists before the tick: none is made inside the timing.
        ks.db_mut(0);
        for id in 1..=64 {
            declare_queued(&mut ks, ns, id, "$.price", IndexKeyType::F64);
        }
        let synced = ks.idx_backfill_tick(now, TURN_SYNC);
        assert_eq!(synced.active, 64, "every index has its job");
        let started = Instant::now();
        let tick = ks.idx_backfill_tick(now, black_box(budget));
        let elapsed = started.elapsed().as_nanos() as f64;
        assert_eq!(tick.completed, ends, "{label}: walks ended in the tick");
        if round != 0 {
            rounds.push(elapsed);
        }
    }
    report_samples(label, &rounds);
    let ns_tick = median(rounds);
    println!("row={label} ticks={TURN_ROUNDS} ns_per_tick={ns_tick:.1}");
    ns_tick
}

fn turn_rows() {
    let ended = sweep_turn("turn_one_store_64_end", TURN_BUDGET, 64);
    let synced = sweep_turn("turn_one_store_64_sync", TURN_SYNC, 0);
    println!("row=turn_64_walks_one_tick ns_over_sync={:.1} bound_ns=25000..45000", ended - synced);
}

/// Rounds of a walk row; documents of the D15 rows.
const WALK_ROUNDS: usize = 15;
const WALK_DOCS: usize = 2_000;
/// A tick of the walk's units alone (`WALK_TICK_CHARGES_MAX`).
const WALK_BUDGET: BackfillBudget = BackfillBudget { max_docs: 1 << 20, max_steps: 1 << 20 };

/// `{"f0":0, …, "f63":63, "pad":"x…"}`, its plain image at most `bytes`.
fn fields_doc(bytes: usize) -> Vec<u8> {
    let fields: Vec<String> = (0..64).map(|f| format!(r#""f{f}":{f}"#)).collect();
    let bare = parse(&format!(r#"{{{},"pad":""}}"#, fields.join(",")));
    let pad = "x".repeat(bytes.saturating_sub(bare.len() + 8));
    let doc = parse(&format!(r#"{{{},"pad":"{pad}"}}"#, fields.join(",")));
    assert!(doc.len() <= bytes, "{} B over {bytes}", doc.len());
    doc
}

/// Writes `docs` copies of `doc` under keys `w<n>`, each in its bracket.
fn write_docs(ks: &mut Keyspace, ns: NsId, doc: &[u8], docs: usize) {
    let doc = CanonicalDoc::validate(doc).expect("canonical fixture");
    let now = Nanos(1_000_000_000);
    for n in 0..docs {
        let key = format!("w{n}").into_bytes();
        ks.idx_bracket_enter(ns).expect("the guard is free");
        let bracket = ks.idx_bracket_begin(ns, &[&key[..]], None).expect("headroom");
        ks.db_mut(ns.0 as usize).json_set(&key, &doc, Default::default(), now).expect("set");
        ks.idx_bracket_commit(ns, bracket);
        ks.idx_bracket_exit(ns);
    }
}

/// Ticks until index `id` converges: the ns, the units and the walk's counts.
fn timed_walk(ks: &mut Keyspace, ns: NsId, id: u32) -> (f64, u64, u64) {
    let counted = ks.idx_counters_total().prune_counted;
    let (mut units, started) = (0, Instant::now());
    while ks.idx_phase(ns, IndexId(id)) != Some(AttachState::Converged) {
        units += black_box(ks.idx_backfill_tick(Nanos(1_000_000_000), WALK_BUDGET)).charges;
    }
    let elapsed = started.elapsed().as_nanos() as f64;
    (elapsed, units, ks.idx_counters_total().prune_counted - counted)
}

/// The walk of index `indexes` over `WALK_DOCS` documents of at most `bytes`,
/// the others converged before the writes: median ns a document, and the
/// counts a document.
fn sweep_walk(label: &str, indexes: u32, bytes: usize) -> (f64, u64) {
    let (ns, doc) = (NsId(0), fields_doc(bytes));
    let (mut rounds, mut counts) = (Vec::with_capacity(WALK_ROUNDS), 0);
    for round in 0..=WALK_ROUNDS {
        let mut ks = Keyspace::new(StoreConfig::default());
        for id in 1..indexes {
            declare(&mut ks, ns, id, &format!("$.f{}", id - 1), IndexKeyType::I64);
        }
        write_docs(&mut ks, ns, &doc, WALK_DOCS);
        declare_queued(&mut ks, ns, indexes, &format!("$.f{}", indexes - 1), IndexKeyType::I64);
        let (elapsed, _, counted) = timed_walk(&mut ks, ns, indexes);
        counts = counted / WALK_DOCS as u64;
        if round != 0 {
            rounds.push(elapsed / WALK_DOCS as f64);
        }
    }
    report_samples(label, &rounds);
    let ns_doc = median(rounds);
    let shape = format!("docs={WALK_DOCS} doc_bytes<={bytes}");
    println!("row={label} {shape} ns_per_doc={ns_doc:.1} counted_per_doc={counts}");
    (ns_doc, counts)
}

/// The walk of one index on `path` over `docs` copies of `json`: median ns a
/// unit (ADR-0223 A1 rule 1).
fn sweep_walk_units(
    label: &str,
    json: &str,
    path: &str,
    key_type: IndexKeyType,
    docs: usize,
) -> f64 {
    let (ns, doc) = (NsId(0), parse(json));
    let mut rounds = Vec::with_capacity(WALK_ROUNDS);
    let mut units = 0;
    for round in 0..=WALK_ROUNDS {
        let mut ks = Keyspace::new(StoreConfig::default());
        write_docs(&mut ks, ns, &doc, docs);
        declare_queued(&mut ks, ns, 1, path, key_type);
        let (elapsed, spent, _) = timed_walk(&mut ks, ns, 1);
        units = spent;
        if round != 0 {
            rounds.push(elapsed / spent.max(1) as f64);
        }
    }
    report_samples(label, &rounds);
    let ns_unit = median(rounds);
    println!("row={label} docs={docs} units={units} ns_per_unit={ns_unit:.2}");
    ns_unit
}

fn walk_rows() {
    let (_, four) = sweep_walk("walk_4idx_1k", 4, 1_024);
    let (_, small) = sweep_walk("walk_64idx_1k", 64, 1_024);
    let (_, large) = sweep_walk("walk_64idx_2k", 64, 2_048);
    // D15's skip: nothing is counted at n × b ≤ T, every neighbour past it.
    let live = four == 0 && small == 0 && large == 63;
    println!("row=walk_skip counted={four}/{small}/{large} want=0/0/63 {}", verdict(live));
    let prefix = "p".repeat(234);
    let strings: Vec<String> = (0..4_096).map(|n| format!(r#""{prefix}{n:016}""#)).collect();
    let utf8 = sweep_walk_units(
        "walk_utf8_250",
        &format!(r#"{{"s":[{}]}}"#, strings.join(",")),
        "$.s[*]",
        IndexKeyType::Utf8,
        16,
    );
    let control = sweep_walk_units(
        "walk_s05_corpus",
        r#"{"price":1234.5,"pad":"xxxxxxxxxxxxxxxx"}"#,
        "$.price",
        IndexKeyType::F64,
        20_000,
    );
    println!(
        "row=walk_weight utf8_ns_per_unit={utf8:.2} s05_ns_per_unit={control:.2} reject_at=31"
    );
}

fn verdict(live: bool) -> &'static str {
    if live { "LIVE" } else { "VACUOUS" }
}

fn report_samples(label: &str, samples: &[f64]) {
    for (round, ns_per_op) in samples.iter().enumerate() {
        println!("sample={label} round={round} ops={OPS_PER_ROUND} ns_per_op={ns_per_op:.6}");
    }
}

fn main() {
    if std::env::args().any(|arg| arg == "turn") {
        turn_rows();
        return;
    }
    if std::env::args().any(|arg| arg == "walk") {
        walk_rows();
        return;
    }
    println!("# index_maint rounds={ROUNDS} ops={OPS_PER_ROUND} warmup_rounds=1");
    let ns = NsId(0);
    let now = Nanos(1_000_000_000);

    // Baseline: no indexes anywhere — the zero-index branch.
    let mut plain = Keyspace::new(StoreConfig::default());
    let zero = sweep_set("json_set_zero_index", &mut plain, ns, false);

    // One f64 index, tree pre-filled to 10M synthetic entries (§4.1:
    // the budget binds at 10M). The hot doc's own entry rides on top.
    let mut ks = Keyspace::new(StoreConfig::default());
    declare(&mut ks, ns, 1, "$.price", IndexKeyType::F64);
    {
        let seed = parse(r#"{"price":0.5,"pad":"xxxxxxxxxxxxxxxx"}"#);
        ks.idx_bracket_enter(ns).expect("the guard is free");
        let bracket = ks.idx_bracket_begin(ns, &[b"bench:hot"], None).expect("headroom");
        let seed = CanonicalDoc::validate(&seed).expect("canonical fixture");
        ks.db_mut(0).json_set(b"bench:hot", &seed, Default::default(), now).expect("seed");
        ks.idx_bracket_commit(ns, bracket);
        ks.idx_bracket_exit(ns);
        let started = Instant::now();
        for i in 0..TREE_FILL {
            // Shuffled-ish fill (odd multiplier walks the space) so the
            // tree shape matches a random corpus, not an append run.
            let v = (i.wrapping_mul(0x9E37_79B9_7F4A_7C15) >> 11) as f64;
            let word = v.to_bits() | 0x8000_0000_0000_0000;
            let pair =
                ks.idx_tree_insert(ns, IndexId(1), &word.to_be_bytes(), PkRef::from_key_hash(i));
            pair.expect("tree").expect("fill");
        }
        eprintln!(
            "# fill: {TREE_FILL} entries in {:.1}s (len {})",
            started.elapsed().as_secs_f64(),
            ks.idx_tree(ns, IndexId(1)).expect("tree").len()
        );
    }
    let indexed = sweep_set("json_set_one_index_10m", &mut ks, ns, true);
    println!("row=maintenance_pair_at_10m ns_per_pair={:.1} budget=600", indexed - zero);

    // Prune A/B: four indexes on paths disjoint from `$.other`.
    let mut ks4 = Keyspace::new(StoreConfig::default());
    declare(&mut ks4, ns, 1, "$.price", IndexKeyType::F64);
    declare(&mut ks4, ns, 2, "$.name", IndexKeyType::Utf8);
    declare(&mut ks4, ns, 3, "$.qty", IndexKeyType::I64);
    declare(&mut ks4, ns, 4, "$.tags[*]", IndexKeyType::Utf8);
    let doc = parse(
        r#"{"price":10.5,"name":"alpha","qty":7,"tags":["a","b"],"other":1,"pad":"xxxxxxxx"}"#,
    );
    ks4.idx_bracket_enter(ns).expect("the guard is free");
    let bracket = ks4.idx_bracket_begin(ns, &[b"bench:hot"], None).expect("headroom");
    let doc = CanonicalDoc::validate(&doc).expect("canonical fixture");
    ks4.db_mut(0).json_set(b"bench:hot", &doc, Default::default(), now).expect("seed");
    ks4.idx_bracket_commit(ns, bracket);
    ks4.idx_bracket_exit(ns);
    let unpruned = sweep_bracket("bracket_4idx_unpruned", &mut ks4, ns, None);
    let pruned = sweep_bracket("bracket_4idx_pruned", &mut ks4, ns, Some("$.other"));
    println!(
        "row=prune_delta unpruned_ns={unpruned:.1} pruned_ns={pruned:.1} ratio={:.1}x",
        unpruned / pruned.max(0.1)
    );
    turn_rows();
    walk_rows();
}
