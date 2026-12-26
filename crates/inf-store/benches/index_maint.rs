#![allow(
    clippy::disallowed_methods,
    reason = "bench target: the wall clock is the instrument and the environment its knob, not \
              cell code"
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
//!   **pair row is the difference** of these two. It is the warm pair: one
//!   document's two values, so two leaves of the tree, and the nodes over
//!   them, stay in cache whatever the tree holds.
//! - `cold_set_zero_index`, `cold_set_one_index_10m` — the same tree under
//!   the pair that 10M entries make: `COLD_DOCS` documents beside the hot one,
//!   each write one of them drawn at random and a fresh random value, so the
//!   remove and the insert each descend to a leaf no recent write touched.
//!   Their difference is `maintenance_pair_cold_at_10m`; the budget names
//!   neither row, so both are read against it.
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
//!   store's turn worked out a slice, ADR-0227 D16) with the 64 walks.
//!
//! - `walk_4idx_1k`, `walk_64idx_1k`, `walk_64idx_2k` — the walk of the last
//!   of 4 or 64 indexes over 2,000 documents of at most 1 or 2 KiB, the
//!   others converged: median ns a document and the counts a document
//!   (ADR-0227 D15's skip: 0 at n × b ≤ T, 63 at 64 × 2 KiB; else `VACUOUS`).
//! - `walk_utf8_250` — A1's weight (ADR-0227 D20 rule 1): a walk over documents of
//!   `WEIGHT_STRINGS` strings of 250 B sharing a 234 B prefix, median ns a charge
//!   (a tick's ns over its `charges`), run twice by the same binary, beside
//!   `walk_s05_corpus`, S05's documents, its control. `row=walk_weight` prints
//!   VOID when the two runs differ by more than `WEIGHT_AA_SPREAD_MAX`, VACUOUS
//!   unless each document offered its `WEIGHT_STRINGS` entries (all fresh in
//!   this walk), REJECT when the median less the two runs' difference is at
//!   least `WEIGHT_REJECT_AT_NS`, else PASS; the line prints each bar. Its planted
//!   red: under `inf_canary_walk_entry_unweighed` an entry weighs nothing, and
//!   the row reads ≥ 5 × its ns a charge.
//!
//! - `tick_1_job`, `tick_2_jobs`, `tick_64_jobs` — a tick that slices one
//!   document or one group (`max_docs` = `max_steps` = 1) of one store's walk
//!   among 64 stores, with 1, 2 or 64 jobs of one store each, median ns a tick
//!   over 15 rounds of 20,000 ticks (ADR-0227 D16). Every job begins its walk
//!   at its store's turn, so the 64 walks are open while a tick slices one.
//!   `tick_64_ends` — a tick in which 64 empty stores' walks begin and end,
//!   timed `TICK_ENDS_BATCH` ticks at once. The 1-job and 64-job rows and the
//!   ending row run twice, an A/A, the rows' rounds in turn. `row=tick_queue`
//!   reads 64 jobs over 1 (none queued), the 2-job row its control: `VOID`
//!   when an A/A differs by more than `TICK_AA_SPREAD_MAX`, the estimator
//!   resolves coarser than `TICK_RESOLUTION_NS_MAX` or the control's
//!   difference passes `TICK_AA_SPREAD_MAX` of the 1-job tick, `REJECT`
//!   when the difference less the A/A's
//!   is over `TICK_QUEUE_REJECT_NS`, else `PASS`. `row=tick_ends`: the same at
//!   `TICK_ENDS_REJECT_NS` a tick, with no control. Both read `VACUOUS` unless
//!   `row=tick_picks` is `LIVE`: the picks are one a slice, the ticks of the
//!   slice rows and the walks of the ending rows. Its planted red: under
//!   `inf_canary_pick_per_job` the pick runs once a job a slice, and the row
//!   reads `RED`.
//!
//! - `rename_4idx_1k`, `rename_4idx_1k_build` — a `RENAME` of a 1 KiB
//!   document under four converged indexes, `a` to `b` then `b` to `a`, in its
//!   bracket over both keys, median ns a `RENAME` over 15 rounds of 200,000;
//!   the second with a fifth index building, its walk begun one group into
//!   64 documents no index holds (ADR-0227 D15, falsifier 16 as its first
//!   amendment restates it; the count reads no walk's position). The
//!   second row runs twice, an A/A: `row=rename_build_aa` prints each leg's
//!   median and their difference, `row=rename_delta` the second row's first
//!   leg less the first row. The judged figure is that delta at build 1's tip
//!   less the same delta at its base, two builds the bench cannot compare
//!   itself. `idx_prune_counted` is read on each timed row and must stay 0
//!   (a count paid under T); `row=rename_count_live` moves a document of
//!   2 × T / 5 bytes, untimed, and reads `LIVE` where it counts the five
//!   indexes a `RENAME`, else `VACUOUS` (the base counts none). Its planted
//!   red: under `inf_canary_move_counts_under_t` the second row counts at
//!   1 KiB.
//!
//!   A seeded claim's run (`index_admit`'s `seeded f20`) is the `move`
//!   rows: their head names the leg the binary was built as and turbo's
//!   read, `row=run_end` the read at the end; on the planted leg
//!   (`inf_canary_admit_tax`) `rename_4idx_1k` prints the tax's tally over
//!   its sweep beside the `RENAME`s it made. `INF_MOVE_OPS` shortens a
//!   smoke of them, whose lines read `smoke`.
//!
//! Run: `taskset -c 4 cargo bench -p inf-store --bench index_maint`; the
//! argument `pair` runs the two pair rows alone (`INF_PAIR_FILL` shortens a
//! smoke, whose lines read `smoke`), `turn` the turn rows, `walk` the walk
//! rows, `tick` the tick rows and `move` the `RENAME` rows, which the default
//! run leaves out, as it does the cold pair
//! (`INF_TICKS_PER_ROUND` shortens a smoke: at a count other than
//! `TICKS_PER_ROUND` both tick verdicts print as `SMOKE(…)`, never F3's
//! claim).
//! Artifact: 3 replicates recorded under `.artifacts/m4.5/s04/`.

