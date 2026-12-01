#![allow(
    clippy::disallowed_methods,
    reason = "bench target: the wall clock is the instrument, not cell code"
)]
//! Ordered-map budget bench (§4.1): point probe, range `next()`, the
//! leaf-fanout 32-vs-64 A/B and the SIMD-vs-scalar leaf-search A/B over
//! fixed keys; insert, probe, `next` and remove over string keys of one
//! length, of mixed lengths, sharing a run, and one value under many
//! documents. What the trees hold is `ordered_memory`'s.
//!
//! Custom harness (the `store`/`resolver` bench precedent): steady-state
//! sweeps over a shuffled hot working set (the "hot" qualifier in the
//! ≤ 150 ns budget), medians over ROUNDS.
//!
//! Run: `taskset -c 4 cargo bench -p inf-store --bench ordered`
//! Size override: `ORDERED_BENCH_N=1000000` (default 10M — the AC shape).
//! Row families: `ORDERED_BENCH_ROWS=fixed,var` (the default); `fixed32`
//! reads the shipped fanout alone.

use std::hint::black_box;
use std::time::Instant;

use inf_store::{
    AliasView, Fixed8, KeyScheme, OrderedCursor, OrderedMap, OrderedMapError, PkRef, VarKey,
};

mod corpus;

use corpus::{Shape, entry_count, median, mix, new_map, shuffle};

const ROUNDS: usize = 15;
const HOT_SET: usize = 100_000;
// A 1k-key sweep alone lasts too little time for a stable comparison.
const PROBE_OPS_PER_ROUND_MIN: usize = 1_000_000;

struct XorShift(u64);

impl XorShift {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
}

/// Build a fixed8 tree of `n` pairs; returns the tree and its key set.
fn build_fixed<const F: usize>(n: usize, sequential: bool) -> (OrderedMap<Fixed8, F>, Vec<u64>) {
    let mut map = new_map();
    let mut keys = Vec::with_capacity(n);
    let mut rng = XorShift(0xBEEF_0001);
    let started = Instant::now();
    // Convention: entry_ref == key, so probes can name the exact pair
    // (contains() is pair-exact) and every probe below is a hit.
    for i in 0..n {
        let key = if sequential { i as u64 } else { rng.next() };
        if map.insert(&key.to_be_bytes(), PkRef::from_key_hash(key)).expect("capacity") {
            keys.push(key);
        }
    }
    let per_insert = started.elapsed().as_nanos() as f64 / n as f64;
    assert_eq!(keys.len(), n, "every insert applied");
    let corpus = if sequential { "sequential" } else { "random" };
    println!("row=insert scheme=fixed8 fanout={F} corpus={corpus} n={n} ns_per_op={per_insert:.3}");
    (map, keys)
}

/// Point probes over a shuffled hot subset (cache-warm after round 1).
fn bench_probe<const F: usize>(
    map: &OrderedMap<Fixed8, F>,
    keys: &[u64],
    hot_set: usize,
    scalar: bool,
) -> f64 {
    let mut hot: Vec<u64> = keys.iter().copied().take(hot_set.min(keys.len())).collect();
    shuffle(&mut hot, 0xBEEF_0002);
    let sweeps = PROBE_OPS_PER_ROUND_MIN.div_ceil(hot.len());
    let ops = sweeps * hot.len();
    let mut rounds = Vec::with_capacity(ROUNDS);
    // The first sweep group warms precisely the measured working set.
    for round in 0..=ROUNDS {
        let started = (round != 0).then(Instant::now);
        let mut found = 0u64;
        for _ in 0..sweeps {
            for &key in &hot {
                let bytes = key.to_be_bytes();
                let pk_ref = PkRef::from_key_hash(black_box(key));
                let hit = if scalar {
                    map.contains_scalar_search(black_box(&bytes), pk_ref)
                } else {
                    map.contains(black_box(&bytes), pk_ref)
                };
                found += u64::from(hit);
            }
        }
        // Guard: a miss path is a different measurement — refuse it.
        assert_eq!(found, ops as u64, "every probe must hit");
        if let Some(started) = started {
            rounds.push(started.elapsed().as_nanos() as f64 / ops as f64);
        }
    }
    let search = if scalar { "count" } else { "early" };
    for (round, ns_per_op) in rounds.iter().enumerate() {
        println!(
            "sample=probe fanout={F} hot_set={hot_set} search={search} round={round} \
             ops={ops} ns_per_op={ns_per_op:.6}"
        );
    }
    median(rounds)
}

