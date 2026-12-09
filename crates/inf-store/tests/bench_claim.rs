#![allow(clippy::disallowed_methods, reason = "the benches' combiner reads its runs' files")]
//! The falsifier benches' combiner (`benches/index_sweep/claim.rs`): a claim
//! is the candidate's A/A, then base and candidate alternated, three each,
//! every run on the first run's counts and CPUs. Any other set of runs is
//! refused, so no verdict is printed over it. The seeded reading's every
//! clause goes red on its plant: a link out of its plain link's order or code,
//! offsets that do not move, a seed that is the plain link, an unrotated
//! order, a planted leg that does not reject, a count past B, a judged call
//! past its line, a turbo read, a count A/A past its bound, a sizing run where
//! no step reaches its shift; and each line's inside stays green. The count's
//! own word is `REJECT` whatever the time reads.

#[allow(dead_code, reason = "the readers the benches call and these tests do not")]
#[path = "../benches/index_sweep/claim.rs"]
mod claim;

use claim::{
    Claim, Count, Link, RowLines, Run, SEEDS, SeededRow, aa, claim_order, count, in_order, judge,
    link, parse_dump, placement, shift, size, sizing_order, words,
};

const ROW: &str = "admit_common";
const SAME: [&str; 3] = ["ops", "fill", "cpus"];

/// One run's output: `leg` is `C` (candidate) or `B` (base).
fn run(at: usize, leg: char, ops: u64, cpus: &str) -> Run {
    let leg = if leg == 'C' { "candidate" } else { "base" };
    let text = format!(
        "# index_admit leg={leg}\nrow={ROW} leg={leg} pair_ns=500.0 ops={ops} fill=10 \
         cpus={cpus} verdict=LIVE\n"
    );
    Run::parse(&format!("run{at}"), &text)
}

/// Runs in argument order, one a letter, all on the same counts and CPU.
fn runs(legs: &str) -> Vec<Run> {
    legs.chars().enumerate().map(|(at, leg)| run(at, leg, 200, "4")).collect()
}

fn refusal(runs: &[Run]) -> String {
    match Claim::try_of(runs, ROW, &SAME) {
        Ok(_) => panic!("a claim was read"),
        Err(why) => why,
    }
}

/// The recipe's order, and its mirror, read as a claim of three a leg.
#[test]
fn the_aa_then_alternated_legs_are_a_claim() {
    for order in ["CCBCBCBC", "CCCBCBCB"] {
        let runs = runs(order);
        let claim = Claim::try_of(&runs, ROW, &SAME).expect("a claim");
        assert_eq!((claim.base.len(), claim.candidate.len()), (3, 3), "{order}");
    }
}

/// Three base runs then three candidate runs hold the counts a claim does,
/// but a drift between the blocks falls on one leg: refused.
#[test]
fn three_base_runs_then_three_candidate_runs_are_refused() {
    let why = refusal(&runs("CCBBBCCC"));
    assert!(why.contains("alternate base and candidate"), "{why}");
    assert!(refusal(&runs("CCBCCBCB")).contains("alternate"));
}

/// The A/A is the candidate's, and a claim is eight runs.
#[test]
fn an_aa_of_another_leg_or_a_short_claim_is_refused() {
    assert!(refusal(&runs("BCBCBCBC")).contains("the A/A is the candidate's"));
    assert!(refusal(&runs("CCBCBCB")).contains("7 runs"));
    assert!(refusal(&runs("CCBCBCBCB")).contains("9 runs"));
}

/// A run at another count, or on another CPU, is another workload: refused,
/// naming the run and the field.
#[test]
fn a_claim_mixing_counts_or_cpus_is_refused() {
    let mut mixed = runs("CCBCBCBC");
    mixed[5] = run(5, 'C', 1_000, "4");
    let why = refusal(&mixed);
    assert!(why.contains("run5: row=admit_common ops=1000, the first run's ops=200"), "{why}");
    let mut moved = runs("CCBCBCBC");
    moved[2] = run(2, 'B', 200, "0-23");
    assert!(refusal(&moved).contains("cpus=0-23"));
    let mut bare = runs("CCBCBCBC");
    bare[7] = Run::parse("run7", &format!("row={ROW} leg=candidate ops=200 fill=10\n"));
    assert!(refusal(&bare).contains("run7: row=admit_common has no cpus"));
}