use std::hint::black_box;
use std::time::Instant;

use inf_doc::path::compile;
use inf_doc::{CanonicalDoc, JsonParser};
use inf_foundation::CellId;
use inf_foundation::rng::{Entropy, SplitMix64};
use inf_foundation::time::Nanos;
use inf_store::{
    AttachState, BackfillBudget, FIRST_NAMED_NS_ID, IndexId, IndexKeyType, IndexSpec, IndexState,
    Keyspace, NsId, NsMode, NsSpec, PathMutation, PkRef, StoreConfig, WriteClass,
};

#[allow(dead_code, reason = "the seeded run's head and tally: one home for every claim reader")]
#[path = "index_sweep/claim.rs"]
mod claim;
#[path = "index_sweep/set.rs"]
mod sweep;
use sweep::{Shape, Swept, sweep_set};

const ROUNDS: usize = 15;
const OPS_PER_ROUND: usize = 200_000;
/// The pair rows' sweep: `ROUNDS` timed rounds of `OPS_PER_ROUND` writes.
const SET_SHAPE: Shape = Shape { rounds: ROUNDS, ops: OPS_PER_ROUND };
const TREE_FILL: u64 = 10_000_000;
/// The cold pair's documents: about as many writes pass between a document's
/// insert and its remove, at INF 1 KiB of tree each, four times a 30 MiB L3.
const COLD_DOCS: usize = 1 << 17;
const COLD_SHAPE: Shape = Shape { rounds: ROUNDS, ops: 50_000 };
const COLD_SEED: u64 = 0x504_C01D;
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
    report_samples(label, (OPS_PER_ROUND, "op"), &rounds);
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
        let mut ks = Keyspace::new(
            StoreConfig::default(),
            &inf_foundation::bounded::CapCensus::new(inf_foundation::CellId(0)).0,
        );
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
    report_samples(label, (1, "tick"), &rounds);
    let ns_tick = median(rounds);
    println!("row={label} ticks={TURN_ROUNDS} ns_per_tick={ns_tick:.1}");
    ns_tick
}

fn turn_rows() {
    let ended = sweep_turn("turn_one_store_64_end", TURN_BUDGET, 64);
    let synced = sweep_turn("turn_one_store_64_sync", TURN_SYNC, 0);
    println!("row=turn_64_walks_one_tick ns_over_sync={:.1}", ended - synced);
}

/// Rounds of a tick row (ADR-0227 D16), each of `INF_TICKS_PER_ROUND` ticks.
const TICK_ROUNDS: usize = 15;
const TICKS_PER_ROUND: usize = 20_000;
/// A tick that slices one document or one group of one store's walk.
const TICK_SLICE: BackfillBudget = BackfillBudget { max_docs: 1, max_steps: 1 };
/// The stores of a tick row: the 16 numbered and 48 named.
const TICK_STORES: u32 = 64;
/// A tick row's A/A: two runs of the same binary further apart than this
/// share of the smaller are `VOID`; so is an estimator coarser than 5 ns.
const TICK_AA_SPREAD_MAX: f64 = 0.05;
const TICK_RESOLUTION_NS_MAX: f64 = 5.0;
/// The verdicts: 64 jobs of 64 stores over none queued, and a tick in which
/// 64 empty stores' walks end.
const TICK_QUEUE_REJECT_NS: f64 = 5_000.0;
const TICK_ENDS_REJECT_NS: f64 = 100_000.0;
/// The ending ticks one timing covers: the row's resolution is the clock's
/// step over the batch, judged against `TICK_RESOLUTION_NS_MAX`.
const TICK_ENDS_BATCH: usize = 16;

/// Ticks a round: the knob shortens a smoke, the claim runs the default.
fn ticks_per_round() -> usize {
    std::env::var("INF_TICKS_PER_ROUND")
        .ok()
        .map_or(TICKS_PER_ROUND, |ticks| ticks.parse().expect("INF_TICKS_PER_ROUND is a count"))
}

/// A tick verdict as its line prints it: F3 is specified at `TICKS_PER_ROUND`
/// ticks a round, so a run at any other count is a smoke and never its claim.
fn tick_claim(verdict: &str, ticks: usize) -> String {
    if ticks == TICKS_PER_ROUND { verdict.to_owned() } else { format!("SMOKE({verdict})") }
}

/// The smallest step the wall clock reads, in ns: what one timing can resolve.
fn clock_step_ns() -> f64 {
    let mut step = u128::MAX;
    for _ in 0..1_000 {
        let first = Instant::now();
        let mut next = Instant::now();
        while next == first {
            next = Instant::now();
        }
        step = step.min((next - first).as_nanos());
    }
    step as f64
}

