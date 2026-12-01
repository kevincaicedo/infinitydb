#![allow(
    clippy::disallowed_methods,
    reason = "bench target: the wall clock is the instrument, not cell code"
)]
//! M4.5-S01 budget bench (§4.1): ordered-map point probe, range next(),
//! the leaf-fanout 32-vs-64 A/B, the SIMD-vs-scalar leaf-search A/B, and
//! bytes/entry attribution at N entries — the §7 memory gate measured
//! early, on random AND sequential (rightmost-split) corpora.
//!
//! Custom harness (the `store`/`resolver` bench precedent): steady-state
//! sweeps over a shuffled hot working set (the "hot" qualifier in the
//! ≤ 150 ns budget), medians over ROUNDS.
//!
//! The string rows price what a suffix heap and a separator cost (ADR-0214):
//! insert, probe, `next` and remove over keys of one length, of mixed
//! lengths, sharing a run, and one value under many documents; and the
//! overhead per entry, total bytes less the key's own, at every key shape
//! the memory gate binds. A row whose keys pass what the heap can address
//! ends at the heap's refusal and prints the entries it reached. How full
//! the leaves are depends on the order pairs arrive in, so the `orders`
//! family reads the same shapes by it.
//!
//! Run: `taskset -c 4 cargo bench -p inf-store --bench ordered`
//! Size override: `ORDERED_BENCH_N=1000000` (default 10M — the AC shape).
//! Row families: `ORDERED_BENCH_ROWS=fixed,var,memory,orders` (default all
//! but `orders`).
//! Artifact: 3–5 replicates recorded under `.artifacts/m4.5/s01/`.

use std::hint::black_box;
use std::time::Instant;

use inf_store::{
    AliasView, Fixed8, InstanceIssuer, KeyScheme, ORDERED_KEY_MAX, OrderedCursor, OrderedMap,
    OrderedMapError, PkRef, VarKey,
};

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

fn shuffle<T>(items: &mut [T], mut seed: u64) {
    for i in (1..items.len()).rev() {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        items.swap(i, (seed % (i as u64 + 1)) as usize);
    }
}

fn median(mut xs: Vec<f64>) -> f64 {
    xs.sort_by(|a, b| a.partial_cmp(b).unwrap());
    xs[xs.len() / 2]
}

fn entry_count() -> usize {
    std::env::var("ORDERED_BENCH_N").ok().and_then(|v| v.parse().ok()).unwrap_or(10_000_000)
}

/// Build a fixed8 tree of `n` pairs; returns the tree and its key set.
fn build_fixed<const F: usize>(n: usize, sequential: bool) -> (OrderedMap<Fixed8, F>, Vec<u64>) {
    let mut map = OrderedMap::new(InstanceIssuer::new().mint());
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
    let corpus = if sequential { "sequential" } else { "random" };
    println!("row=insert scheme=fixed8 fanout={F} corpus={corpus} n={n} ns_per_op={per_insert:.1}");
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

fn report_memory<S: KeyScheme, const F: usize>(map: &OrderedMap<S, F>, scheme: &str, corpus: &str) {
    let memory = map.memory();
    let per_entry = memory.total_bytes() as f64 / memory.entries as f64;
    println!(
        "row=memory scheme={scheme} fanout={F} corpus={corpus} entries={} \
         total_bytes={} slack_bytes={} bytes_per_entry={per_entry:.2}",
        memory.entries,
        memory.total_bytes(),
        memory.slack_bytes,
    );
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
             ns_per_op={early:.1}"
        );
        println!(
            "row=probe scheme=fixed8 fanout={F} hot_set={hot_set} search=count \
             ns_per_op={count:.1}"
        );
    }
    let next = bench_next(&map);
    println!("row=next scheme=fixed8 fanout={F} ns_per_op={next:.2}");
    report_memory(&map, "fixed8", "random");
    drop(map);

    let (map, _) = build_fixed::<F>(n, true);
    report_memory(&map, "fixed8", "sequential");
}

/// One string key shape of the memory gate (ADR-0214): every entry's key is
/// a pure function of its ordinal, so nothing holds the key set in memory.
#[derive(Clone, Copy)]
enum Shape {
    /// Keys of one length, each its own.
    Length(usize),
    /// Keys of one length that share their first bytes.
    Shared { length: usize, run: usize },
    /// Values of one length, each under this many documents.
    Documents { length: usize, each: u64 },
    /// Each key its own, 9 to 1,024 bytes.
    Mixed,
}

impl Shape {
    fn name(self) -> String {
        match self {
            Shape::Length(length) => format!("len{length}"),
            Shape::Shared { length, run } => format!("len{length}-shared{run}"),
            Shape::Documents { length, each } => format!("len{length}-docs{each}"),
            Shape::Mixed => "mixed".to_string(),
        }
    }