/// An A/A prints its difference and its share of the mean, judged against
/// its bound.
#[test]
fn an_aa_reads_its_share_of_the_mean() {
    let pair = aa(100.0, 106.1, 0.05);
    assert!((pair.difference - 6.1).abs() < 1e-9);
    assert!((pair.share - 6.1 / 103.05).abs() < 1e-12);
    assert!(!pair.steady);
    assert!(aa(100.0, 104.0, 0.05).steady);
}

/// The shift's lower bound is the 84th smallest of the 256 differences: at
/// a constant shift of 10 every difference is 10; with the candidate's
/// figures spread by seed, the bound sits below the estimate.
#[test]
fn the_shift_reads_the_84th_difference() {
    let base: Vec<f64> = (0..SEEDS).map(|n| 100.0 + n as f64).collect();
    let even: Vec<f64> = base.iter().map(|b| b + 10.0).collect();
    let at = shift(&even, &base);
    assert!((at.estimate - 10.0).abs() < 1e-9 && at.lower < 10.0, "{} {}", at.estimate, at.lower);
    // Figures with no tie among their differences: the bound is the 84th
    // smallest, not its neighbour.
    let base: Vec<f64> = (0..SEEDS).map(|n| (n as f64).powf(1.5)).collect();
    let candidate: Vec<f64> = (0..SEEDS).map(|n| 10.0 + (n as f64).sqrt() * 3.1).collect();
    let mut all: Vec<f64> =
        candidate.iter().flat_map(|c| base.iter().map(move |b| c - b)).collect();
    all.sort_by(f64::total_cmp);
    assert!(all[82] < all[83] && all[83] < all[84], "the fixture has no tie at the rank");
    assert_eq!(shift(&candidate, &base).lower, all[83]);
}

/// The claim's 50 runs: the A/A, then each seed's three legs rotated by
/// one; the same legs unrotated are refused.
#[test]
fn a_claim_runs_rotated_and_an_unrotated_order_is_refused() {
    let order = claim_order();
    assert_eq!(order.len(), 50);
    assert_eq!(
        &order[..5],
        &[("candidate", 1), ("candidate", 1), ("base", 1), ("candidate", 1), ("plant", 1)]
    );
    assert_eq!(&order[5..8], &[("candidate", 2), ("plant", 2), ("base", 2)]);
    let runs: Vec<(String, usize)> =
        order.iter().map(|(leg, seed)| (leg.to_string(), *seed)).collect();
    assert!(in_order(&runs, &order).is_ok());
    let mut unrotated = runs[..2].to_vec();
    for seed in 1..=SEEDS {
        unrotated.extend(["base", "candidate", "plant"].map(|leg| (leg.to_string(), seed)));
    }
    let why = in_order(&unrotated, &order).expect_err("an unrotated order is refused");
    assert!(why.contains("run 5 is base seed 2"), "{why}");
    assert_eq!(sizing_order()[..7], ["off", "0", "4", "8", "16", "24", "0"]);
}

/// A link's `nm` listing (`address size kind name`), its symbols `names`
/// with `sizes`, each placed after the last with `pad` bytes between.
fn listing(names: &[&str], sizes: &[u64], pad: u64) -> String {
    let mut address = 0x1000;
    let mut out = String::new();
    for (name, size) in names.iter().zip(sizes) {
        out.push_str(&format!("{address:016x} {size:016x} t {name}\n"));
        address += size + pad;
    }
    out
}