/// Full-scan cursor sweep: amortized ns per `next()`.
fn bench_next<S: KeyScheme, const F: usize>(map: &OrderedMap<S, F>) -> f64 {
    let mut rounds = Vec::with_capacity(5);
    for _ in 0..5 {
        let mut cursor = OrderedCursor::from_start();
        let started = Instant::now();
        let mut n = 0u64;
        while let Some((key, entry_ref)) = cursor.next(map) {
            black_box((key, entry_ref));
            n += 1;
        }
        rounds.push(started.elapsed().as_nanos() as f64 / n as f64);
    }
    median(rounds)
}

fn fixed_rows<const F: usize>(n: usize) {
    let (map, keys) = build_fixed::<F>(n, false);
    // Three hot-set widths: 1k (everything cache-resident — the floor),
    // 10k (upper levels + probed leaves mostly resident — the budget's
    // "hot"), 100k (leaf working set past L3 — the DRAM-facing shape,
    // reported beside it, never blended).
    for hot_set in [1_000usize, 10_000, HOT_SET] {
        let early = bench_probe(&map, &keys, hot_set, false);
        let count = bench_probe(&map, &keys, hot_set, true);
        println!(
            "row=probe scheme=fixed8 fanout={F} hot_set={hot_set} search=early \
             ns_per_op={early:.3}"
        );
        println!(
            "row=probe scheme=fixed8 fanout={F} hot_set={hot_set} search=count \
             ns_per_op={count:.3}"
        );
    }
    let next = bench_next(&map);
    println!("row=next scheme=fixed8 fanout={F} ns_per_op={next:.3}");
    drop(map);
    build_fixed::<F>(n, true);
}

/// Keys are made untimed, this many at a time.
const KEY_BATCH: u64 = 4096;

/// Runs `op` on entries `0..n` in `order`, timing the calls alone; stops at
/// the first refusal. Answers the entries done and the ns per entry.
fn timed_over(
    n: u64,
    shape: Shape,
    order: impl Fn(u64) -> u64,
    mut op: impl FnMut(&[u8], u64) -> bool,
) -> (u64, f64) {
    let mut keys: Vec<(Vec<u8>, u64)> = (0..KEY_BATCH).map(|_| (Vec::new(), 0)).collect();
    let (mut done, mut spent) = (0u64, 0u128);
    while done < n {
        let batch = KEY_BATCH.min(n - done);
        for (slot, (key, i)) in keys.iter_mut().take(batch as usize).enumerate() {
            *i = order(done + slot as u64);
            shape.key(*i, key);
        }
        let started = Instant::now();
        let mut held = 0u64;
        for (key, i) in keys.iter().take(batch as usize) {
            if !op(black_box(key), *i) {
                break;
            }
            held += 1;
        }
        spent += started.elapsed().as_nanos();
        done += held;
        if held < batch {
            break;
        }
    }
    (done, spent as f64 / done as f64)
}

fn fill_var<const F: usize>(map: &mut OrderedMap<VarKey, F>, n: u64, shape: Shape) -> (u64, f64) {
    timed_over(
        n,
        shape,
        |at| at,
        |key, i| match map.insert(key, PkRef::from_key_hash(i)) {
            Ok(inserted) => {
                assert!(inserted, "every entry is its own pair");
                true
            }
            Err(OrderedMapError::HeapFull) => false,
            Err(other) => panic!("the fill was refused: {other:?}"),
        },
    )
}

