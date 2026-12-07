#![allow(
    clippy::disallowed_methods,
    reason = "bench target: the wall clock is the instrument and the environment its knob, not \
              cell code"
)]
//! The admit's falsifier (ADR-0139 D5, ADR-0223 D5), two rows, each an
//! instrument named before it measures. A run is one leg's: the candidate,
//! the tree that reserves before publication, or the base, its first parent,
//! which reserves by arithmetic. A row's verdict needs both legs, so a run
//! prints its figures and the clauses one leg can judge, and `verdict` reads
//! the runs of a claim and prints the row's verdict.
//!
//! **The common admit** (`row=admit_common`): ns a pair, the median of
//! `ROUNDS` rounds of `OPS_PER_ROUND` bracketed `JSON.SET`s after one untimed
//! round on one `F64` index filled to `TREE_FILL`, less the same sweep on a
//! namespace with no index; the store tier. Resolution: a round's clock over
//! its ops. The ratio: chunks the reservations took over the brackets that
//! committed, over the timed rounds, on that tree and on a tree holding the
//! hot document's entry alone (`json_set_one_index_1`, its ns printed, not
//! judged). Liveness: over all a sweep's rounds the inserts and removes each
//! rise by its writes, and the admits and commits by the same, all four 0 on
//! the unindexed sweep; and a reservation leg, one bracket of a 600-entry
//! array into an empty `I64` index, takes a chunk. Planted reds:
//! `inf_canary_admit_reserves_nothing` reads `VACUOUS` (the leg takes none),
//! `inf_canary_acquire_takes_fresh` `REJECT` (a chunk every bracket).
//!
//! **The cap-sized write** (`row=admit_cap_fixed8`, `row=admit_cap_varkey`):
//! one bracketed `JSON.SET` whose index path matches `BRACKET_ENTRY_CAP`
//! entries into an empty index of a fresh keyspace built untimed: `$.v[*]`
//! `I64` and `$.s[*]` `Utf8`, the strings the longest a document admits at the
//! cap (found from the parser's ceiling, `DOC_BYTES_MAX`). Timed: the bracket
//! whole and its commit-half alone, the median of `CAP_BRACKETS` after one
//! untimed. On the candidate, the close alone: `OrderedMap::reserve` of the
//! same need into a fresh tree (untimed), then `close(Keep::Nothing)` timed,
//! live when the tree's chunks rise at the reservation and fall back at the
//! close. Liveness: each bracket inserts the cap's entries and, on the
//! candidate, takes a chunk, is refused nothing and draws nothing unowned.
//! Planted red: `inf_canary_admit_reserves_nothing` reads `VACUOUS`.
//!
//! **A claim** runs, on one pinned core, the candidate twice (the same-binary
//! A/A), then base and candidate alternated, three each; `verdict` reads the
//! eight runs' output, the A/A's two first:
//! - common: `VOID` when the A/A's pairs differ by more than `PAIR_AA_MAX` of
//!   their mean; `VACUOUS` when a run's liveness fails; `REJECT` when a
//!   candidate run's ratio is at least `RATIO_REJECT_AT` on either tree, or
//!   when the candidate's median pair less the base's exceeds
//!   `PAIR_REJECT_OVER` of the base's by more than the A/A's difference;
//!   else `PASS`.
//! - cap, per scheme: `VOID` when an A/A (the bracket, the commit-half, the
//!   close) differs by more than `CAP_AA_MAX` of its mean; `VACUOUS` as
//!   above; T_add the candidate's bracket less the base's, T_release the
//!   close, T_apply the candidate's commit-half less T_release; `REJECT` when
//!   T_add less the bracket's A/A difference exceeds T_apply; else `PASS`.
//!
//! A base leg's run reads only what its tree raises: the leg module at the
//! end of this file is the one part a base checkout adapts (its bracket has no
//! guard and commits by keys; the counters and the close it lacks read
//! `None`), and its rows print `BASE` or `VACUOUS`.
//!
//! Run: `taskset -c 4 cargo bench -p inf-store --features doc --bench index_admit`
//! (`common` or `cap` runs one row); `INF_ADMIT_OPS`, `INF_ADMIT_FILL` and
//! `INF_ADMIT_BRACKETS` shorten a smoke, whose lines read `smoke`. The
//! verdict: `cargo bench … --bench index_admit -- verdict <aa1> <aa2> <run>…`.