/// A plain link and 16 seeds: 20 hot symbols in 20 of 30, each seed's
/// padding another.
fn links() -> (Link, Vec<Link>) {
    let names: Vec<String> = (0..30).map(|n| format!("f{n}")).collect();
    let names: Vec<&str> = names.iter().map(String::as_str).collect();
    let sizes: Vec<u64> = (0..30).map(|n| 100 + 7 * n).collect();
    let hot: Vec<&str> = names[5..25].to_vec();
    let at = |pad| link(&listing(&names, &sizes, pad), &hot).expect("one address each");
    (at(0), (1..=SEEDS as u64).map(|seed| at(seed * 3)).collect())
}

/// Seeds that hold the plain link's order and code and move every hot
/// symbol are live; a changed order, a changed size, offsets that do not
/// move, and a seed that is the plain link are each `VACUOUS`.
#[test]
fn placement_is_vacuous_on_each_plant() {
    let (plain, seeds) = links();
    assert_eq!(placement(&plain, &seeds), Ok(()));
    let names = ["a", "b", "c"];
    let base = link(&listing(&names, &[8, 8, 8], 0), &[]).expect("a link");
    let reordered = link(&listing(&["b", "a", "c"], &[8, 8, 8], 0), &[]).expect("a link");
    let resized = link(&listing(&names, &[8, 9, 8], 0), &[]).expect("a link");
    assert_ne!(base.order, reordered.order);
    assert_eq!(base.code, reordered.code);
    assert_ne!(base.code, resized.code);
    let mut changed = seeds.clone();
    changed[3].order ^= 1;
    assert!(placement(&plain, &changed).expect_err("order").contains("text order"));
    let mut changed = seeds.clone();
    changed[7].code ^= 1;
    assert!(placement(&plain, &changed).expect_err("size").contains("code"));
    let mut stale = seeds.clone();
    stale[9] = plain.clone();
    assert!(placement(&plain, &stale).expect_err("stale").contains("16 distinct vectors"));
    let still: Vec<Link> = seeds
        .iter()
        .map(|seed| {
            let mut seed = seed.clone();
            seed.addresses[0] = plain.addresses[0] + 4096 * (seed.addresses[1] % 7 + 1);
            seed
        })
        .collect();
    assert!(placement(&plain, &still).expect_err("repeated").contains("hot symbol 0"));
    let doubled = listing(&["a", "a"], &[8, 8], 0);
    assert!(link(&doubled, &["a"]).is_err(), "a name of two addresses is no hot symbol");
}

/// A callgrind dump of `ir` instructions in `file` and `calls` calls to
/// `callee` (whose own cost line follows the call and is not counted).
fn dump(ir: u64, file: &str, callee: &str, calls: u64) -> String {
    format!(
        "events: Ir\nfl=(1) {file}\nfn=(1) f\n10 {ir}\ncfl=(2) malloc.c\ncfn=(2) {callee}\n\
         calls={calls} 0\n11 999999\nfl=(2)\nfn=(2)\n1 {}\n",
        calls * 3
    )
}

/// A row's count: `instructions` and `calls` to `malloc` a command, as
/// read from two dumps 1,000 commands apart.
fn count_of(instructions: f64, calls: f64) -> Count {
    let ir = |n: f64| (n * 1_000.0).round() as u64;
    let small = parse_dump(&dump(0, "/x/crates/inf-server/src/plane/shared.rs", "malloc", 0));
    let large = parse_dump(&dump(
        ir(instructions),
        "/x/crates/inf-server/src/plane/shared.rs",
        "malloc",
        ir(calls),
    ));
    count(&small, &large, 1_000.0)
}

const LINES: RowLines = RowLines {
    budget: 19.0,
    count_resolution: 0.5,
    count_aa_max: 0.25,
    calls_over: 0.01,
    time_over: 0.02,
    time_aa_max: 0.02,
};

/// One row's readings: the base at 100 ns a seed, the candidate `cost`
/// slower, the plant 20 ns past the candidate.
struct Row {
    figures: [Vec<f64>; 3],
    counts: [Count; 4],
    aa: [f64; 2],
    turbo_off: bool,
    live: Result<(), String>,
    plant_calls: f64,
}

