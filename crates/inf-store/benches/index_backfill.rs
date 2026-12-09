#![allow(
    clippy::disallowed_methods,
    reason = "bench target: the wall clock is the instrument and the environment its knob, not \
              cell code"
)]
//! M4.5-S05 backfill gate bench (§4.1): ≥ 500k entries/s/cell **with**
//! foreground p99.9 < 2 ms in the same run — both numbers, one run
//! (the co-gate; plan S05 AC 1).
//!
//! Method: build a 10M-document corpus with no index declared, declare
//! one f64 chain index (`$.price` — one entry per document, so the walk
//! rate *is* the entry rate), then drive plane-shaped MAINTAIN ticks
//! (`max_docs = 1024`, the plane's hard cap) to completion while
//! foreground traffic interleaves between slices — bracketed `JSON.SET`
//! plus `GET` on corpus keys, so the mutations race the walk through
//! the real hook.
//!
//! Foreground latency uses the worst-case arrival model: a command
//! arriving during a slice queues behind it, so each sampled op's
//! reported latency is (preceding slice duration + its own execution).
//! The p99.9 of that distribution is the co-gate number — honest about
//! the stall a slice can impose, not just op cost on an idle cell.
//!
//! The store's shapes (ADR-0223 falsifier 6): with `INF_BACKFILL_INDEXES=n`
//! the corpus is `INF_BACKFILL_DOCS` documents (`SHAPE_DOCS` unless set; any
//! other count prints `row=shape_gate`'s verdict as `SMOKE(…)`) of at most 1
//! KiB, `{"f0":0, …, "f63":63, "pad":"x…"}`, written while the first n − 1
//! indexes (`$.f0` …) are converged, each then flipped catalog-`Ready` as the
//! plane does, so its job retires, and the walk is the last one's, its
//! foreground `JSON.SET`s rewriting every field. Each shape runs three
//! replicates beside three of its control, one index over the same documents,
//! in the same binary. `row=shape_gate` reads `VACUOUS` unless the shape's runs
//! counted nothing (`idx_prune_counted` 0, walk and foreground: D15's count is
//! skipped under T) and the liveness leg's walk counts 63 a document scanned
//! (64 indexes over 2 KiB, the last walk's ticks alone), `VOID` when the
//! shape's or the control's replicates' walk rates spread past
//! `SHAPE_SPREAD_MAX` or the control loses the co-gate, `REJECT` when the
//! shape's median replicate loses it, else `PASS`. The liveness leg's planted
//! red: under `inf_canary_prune_threshold_loose` it reads 0.
//!
//! Run: `taskset -c 4 cargo bench -p inf-store --bench index_backfill`, with
//! `INF_BACKFILL_INDEXES=4` or `=64` for a shape.
//! Artifact: 3 replicates recorded under `.artifacts/m4.5/s05/`.

use std::hint::black_box;
use std::time::Instant;

use inf_doc::path::compile;
use inf_doc::{CanonicalDoc, JsonParser};
use inf_foundation::time::Nanos;
use inf_store::{
    AttachState, BackfillBudget, IndexId, IndexKeyType, IndexSpec, IndexState, Keyspace, NsId,
    StoreConfig,
};

const DOCS: u64 = 10_000_000;
/// The plane's per-tick cap (`MAX_BACKFILL_DOCS_PER_TICK`).
const SLICE_DOCS: u32 = 1024;
const SLICE_STEPS: u32 = 8192;
/// Foreground ops sampled after every slice.
const FG_PER_SLICE: usize = 4;
/// The co-gate.
const RATE_MIN: f64 = 500_000.0;
const P999_NS_MAX: u64 = 2_000_000;
/// The shapes' corpus unless `INF_BACKFILL_DOCS` sets it, and their replicates.
const SHAPE_DOCS: u64 = 1_000_000;
const SHAPE_REPLICATES: usize = 3;
/// The spread budget: three pinned replicates' walk rates, the shape's and
/// the control's each, within this share of their slowest.
const SHAPE_SPREAD_MAX: f64 = 0.05;
/// The liveness leg: 64 indexes over 2 KiB, past T, each document of the last
/// walk counted under the 63 others (ADR-0223 D15).
const LIVE_INDEXES: u32 = 64;
const LIVE_BYTES: usize = 2_048;
const LIVE_DOCS: u64 = 2_000;
const LIVE_COUNTED_PER_DOC: u64 = 63;

