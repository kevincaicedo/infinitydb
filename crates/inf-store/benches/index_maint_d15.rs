//! ADR-0227 D15's measurement (falsifier 5), its instrument named before it
//! measures: what a pruned write pays for its maintenance, under T the skip.
//!
//! - Estimator and scope: the median ns an op over `ROUNDS` rounds of
//!   `OPS` ops (one warm-up round dropped), at the gate's shape: four
//!   indexes, a 1 KiB document. `bracket_4idx_pruned_1k` is the bracket
//!   around a `$.other` path write with all four pruned, `json_set_zero_index_1k`
//!   the same write on a namespace with no index (w); Δ is their difference.
//! - Resolution: a round's clock over 200,000 ops, < 0.01 ns an op.
//! - Spread, the same-binary control leg: `bracket_4idx_pruned_1k` run twice
//!   (the A/A); its two Δ more than `AA_MAX` apart (printed `spread_max`) and
//!   the run prints `VOID`.
//! - Liveness, with its planted red: `idx_prune_counted` reads 0 over the
//!   1 KiB row and 4 × the ops over the same row at 2 × T / 4 a document,
//!   else `VACUOUS`; under `inf_canary_prune_uncounted` the second reads 0.
//! - The decision is the base's: the tree before ADR-0227 D15's meter builds
//!   this file and runs it in the same session, run for run; Δ above the base's Δ
//!   by more than the A/A spread rejects. The base leg drops `liveness` (no
//!   count exists there) and keeps every other line.
//!
//! - A seeded claim's run (`index_admit`'s `seeded f5`): the head names the
//!   leg the binary was built as and turbo's read, `row=run_end` the read at
//!   the end; on the planted leg (`inf_canary_admit_tax`) `row=d15` prints
//!   the tax's tally over both bracketed sweeps beside the writes they made.
//!
//! Run: `taskset -c 4 cargo bench -p inf-store --features doc --bench index_maint_d15`;
//! `INF_D15_OPS` shortens a smoke, whose lines read `smoke`.

#![allow(
    clippy::disallowed_methods,
    reason = "bench target: the wall clock is the instrument, not cell code"
)]

use std::hint::black_box;
use std::time::Instant;

use inf_doc::path::compile;
use inf_doc::{CanonicalDoc, JsonParser};
use inf_foundation::time::Nanos;
use inf_store::{
    IdxCounters, IndexId, IndexKeyType, IndexSpec, IndexState, Keyspace, NsId, PathMutation,
    StoreConfig, WriteClass,
};

#[allow(dead_code, reason = "the seeded run's head and tally: one home for every claim reader")]
#[path = "index_sweep/claim.rs"]
mod claim;

const ROUNDS: usize = 15;
const OPS: usize = 200_000;
/// The liveness legs' ops: counted, not timed.
const LIVE_OPS: u64 = 1_000;
/// The A/A's bound on its two Δ, a fraction of the first.
const AA_MAX: f64 = 0.05;
/// The pad of a 1 KiB document and of one at 2 × T / 4 (T = 65,536 B).
const PAD_1K: usize = 960;
const PAD_T: usize = 32_768;
const NS: NsId = NsId(0);
const KEY: &[u8] = b"bench:hot";
const NOW: Nanos = Nanos(1_000_000_000);

/// The document's two images, `$.other` 1 and 2, every indexed field equal.
fn images(pad: usize) -> [Vec<u8>; 2] {
    [1, 2].map(|other| {
        let indexed = r#""price":10.5,"name":"alpha","qty":7,"tags":["a","b"]"#;
        let json = format!(r#"{{{indexed},"other":{other},"pad":"{}"}}"#, "x".repeat(pad));
        JsonParser::new().parse(json.as_bytes()).expect("a document")
    })
}

/// A keyspace with `indexes` of the four, walked over the empty store, then
/// the key written once.
fn keyspace(indexes: usize, seed: &[u8]) -> Keyspace {
    let mut ks = Keyspace::new(
        StoreConfig::default(),
        &inf_foundation::bounded::CapCensus::new(inf_foundation::CellId(0)).0,
    );
    let paths = [
        ("$.price", IndexKeyType::F64),
        ("$.name", IndexKeyType::Utf8),
        ("$.qty", IndexKeyType::I64),
        ("$.tags[*]", IndexKeyType::Utf8),
    ];
    for (at, (path, key_type)) in paths.into_iter().take(indexes).enumerate() {
        let id = u32::try_from(at + 1).expect("four");
        ks.idx_create(IndexSpec {
            id: IndexId(id),
            generation: u64::from(id),
            ns: NS,
            name: format!("idx-{id}").into_bytes(),
            program: compile(path.as_bytes()).expect("a path").as_bytes().to_vec(),
            key_type,
            state: IndexState::Declared,
        })
        .expect("declare");
    }
    // A queued index measures no write: each walks the empty store first.
    ks.idx_backfill_tick(NOW, inf_store::BackfillBudget::default());
    let doc = CanonicalDoc::validate(seed).expect("canonical");
    ks.idx_bracket_enter(NS).expect("the guard is free");
    let bracket = ks.idx_bracket_begin(NS, &[KEY], None).expect("headroom");
    ks.db_mut(0).json_set(KEY, &doc, Default::default(), NOW).expect("seed");
    ks.idx_bracket_commit(NS, bracket);
    ks.idx_bracket_exit(NS);
    ks
}

/// `ops` path writes of `$.other`, alternating the two images, each in its
/// bracket where the keyspace has an index: the per-round ns an op.
fn sweep(ks: &mut Keyspace, images: &[Vec<u8>; 2], bracketed: bool, rounds: usize) -> Vec<f64> {
    let ops = ops();
    let docs = images.each_ref().map(|image| CanonicalDoc::validate(image).expect("canonical"));
    let mutation =
        PathMutation { program: compile(b"$.other").expect("a path"), class: WriteClass::Keeps };
    let mut out = Vec::with_capacity(rounds);
    for round in 0..=rounds {
        let started = (round != 0).then(Instant::now);
        for i in 0..ops {
            let bracket = bracketed.then(|| {
                ks.idx_bracket_enter(NS).expect("the guard is free");
                ks.idx_bracket_begin(NS, &[KEY], black_box(Some(&mutation))).expect("headroom")
            });
            let replaced = ks.db_mut(0).json_replace(KEY, black_box(&docs[i % 2]), NOW);
            assert_eq!(replaced, Ok(true), "the key is live");
            if let Some(bracket) = bracket {
                ks.idx_bracket_commit(NS, bracket);
                ks.idx_bracket_exit(NS);
            }
        }
        if let Some(started) = started {
            out.push(started.elapsed().as_nanos() as f64 / ops as f64);
        }
    }
    out
}

/// Ops a round: `OPS`, or a smoke's `INF_D15_OPS`.
fn ops() -> usize {
    std::env::var("INF_D15_OPS").ok().map_or(OPS, |ops| ops.parse().expect("INF_D15_OPS: ops"))
}

/// ` smoke` on a run at other ops than `OPS`.
fn tag() -> &'static str {
    if ops() == OPS { "" } else { " smoke" }
}