fn row(cost: f64, counted: f64) -> Row {
    let base: Vec<f64> = (0..SEEDS).map(|n| 100.0 + (n % 4) as f64).collect();
    let candidate: Vec<f64> = base.iter().map(|b| b + cost).collect();
    let plant: Vec<f64> = candidate.iter().map(|c| c + 20.0).collect();
    Row {
        figures: [base, candidate, plant],
        counts: [
            count_of(100.0, 1.0),
            count_of(100.0 + counted, 1.0),
            count_of(100.0 + counted, 1.0),
            count_of(150.0, 1.0),
        ],
        aa: [101.0, 101.5],
        turbo_off: true,
        live: Ok(()),
        plant_calls: 1.0,
    }
}

fn judged(row: &Row) -> claim::Judged {
    let [base, candidate, again, plant] = &row.counts;
    let seeded = SeededRow {
        figures: [&row.figures[0], &row.figures[1], &row.figures[2]],
        aa: row.aa,
        turbo_off: row.turbo_off,
        live: row.live.clone(),
        counts: [base, candidate, again, plant],
        plant_calls: row.plant_calls,
    };
    judge(&seeded, &LINES)
}

fn word(row: &Row) -> &'static str {
    words(&[judged(row)])[0]
}

/// The count's own clauses: B passes, B + 1 rejects, a judged call 0.02 a
/// command over the base rejects; its A/A at 0.3 and a turbo read of 0 are
/// `VOID`; the time past δ at its bound rejects.
#[test]
fn each_judged_clause_reads_its_word() {
    assert_eq!(word(&row(0.0, 19.0)), "PASS");
    assert_eq!(word(&row(0.0, 20.0)), "REJECT");
    let mut calls = row(0.0, 19.0);
    calls.counts[1] = count_of(119.0, 1.02);
    assert_eq!(word(&calls), "REJECT");
    let reasons = judged(&calls).counted.reject;
    assert!(reasons[0].contains("calls to malloc"), "{reasons:?}");
    let mut count_aa = row(0.0, 19.0);
    count_aa.counts[2] = count_of(119.3, 1.0);
    assert_eq!(word(&count_aa), "VOID");
    let mut turbo = row(0.0, 19.0);
    turbo.turbo_off = claim::turbo_off("1", "0");
    assert_eq!(word(&turbo), "VOID");
    for (start, end) in [("0", "1"), ("unknown", "1"), ("1", "")] {
        assert!(!claim::turbo_off(start, end), "{start} {end}");
    }
    assert!(claim::turbo_off("1", "1"));
    assert_eq!(word(&row(5.0, 19.0)), "REJECT", "5 ns past a δ of 2 ns");
    let mut unplanted = row(0.0, 19.0);
    unplanted.plant_calls = 0.0;
    assert_eq!(word(&unplanted), "VACUOUS");
}

/// Each line's inside: the count at B + 0.4 passes and at B + 0.6 rejects
/// (its resolution, 0.5), a judged call 0.005 a command over the base passes
/// (its line, 0.01), a count A/A of 0.2 is no `VOID` (its bound, 0.25).
#[test]
fn each_line_holds_its_inside() {
    assert_eq!(word(&row(0.0, 19.4)), "PASS", "B + 0.4 is inside the count's resolution");
    assert_eq!(word(&row(0.0, 19.6)), "REJECT", "B + 0.6 is past it");
    let mut calls = row(0.0, 19.0);
    calls.counts[1] = count_of(119.0, 1.005);
    assert_eq!(word(&calls), "PASS", "calls 0.005 a command over the base");
    let mut count_aa = row(0.0, 19.0);
    count_aa.counts[2] = count_of(119.2, 1.0);
    assert_eq!(word(&count_aa), "PASS", "a count A/A of 0.2");
}

