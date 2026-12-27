#![allow(
    clippy::disallowed_methods,
    reason = "bench target: the wall clock is the instrument and the environment its knob, not \
              cell code"
)]
//! The admit's falsifier (ADR-0227 D5), two rows, each an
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
//! untimed. On the candidate, the close alone (the `release` module): the
//! need the row's admit holds, at the tier its untimed bracket took, held on
//! the first timed bracket's fresh tree before that bracket and closed with
//! nothing kept, the close timed; live when each hold took the chunks that
//! bracket's admit takes and each close gave them back. Liveness: each
//! bracket inserts the cap's entries and, on the candidate, takes a chunk,
//! is refused nothing and draws nothing unowned. Planted red:
//! `inf_canary_admit_reserves_nothing` reads `VACUOUS`.
//!
//! **A claim** runs, on one pinned core, `claim::eight_order` (`order
//! eight`): a warm-up, read for nothing, then the candidate's control at the
//! start, middle and end around base and candidate alternated, three each;
//! `verdict` reads the runs' output in that order (the A/A is the control's
//! widest pair):
//! - common: `VOID` when the control's pairs differ by more than `PAIR_AA_MAX`
//!   of their mean; `VACUOUS` when a run's liveness fails; `REJECT` when a
//!   candidate run's ratio is at least `RATIO_REJECT_AT` on either tree, or
//!   when the candidate's median pair less the base's exceeds
//!   `PAIR_REJECT_OVER` of the base's by more than the A/A's difference;
//!   else `PASS`.
//! - cap, per scheme: `VOID` when an A/A (the bracket, the commit-half, the
//!   close) differs by more than `CAP_AA_MAX` of its mean; `VACUOUS` as
//!   above; T_add the candidate's bracket less the base's, T_release the
//!   close, T_apply the candidate's commit-half less T_release; `REJECT` when
//!   T_add less the bracket's A/A difference exceeds T_apply; else `PASS`.
//!   Each A/A prints its difference and its share of the mean, so a `VOID`
//!   names the one that failed.
//! - The common claim line also prints each leg's median `zero_ns`, the
//!   store tier's `JSON.SET` on no index, not judged: beside `bracket_entry`'s
//!   `JSON.SET` row, it says which tier a wire-level `REJECT` is in.
//! - The verdict refuses runs that are not a claim: runs in another
//!   order, or a run whose counts or `cpus` differ from the first run's.
//!
//! A base leg's run reads only what its tree raises: the leg module at the
//! end of this file is the one part a base checkout adapts (its bracket has no
//! guard and commits by keys; the counters and the close it lacks read
//! `None`), and its rows print `BASE` or `VACUOUS`.
//!
//! **The filled tree** (the `tree` group and module): row 2's stage into a
//! tree of `fill` entries on each scheme and over a removal (ADR-0227
//! falsifier 18). Its claim (`row=f18_claim`) reads (e) and (p) on both
//! schemes by the cap rows' lines; (r), the removal, takes tier 1, so its
//! T_add is D5's deviation's figure, reported (`REPORTED`) and never judged.
//! **The side rows** (the `side` and `side_large` groups, the
//! `side` module): a few inserts a bracket into that tree on each scheme,
//! each bracket's tier asserted. Falsifier 18's liveness on row 2 (its (e)):
//! tier 2 on every bracket, `counted` = brackets + 1.
//!
//! **Seeded claims** (the `seeded` module): the runner's links of each leg,
//! read by this binary's `seeded <claim> <run>…` whichever bench printed
//! them; `sizing <claim> <run>…` sizes the planted admit tax; `order
//! claim <claim>` and `order sizing`, `hot <callgrind-out> <nm>` and `link <nm> <hot>` serve the
//! runner. A run's head names the leg the binary was built as
//! (`INF_CLAIM_LEG` at the build) and turbo's read; `row=run_end` the read
//! at its end.
//!
//! **The bracket's rows** (`bracket`, by name alone; the `bracket` module):
//! ns a bracket of 1 to 16 inserts into a tree of 10⁴, 10⁵ and 10⁷ entries.
//! `bracket-verdict <before> <before again> <candidate> <planted>` reads two
//! builds of the tree against each other.
//!
//! Run: `taskset -c 4 cargo bench -p inf-store --features doc --bench index_admit`
//! (`common`, `cap`, `tree`, `side` or `side_large` runs one group; `common`
//! and `cap` by default); `INF_ADMIT_OPS`, `INF_ADMIT_FILL` and `INF_ADMIT_BRACKETS`
//! shorten a smoke, whose lines read `smoke`. The eight-run verdict:
//! `cargo bench … --bench index_admit -- verdict <run>…`, in `order eight`.