/// Settles the planted admit tax ran, on its build alone.
fn taxed(at: &IdxCounters) -> Option<u64> {
    #[cfg(inf_canary_admit_tax)]
    return Some(at.admit_taxed);
    #[cfg(not(inf_canary_admit_tax))]
    {
        let _ = at;
        None
    }
}

fn median(mut xs: Vec<f64>) -> f64 {
    xs.sort_by(f64::total_cmp);
    xs[xs.len() / 2]
}

fn row(label: &str, samples: Vec<f64>) -> f64 {
    for (round, ns) in samples.iter().enumerate() {
        println!("sample={label} round={round} ops={} ns_per_op={ns:.6}", ops());
    }
    let ns = median(samples);
    println!("row={label} ops={} ns_per_op={ns:.3}{}", ops(), tag());
    ns
}

/// `idx_prune_counted` over the 1 KiB row's runs and over `LIVE_OPS` of the
/// same row at 2 × T / 4 a document: `LIVE` only at 0 and 4 × `LIVE_OPS`.
fn liveness(counted_1k: u64) -> &'static str {
    let big = images(PAD_T);
    let mut ks = keyspace(4, &big[0]);
    let before = ks.idx_counters_total().prune_counted;
    let docs = big.each_ref().map(|image| CanonicalDoc::validate(image).expect("canonical"));
    let mutation =
        PathMutation { program: compile(b"$.other").expect("a path"), class: WriteClass::Keeps };
    for i in 0..LIVE_OPS {
        ks.idx_bracket_enter(NS).expect("the guard is free");
        let bracket = ks.idx_bracket_begin(NS, &[KEY], Some(&mutation)).expect("headroom");
        let replaced = ks.db_mut(0).json_replace(KEY, &docs[(i % 2) as usize], NOW);
        assert_eq!(replaced, Ok(true), "the key is live");
        ks.idx_bracket_commit(NS, bracket);
        ks.idx_bracket_exit(NS);
    }
    let counted_t = ks.idx_counters_total().prune_counted - before;
    let live = if counted_1k == 0 && counted_t == 4 * LIVE_OPS { "LIVE" } else { "VACUOUS" };
    println!(
        "row=d15_liveness counted_1k={counted_1k} counted_t={counted_t} ops={LIVE_OPS} \
         verdict={live}"
    );
    live
}

fn main() {
    println!(
        "# index_maint_d15 leg={} rounds={ROUNDS} ops={} warmup_rounds=1 no_turbo={}{}",
        claim::LEG,
        ops(),
        claim::no_turbo(),
        tag()
    );
    let small = images(PAD_1K);
    println!("# document tape bytes {}", small[0].len());
    let mut plain = Keyspace::new(
        StoreConfig::default(),
        &inf_foundation::bounded::CapCensus::new(inf_foundation::CellId(0)).0,
    );
    {
        let doc = CanonicalDoc::validate(&small[0]).expect("canonical");
        plain.db_mut(0).json_set(KEY, &doc, Default::default(), NOW).expect("seed");
    }
    let w = row("json_set_zero_index_1k", sweep(&mut plain, &small, false, ROUNDS));
    let mut ks = keyspace(4, &small[0]);
    let counted = ks.idx_counters_total().prune_counted;
    let taxed_before = taxed(&ks.idx_counters_total());
    let first = row("bracket_4idx_pruned_1k", sweep(&mut ks, &small, true, ROUNDS)) - w;
    let second = row("bracket_4idx_pruned_1k_aa", sweep(&mut ks, &small, true, ROUNDS)) - w;
    let counted_1k = ks.idx_counters_total().prune_counted - counted;
    let tally = claim::tally(taxed_before, taxed(&ks.idx_counters_total()));
    let writes = 2 * (ROUNDS + 1) * ops();
    let spread = (first - second).abs();
    let live = liveness(counted_1k);
    let verdict = if spread > AA_MAX * first.abs() { "VOID" } else { live };
    println!(
        "row=d15 w_ns={w:.3} delta_ns={first:.3} delta_aa_ns={second:.3} spread_ns={spread:.3} \
         spread_max={AA_MAX} ops={} plant_tally={tally} plant_want={writes}{} verdict={verdict}",
        ops(),
        tag()
    );
    println!("row=run_end no_turbo={} cpus={}", claim::no_turbo(), claim::cpus());
}