/// The count's own word: past B, or a judged call past its line, with its
/// own clauses holding, is `REJECT` whatever the time reads (turbo on, a time
/// A/A past its bound, a run's liveness failed). Its own A/A past its bound
/// is `VOID`, its plant's calls off one `VACUOUS`, and a count plant that
/// does not reject on another row `VOID`.
#[test]
fn the_count_rejects_whatever_the_time_reads() {
    let mut turbo = row(0.0, 20.0);
    turbo.turbo_off = false;
    assert_eq!(word(&turbo), "REJECT", "turbo at 0, the count at B + 1");
    let mut time_aa = row(0.0, 20.0);
    time_aa.aa = [100.0, 110.0];
    assert_eq!(word(&time_aa), "REJECT", "a time A/A past its bound");
    let mut unlive = row(0.0, 20.0);
    unlive.live = Err("a run read VACUOUS".to_string());
    assert_eq!(word(&unlive), "REJECT", "a timed run's liveness failed");
    let mut calls = row(0.0, 19.0);
    calls.turbo_off = false;
    calls.counts[1] = count_of(119.0, 1.02);
    assert_eq!(word(&calls), "REJECT", "turbo at 0, a judged call past its line");
    let mut count_aa = row(0.0, 20.0);
    count_aa.turbo_off = false;
    count_aa.counts[2] = count_of(120.3, 1.0);
    assert_eq!(word(&count_aa), "VOID", "the count's own A/A past its bound");
    let mut unplanted = row(0.0, 20.0);
    unplanted.plant_calls = 0.0;
    assert_eq!(word(&unplanted), "VACUOUS", "the count's plant not held once a command");
    let mut uncounted = row(0.0, 19.0);
    uncounted.counts[3] = count_of(119.0, 1.0);
    let rows = [judged(&row(0.0, 20.0)), judged(&uncounted)];
    assert_eq!(words(&rows), ["VOID", "VOID"], "the count's plant blind on another row");
}

/// A planted leg that does not reject, by time against the candidate or by
/// count against the base, on any row, makes every row `VOID`.
#[test]
fn a_plant_that_does_not_trip_voids_the_claim() {
    let live = row(0.0, 19.0);
    let mut quiet = row(0.0, 19.0);
    quiet.figures[2] = quiet.figures[1].clone();
    assert_eq!(words(&[judged(&live), judged(&quiet)]), ["VOID", "VOID"]);
    let mut uncounted = row(0.0, 19.0);
    uncounted.counts[3] = count_of(119.0, 1.0);
    assert_eq!(words(&[judged(&live), judged(&uncounted)]), ["VOID", "VOID"]);
    assert_eq!(words(&[judged(&live), judged(&live)]), ["PASS", "PASS"]);
}

/// Sizing: the least step whose shift reaches 2.5δ on both rows; none is
/// `VOID`.
#[test]
fn sizing_takes_the_least_step_that_reaches_and_voids_when_none_does() {
    let off = [400.0, 380.0];
    let steps =
        vec![("0", vec![415.0, 400.0]), ("4", vec![421.0, 398.0]), ("8", vec![425.0, 400.0])];
    assert_eq!(size(&off, &steps, 0.02), Some("8"));
    let short = vec![("0", vec![405.0, 385.0]), ("24", vec![419.0, 418.0])];
    assert_eq!(size(&off, &short, 0.02), None);
}

/// The take-out and the judged calls: `malloc.c`'s instructions are out of
/// the count; an allocator entry and a `mem*` variant are judged, an
/// allocator internal and a Rust function are not.
#[test]
fn the_count_takes_out_by_file_and_judges_entry_calls() {
    let counted = count_of(10.0, 1.0);
    assert!((counted.instructions - 10.0).abs() < 1e-9, "{}", counted.instructions);
    assert!((counted.taken_out - 3.0).abs() < 1e-9, "{}", counted.taken_out);
    for entry in [
        "malloc",
        "free",
        "posix_memalign",
        "__memcpy_avx_unaligned_erms",
        "memcpy@@GLIBC_2.14",
        "bcmp",
        "__strlen_avx2",
    ] {
        assert!(claim::judged_entry(entry), "{entry}");
    }
    for other in ["_int_malloc", "__libc_malloc2", "core::mem::swap", "strchr"] {
        assert!(!claim::judged_entry(other), "{other}");
    }
}