use std::hint::black_box;
use std::num::NonZeroU32;
use std::time::Instant;

use inf_doc::limits::DOC_BYTES_MAX;
use inf_doc::path::compile;
use inf_doc::{CanonicalDoc, JsonParser};
use inf_foundation::time::Nanos;
use inf_store::{
    BRACKET_ENTRY_CAP, BackfillBudget, IdxCounters, IndexId, IndexKeyType, IndexSpec, IndexState,
    Keyspace, NsId, PkRef, StoreConfig,
};

#[path = "index_sweep/set.rs"]
mod sweep;
use sweep::{HOT_KEY, Shape, Swept, sweep_set};

const ROUNDS: usize = 15;
const OPS_PER_ROUND: usize = 200_000;
const TREE_FILL: u64 = 10_000_000;
/// The cap rows' timed brackets, after one untimed.
const CAP_BRACKETS: usize = 15;
/// The common row: a chunk a hundred brackets rejects; so does a pair over
/// the base's by more than this share of it, past the A/A's difference.
const RATIO_REJECT_AT: f64 = 0.01;
const PAIR_REJECT_OVER: f64 = 0.05;
/// The A/A's bound: two runs' figures this share of their mean apart are
/// `VOID`.
const PAIR_AA_MAX: f64 = 0.02;
const CAP_AA_MAX: f64 = 0.05;
/// The reservation leg's array: past a leaf chunk, so a bracket into an
/// empty tree takes one.
const RESERVATION_ENTRIES: usize = 600;
/// Ticks a walk of an empty store may take before the fixture is broken.
const WALK_TICKS_MAX: usize = 64;
const NS: NsId = NsId(0);
const NOW: Nanos = Nanos(1_000_000_000);

/// A run's counts: the defaults, or a smoke's.
struct Counts {
    ops: usize,
    fill: u64,
    brackets: usize,
}

impl Counts {
    fn from_env() -> Counts {
        let read = |name: &str, default: usize| {
            std::env::var(name)
                .ok()
                .map_or(default, |count| count.parse().unwrap_or_else(|_| panic!("{name}: count")))
        };
        Counts {
            ops: read("INF_ADMIT_OPS", OPS_PER_ROUND),
            fill: read("INF_ADMIT_FILL", TREE_FILL as usize) as u64,
            brackets: read("INF_ADMIT_BRACKETS", CAP_BRACKETS),
        }
    }

    /// ` smoke` on a run at counts other than the defaults.
    fn tag(&self) -> &'static str {
        let default =
            self.ops == OPS_PER_ROUND && self.fill == TREE_FILL && self.brackets == CAP_BRACKETS;
        if default { "" } else { " smoke" }
    }
}

fn median(mut xs: Vec<f64>) -> f64 {
    xs.sort_by(f64::total_cmp);
    xs[xs.len() / 2]
}

/// The smallest step the wall clock reads, in ns: what one timing resolves.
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

/// `id` on `path` declared and walked over the empty store: the ticks'
/// `completed` sum to 1 and the last reads no job active.
fn declare(ks: &mut Keyspace, id: u32, path: &str, key_type: IndexKeyType) {
    ks.idx_create(IndexSpec {
        id: IndexId(id),
        generation: u64::from(id),
        ns: NS,
        name: format!("idx-{id}").into_bytes(),
        program: compile(path.as_bytes()).expect("valid path").as_bytes().to_vec(),
        key_type,
        state: IndexState::Declared,
    })
    .expect("declare");
    let mut completed = 0;
    for _ in 0..WALK_TICKS_MAX {
        let tick = ks.idx_backfill_tick(NOW, BackfillBudget::default());
        completed += tick.completed;
        if tick.active == 0 {
            assert_eq!(completed, 1, "index {id}: the walk ended once");
            return;
        }
    }
    panic!("index {id}: the walk of an empty store ended within {WALK_TICKS_MAX} ticks");
}

fn canonical(json: &str) -> Vec<u8> {
    JsonParser::new().parse(json.as_bytes()).expect("valid bench JSON")
}