fn parse(json: &str) -> Vec<u8> {
    JsonParser::new().parse(json.as_bytes()).expect("valid bench JSON")
}

fn key_of(i: u64) -> Vec<u8> {
    format!("doc:{i:07}").into_bytes()
}

fn quantile(sorted: &[u64], q: f64) -> u64 {
    if sorted.is_empty() {
        return 0;
    }
    let at = ((sorted.len() as f64 - 1.0) * q).round() as usize;
    sorted[at]
}

fn env_count(name: &str) -> Option<u64> {
    let value = std::env::var(name).ok()?;
    Some(value.parse().unwrap_or_else(|_| panic!("{name} is a count, not {value:?}")))
}

/// An index on `path`, declared: queued until a tick's sync makes its job.
fn declare(ks: &mut Keyspace, ns: NsId, id: u32, path: &str, key_type: IndexKeyType) {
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

/// A bracketed `JSON.SET`, the hook measuring every index of the store.
fn set(ks: &mut Keyspace, ns: NsId, key: &[u8], doc: &CanonicalDoc<'_>, now: Nanos) {
    ks.idx_bracket_enter(ns).expect("the guard is free");
    let bracket = ks.idx_bracket_begin(ns, &[key], None).expect("headroom");
    ks.db_mut(0).json_set(key, black_box(doc), Default::default(), now).expect("set");
    ks.idx_bracket_commit(ns, bracket);
    ks.idx_bracket_exit(ns);
}

/// One walk to `Ready` with the foreground racing it between slices.
struct Walk {
    walk_ns: u64,
    wall_ns: u64,
    entries: u64,
    docs_scanned: u64,
    slices: u64,
    slice_max_ns: u64,
    /// Foreground latencies under the queued-arrival model, sorted.
    fg_lat_ns: Vec<u64>,
    /// `idx_prune_counted` over the walk's ticks alone.
    counted: u64,
    /// `idx_prune_counted` over the walk and its foreground.
    counted_total: u64,
}

impl Walk {
    fn rate(&self) -> f64 {
        self.docs_scanned as f64 / (self.walk_ns as f64 / 1e9)
    }

    fn p999(&self) -> u64 {
        quantile(&self.fg_lat_ns, 0.999)
    }

    fn gate(&self) -> bool {
        self.rate() >= RATE_MIN && self.p999() < P999_NS_MAX
    }
}

/// Drives plane-shaped ticks until index `id` is `Ready`, `FG_PER_SLICE`
/// foreground ops after each slice: a bracketed `JSON.SET` of `docs`' two,
/// then a `GET`, on corpus keys of `0..corpus`.
fn walk(ks: &mut Keyspace, id: u32, corpus: u64, docs: [&CanonicalDoc<'_>; 2]) -> Walk {
    let (ns, now) = (NsId(0), Nanos(1_000_000_000));
    let counted = ks.idx_counters_total().prune_counted;
    let budget = BackfillBudget { max_docs: SLICE_DOCS, max_steps: SLICE_STEPS };
    let mut out = Walk {
        walk_ns: 0,
        wall_ns: 0,
        entries: 0,
        docs_scanned: 0,
        slices: 0,
        slice_max_ns: 0,
        fg_lat_ns: Vec::with_capacity(1 << 16),
        counted: 0,
        counted_total: 0,
    };
    let mut fg_rng = 0x5EED_0512u64;
    let wall_started = Instant::now();
    loop {
        let before = ks.idx_counters_total().prune_counted;
        let slice_started = Instant::now();
        let stats = ks.idx_backfill_tick(now, budget);
        let slice_ns = slice_started.elapsed().as_nanos() as u64;
        out.counted += ks.idx_counters_total().prune_counted - before;
        out.walk_ns += slice_ns;
        out.slice_max_ns = out.slice_max_ns.max(slice_ns);
        out.entries += stats.entries_inserted;
        out.docs_scanned += stats.docs_scanned;
        out.slices += 1;
        let done = ks.idx_registry().cell_state(IndexId(id)) == Some(IndexState::Ready);
        // Foreground between slices: worst-case arrival queues behind
        // the slice just measured.
        for f in 0..FG_PER_SLICE {
            fg_rng = fg_rng.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
            let key = key_of(fg_rng % corpus);
            let op_started = Instant::now();
            if f % 2 == 0 {
                set(ks, ns, &key, docs[usize::from(fg_rng & 2 != 0)], now);
            } else {
                black_box(ks.db_mut(0).json_get(&key, now).expect("type").is_some());
            }
            let op_ns = op_started.elapsed().as_nanos() as u64;
            out.fg_lat_ns.push(slice_ns + op_ns);
        }
        if done {
            break;
        }
    }
    out.wall_ns = wall_started.elapsed().as_nanos() as u64;
    out.fg_lat_ns.sort_unstable();
    out.counted_total = ks.idx_counters_total().prune_counted - counted;
    out
}

/// S05's corpus and its one f64 index, the lines its artifact records.
fn s05_row() {
    let ns = NsId(0);
    let mut ks = Keyspace::new(
        StoreConfig::default(),
        &inf_foundation::bounded::CapCensus::new(inf_foundation::CellId(0)).0,
    );
    let now = Nanos(1_000_000_000);

    // ---- corpus (no index exists yet — the population the walk covers)
    let build_started = Instant::now();
    let bytes_a = parse(r#"{"price":1234.5,"pad":"xxxxxxxxxxxxxxxx"}"#);
    let bytes_b = parse(r#"{"price":77.5,"pad":"yyyyyyyyyyyyyyyy"}"#);
    // Receipts built once, outside every timed section.
    let doc_a = CanonicalDoc::validate(&bytes_a).expect("canonical fixture");
    let doc_b = CanonicalDoc::validate(&bytes_b).expect("canonical fixture");
    for i in 0..DOCS {
        let key = key_of(i);
        let doc = if i % 2 == 0 { &doc_a } else { &doc_b };
        ks.db_mut(0).json_set(&key, doc, Default::default(), now).expect("corpus set");
    }
    println!(
        "corpus: {DOCS} docs in {:.1}s ({} MiB attributed)",
        build_started.elapsed().as_secs_f64(),
        ks.used_bytes() >> 20
    );

    // ---- declare + walk to completion, foreground racing between slices
    declare(&mut ks, ns, 1, "$.price", IndexKeyType::F64);
    let walked = walk(&mut ks, 1, DOCS, [&doc_a, &doc_b]);

    // The gate rate counts entries the walk *processed* (docs × 1 entry
    // each): foreground SETs racing the walk insert some entries through
    // the hook first, so the walk's fresh-insert count runs below the
    // corpus by exactly the raced share (idempotence at work — reported).
    let lat = &walked.fg_lat_ns;
    println!(
        "backfill: {} entries processed ({} fresh, rest raced by the \
         hook) in {} slices; walk {:.2}s → {:.0} entries/s walk-time, \
         {:.0} entries/s wall",
        walked.docs_scanned,
        walked.entries,
        walked.slices,
        walked.walk_ns as f64 / 1e9,
        walked.rate(),
        walked.docs_scanned as f64 / (walked.wall_ns as f64 / 1e9)
    );
    println!(
        "slice: max {:.3} ms (cap {SLICE_DOCS} docs); foreground (queued-arrival model, \
         {} samples): p50 {:.3} ms · p99 {:.3} ms · p99.9 {:.3} ms · max {:.3} ms",
        walked.slice_max_ns as f64 / 1e6,
        lat.len(),
        quantile(lat, 0.50) as f64 / 1e6,
        quantile(lat, 0.99) as f64 / 1e6,
        walked.p999() as f64 / 1e6,
        *lat.last().unwrap_or(&0) as f64 / 1e6,
    );
    let rate_ok = walked.rate() >= RATE_MIN;
    let lat_ok = walked.p999() < P999_NS_MAX;
    println!(
        "co-gate: entries/s {} (≥ {RATE_MIN:.0}) · foreground p99.9 {} (< {:.3} ms) → {}",
        if rate_ok { "PASS" } else { "FAIL" },
        if lat_ok { "PASS" } else { "FAIL" },
        P999_NS_MAX as f64 / 1e6,
        if rate_ok && lat_ok { "PASS" } else { "FAIL" }
    );
    // Completeness: one entry per live document, whichever side (walk or
    // hook) inserted it — the convergence property, asserted on the tree.
    let tree_len = ks.idx_tree(ns, IndexId(1)).expect("attached").len();
    assert_eq!(tree_len, DOCS, "one entry per document at convergence");
}

/// `{"f0":v, …, "f63":v + 63, "pad":"x…"}`, its plain image at most `bytes`.
fn fields_doc(bytes: usize, v: u64) -> Vec<u8> {
    let fields: Vec<String> = (0..64).map(|f| format!(r#""f{f}":{}"#, v + f)).collect();
    let bare = parse(&format!(r#"{{{},"pad":""}}"#, fields.join(",")));
    let pad = "x".repeat(bytes.saturating_sub(bare.len() + 8));
    let doc = parse(&format!(r#"{{{},"pad":"{pad}"}}"#, fields.join(",")));
    assert!(doc.len() <= bytes, "{} B over {bytes}", doc.len());
    doc
}

/// The walk of the last of `indexes` over `docs` documents of at most
/// `bytes`, written while the others were converged.
fn shape_walk(indexes: u32, bytes: usize, docs: u64) -> Walk {
    let (ns, now) = (NsId(0), Nanos(1_000_000_000));
    let mut ks = Keyspace::new(
        StoreConfig::default(),
        &inf_foundation::bounded::CapCensus::new(inf_foundation::CellId(0)).0,
    );
    for id in 1..indexes {
        declare(&mut ks, ns, id, &format!("$.f{}", id - 1), IndexKeyType::I64);
        // Walked over the empty store before any write: converged, measured.
        ks.idx_backfill_tick(now, BackfillBudget::default());
        assert_eq!(ks.idx_phase(ns, IndexId(id)), Some(AttachState::Converged), "index {id}");
        // The catalog flips `Ready`, as the plane's does once every cell
        // reports, so the next tick retires the job (ADR-0216 D7).
        let catalog = ks.idx_registry_mut().set_catalog_state(IndexId(id), IndexState::Ready);
        catalog.expect("Backfilling → Ready is an ADR-0075 D3 edge");
    }
    let (bytes_a, bytes_b) = (fields_doc(bytes, 0), fields_doc(bytes, 1_000));
    let doc_a = CanonicalDoc::validate(&bytes_a).expect("canonical fixture");
    let doc_b = CanonicalDoc::validate(&bytes_b).expect("canonical fixture");
    for i in 0..docs {
        set(&mut ks, ns, &key_of(i), if i % 2 == 0 { &doc_a } else { &doc_b }, now);
    }
    declare(&mut ks, ns, indexes, &format!("$.f{}", indexes - 1), IndexKeyType::I64);
    let walked = walk(&mut ks, indexes, docs, [&doc_a, &doc_b]);
    let tree_len = ks.idx_tree(ns, IndexId(indexes)).expect("attached").len();
    assert_eq!(tree_len, docs, "one entry per document at convergence");
    walked
}

fn print_replicate(label: &str, replicate: usize, walked: &Walk) {
    println!(
        "row={label} replicate={replicate} entries_per_s={:.0} p999_ms={:.3} slice_max_ms={:.3} \
         slices={} counted_walk={} counted_total={} gate={}",
        walked.rate(),
        walked.p999() as f64 / 1e6,
        walked.slice_max_ns as f64 / 1e6,
        walked.slices,
        walked.counted,
        walked.counted_total,
        if walked.gate() { "PASS" } else { "FAIL" }
    );
}

/// The replicate of the median walk rate.
fn median_walk(mut walks: Vec<Walk>) -> Walk {
    walks.sort_by(|a, b| a.rate().partial_cmp(&b.rate()).expect("no NaN rates"));
    walks.swap_remove(walks.len() / 2)
}

/// The replicates' walk-rate spread, (max − min) / min.
fn rate_spread(walks: &[Walk]) -> f64 {
    let rates = walks.iter().map(Walk::rate);
    let (min, max) = rates.fold((f64::MAX, 0.0f64), |(lo, hi), r| (lo.min(r), hi.max(r)));
    (max - min) / min
}

/// S05's co-gate on a store of `indexes` indexes (ADR-0223 falsifier 6).
fn shape_rows(indexes: u32) {
    let docs = env_count("INF_BACKFILL_DOCS").unwrap_or(SHAPE_DOCS);
    println!("# shape indexes={indexes} doc_bytes<=1024 docs={docs} replicates={SHAPE_REPLICATES}");
    let live = shape_walk(LIVE_INDEXES, LIVE_BYTES, LIVE_DOCS);
    // Exact: the walk's ticks count 63 a document they scanned, no more.
    let live_ok = live.docs_scanned > 0 && live.counted == LIVE_COUNTED_PER_DOC * live.docs_scanned;
    println!(
        "row=shape_liveness indexes={LIVE_INDEXES} doc_bytes<={LIVE_BYTES} docs={LIVE_DOCS} \
         counted_walk={} counted_total={} docs_scanned={} want={LIVE_COUNTED_PER_DOC}_per_doc {}",
        live.counted,
        live.counted_total,
        live.docs_scanned,
        if live_ok { "LIVE" } else { "RED" }
    );
    let (mut shapes, mut controls) = (Vec::new(), Vec::new());
    for replicate in 0..SHAPE_REPLICATES {
        let control = shape_walk(1, 1_024, docs);
        print_replicate("shape_control", replicate, &control);
        controls.push(control);
        let shape = shape_walk(indexes, 1_024, docs);
        print_replicate("shape", replicate, &shape);
        shapes.push(shape);
    }
    let counted: u64 = shapes.iter().map(|walked| walked.counted_total).sum();
    let (spread, control_spread) = (rate_spread(&shapes), rate_spread(&controls));
    let (shape, control) = (median_walk(shapes), median_walk(controls));
    let spread_over = spread.max(control_spread) > SHAPE_SPREAD_MAX;
    let verdict = match () {
        () if counted != 0 || !live_ok => "VACUOUS",
        () if spread_over || !control.gate() => "VOID",
        () if !shape.gate() => "REJECT",
        () => "PASS",
    };
    // F4 is claimed at `SHAPE_DOCS`: a run at another count is a smoke.
    let verdict = if docs == SHAPE_DOCS { verdict.to_owned() } else { format!("SMOKE({verdict})") };
    println!(
        "row=shape_gate indexes={indexes} docs={docs} entries_per_s={:.0} p999_ms={:.3} \
         spread={:.4} control_entries_per_s={:.0} control_p999_ms={:.3} control_spread={:.4} \
         spread_max={SHAPE_SPREAD_MAX} counted={counted} gate={RATE_MIN:.0}/{:.3} {verdict}",
        shape.rate(),
        shape.p999() as f64 / 1e6,
        spread,
        control.rate(),
        control.p999() as f64 / 1e6,
        control_spread,
        P999_NS_MAX as f64 / 1e6,
    );
}

fn main() {
    match env_count("INF_BACKFILL_INDEXES") {
        None => s05_row(),
        Some(indexes) => {
            let indexes = u32::try_from(indexes).expect("an index count");
            assert!((2..=64).contains(&indexes), "a shape holds 2 to 64 indexes");
            shape_rows(indexes);
        }
    }
}