    /// The key of entry `i`: filler, the entry's own 8 bytes, more filler.
    fn key(self, i: u64, out: &mut Vec<u8>) {
        let (length, at, value) = match self {
            Shape::Length(length) => (length, 0, i),
            Shape::Shared { length, run } => (length, run, i),
            Shape::Documents { length, each } => (length, 0, i / each),
            Shape::Mixed => {
                let span = (ORDERED_KEY_MAX - 9 + 1) as u64;
                (9 + (mix(i ^ 0xBEEF_0005) % span) as usize, 0, i)
            }
        };
        out.clear();
        out.resize(length, 0x5A);
        out[at..at + 8].copy_from_slice(&mix(value).to_be_bytes());
    }
}

/// A bijection of `u64`, so distinct ordinals give distinct keys.
fn mix(mut x: u64) -> u64 {
    x ^= x >> 30;
    x = x.wrapping_mul(0xBF58_476D_1CE4_E5B9);
    x ^= x >> 27;
    x = x.wrapping_mul(0x94D0_49BB_1331_11EB);
    x ^ (x >> 31)
}

/// The order a fill's pairs arrive in.
#[derive(Clone, Copy, PartialEq)]
enum Order {
    /// Ordinals in turn: values in random order, each value's documents one
    /// after another.
    Arrival,
    /// Keys ascending.
    Key,
    /// Pairs of value and document in random order.
    Shuffled,
    /// One document a value, in turn over the values.
    Rounds,
}

impl Order {
    fn name(self) -> &'static str {
        match self {
            Order::Arrival => "arrival",
            Order::Key => "key",
            Order::Shuffled => "shuffled",
            Order::Rounds => "rounds",
        }
    }

    /// The ordinal of the pair that arrives `at`-th of `n`.
    fn ordinal(self, at: u64, n: u64, each: u64) -> u64 {
        match self {
            Order::Arrival | Order::Key => at,
            Order::Shuffled => permuted(at, n),
            Order::Rounds => (at % (n / each)) * each + at / (n / each),
        }
    }
}