/// Mixed keys are timed at a count every heap under comparison holds.
const MIXED_TIMED_MAX: u64 = 7_000_000;

/// `row=insert|probe|next|remove scheme=var`, one shape, the shipped fanout.
fn var_timed_rows(n: u64, shape: Shape) {
    let corpus = shape.name();
    let n = if matches!(shape, Shape::Mixed) { n.min(MIXED_TIMED_MAX) } else { n };
    let mut map: OrderedMap<VarKey, 32> = new_map();
    let (held, insert) = fill_var(&mut map, n, shape);
    println!("row=insert scheme=var corpus={corpus} n={held} ns_per_op={insert:.3}");
    for hot_set in [10_000u64, HOT_SET as u64] {
        let probe = bench_probe_var(&map, shape, held, hot_set.min(held));
        println!(
            "row=probe scheme=var corpus={corpus} n={held} hot_set={hot_set} ns_per_op={probe:.3}"
        );
    }
    let next = bench_next(&map);
    println!("row=next scheme=var corpus={corpus} n={held} ns_per_op={next:.3}");
    // A stride coprime to every count below it visits each entry once.
    let stride = 0x9E37_79B1u64;
    let (removed, remove) = timed_over(
        held,
        shape,
        |at| ((u128::from(at) * u128::from(stride)) % u128::from(held)) as u64,
        |key, i| {
            let pk_ref = PkRef::from_key_hash(i);
            assert!(
                map.remove(key, pk_ref, &AliasView::unaliased_for_tests(pk_ref)),
                "every removed entry was held"
            );
            true
        },
    );
    assert_eq!(removed, held);
    println!("row=remove scheme=var corpus={corpus} n={held} ns_per_op={remove:.3}");
}

fn bench_probe_var<const F: usize>(
    map: &OrderedMap<VarKey, F>,
    shape: Shape,
    held: u64,
    hot_set: u64,
) -> f64 {
    let mut hot: Vec<(Vec<u8>, u64)> = (0..hot_set)
        .map(|at| {
            let i = mix(at) % held;
            let mut key = Vec::new();
            shape.key(i, &mut key);
            (key, i)
        })
        .collect();
    shuffle(&mut hot, 0xBEEF_0004);
    let sweeps = PROBE_OPS_PER_ROUND_MIN.div_ceil(hot.len());
    let ops = sweeps * hot.len();
    let mut rounds = Vec::with_capacity(ROUNDS);
    for round in 0..=ROUNDS {
        let started = Instant::now();
        let mut found = 0u64;
        for _ in 0..sweeps {
            for (key, i) in &hot {
                found += u64::from(map.contains(black_box(key), PkRef::from_key_hash(*i)));
            }
        }
        assert_eq!(found, ops as u64, "every probe must hit");
        if round > 0 {
            rounds.push(started.elapsed().as_nanos() as f64 / ops as f64);
        }
    }
    median(rounds)
}

fn main() {
    let n = entry_count();
    let rows = std::env::var("ORDERED_BENCH_ROWS").unwrap_or_else(|_| "fixed,var".into());
    let wants = |family: &str| rows.split(',').any(|row| row == family);
    println!("# ordered bench: n={n} rounds={ROUNDS} hot_set={HOT_SET}");
    println!("# probe_ops_per_round_min={PROBE_OPS_PER_ROUND_MIN} warmup_rounds=1");
    if wants("fixed") {
        fixed_rows::<64>(n);
    }
    if wants("fixed") || wants("fixed32") {
        fixed_rows::<32>(n);
    }
    if wants("var") {
        for shape in [
            Shape::Length(48),
            Shape::Mixed,
            Shape::Shared { length: 137, run: 64 },
            Shape::Documents { length: 73, each: 64 },
        ] {
            var_timed_rows(n as u64, shape);
        }
    }
    println!("# done");
}