use std::hint::black_box;
use std::time::Instant;

use inf_doc::limits::DOC_BYTES_MAX;
use inf_doc::path::compile;
use inf_doc::{CanonicalDoc, JsonParser};
use inf_foundation::time::Nanos;
use inf_store::{
    BRACKET_ENTRY_CAP, BackfillBudget, IdxCounters, IndexId, IndexKeyType, IndexSpec, IndexState,
    Keyspace, NsId, PkRef, StoreConfig,
};

#[path = "index_admit/bracket.rs"]
mod bracket;
#[allow(
    dead_code,
    reason = "the seeded reading, the zero-index bench's: one home for every claim reader"
)]
#[path = "index_sweep/claim.rs"]
mod claim;
#[path = "index_admit/seeded.rs"]
mod seeded;
#[path = "index_sweep/set.rs"]
mod sweep;
use claim::{CapFigures, CapPart, Claim, Run, cpus, no_turbo};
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
/// The A/A's bound: the control's widest pair this share of its mean apart is
/// `VOID`.
const PAIR_AA_MAX: f64 = 0.02;
const CAP_AA_MAX: f64 = 0.05;
/// Ticks a walk of an empty store may take before the fixture is broken.
const WALK_TICKS_MAX: usize = 64;
/// The fields every run of a claim shares: the workload's counts and its CPUs.
const COMMON_SAME: [&str; 4] = ["rounds", "ops", "fill", "cpus"];
const CAP_SAME: [&str; 4] = ["entries", "key_bytes", "brackets", "cpus"];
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
    let mut ks = leg::keyspace();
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
    let mut plain = leg::keyspace();
    let zero = sweep_set("json_set_zero_index", &mut plain, NS, false, shape);
    let mut big = priced_keyspace();
    fill(&mut big, counts.fill);
    let tree = sweep_set("json_set_one_index_10m", &mut big, NS, true, shape);
    let mut short = leg::short(&big);
    drop(big);
    let mut small = priced_keyspace();
    let one = sweep_set("json_set_one_index_1", &mut small, NS, true, shape);
    short = short.zip(leg::short(&small)).map(|(big, small)| big + small);
    let mut live = engaged("json_set_zero_index", &zero, 0);
    live &= engaged("json_set_one_index_10m", &tree, writes);
    live &= engaged("json_set_one_index_1", &one, writes);
    let reserved = leg::reservation_chunks();
    live &= reserved.is_none_or(|chunks| chunks >= 1);
    let (ratio_tree, ratio_one) = (ratio(&tree), ratio(&one));
    let over = |ratio: Option<f64>| ratio.is_some_and(|ratio| ratio >= RATIO_REJECT_AT);
    let ratio_over = over(ratio_tree) || over(ratio_one);
    let verdict = match (live, ratio_over) {
        (false, _) => "VACUOUS",
        (true, true) => "REJECT",
        (true, false) => leg::LIVE,
    };
    let show = |x: Option<f64>| x.map_or("-".to_string(), |x| format!("{x:.4}"));
    let number = |x: Option<u64>| x.map_or("-".to_string(), |x| x.to_string());
    let reserved = number(reserved);
    // The 10⁷ tree's skips over its timed rounds, its short over the run,
    // and the planted leg's tally over every round of its sweep.
    let skipped = number(leg::tiers(&tree.marks[1], &tree.marks[2]).0);
    let tally = number(leg::plant_tally(&tree.marks[0], &tree.marks[2]));
    println!(
        "row=admit_common leg={} pair_ns={:.3} zero_ns={:.3} one_index_10m_ns={:.3} \
         one_index_1_ns={:.3} ratio_10m={} ratio_1={} ratio_over={ratio_over} \
         reservation_chunks={reserved} short={} skipped={skipped} timed={} \
         plant_tally={tally} plant_want={writes} live={live} \
         ratio_reject_at={RATIO_REJECT_AT} rounds={ROUNDS} ops={} fill={} cpus={} \
         resolution_ns={:.6}{} verdict={verdict}",
        leg::LEG,
        tree.ns_op - zero.ns_op,
        zero.ns_op,
        tree.ns_op,
        one.ns_op,
        show(ratio_tree),
        show(ratio_one),
        number(short),
        ROUNDS * counts.ops,
        counts.ops,
        counts.fill,
        cpus(),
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

/// A `Utf8` index key: the string's bytes, then the encoder's terminator
/// (a string with no NUL takes no escape).
fn utf8_key(string: &[u8]) -> Vec<u8> {
    assert!(!string.contains(&0), "a bench string holds no NUL");
    let mut key = Vec::with_capacity(string.len() + 1);
    key.extend_from_slice(string);
    key.push(0);
    key
}

/// The cap stage's index keys in the tree's order, for T_count: the
/// `I64` keys of 0 to the cap (the sign bit flipped, big endian), or the
/// strings' `Utf8` keys, which `strings_json` writes in order.
fn cap_keys(scheme: Scheme, key_bytes: usize) -> Vec<Vec<u8>> {
    let cap = BRACKET_ENTRY_CAP as u64;
    match scheme {
        Scheme::Fixed8 => {
            (0..cap).map(|n| (n ^ 0x8000_0000_0000_0000).to_be_bytes().to_vec()).collect()
        }
        Scheme::VarKey => {
            let filler = "s".repeat(key_bytes - 10);
            (0..cap).map(|n| utf8_key(format!("{filler}{n:010}").as_bytes())).collect()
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
    let (mut sorts, mut tally) = (Some(0u64), Some(0u64));
    let (mut counted, mut drawn) = (None, None);
    let mut counted_admits = Some(0u64);
    let (mut first_counted, mut release, mut admit) = (None, None, None);
    let keys = cap_keys(scheme, key_bytes);
    for bracket in 0..=counts.brackets {
        let mut ks = leg::keyspace();
        declare(&mut ks, 1, path, key_type);
        let tree = |ks: &Keyspace| leg::issued(ks.idx_tree(NS, IndexId(1)).expect("the index"));
        let issued = tree(&ks);
        if bracket == 1 {
            counted = leg::count_need(ks.idx_tree(NS, IndexId(1)).expect("the index"), &keys);
            release = leg::release(&mut ks, 1, &keys, first_counted, counts);
        }
        let before = (ks.idx_counters_total(), ks.idx_backing().reserve_short);
        let (bracket_ns, commit_ns) = leg::timed_bracket(&mut ks, HOT_KEY, &doc);
        let after = (ks.idx_counters_total(), ks.idx_backing().reserve_short);
        if bracket == 1 {
            drawn = tree(&ks).zip(issued).map(|(after, before)| after - before);
            admit = leg::chunks_per_commit(&before.0, &after.0).map(|(chunks, _)| chunks);
        }
        let (bracket_live, counted) = leg::cap_live(before, after, entries);
        live &= bracket_live;
        shown = counted;
        let more = leg::tiers(&before.0, &after.0).1;
        if bracket == 0 {
            first_counted = more;
        }
        counted_admits = counted_admits.zip(more).map(|(sum, more)| sum + more);
        if bracket != 0 {
            whole.push(bracket_ns);
            commit.push(commit_ns);
            let skipped = leg::sorts_skipped(&before.0, &after.0);
            sorts = sorts.zip(skipped).map(|(sum, more)| sum + more);
            let planted = leg::plant_tally(&before.0, &after.0);
            tally = tally.zip(planted).map(|(sum, more)| sum + more);
        }
    }
    // Falsifier 18's liveness on (e): tier 2 on every bracket, the untimed
    // one too (a fresh tree owns none of the need); a leg before the count
    // reads `None`.
    let want = counts.brackets as u64 + 1;
    live &= counted_admits.is_none_or(|admits| admits == want);
    let (close_ns, release_live, release) = release_of(release, admit);
    live &= release_live;
    let (bracket_ns, commit_ns) = (median(whole), median(commit));
    let verdict = if live { leg::LIVE } else { "VACUOUS" };
    let show = |x: Option<f64>| x.map_or("-".to_string(), |x| format!("{x:.1}"));
    let number = |x: Option<u64>| x.map_or("-".to_string(), |x| x.to_string());
    // T_apply (ADR-0227 A2): the commit half less the close alone.
    let apply_ns = show(close_ns.map(|close| commit_ns - close));
    let (count_ns, nodes) = (counted.map(|(ns, _)| ns), counted.map(|(_, nodes)| nodes));
    println!(
        "row=admit_cap_{} leg={} entries={entries} key_bytes={key_bytes} \
         bracket_ns={bracket_ns:.1} commit_ns={commit_ns:.1} close_ns={} apply_ns={apply_ns} \
         {release} count_ns={} counted_nodes={} draw={} counted={} {shown} sorts_skipped={} \
         plant_tally={} plant_want={} brackets={} cpus={} resolution={:.2e}{} verdict={verdict}",
        scheme.label(),
        leg::LEG,
        show(close_ns),
        show(count_ns),
        number(nodes.map(u64::from)),
        number(drawn),
        number(counted_admits),
        number(sorts),
        number(tally),
        counts.brackets,
        counts.brackets,
        cpus(),
        step_ns / bracket_ns,
        counts.tag(),
    );
}

/// A row's T_release from the `release` module's closes: their median, and
/// whether every hold took the chunks the row's first timed admit took
/// (`admit`) and every close gave them back; both counts as words. A leg
/// with no close to time reads `None` and holds the clause.
fn release_of(
    release: Option<(Vec<f64>, u32, bool)>,
    admit: Option<u64>,
) -> (Option<f64>, bool, String) {
    let Some((closes, taken, back)) = release else {
        return (None, true, "release_chunks=- admit_chunks=-".to_string());
    };
    let live = back && admit == Some(u64::from(taken));
    let admit = admit.map_or("-".to_string(), |chunks| chunks.to_string());
    (Some(median(closes)), live, format!("release_chunks={taken} admit_chunks={admit}"))
}

fn common_verdict(runs: &[Run]) {
    let row = "admit_common";
    let claim = Claim::of(runs, row, &COMMON_SAME);
    let pair = claim.aa(row, "pair_ns", PAIR_AA_MAX);
    let difference = pair.difference;
    let base = Claim::median(&claim.base, row, "pair_ns");
    let candidate = Claim::median(&claim.candidate, row, "pair_ns");
    let base_zero = Claim::median(&claim.base, row, "zero_ns");
    let candidate_zero = Claim::median(&claim.candidate, row, "zero_ns");
    let (vacuous, ratio_rejected) = claim.words(row);
    let slower = candidate - base - PAIR_REJECT_OVER * base > difference;
    let verdict = match (pair.steady && claim.turbo_off, vacuous, ratio_rejected || slower) {
        (false, _, _) => "VOID",
        (true, true, _) => "VACUOUS",
        (true, false, true) => "REJECT",
        (true, false, false) => "PASS",
    };
    println!(
        "row=admit_common_claim base_pair_ns={base:.3} candidate_pair_ns={candidate:.3} \
         aa_difference_ns={difference:.3} aa_share={:.4} aa_max={PAIR_AA_MAX} \
         reject_over={PAIR_REJECT_OVER} ratio_rejected={ratio_rejected} \
         base_zero_ns={base_zero:.3} candidate_zero_ns={candidate_zero:.3} verdict={verdict}",
        pair.share,
    );
}

/// The cap rows in print order, each its part in the claim: row 2's (e) and
/// (p) on each scheme judged, (r) reported (ADR-0227 falsifier 18).
const CAP_ROWS: [(&str, CapPart); 5] = [
    ("admit_cap_fixed8", CapPart::Judged),
    ("admit_cap_varkey", CapPart::Judged),
    ("admit_cap10m_fixed8", CapPart::Judged),
    ("admit_cap10m_removal_fixed8", CapPart::Reported),
    ("admit_cap10m_varkey", CapPart::Judged),
];
/// (p), whose runs make the claim falsifier 18's.
const FILLED_ROWS: [&str; 2] = ["admit_cap10m_fixed8", "admit_cap10m_varkey"];

/// A cap row's claim, row 2's (`admit_cap_*`) or (p)'s (each scheme) and
/// (r)'s on the filled tree; where its runs print T_count, falsifier 18's two
/// lines too: `REJECT` where the candidate's T_count is over half its T_apply
/// (judged on (p) alone, reported elsewhere) or its counted need over four
/// times the draw. A reported row reads no line ([`claim::cap_word`]).
fn cap_verdict(runs: &[Run], row: &str, part: CapPart) -> &'static str {
    let claim = Claim::of(runs, row, &CAP_SAME);
    let pair = |key: &str| claim.aa(row, key, CAP_AA_MAX);
    let (bracket, commit, close) = (pair("bracket_ns"), pair("commit_ns"), pair("close_ns"));
    let bracket_difference = bracket.difference;
    let t_add = Claim::median(&claim.candidate, row, "bracket_ns")
        - Claim::median(&claim.base, row, "bracket_ns");
    let t_release = Claim::median(&claim.candidate, row, "close_ns");
    let t_apply = Claim::median(&claim.candidate, row, "commit_ns") - t_release;
    let (vacuous, _) = claim.words(row);
    let number = |run: &Run, key: &str| run.field(row, key).parse::<f64>().ok();
    let t_count =
        claim.candidate.iter().map(|run| number(run, "count_ns")).collect::<Option<Vec<_>>>();
    let t_count = t_count.map(median);
    let over_draw = claim.candidate.iter().any(|run| {
        number(run, "counted_nodes").zip(number(run, "draw")).is_some_and(|(n, d)| n > 4.0 * d)
    });
    let p_row = matches!(row, "admit_cap10m_fixed8" | "admit_cap10m_varkey");
    let pass_over = p_row && t_count.is_some_and(|ns| ns > t_apply / 2.0);
    let figures = CapFigures {
        t_add,
        t_apply,
        aa_difference: bracket_difference,
        count_over_half_apply: pass_over,
        counted_over_4x_draw: over_draw,
        steady: claim.turbo_off && bracket.steady && commit.steady && close.steady,
        vacuous,
    };
    let verdict = claim::cap_word(&figures, part);
    let t_count = t_count.map_or("-".to_string(), |ns| format!("{ns:.1}"));
    println!(
        "row={row}_claim t_add_ns={t_add:.1} t_release_ns={t_release:.1} t_apply_ns={t_apply:.1} \
         t_count_ns={t_count} count_over_half_apply={pass_over} counted_over_4x_draw={over_draw} \
         aa_bracket_difference_ns={bracket_difference:.1} aa_bracket_share={:.4} \
         aa_commit_difference_ns={:.1} aa_commit_share={:.4} \
         aa_close_difference_ns={:.1} aa_close_share={:.4} aa_max={CAP_AA_MAX} \
         verdict={verdict}",
        bracket.share, commit.difference, commit.share, close.difference, close.share,
    );
    verdict
}

/// The eight-run claim over every row its runs hold.
fn verdict(paths: &[String]) {
    let runs: Vec<Run> = paths.iter().map(|path| Run::read(path)).collect();
    let holds = |row: &str| runs.first().is_some_and(|run| run.get(row, "leg").is_ok());
    if holds("admit_common") {
        common_verdict(&runs);
    }
    let held = CAP_ROWS.iter().filter(|(row, _)| holds(row));
    let words: Vec<(CapPart, &str)> =
        held.map(|(row, part)| (*part, cap_verdict(&runs, row, *part))).collect();
    // Falsifier 18's claim: (e) and (p) on both schemes, (r) reported.
    if FILLED_ROWS.iter().any(|row| holds(row)) {
        let judged = CAP_ROWS.iter().filter(|(_, part)| *part == CapPart::Judged);
        if let Some((row, _)) = judged.clone().find(|(row, _)| !holds(row)) {
            claim::refused(&format!(
                "falsifier 18 judges (e) and (p) on both schemes: no row={row}"
            ));
        }
        let rows: Vec<&str> = judged.map(|(row, _)| *row).collect();
        println!("row=f18_claim judged={} verdict={}", rows.join(","), claim::f18_word(&words));
    }
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).filter(|arg| arg != "--bench").collect();
    let words: Vec<&str> = args.iter().map(String::as_str).collect();
    match words.as_slice() {
        ["verdict", ..] => verdict(&args[1..]),
        ["seeded", name, ..] => seeded::verdict(name, &args[2..]),
        ["sizing", name, ..] => seeded::sizing(name, &args[2..]),
        ["order", "claim", name] => seeded::print_order(name),
        ["order", "eight"] => claim::eight_order().iter().for_each(|(_, leg)| println!("{leg}")),
        ["order", "sizing"] => {
            claim::sizing_order_of(&seeded::SIZING_STEPS).iter().for_each(|step| println!("{step}"))
        }
        ["hot", dump, nm] => seeded::hot(dump, nm),
        ["link", nm, hot] => seeded::link(nm, hot),
        ["bracket-verdict", ..] => {
            let runs: Vec<Run> = args[1..].iter().map(|path| Run::read(path)).collect();
            bracket::verdict(&runs);
        }
        named if named.contains(&"bracket") => bracket::rows(),
        _ => run(&args),
    }
}

/// One run of this leg's rows: `common` and `cap` by default, or the groups
/// named (`common`, `cap`, `tree`, `side`, `side_large`).
fn run(args: &[String]) {
    let counts = Counts::from_env();
    let step_ns = clock_step_ns();
    println!(
        "# index_admit leg={} rounds={ROUNDS} ops={} fill={} brackets={} warmup_rounds=1 \
         clock_step_ns={step_ns:.0} no_turbo={}{}",
        leg::LEG,
        counts.ops,
        counts.fill,
        counts.brackets,
        no_turbo(),
        counts.tag(),
    );
    let named = |row: &str| args.iter().any(|arg| arg == row);
    let only = |row: &str| args.is_empty() || named(row);
    if only("common") {
        common_row(&counts, step_ns);
    }
    if only("cap") {
        cap_row(Scheme::Fixed8, &counts, step_ns);
        cap_row(Scheme::VarKey, &counts, step_ns);
    }
    println!("row=run_end no_turbo={} cpus={}", no_turbo(), cpus());
}

/// How this leg makes a keyspace and writes its bracket, and what its tree
/// raises: the one part a base checkout adapts. The candidate guards its
/// bracket and commits by token; it counts admits, commits and the
/// reservations' chunks and has the tree's own reservation to close.
mod leg {
    use super::*;

    /// The reservation leg's array: past a leaf chunk, so a bracket into an
    /// empty tree takes one.
    const RESERVATION_ENTRIES: usize = 600;

    /// The leg this binary was built as (`claim::LEG`).
    pub const LEG: &str = claim::LEG;
    /// A run whose every clause holds: the candidate's figures await the base's.
    pub const LIVE: &str = "LIVE";

    /// A fresh keyspace of the default configuration.
    pub fn keyspace() -> Keyspace {
        Keyspace::new(
            StoreConfig::default(),
            &inf_foundation::bounded::CapCensus::new(inf_foundation::CellId(0)).0,
        )
    }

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
        let mut ks = keyspace();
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

    /// Commit halves of one bracket that skipped their sorts, the settle's
    /// stamp holding (the single sort's liveness, one a cap bracket); a base
    /// leg that predates the stamp reads `None`.
    pub fn sorts_skipped(before: &IdxCounters, after: &IdxCounters) -> Option<u64> {
        let _ = (before, after);
        None
    }

    /// Skips and tier-2 admits between two marks.
    pub fn tiers(from: &IdxCounters, to: &IdxCounters) -> (Option<u64>, Option<u64>) {
        (Some(to.reserve_skipped - from.reserve_skipped), None)
    }

    /// The size where tier 2 begins, this tree's.
    pub fn counted_min() -> Option<u32> {
        None
    }

    /// Settles the planted admit tax ran, on its build alone.
    pub fn taxed(at: &IdxCounters) -> Option<u64> {
        #[cfg(inf_canary_admit_tax)]
        return Some(at.admit_taxed);
        #[cfg(not(inf_canary_admit_tax))]
        {
            let _ = at;
            None
        }
    }

    /// The planted leg's tally between two marks: the undone sort's commit
    /// halves (`inf_canary_sorts_anyway`), else the admit tax's settles.
    pub fn plant_tally(from: &IdxCounters, to: &IdxCounters) -> Option<u64> {
        taxed(to).zip(taxed(from)).map(|(to, from)| to - from)
    }

    /// The keyspace's draws that found nothing owned.
    pub fn short(ks: &Keyspace) -> Option<u64> {
        Some(ks.idx_backing().reserve_short)
    }

    /// Ids the tree's two pools issued.
    pub fn issued(tree: &inf_store::IndexTree) -> Option<u64> {
        let fit = tree.fit_state();
        Some(u64::from(fit.leaves_issued) + u64::from(fit.internals_issued))
    }

    /// T_count: the tree's `counted_need` over `keys` (in its order) timed
    /// alone, the median of `COUNT_PASSES` after one untimed; and its nodes.
    pub fn count_need(tree: &inf_store::IndexTree, keys: &[Vec<u8>]) -> Option<(f64, u32)> {
        let _ = (tree, keys);
        None
    }

    /// T_release in its old form, a leg before the counted need (no
    /// `reserve_counted`, no `idx_tree_drive`): each round a fresh tree of
    /// the row's scheme holds tier 1's need of the stage and closes with
    /// nothing kept, the close timed; `brackets` rounds after one untimed.
    /// Tier 1 alone, the tier every admit on this leg takes.
    pub fn release(
        ks: &mut Keyspace,
        id: u32,
        keys: &[Vec<u8>],
        counted: Option<u64>,
        counts: &Counts,
    ) -> Option<(Vec<f64>, u32, bool)> {
        let _ = counted;
        let tree = ks.idx_tree(NS, IndexId(id)).expect("the row's tree");
        let fixed8 = tree.fixed8();
        let ins = u32::try_from(keys.len()).ok().and_then(std::num::NonZeroU32::new);
        let ins = ins.expect("a stage of one to a u32's keys");
        let mut issuer = inf_store::InstanceIssuer::new();
        let mut once = || {
            let stamp = issuer.mint();
            if fixed8 {
                close_fresh(inf_store::OrderedMap::<inf_store::Fixed8>::new(stamp), ins)
            } else {
                close_fresh(inf_store::OrderedMap::<inf_store::VarKey>::new(stamp), ins)
            }
        };
        let (_, taken, first_back) = once();
        let (mut out, mut back) = (Vec::with_capacity(counts.brackets), first_back);
        for _ in 0..counts.brackets {
            let (ns, chunks, gave) = once();
            back &= gave && chunks == taken;
            out.push(ns);
        }
        Some((out, taken, back))
    }

    /// T_release's old form, one round: tier 1's need of a stage of `ins`
    /// held on a fresh tree, closed with nothing kept, the close timed; its
    /// ns, the chunks the hold took, and whether the close gave them back.
    fn close_fresh<S: inf_store::KeyScheme>(
        mut tree: inf_store::OrderedMap<S>,
        ins: std::num::NonZeroU32,
    ) -> (f64, u32, bool) {
        let before = tree.chunks();
        let taken = tree.reserve(ins).expect("a fresh tree owns tier 1's need");
        let started = Instant::now();
        tree.close(black_box(inf_store::Keep::Nothing));
        let ns = started.elapsed().as_nanos() as f64;
        (ns, taken, tree.chunks() == before)
    }
}