/// A permutation of `0..n`: mixing steps over `n`'s bits, walked until it is
/// back inside.
fn permuted(at: u64, n: u64) -> u64 {
    let bits = u64::BITS - (n - 1).leading_zeros();
    let mask = (1u64 << bits) - 1;
    let mut x = at;
    loop {
        for multiplier in [0xBF58_476D_1CE4_E5B9u64, 0x94D0_49BB_1331_11EB, 0x9E37_79B9_7F4A_7C15] {
            x ^= x >> (bits / 2 + 1);
            x = x.wrapping_mul(multiplier) & mask;
        }
        if x < n {
            return x;
        }
    }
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

/// `row=insert|probe|next|remove scheme=var`, one shape, the shipped fanout.
fn var_timed_rows(n: u64, shape: Shape) {
    let corpus = shape.name();
    let mut map: OrderedMap<VarKey, 32> = OrderedMap::new(InstanceIssuer::new().mint());
    let (held, insert) = fill_var(&mut map, n, shape);
    println!("row=insert scheme=var corpus={corpus} n={held} ns_per_op={insert:.1}");
    for hot_set in [10_000u64, HOT_SET as u64] {
        let probe = bench_probe_var(&map, shape, held, hot_set.min(held));
        println!(
            "row=probe scheme=var corpus={corpus} n={held} hot_set={hot_set} ns_per_op={probe:.1}"
        );
    }
    let next = bench_next(&map);
    println!("row=next scheme=var corpus={corpus} n={held} ns_per_op={next:.2}");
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
    println!("row=remove scheme=var corpus={corpus} n={held} ns_per_op={remove:.1}");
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

/// `row=overhead`: total bytes less the key's own, at one shape.
fn overhead_row<const F: usize>(n: u64, shape: Shape) {
    let mut map: OrderedMap<VarKey, F> = OrderedMap::new(InstanceIssuer::new().mint());
    let (held, _) = fill_var(&mut map, n, shape);
    print_overhead(&map, held, shape, "");
}

/// `row=overhead` of one shape by the order its pairs arrive in. A
/// document's ref is a hash of its key: `hashed`; `ordinal` refs ascend with
/// the documents instead. A fill the heap refuses is made again at fewer
/// values, so that each has its documents.
fn order_row<const F: usize>(n: u64, shape: Shape, order: Order, hashed: bool) {
    let each = match shape {
        Shape::Documents { each, .. } => each,
        Shape::Length(_) | Shape::Shared { .. } | Shape::Mixed => 1,
    };
    let mut count = n - n % each;
    loop {
        let mut map: OrderedMap<VarKey, F> = OrderedMap::new(InstanceIssuer::new().mint());
        let mut key = Vec::new();
        let filled = (0..count).take_while(|at| {
            let i = order.ordinal(*at, count, each);
            shape.key(i, &mut key);
            if order == Order::Key {
                key[..8].copy_from_slice(&i.to_be_bytes());
            }
            let pk_ref = PkRef::from_key_hash(if hashed { mix(i ^ 0xBEEF_0006) } else { i });
            match map.insert(&key, pk_ref) {
                Ok(inserted) => {
                    assert!(inserted, "every pair is its own");
                    true
                }
                Err(OrderedMapError::HeapFull) => false,
                Err(other) => panic!("the fill was refused: {other:?}"),
            }
        });
        let held = filled.count() as u64;
        if held == count || each == 1 {
            let refs = if hashed { "hashed" } else { "ordinal" };
            let order = format!("order={} refs={refs} ", order.name());
            return print_overhead(&map, held, shape, &order);
        }
        count = held - held % each - each * (held / each / 512);
    }
}

fn print_overhead<const F: usize>(
    map: &OrderedMap<VarKey, F>,
    held: u64,
    shape: Shape,
    order: &str,
) {
    let mut key = Vec::new();
    let key_bytes: u64 = (0..held)
        .map(|i| {
            shape.key(i, &mut key);
            key.len() as u64
        })
        .sum();
    let memory = map.memory();
    let each = |bytes: u64| bytes as f64 / held as f64;
    println!(
        "row=overhead scheme=var fanout={F} corpus={} {order}entries={held} leaf={:.2} \
         internal={:.2} heap={:.2} slack={:.2} key={:.2} total={:.2} overhead={:.2}",
        shape.name(),
        each(memory.leaf_bytes),
        each(memory.internal_bytes),
        each(memory.heap_bytes),
        each(memory.slack_bytes),
        each(key_bytes),
        each(memory.total_bytes()),
        each(memory.total_bytes()) - each(key_bytes),
    );
}

fn memory_rows(n: usize) {
    // 16-byte string-shaped keys: 8-byte prefix + 8-byte heap suffix, at the
    // fanout the row was first measured at.
    let mut map: OrderedMap<VarKey, 64> = OrderedMap::new(InstanceIssuer::new().mint());
    let mut rng = XorShift(0xBEEF_0003);
    for i in 0..n {
        let mut key = [0u8; 16];
        key[..8].copy_from_slice(&rng.next().to_be_bytes());
        key[8..].copy_from_slice(&(i as u64).to_be_bytes());
        map.insert(&key, PkRef::from_key_hash(i as u64)).expect("capacity");
    }
    report_memory(&map, "var16", "random");
    drop(map);
    overhead_row::<64>(n as u64, Shape::Length(16));
    for length in [9, 12, 13, 16, 21, 24, 29, 48, 56, 73, 137, 416, 521, 925, 957, 1017] {
        overhead_row::<32>(n as u64, Shape::Length(length));
    }
    for (length, run) in [(137, 64), (957, 256), (1017, 1000)] {
        overhead_row::<32>(n as u64, Shape::Shared { length, run });
    }
    for length in [73, 1017] {
        overhead_row::<32>(n as u64, Shape::Documents { length, each: 64 });
    }
    overhead_row::<32>(n as u64, Shape::Mixed);
}

fn order_rows(n: u64) {
    for order in [Order::Arrival, Order::Key] {
        order_row::<32>(n, Shape::Length(16), order, false);
    }
    for length in [13, 73, 137, 925, 1017] {
        order_row::<32>(n, Shape::Length(length), Order::Arrival, false);
    }
    for length in [73, 1017] {
        for order in [Order::Shuffled, Order::Arrival, Order::Rounds] {
            for hashed in [false, true] {
                order_row::<32>(n, Shape::Documents { length, each: 64 }, order, hashed);
            }
        }
    }
}

fn main() {
    let n = entry_count();
    let rows = std::env::var("ORDERED_BENCH_ROWS").unwrap_or_else(|_| "fixed,var,memory".into());
    let wants = |family: &str| rows.split(',').any(|row| row == family);
    println!("# ordered bench: n={n} rounds={ROUNDS} hot_set={HOT_SET}");
    println!("# probe_ops_per_round_min={PROBE_OPS_PER_ROUND_MIN} warmup_rounds=1");
    if wants("fixed") {
        fixed_rows::<64>(n);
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
    if wants("memory") {
        memory_rows(n);
    }
    if wants("orders") {
        order_rows(n as u64);
    }
}