/// A keyspace with one `F64` index on `$.price`, the hot key written once.
fn priced_keyspace() -> Keyspace {
    let mut ks = Keyspace::new(StoreConfig::default());
    declare(&mut ks, 1, "$.price", IndexKeyType::F64);
    let seed = canonical(r#"{"price":0.5,"pad":"xxxxxxxxxxxxxxxx"}"#);
    let seed = CanonicalDoc::validate(&seed).expect("canonical fixture");
    leg::bracket_set(&mut ks, HOT_KEY, &seed);
    ks
}

/// `fill` synthetic entries in index 1's tree, shuffled-ish (an odd
/// multiplier walks the space) so its shape is a random corpus's.
fn fill(ks: &mut Keyspace, fill: u64) {
    let started = Instant::now();
    for i in 0..fill {
        let v = (i.wrapping_mul(0x9E37_79B9_7F4A_7C15) >> 11) as f64;
        let word = v.to_bits() | 0x8000_0000_0000_0000;
        let pair = ks.idx_tree_insert(NS, IndexId(1), &word.to_be_bytes(), PkRef::from_key_hash(i));
        pair.expect("tree").expect("fill");
    }
    let len = ks.idx_tree(NS, IndexId(1)).expect("tree").len();
    eprintln!("# fill: {fill} entries in {:.1}s (len {len})", started.elapsed().as_secs_f64());
}

/// A sweep's engagement over all its rounds: each count `want`.
fn engaged(label: &str, swept: &Swept, want: u64) -> bool {
    let counts = leg::engagement(&swept.marks[0], &swept.marks[2]);
    let live = counts.iter().all(|&(_, count)| count == want);
    let shown: Vec<String> = counts.iter().map(|(name, count)| format!("{name}={count}")).collect();
    println!("row=admit_engagement sweep={label} {} want={want} live={live}", shown.join(" "));
    live
}

/// Chunks taken over brackets committed, over the timed rounds.
fn ratio(swept: &Swept) -> Option<f64> {
    let (chunks, commits) = leg::chunks_per_commit(&swept.marks[1], &swept.marks[2])?;
    Some(chunks as f64 / commits.max(1) as f64)
}

fn common_row(counts: &Counts, step_ns: f64) {
    let shape = Shape { rounds: ROUNDS, ops: counts.ops };
    let writes = (ROUNDS as u64 + 1) * counts.ops as u64;
    let mut plain = Keyspace::new(StoreConfig::default());
    let zero = sweep_set("json_set_zero_index", &mut plain, NS, false, shape);
    let mut big = priced_keyspace();
    fill(&mut big, counts.fill);
    let tree = sweep_set("json_set_one_index_10m", &mut big, NS, true, shape);
    drop(big);
    let mut small = priced_keyspace();
    let one = sweep_set("json_set_one_index_1", &mut small, NS, true, shape);
    let mut live = engaged("json_set_zero_index", &zero, 0);
    live &= engaged("json_set_one_index_10m", &tree, writes);
    live &= engaged("json_set_one_index_1", &one, writes);
    let reserved = leg::reservation_chunks();
    live &= reserved.is_none_or(|chunks| chunks >= 1);
    let (ratio_tree, ratio_one) = (ratio(&tree), ratio(&one));
    let over = |ratio: Option<f64>| ratio.is_some_and(|ratio| ratio >= RATIO_REJECT_AT);
    let verdict = if !live {
        "VACUOUS"
    } else if over(ratio_tree) || over(ratio_one) {
        "REJECT"
    } else {
        leg::LIVE
    };
    let show = |x: Option<f64>| x.map_or("-".to_string(), |x| format!("{x:.4}"));
    let reserved = reserved.map_or("-".to_string(), |chunks| chunks.to_string());
    println!(
        "row=admit_common leg={} pair_ns={:.3} zero_ns={:.3} one_index_10m_ns={:.3} \
         one_index_1_ns={:.3} ratio_10m={} ratio_1={} reservation_chunks={reserved} \
         ratio_reject_at={RATIO_REJECT_AT} rounds={ROUNDS} ops={} fill={} \
         resolution_ns={:.6}{} verdict={verdict}",
        leg::LEG,
        tree.ns_op - zero.ns_op,
        zero.ns_op,
        tree.ns_op,
        one.ns_op,
        show(ratio_tree),
        show(ratio_one),
        counts.ops,
        counts.fill,
        step_ns / counts.ops as f64,
        counts.tag(),
    );
}

/// The cap row's two schemes.
#[derive(Clone, Copy)]
enum Scheme {
    Fixed8,
    VarKey,
}

impl Scheme {
    fn label(self) -> &'static str {
        match self {
            Scheme::Fixed8 => "fixed8",
            Scheme::VarKey => "varkey",
        }
    }
}