/// A keyspace of 64 stores, store `n` holding `docs(n)` documents
/// `{"price":n}`, and `jobs` of them, from store 0, with one index on
/// `$.price` declared after the writes: index `n + 1` on store `n`.
fn tick_keyspace(docs: impl Fn(u32) -> usize, jobs: u32) -> Keyspace {
    let census = inf_foundation::bounded::CapCensus::new(CellId(0)).0;
    let mut ks = Keyspace::new(
        StoreConfig::default(),
        &inf_foundation::bounded::CapCensus::new(inf_foundation::CellId(0)).0,
    );
    for n in 0..TICK_STORES {
        if n >= FIRST_NAMED_NS_ID {
            let spec = NsSpec {
                id: NsId(n),
                name: format!("s{n}").into_bytes(),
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
        for d in 0..docs(n) {
            let bytes = parse(&format!(r#"{{"price":{d}}}"#));
            let doc = CanonicalDoc::validate(&bytes).expect("canonical fixture");
            let key = format!("t{d}").into_bytes();
            store.json_set(&key, &doc, Default::default(), Nanos(1_000_000_000)).expect("set");
        }
    }
    for n in 0..jobs {
        declare_queued(&mut ks, NsId(n), n + 1, "$.price", IndexKeyType::F64);
    }
    ks
}

/// A tick row's rounds: ns a tick, the picks made and owed.
#[derive(Default)]
struct TickRow {
    rounds: Vec<f64>,
    picks: u64,
    owed: u64,
}

impl TickRow {
    fn push(&mut self, (ns_tick, picks, owed): (f64, u64, u64)) {
        self.rounds.push(ns_tick);
        self.picks += picks;
        self.owed += owed;
    }

    /// Prints the row's sample lines and its line; its median ns a tick.
    fn report(&self, label: &str, ticks: usize, shape: &str) -> f64 {
        report_samples(label, (ticks, "tick"), &self.rounds);
        let ns_tick = median(self.rounds.clone());
        println!("row={label} {shape} ticks={ticks} ns_per_tick={ns_tick:.1}");
        ns_tick
    }
}

/// One round of a slice row: `ticks` ticks of one slice over `jobs` jobs of 64
/// stores (ADR-0227 D16), on a fresh keyspace whose jobs all began their walks
/// in untimed ticks, the store that walks alone or one of two holding the
/// documents of a round, the others a 64th of it: no walk ends in a round.
/// Its ns a tick, the picks made and the picks owed.
fn tick_round(label: &str, jobs: u32, ticks: usize) -> (f64, u64, u64) {
    let now = Nanos(1_000_000_000);
    let docs = |n: u32| if n < 2 { ticks + ticks / 4 } else { ticks / 32 + 64 };
    let mut ks = tick_keyspace(docs, jobs);
    for _ in 0..jobs {
        ks.idx_backfill_tick(now, TICK_SLICE);
    }
    let walking = (0..jobs)
        .filter(|&n| {
            matches!(ks.idx_phase(NsId(n), IndexId(n + 1)), Some(AttachState::Building(_)))
        })
        .count();
    assert_eq!(walking, jobs as usize, "{label}: a job never began its walk");
    let (mut picks, mut ended) = (0u64, 0u32);
    let started = Instant::now();
    for _ in 0..ticks {
        let tick = ks.idx_backfill_tick(now, black_box(TICK_SLICE));
        picks += u64::from(tick.picks);
        ended += tick.completed;
    }
    let elapsed = started.elapsed().as_nanos() as f64;
    assert_eq!(ended, 0, "{label}: a walk ended inside a round");
    (elapsed / ticks as f64, picks, ticks as u64)
}

/// One round of an ending row: `ticks` ticks in which 64 empty stores' walks
/// begin and end, each on a fresh keyspace whose 64 jobs one tick with no
/// budget made. `TICK_ENDS_BATCH` keyspaces are built untimed, then their
/// ticks are timed together, so a timing resolves the clock over the batch.
/// Its ns a tick, the picks made and owed, and the timings it took.
fn ends_round(label: &str, ticks: usize) -> (f64, u64, u64, usize) {
    let now = Nanos(1_000_000_000);
    let (mut elapsed, mut picks, mut done, mut timings) = (0u128, 0u64, 0, 0);
    while done < ticks {
        let batch = TICK_ENDS_BATCH.min(ticks - done);
        let mut keyspaces: Vec<Keyspace> = (0..batch)
            .map(|_| {
                let mut ks = tick_keyspace(|_| 0, TICK_STORES);
                let synced = ks.idx_backfill_tick(now, TURN_SYNC);
                assert_eq!(synced.active, TICK_STORES, "{label}: jobs");
                ks
            })
            .collect();
        let mut ticked = Vec::with_capacity(batch);
        let started = Instant::now();
        for ks in &mut keyspaces {
            ticked.push(ks.idx_backfill_tick(now, black_box(TURN_BUDGET)));
        }
        elapsed += started.elapsed().as_nanos();
        for tick in &ticked {
            assert_eq!(tick.completed, TICK_STORES, "{label}: a walk ended past the tick");
            picks += u64::from(tick.picks);
        }
        (done, timings) = (done + batch, timings + 1);
    }
    let owed = ticks as u64 * u64::from(TICK_STORES);
    (elapsed as f64 / ticks as f64, picks, owed, timings)
}

/// A tick row's verdict: `VACUOUS` unless the picks are the ones owed, `VOID`
/// past the A/A's spread budget, the resolution's, or, with a control (its
/// difference, the tick it is over), where that difference passes the same
/// budget of the tick: the 2-job row is another workload, not a repeat, so
/// its difference does not shrink with the A/A's; `REJECT` when the cost less
/// the A/A's difference is over `reject_ns`, else `PASS`.
fn tick_verdict(
    live: bool,
    cost: f64,
    aa: (f64, f64),
    control: Option<(f64, f64)>,
    resolution: f64,
    reject_ns: f64,
) -> &'static str {
    let spread = (aa.0 - aa.1).abs();
    if !live {
        return "VACUOUS";
    }
    let control_over = control.is_some_and(|(diff, tick)| diff.abs() > TICK_AA_SPREAD_MAX * tick);
    if spread > TICK_AA_SPREAD_MAX * aa.0.min(aa.1)
        || resolution > TICK_RESOLUTION_NS_MAX
        || control_over
    {
        return "VOID";
    }
    if cost - spread > reject_ns { "REJECT" } else { "PASS" }
}

/// The tick rows (ADR-0227 D16): a tick at 64 jobs of 64 stores over one job
/// (none queued), each a slice of one store's walk, with its two-job control;
/// and a tick in which 64 empty stores' walks end. Each row runs twice, an
/// A/A. A round of each slice row runs in turn (1 job, 64, 1, 64, 2), and of
/// each ending row (64 ends, 64 ends), so a drift falls on every row alike.
fn tick_rows() {
    let ticks = ticks_per_round();
    let step = clock_step_ns();
    let resolution = step / ticks as f64;
    println!("# tick rows rounds={TICK_ROUNDS} ticks={ticks} resolution_ns={resolution:.4}");
    let slices = [1, TICK_STORES, 1, TICK_STORES, 2];
    let labels =
        ["tick_1_job", "tick_64_jobs", "tick_1_job_repeat", "tick_64_jobs_repeat", "tick_2_jobs"];
    let mut rows: [TickRow; 5] = Default::default();
    let mut ends: [TickRow; 2] = Default::default();
    let mut ends_timings = 0;
    for round in 0..=TICK_ROUNDS {
        for ((&jobs, label), row) in slices.iter().zip(labels).zip(&mut rows) {
            let read = tick_round(label, jobs, ticks);
            if round != 0 {
                row.push(read);
            }
        }
        for (label, row) in ["tick_64_ends", "tick_64_ends_repeat"].into_iter().zip(&mut ends) {
            let (ns_tick, picks, owed, timings) = ends_round(label, ticks);
            if round != 0 {
                row.push((ns_tick, picks, owed));
                ends_timings = timings;
            }
        }
    }
    let ns: Vec<f64> = slices
        .iter()
        .zip(labels)
        .zip(&rows)
        .map(|((jobs, label), row)| {
            row.report(label, ticks, &format!("jobs={jobs} stores={TICK_STORES}"))
        })
        .collect();
    let [none, full, none_again, full_again, one] = ns[..] else { unreachable!("five rows") };
    let shape = format!("stores={TICK_STORES} batch={TICK_ENDS_BATCH}");
    let end = ends[0].report("tick_64_ends", ticks, &shape);
    let end_again = ends[1].report("tick_64_ends_repeat", ticks, &shape);
    let all = rows.iter().chain(&ends);
    let (picks, owed) = all.fold((0, 0), |(p, o), row| (p + row.picks, o + row.owed));
    let live = picks == owed;
    println!("row=tick_picks picks={picks} owed={owed} {}", if live { "LIVE" } else { "RED" });
    // The A/A of a difference: the larger of its two rows' run-to-run differences.
    let base = (none + none_again) / 2.0;
    let over = (full + full_again) / 2.0 - base;
    let aa = if (full - full_again).abs() >= (none - none_again).abs() {
        (full, full_again)
    } else {
        (none, none_again)
    };
    let control = one - base;
    let verdict =
        tick_verdict(live, over, aa, Some((control, base)), resolution, TICK_QUEUE_REJECT_NS);
    let verdict = tick_claim(verdict, ticks);
    println!(
        "row=tick_queue ticks={ticks} ns_over_none={over:.1} spread_ns={:.1} \
         spread_max={TICK_AA_SPREAD_MAX} resolution_ns={resolution:.4} \
         resolution_max={TICK_RESOLUTION_NS_MAX} control_ns_over_none={control:.1} \
         reject_over={TICK_QUEUE_REJECT_NS} {verdict}",
        (aa.0 - aa.1).abs(),
    );
    // A timing covers a batch: its resolution is the clock's step over the
    // batch's ticks, every timing's error summed over the round's ticks.
    let ends_resolution = step * ends_timings as f64 / ticks as f64;
    let verdict =
        tick_verdict(live, end, (end, end_again), None, ends_resolution, TICK_ENDS_REJECT_NS);
    let verdict = tick_claim(verdict, ticks);
    println!(
        "row=tick_ends ticks={ticks} ns_per_tick={end:.1} repeat_ns_per_tick={end_again:.1} \
         spread_max={TICK_AA_SPREAD_MAX} resolution_ns={ends_resolution:.4} \
         resolution_max={TICK_RESOLUTION_NS_MAX} reject_over={TICK_ENDS_REJECT_NS} {verdict}"
    );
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

/// What a walk to its convergence spent.
struct Walked {
    elapsed_ns: f64,
    charges: u64,
    counted: u64,
    inserted: u64,
}

/// Ticks until index `id` converges.
fn timed_walk(ks: &mut Keyspace, ns: NsId, id: u32) -> Walked {
    let counted = ks.idx_counters_total().prune_counted;
    let (mut charges, mut inserted, started) = (0, 0, Instant::now());
    while ks.idx_phase(ns, IndexId(id)) != Some(AttachState::Converged) {
        let tick = black_box(ks.idx_backfill_tick(Nanos(1_000_000_000), WALK_BUDGET));
        charges += tick.charges;
        inserted += tick.entries_inserted;
    }
    let elapsed_ns = started.elapsed().as_nanos() as f64;
    let counted = ks.idx_counters_total().prune_counted - counted;
    Walked { elapsed_ns, charges, counted, inserted }
}

/// The walk of index `indexes` over `WALK_DOCS` documents of at most `bytes`,
/// the others converged before the writes: median ns a document, and the
/// counts a document.
fn sweep_walk(label: &str, indexes: u32, bytes: usize) -> (f64, u64) {
    let (ns, doc) = (NsId(0), fields_doc(bytes));
    let (mut rounds, mut counts) = (Vec::with_capacity(WALK_ROUNDS), 0);
    for round in 0..=WALK_ROUNDS {
        let mut ks = Keyspace::new(
            StoreConfig::default(),
            &inf_foundation::bounded::CapCensus::new(inf_foundation::CellId(0)).0,
        );
        for id in 1..indexes {
            declare(&mut ks, ns, id, &format!("$.f{}", id - 1), IndexKeyType::I64);
        }
        write_docs(&mut ks, ns, &doc, WALK_DOCS);
        declare_queued(&mut ks, ns, indexes, &format!("$.f{}", indexes - 1), IndexKeyType::I64);
        let walked = timed_walk(&mut ks, ns, indexes);
        counts = walked.counted / WALK_DOCS as u64;
        if round != 0 {
            rounds.push(walked.elapsed_ns / WALK_DOCS as f64);
        }
    }
    report_samples(label, (WALK_DOCS, "doc"), &rounds);
    let ns_doc = median(rounds);
    let shape = format!("docs={WALK_DOCS} doc_bytes<={bytes}");
    println!("row={label} {shape} ns_per_doc={ns_doc:.1} counted_per_doc={counts}");
    (ns_doc, counts)
}

/// The walk of one index on `path` over `docs` copies of `json`: median ns a
/// charge, a tick's ns over its `charges` (ADR-0227 D20 rule 1), and the
/// entries each document inserted.
fn sweep_walk_charges(
    label: &str,
    json: &str,
    path: &str,
    key_type: IndexKeyType,
    docs: usize,
) -> (f64, u64) {
    let (ns, doc) = (NsId(0), parse(json));
    let mut rounds = Vec::with_capacity(WALK_ROUNDS);
    let (mut charges, mut inserted) = (0, 0);
    for round in 0..=WALK_ROUNDS {
        let mut ks = Keyspace::new(
            StoreConfig::default(),
            &inf_foundation::bounded::CapCensus::new(inf_foundation::CellId(0)).0,
        );
        write_docs(&mut ks, ns, &doc, docs);
        declare_queued(&mut ks, ns, 1, path, key_type);
        let walked = timed_walk(&mut ks, ns, 1);
        (charges, inserted) = (walked.charges, walked.inserted / docs as u64);
        if round != 0 {
            rounds.push(walked.elapsed_ns / walked.charges.max(1) as f64);
        }
    }
    report_samples(label, (charges as usize, "charge"), &rounds);
    let ns_charge = median(rounds);
    let shape = format!("docs={docs} charges={charges} inserted_per_doc={inserted}");
    println!("row={label} {shape} ns_per_charge={ns_charge:.2}");
    (ns_charge, inserted)
}

/// F9's bar on A1's weight, ns a charge, and its A/A's spread budget.
const WEIGHT_REJECT_AT_NS: f64 = 31.0;
const WEIGHT_AA_SPREAD_MAX: f64 = 0.05;
/// The weight row's strings a document, each a fresh entry its walk offers.
const WEIGHT_STRINGS: u64 = 4_096;
/// D15's skip: counted a document at 4 × 1 KiB, 64 × 1 KiB and 64 × 2 KiB.
const WALK_SKIP_WANT: [u64; 3] = [0, 0, 63];

/// F9's verdict on A1's weight: the utf8 row and its same-binary repeat.
fn weight_verdict(utf8: f64, repeat: f64, inserted_per_doc: u64) -> &'static str {
    let spread = (utf8 - repeat).abs();
    if spread > WEIGHT_AA_SPREAD_MAX * utf8.min(repeat) {
        return "VOID";
    }
    if inserted_per_doc != WEIGHT_STRINGS {
        return "VACUOUS";
    }
    if utf8 - spread >= WEIGHT_REJECT_AT_NS { "REJECT" } else { "PASS" }
}

fn walk_rows() {
    let (_, four) = sweep_walk("walk_4idx_1k", 4, 1_024);
    let (_, small) = sweep_walk("walk_64idx_1k", 64, 1_024);
    let (_, large) = sweep_walk("walk_64idx_2k", 64, 2_048);
    // D15's skip: nothing is counted at n × b ≤ T, every neighbour past it.
    let live = [four, small, large] == WALK_SKIP_WANT;
    let want = WALK_SKIP_WANT.map(|count| count.to_string()).join("/");
    println!("row=walk_skip counted={four}/{small}/{large} want={want} {}", verdict(live));
    let prefix = "p".repeat(234);
    let strings: Vec<String> =
        (0..WEIGHT_STRINGS).map(|n| format!(r#""{prefix}{n:016}""#)).collect();
    let utf8_doc = format!(r#"{{"s":[{}]}}"#, strings.join(","));
    let utf8_row = |label| sweep_walk_charges(label, &utf8_doc, "$.s[*]", IndexKeyType::Utf8, 16);
    let (utf8, inserted) = utf8_row("walk_utf8_250");
    let (repeat, _) = utf8_row("walk_utf8_250_repeat");
    let (control, _) = sweep_walk_charges(
        "walk_s05_corpus",
        r#"{"price":1234.5,"pad":"xxxxxxxxxxxxxxxx"}"#,
        "$.price",
        IndexKeyType::F64,
        20_000,
    );
    let verdict = weight_verdict(utf8, repeat, inserted);
    println!(
        "row=walk_weight utf8_ns_per_charge={utf8:.2} repeat_ns_per_charge={repeat:.2} \
         inserted_per_doc={inserted} want={WEIGHT_STRINGS} s05_ns_per_charge={control:.2} \
         spread_max={WEIGHT_AA_SPREAD_MAX} reject_at={WEIGHT_REJECT_AT_NS} {verdict}"
    );
}

/// The move rows' document: one `0` under each index's array and a pad
/// string grown until its plain canonical image holds at least `bytes`.
fn move_doc(bytes: usize) -> Vec<u8> {
    let image = |pad: usize| {
        let indexed = r#""a":[0],"b":[0],"c":[0],"d":[0],"e":[0]"#;
        parse(&format!(r#"{{{indexed},"pad":"{}"}}"#, "x".repeat(pad)))
    };
    let mut pad = bytes.saturating_sub(image(0).len());
    loop {
        let idoc = image(pad);
        if idoc.len() >= bytes {
            return idoc;
        }
        pad += 1;
    }
}

/// Documents no index holds, beside the moved one: a walk of one group
/// a tick passes one of them and goes on.
const MOVE_FILLER_DOCS: usize = 64;

/// Four converged indexes and the document at `bench:a`; with `build`, a
/// fifth index whose walk has begun, one group in.
fn move_keyspace(idoc: &[u8], build: bool) -> Keyspace {
    let (ns, now) = (NsId(0), Nanos(1_000_000_000));
    let mut ks = Keyspace::new(
        StoreConfig::default(),
        &inf_foundation::bounded::CapCensus::new(inf_foundation::CellId(0)).0,
    );
    for (id, path) in [(1, "$.a[*]"), (2, "$.b[*]"), (3, "$.c[*]"), (4, "$.d[*]")] {
        declare(&mut ks, ns, id, path, IndexKeyType::I64);
    }
    let filler = parse(r#"{"pad":"x"}"#);
    let docs = (0..MOVE_FILLER_DOCS).map(|n| (format!("bench:f{n}").into_bytes(), &filler[..]));
    for (key, idoc) in docs.chain([(b"bench:a".to_vec(), idoc)]) {
        let doc = CanonicalDoc::validate(idoc).expect("canonical fixture");
        ks.idx_bracket_enter(ns).expect("the guard is free");
        let bracket = ks.idx_bracket_begin(ns, &[&key], None).expect("headroom");
        ks.db_mut(0).json_set(&key, &doc, Default::default(), now).expect("seed");
        ks.idx_bracket_commit(ns, bracket);
        ks.idx_bracket_exit(ns);
    }
    if build {
        declare_queued(&mut ks, ns, 5, "$.e[*]", IndexKeyType::I64);
        ks.idx_backfill_tick(now, BackfillBudget { max_docs: 1, max_steps: 1 });
        let walks = matches!(ks.idx_phase(ns, IndexId(5)), Some(AttachState::Building(_)));
        assert!(walks, "the fifth index's walk begun");
    }
    ks
}

/// `ops` `RENAME`s of the document, `a` to `b` then back, each in its
/// bracket over both keys; the `idx_prune_counted` they moved.
/// `RENAME`s a round: `OPS_PER_ROUND`, or a smoke's `INF_MOVE_OPS`.
fn move_ops() -> usize {
    let read = std::env::var("INF_MOVE_OPS").ok();
    read.map_or(OPS_PER_ROUND, |ops| ops.parse().expect("INF_MOVE_OPS: ops"))
}

/// ` smoke` on a run at other ops than `OPS_PER_ROUND`.
fn move_tag() -> &'static str {
    if move_ops() == OPS_PER_ROUND { "" } else { " smoke" }
}

/// Settles the planted admit tax ran, on its build alone.
fn taxed(at: &inf_store::IdxCounters) -> Option<u64> {
    #[cfg(inf_canary_admit_tax)]
    return Some(at.admit_taxed);
    #[cfg(not(inf_canary_admit_tax))]
    {
        let _ = at;
        None
    }
}

fn renames(ks: &mut Keyspace, ops: usize) -> u64 {
    let (ns, now) = (NsId(0), Nanos(1_000_000_000));
    let counted = ks.idx_counters_total().prune_counted;
    for op in 0..ops {
        let keys: [&[u8]; 2] =
            if op % 2 == 0 { [b"bench:a", b"bench:b"] } else { [b"bench:b", b"bench:a"] };
        ks.idx_bracket_enter(ns).expect("the guard is free");
        let bracket = ks.idx_bracket_begin(ns, &keys, None).expect("headroom");
        let moved = ks.db_mut(0).rename(black_box(keys[0]), keys[1], now);
        assert_eq!(moved, Ok(true), "the document moves");
        ks.idx_bracket_commit(ns, bracket);
        ks.idx_bracket_exit(ns);
    }
    ks.idx_counters_total().prune_counted - counted
}

/// Median ns a `RENAME` over `ROUNDS` of `OPS_PER_ROUND`, after one untimed;
/// `idx_prune_counted` over the timed rounds beside it.
fn sweep_renames(label: &str, ks: &mut Keyspace) -> (f64, u64) {
    let (ops, mut rounds) = (move_ops(), Vec::with_capacity(ROUNDS));
    let mut counted = 0;
    let taxed_before = taxed(&ks.idx_counters_total());
    for round in 0..=ROUNDS {
        let started = Instant::now();
        let moved = renames(ks, ops);
        if round != 0 {
            rounds.push(started.elapsed().as_nanos() as f64 / ops as f64);
            counted += moved;
        }
    }
    let tally = claim::tally(taxed_before, taxed(&ks.idx_counters_total()));
    report_samples(label, (ops, "op"), &rounds);
    let ns_op = median(rounds);
    println!(
        "row={label} ops={ops} ns_per_op={ns_op:.1} prune_counted={counted} plant_tally={tally} \
         plant_want={}{}",
        (ROUNDS + 1) * ops,
        move_tag()
    );
    (ns_op, counted)
}

/// The `RENAME` rows (ADR-0227 falsifier 16 as its first amendment restates
/// it): the two rows, the second's A/A, its delta and the liveness leg.
fn move_rows() {
    let kib = move_doc(1_024);
    println!(
        "# index_maint leg={} rounds={ROUNDS} ops={} tape_bytes={} no_turbo={}{}",
        claim::LEG,
        move_ops(),
        kib.len(),
        claim::no_turbo(),
        move_tag()
    );
    let (plain, plain_counted) = sweep_renames("rename_4idx_1k", &mut move_keyspace(&kib, false));
    let mut built = move_keyspace(&kib, true);
    let (first, first_counted) = sweep_renames("rename_4idx_1k_build", &mut built);
    let (second, second_counted) = sweep_renames("rename_4idx_1k_build", &mut built);
    let spread = (first - second).abs();
    println!(
        "row=rename_build_aa first_ns={first:.1} second_ns={second:.1} diff_ns={spread:.1} \
         diff_pct={:.2}",
        100.0 * spread / first.min(second).max(0.1)
    );
    let counted = plain_counted + first_counted + second_counted;
    let paid = if counted == 0 { "UNCOUNTED" } else { "COUNTED_UNDER_T" };
    println!("row=rename_delta ns={:.1} prune_counted={counted} {paid}", first - plain);
    // 2 × T / 5 bytes: five indexes over it pass T at the shipped limits.
    let past_t = move_doc(26_214);
    let mut live = move_keyspace(&past_t, true);
    let ops = 2_000;
    let live_counted = renames(&mut live, ops);
    let tape = past_t.len();
    println!(
        "row=rename_count_live tape_bytes={tape} ops={ops} prune_counted={live_counted} \
         verdict={}",
        verdict(live_counted == 5 * ops as u64)
    );
    println!("row=run_end no_turbo={} cpus={}", claim::no_turbo(), claim::cpus());
}

fn verdict(live: bool) -> &'static str {
    if live { "LIVE" } else { "VACUOUS" }
}

/// One line a round: its count of `unit`s and the median's estimator, ns a unit.
fn report_samples(label: &str, (count, unit): (usize, &str), samples: &[f64]) {
    for (round, ns) in samples.iter().enumerate() {
        println!("sample={label} round={round} {unit}s={count} ns_per_{unit}={ns:.6}");
    }
}

fn keyspace() -> Keyspace {
    Keyspace::new(
        StoreConfig::default(),
        &inf_foundation::bounded::CapCensus::new(inf_foundation::CellId(0)).0,
    )
}

/// A keyspace whose one index holds `fill` entries and the hot document's.
fn pair_tree(ns: NsId, fill: u64) -> Keyspace {
    // One f64 index, tree pre-filled to 10M synthetic entries (§4.1:
    // the budget binds at 10M). The hot doc's own entry rides on top.
    let mut ks = keyspace();
    declare(&mut ks, ns, 1, "$.price", IndexKeyType::F64);
    let seed = parse(r#"{"price":0.5,"pad":"xxxxxxxxxxxxxxxx"}"#);
    write(&mut ks, ns, true, sweep::HOT_KEY, &CanonicalDoc::validate(&seed).expect("canonical"));
    let started = Instant::now();
    for i in 0..fill {
        // Shuffled-ish fill (odd multiplier walks the space) so the
        // tree shape matches a random corpus, not an append run.
        let v = (i.wrapping_mul(0x9E37_79B9_7F4A_7C15) >> 11) as f64;
        let word = v.to_bits() | 0x8000_0000_0000_0000;
        let pair = ks.idx_tree_insert(ns, IndexId(1), &word.to_be_bytes(), PkRef::from_key_hash(i));
        pair.expect("tree").expect("fill");
    }
    eprintln!(
        "# fill: {fill} entries in {:.1}s (len {})",
        started.elapsed().as_secs_f64(),
        ks.idx_tree(ns, IndexId(1)).expect("tree").len()
    );
    ks
}

/// One `JSON.SET` of a whole document, in its bracket when `indexed`.
fn write(ks: &mut Keyspace, ns: NsId, indexed: bool, key: &[u8], doc: &CanonicalDoc<'_>) {
    let bracket = indexed.then(|| {
        ks.idx_bracket_enter(ns).expect("the guard is free");
        ks.idx_bracket_begin(ns, &[key], None).expect("headroom")
    });
    let now = Nanos(1_000_000_000);
    ks.db_mut(ns.0 as usize).json_set(key, black_box(doc), Default::default(), now).expect("set");
    if let Some(bracket) = bracket {
        ks.idx_bracket_commit(ns, bracket);
        ks.idx_bracket_exit(ns);
    }
}

/// The pair row the budget has been read at since it was written.
fn warm_pair(plain: &mut Keyspace, ks: &mut Keyspace, ns: NsId, tag: &str) {
    let zero = sweep_set("json_set_zero_index", plain, ns, false, SET_SHAPE);
    let indexed = sweep_set("json_set_one_index_10m", ks, ns, true, SET_SHAPE);
    pair_row("maintenance_pair_at_10m", (&zero, &indexed), SET_SHAPE, tag);
}

/// A pair row: the indexed sweep less the plain one, over sweeps whose every
/// timed write was one remove and one insert, or none and none.
fn pair_row(row: &str, (zero, indexed): (&Swept, &Swept), shape: Shape, tag: &str) {
    let writes = (shape.rounds * shape.ops) as u64;
    let moved = |swept: &Swept| {
        let [_, from, to] = &swept.marks;
        (to.maint_removes - from.maint_removes, to.maint_inserts - from.maint_inserts)
    };
    assert_eq!(moved(zero), (0, 0), "{row}: the plain sweep keeps no index");
    assert_eq!(moved(indexed), (writes, writes), "{row}: a write is one remove and one insert");
    println!("row={row} ns_per_pair={:.1} pairs={writes}{tag}", indexed.ns_op - zero.ns_op);
}

/// Median ns a write over `COLD_DOCS` documents, each write one drawn at
/// random and given a fresh random `$.price` over the fill's own range. The
/// stream is a function of the seed, so both arms write the same.
fn sweep_cold(label: &str, ks: &mut Keyspace, ns: NsId, indexed: bool) -> Swept {
    let mut rng = SplitMix64::new(COLD_SEED);
    let price = |rng: &mut SplitMix64| {
        parse(&format!(r#"{{"price":{},"pad":"xxxxxxxxxxxxxxxx"}}"#, rng.next_u64() >> 11))
    };
    let keys: Vec<String> = (0..COLD_DOCS).map(|at| format!("bench:cold:{at:06}")).collect();
    for key in &keys {
        let doc = price(&mut rng);
        let doc = CanonicalDoc::validate(&doc).expect("canonical");
        write(ks, ns, indexed, key.as_bytes(), &doc);
    }
    let mut rounds = Vec::with_capacity(COLD_SHAPE.rounds);
    let mut marks = [ks.idx_counters_total(); 3];
    for round in 0..=COLD_SHAPE.rounds {
        let stream: Vec<(usize, Vec<u8>)> = (0..COLD_SHAPE.ops)
            .map(|_| (rng.next_below(COLD_DOCS as u64) as usize, price(&mut rng)))
            .collect();
        let stream: Vec<(&[u8], CanonicalDoc<'_>)> = stream
            .iter()
            .map(|(at, doc)| {
                (keys[*at].as_bytes(), CanonicalDoc::validate(doc).expect("canonical"))
            })
            .collect();
        if round == 1 {
            marks[1] = ks.idx_counters_total();
        }
        let started = Instant::now();
        for (key, doc) in &stream {
            write(ks, ns, indexed, key, doc);
        }
        let took = started.elapsed().as_nanos() as f64 / COLD_SHAPE.ops as f64;
        if round != 0 {
            rounds.push(took);
        }
    }
    marks[2] = ks.idx_counters_total();
    report_samples(label, (COLD_SHAPE.ops, "op"), &rounds);
    let ns_op = median(rounds);
    println!("row={label} ops={} ns_per_op={ns_op:.1}", COLD_SHAPE.ops);
    Swept { ns_op, marks }
}

/// The two pairs the budget is read at, over one tree: the hot document's,
/// then the cold documents'.
fn pair_rows() {
    let fill = std::env::var("INF_PAIR_FILL")
        .map_or(TREE_FILL, |count| count.parse().expect("INF_PAIR_FILL: a count"));
    let tag = if fill == TREE_FILL { "" } else { " smoke" };
    println!("# index_maint pair rounds={ROUNDS} fill={fill} cold_docs={COLD_DOCS}{tag}");
    let ns = NsId(0);
    let (mut plain, mut ks) = (keyspace(), pair_tree(ns, fill));
    warm_pair(&mut plain, &mut ks, ns, tag);
    let zero = sweep_cold("cold_set_zero_index", &mut plain, ns, false);
    let indexed = sweep_cold("cold_set_one_index_10m", &mut ks, ns, true);
    pair_row("maintenance_pair_cold_at_10m", (&zero, &indexed), COLD_SHAPE, tag);
}

fn main() {
    if std::env::args().any(|arg| arg == "pair") {
        pair_rows();
        return;
    }
    if std::env::args().any(|arg| arg == "turn") {
        turn_rows();
        return;
    }
    if std::env::args().any(|arg| arg == "walk") {
        walk_rows();
        return;
    }
    if std::env::args().any(|arg| arg == "tick") {
        tick_rows();
        return;
    }
    if std::env::args().any(|arg| arg == "move") {
        move_rows();
        return;
    }
    println!("# index_maint rounds={ROUNDS} ops={OPS_PER_ROUND} warmup_rounds=1");
    let ns = NsId(0);
    let now = Nanos(1_000_000_000);
    warm_pair(&mut keyspace(), &mut pair_tree(ns, TREE_FILL), ns, "");

    // Prune A/B: four indexes on paths disjoint from `$.other`.
    let mut ks4 = Keyspace::new(
        StoreConfig::default(),
        &inf_foundation::bounded::CapCensus::new(inf_foundation::CellId(0)).0,
    );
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