/// `{"s":[…]}` of `BRACKET_ENTRY_CAP` distinct strings of `bytes` bytes.
fn strings_json(bytes: usize) -> String {
    let digits = 10;
    let filler = "s".repeat(bytes - digits);
    let strings: Vec<String> =
        (0..BRACKET_ENTRY_CAP).map(|n| format!(r#""{filler}{n:0digits$}""#)).collect();
    format!(r#"{{"s":[{}]}}"#, strings.join(","))
}

/// The longest strings a document admits at the cap: the largest length
/// the parser takes, whose ceiling (`DOC_BYTES_MAX`, its input and its tape)
/// bounds it.
fn longest_strings() -> (usize, Vec<u8>) {
    let admits = |bytes: usize| {
        let parsed = JsonParser::new().parse(strings_json(bytes).as_bytes()).ok()?;
        (parsed.len() <= DOC_BYTES_MAX).then_some(parsed)
    };
    let (mut fits, mut over) = (10, DOC_BYTES_MAX / BRACKET_ENTRY_CAP + 1);
    assert!(admits(fits).is_some(), "the shortest strings fit");
    assert!(admits(over).is_none(), "a share of the cap's bytes an entry does not fit");
    while over - fits > 1 {
        let mid = fits + (over - fits) / 2;
        if admits(mid).is_some() { fits = mid } else { over = mid }
    }
    (fits, admits(fits).expect("the longest that fits"))
}

/// The cap row's document and index: its path, key type and key bytes.
fn cap_fixture(scheme: Scheme) -> (Vec<u8>, &'static str, IndexKeyType, usize) {
    match scheme {
        Scheme::Fixed8 => {
            let values: Vec<String> = (0..BRACKET_ENTRY_CAP).map(|n| n.to_string()).collect();
            let doc = canonical(&format!(r#"{{"v":[{}]}}"#, values.join(",")));
            (doc, "$.v[*]", IndexKeyType::I64, 8)
        }
        Scheme::VarKey => {
            let (bytes, doc) = longest_strings();
            (doc, "$.s[*]", IndexKeyType::Utf8, bytes)
        }
    }
}

fn cap_row(scheme: Scheme, counts: &Counts, step_ns: f64) {
    let (tape, path, key_type, key_bytes) = cap_fixture(scheme);
    let doc = CanonicalDoc::validate(&tape).expect("canonical fixture");
    let entries = BRACKET_ENTRY_CAP as u64;
    let (mut whole, mut commit) = (Vec::new(), Vec::new());
    let mut live = true;
    let mut shown = String::new();
    for bracket in 0..=counts.brackets {
        let mut ks = Keyspace::new(StoreConfig::default());
        declare(&mut ks, 1, path, key_type);
        let before = (ks.idx_counters_total(), ks.idx_backing().reserve_short);
        let (bracket_ns, commit_ns) = leg::timed_bracket(&mut ks, HOT_KEY, &doc);
        let after = (ks.idx_counters_total(), ks.idx_backing().reserve_short);
        let (bracket_live, counted) = leg::cap_live(before, after, entries);
        live &= bracket_live;
        shown = counted;
        if bracket != 0 {
            whole.push(bracket_ns);
            commit.push(commit_ns);
        }
    }
    let close = leg::close_ns(scheme, counts.brackets);
    live &= close.as_ref().is_none_or(|(_, close_live)| *close_live);
    let close_ns = close.map_or("-".to_string(), |(ns, _)| format!("{:.1}", median(ns)));
    let (bracket_ns, commit_ns) = (median(whole), median(commit));
    let verdict = if live { leg::LIVE } else { "VACUOUS" };
    println!(
        "row=admit_cap_{} leg={} entries={entries} key_bytes={key_bytes} \
         bracket_ns={bracket_ns:.1} commit_ns={commit_ns:.1} close_ns={close_ns} {shown} \
         brackets={} resolution={:.2e}{} verdict={verdict}",
        scheme.label(),
        leg::LEG,
        counts.brackets,
        step_ns / bracket_ns,
        counts.tag(),
    );
}

/// One run's `row=` lines, each `row=<name>` and its `key=value` fields.
struct Run {
    path: String,
    rows: Vec<(String, Vec<(String, String)>)>,
}

impl Run {
    fn read(path: &str) -> Run {
        let text = std::fs::read_to_string(path).unwrap_or_else(|e| panic!("{path}: {e}"));
        let rows = text
            .lines()
            .filter_map(|line| line.strip_prefix("row="))
            .map(|line| {
                let mut words = line.split(' ');
                let name = words.next().unwrap_or_default().to_string();
                // A bare word (`smoke`) is a field with no value.
                let fields = words
                    .map(|word| word.split_once('=').unwrap_or((word, "")))
                    .map(|(k, v)| (k.to_string(), v.to_string()))
                    .collect();
                (name, fields)
            })
            .collect();
        Run { path: path.to_string(), rows }
    }

    fn field(&self, row: &str, key: &str) -> &str {
        let fields = self.rows.iter().rev().find(|(name, _)| name == row);
        let fields = fields.unwrap_or_else(|| panic!("{}: no row={row}", self.path));
        let value = fields.1.iter().find(|(k, _)| k == key);
        value.unwrap_or_else(|| panic!("{}: row={row} has no {key}", self.path)).1.as_str()
    }

    fn number(&self, row: &str, key: &str) -> f64 {
        let value = self.field(row, key);
        value.parse().unwrap_or_else(|_| panic!("{}: row={row} {key}={value}", self.path))
    }

    fn smoke(&self, row: &str) -> bool {
        let fields = self.rows.iter().rev().find(|(name, _)| name == row);
        fields.is_some_and(|(_, fields)| fields.iter().any(|(k, _)| k == "smoke"))
    }
}

/// The A/A's difference and whether it is within `max` of its mean.
fn aa(first: f64, second: f64, max: f64) -> (f64, bool) {
    let difference = (first - second).abs();
    (difference, difference <= max * (first + second) / 2.0)
}

/// A claim's runs: the A/A's two, then each leg's three, by their `leg=`.
struct Claim<'a> {
    aa: [&'a Run; 2],
    base: Vec<&'a Run>,
    candidate: Vec<&'a Run>,
}

impl<'a> Claim<'a> {
    fn of(runs: &'a [Run], row: &str) -> Claim<'a> {
        let [first, second, rest @ ..] = runs else { panic!("verdict: two A/A runs, then six") };
        let on = |leg: &str| -> Vec<&Run> {
            rest.iter().filter(|run| run.field(row, "leg") == leg).collect()
        };
        let claim = Claim { aa: [first, second], base: on("base"), candidate: on("candidate") };
        assert_eq!(first.field(row, "leg"), "candidate", "the A/A is the candidate's");
        assert_eq!(second.field(row, "leg"), "candidate", "the A/A is the candidate's");
        assert_eq!(claim.base.len(), 3, "three base runs");
        assert_eq!(claim.candidate.len(), 3, "three candidate runs");
        claim
    }

    fn all(&self) -> impl Iterator<Item = &&'a Run> {
        self.aa.iter().chain(&self.base).chain(&self.candidate)
    }

    fn median(runs: &[&Run], row: &str, key: &str) -> f64 {
        median(runs.iter().map(|run| run.number(row, key)).collect())
    }

    fn words(&self, row: &str) -> (bool, bool) {
        let vacuous = self.all().any(|run| run.field(row, "verdict") == "VACUOUS");
        let rejected = self.all().any(|run| run.field(row, "verdict") == "REJECT");
        (vacuous, rejected)
    }

    fn tag(&self, row: &str) -> &'static str {
        if self.all().any(|run| run.smoke(row)) { " smoke" } else { "" }
    }
}

fn common_verdict(runs: &[Run]) {
    let row = "admit_common";
    let claim = Claim::of(runs, row);
    let (difference, steady) =
        aa(claim.aa[0].number(row, "pair_ns"), claim.aa[1].number(row, "pair_ns"), PAIR_AA_MAX);
    let base = Claim::median(&claim.base, row, "pair_ns");
    let candidate = Claim::median(&claim.candidate, row, "pair_ns");
    let (vacuous, ratio_rejected) = claim.words(row);
    let slower = candidate - base - PAIR_REJECT_OVER * base > difference;
    let verdict = match (steady, vacuous, ratio_rejected || slower) {
        (false, _, _) => "VOID",
        (true, true, _) => "VACUOUS",
        (true, false, true) => "REJECT",
        (true, false, false) => "PASS",
    };
    println!(
        "row=admit_common_claim base_pair_ns={base:.3} candidate_pair_ns={candidate:.3} \
         aa_difference_ns={difference:.3} aa_max={PAIR_AA_MAX} reject_over={PAIR_REJECT_OVER} \
         ratio_rejected={ratio_rejected}{} verdict={verdict}",
        claim.tag(row),
    );
}

fn cap_verdict(runs: &[Run], scheme: Scheme) {
    let row = format!("admit_cap_{}", scheme.label());
    let row = row.as_str();
    let claim = Claim::of(runs, row);
    let pair =
        |key: &str| aa(claim.aa[0].number(row, key), claim.aa[1].number(row, key), CAP_AA_MAX);
    let (bracket_difference, bracket_steady) = pair("bracket_ns");
    let (_, commit_steady) = pair("commit_ns");
    let (_, close_steady) = pair("close_ns");
    let t_add = Claim::median(&claim.candidate, row, "bracket_ns")
        - Claim::median(&claim.base, row, "bracket_ns");
    let t_release = Claim::median(&claim.candidate, row, "close_ns");
    let t_apply = Claim::median(&claim.candidate, row, "commit_ns") - t_release;
    let (vacuous, _) = claim.words(row);
    let verdict = if !(bracket_steady && commit_steady && close_steady) {
        "VOID"
    } else if vacuous {
        "VACUOUS"
    } else if t_add - bracket_difference > t_apply {
        "REJECT"
    } else {
        "PASS"
    };
    println!(
        "row={row}_claim t_add_ns={t_add:.1} t_release_ns={t_release:.1} t_apply_ns={t_apply:.1} \
         aa_bracket_difference_ns={bracket_difference:.1} aa_max={CAP_AA_MAX}{} \
         verdict={verdict}",
        claim.tag(row),
    );
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).filter(|arg| arg != "--bench").collect();
    if args.first().is_some_and(|arg| arg == "verdict") {
        let runs: Vec<Run> = args[1..].iter().map(|path| Run::read(path)).collect();
        common_verdict(&runs);
        cap_verdict(&runs, Scheme::Fixed8);
        cap_verdict(&runs, Scheme::VarKey);
        return;
    }
    let counts = Counts::from_env();
    let step_ns = clock_step_ns();
    println!(
        "# index_admit leg={} rounds={ROUNDS} ops={} fill={} brackets={} warmup_rounds=1 \
         clock_step_ns={step_ns:.0}{}",
        leg::LEG,
        counts.ops,
        counts.fill,
        counts.brackets,
        counts.tag(),
    );
    let only = |row: &str| args.is_empty() || args.iter().any(|arg| arg == row);
    if only("common") {
        common_row(&counts, step_ns);
    }
    if only("cap") {
        cap_row(Scheme::Fixed8, &counts, step_ns);
        cap_row(Scheme::VarKey, &counts, step_ns);
    }
}

/// What this leg's tree raises and how its bracket is written: the one part
/// a base checkout adapts. The candidate guards its bracket and commits by
/// token; it counts admits, commits and the reservations' chunks and has the
/// tree's own reservation to close.
mod leg {
    use super::*;
    use inf_store::{Fixed8, InstanceIssuer, Keep, KeyScheme, OrderedMap, VarKey};

    pub const LEG: &str = "candidate";
    /// A run whose every clause holds: the candidate's figures await the base's.
    pub const LIVE: &str = "LIVE";

    /// One bracketed `JSON.SET` of `doc` at `key`.
    pub fn bracket_set(ks: &mut Keyspace, key: &[u8], doc: &CanonicalDoc<'_>) {
        ks.idx_bracket_enter(NS).expect("the guard is free");
        let bracket = ks.idx_bracket_begin(NS, &[key], None).expect("headroom");
        ks.db_mut(0).json_set(key, doc, Default::default(), NOW).expect("set");
        ks.idx_bracket_commit(NS, bracket);
        ks.idx_bracket_exit(NS);
    }

    /// The same bracket timed: ns of the whole (guard, begin, the write,
    /// commit) and of the commit-half alone.
    pub fn timed_bracket(ks: &mut Keyspace, key: &[u8], doc: &CanonicalDoc<'_>) -> (f64, f64) {
        let started = Instant::now();
        ks.idx_bracket_enter(NS).expect("the guard is free");
        let bracket = ks.idx_bracket_begin(NS, &[key], None).expect("headroom");
        ks.db_mut(0).json_set(key, black_box(doc), Default::default(), NOW).expect("set");
        let committing = Instant::now();
        ks.idx_bracket_commit(NS, bracket);
        let committed = Instant::now();
        ks.idx_bracket_exit(NS);
        let ended = Instant::now();
        let ns = |from: Instant, to: Instant| (to - from).as_nanos() as f64;
        (ns(started, ended), ns(committing, committed))
    }

    /// A sweep's four counts between two marks.
    pub fn engagement(from: &IdxCounters, to: &IdxCounters) -> Vec<(&'static str, u64)> {
        vec![
            ("inserts", to.maint_inserts - from.maint_inserts),
            ("removes", to.maint_removes - from.maint_removes),
            ("admits", to.admit_calls - from.admit_calls),
            ("commits", to.bracket_commits - from.bracket_commits),
        ]
    }

    /// Chunks the reservations took and brackets committed between two marks.
    pub fn chunks_per_commit(from: &IdxCounters, to: &IdxCounters) -> Option<(u64, u64)> {
        Some((to.reserve_chunks - from.reserve_chunks, to.bracket_commits - from.bracket_commits))
    }

    /// The reservation leg: chunks one bracket of a `RESERVATION_ENTRIES`
    /// array took on an empty `I64` index.
    pub fn reservation_chunks() -> Option<u64> {
        let mut ks = Keyspace::new(StoreConfig::default());
        declare(&mut ks, 1, "$.n[*]", IndexKeyType::I64);
        let values: Vec<String> = (0..RESERVATION_ENTRIES).map(|n| n.to_string()).collect();
        let doc = canonical(&format!(r#"{{"n":[{}]}}"#, values.join(",")));
        let doc = CanonicalDoc::validate(&doc).expect("canonical fixture");
        let before = ks.idx_counters_total().reserve_chunks;
        bracket_set(&mut ks, HOT_KEY, &doc);
        Some(ks.idx_counters_total().reserve_chunks - before)
    }

    /// A cap bracket's clauses, and its counts as `key=value` words.
    pub fn cap_live(
        (before, short_before): (IdxCounters, u64),
        (after, short_after): (IdxCounters, u64),
        entries: u64,
    ) -> (bool, String) {
        let inserts = after.maint_inserts - before.maint_inserts;
        let chunks = after.reserve_chunks - before.reserve_chunks;
        let refused = after.reserve_refused - before.reserve_refused;
        let short = short_after - short_before;
        let live = inserts == entries && chunks >= 1 && refused == 0 && short == 0;
        (live, format!("inserts={inserts} chunks={chunks} refused={refused} short={short}"))
    }

    /// The close of the cap's need on a fresh tree of `scheme`, timed, one
    /// untimed first: each close's ns, and whether every tree's chunks rose
    /// at the reservation and fell back to the fresh tree's at the close.
    pub fn close_ns(scheme: Scheme, brackets: usize) -> Option<(Vec<f64>, bool)> {
        let need = u32::try_from(BRACKET_ENTRY_CAP).ok().and_then(NonZeroU32::new);
        let need = need.expect("the cap is a nonzero u32");
        let mut issuer = InstanceIssuer::new();
        let (mut out, mut live) = (Vec::new(), true);
        for round in 0..=brackets {
            let (ns, closed) = match scheme {
                Scheme::Fixed8 => close_one(&mut OrderedMap::<Fixed8>::new(issuer.mint()), need),
                Scheme::VarKey => close_one(&mut OrderedMap::<VarKey>::new(issuer.mint()), need),
            };
            live &= closed;
            if round != 0 {
                out.push(ns);
            }
        }
        Some((out, live))
    }

    fn close_one<S: KeyScheme>(tree: &mut OrderedMap<S>, need: NonZeroU32) -> (f64, bool) {
        let fresh = tree.chunks();
        tree.reserve(need).expect("a fresh tree owns the cap's need");
        let reserved = tree.chunks();
        let started = Instant::now();
        tree.close(black_box(Keep::Nothing));
        let ns = started.elapsed().as_nanos() as f64;
        (ns, reserved > fresh && tree.chunks() == fresh)
    }
}
