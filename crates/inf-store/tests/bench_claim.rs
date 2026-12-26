#![allow(clippy::disallowed_methods, reason = "the benches' combiner reads its runs' files")]
//! The falsifier benches' combiner (`benches/index_sweep/claim.rs`): a claim
//! is `eight_order`'s runs, a warm-up and the candidate's control at the
//! start, middle and end around base and candidate alternated, three each,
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
    Claim, Count, Link, RowLines, Run, SEEDS, SeededRow, Slot, aa, claim_order, count, in_order,
    judge, link, parse_dump, placement, shift, size, sizing_order, words,
};

const ROW: &str = "admit_common";
const SAME: [&str; 3] = ["ops", "fill", "cpus"];
/// `claim::eight_order`, a letter a run.
const ORDER: &str = "CCBCBCCBCC";

/// One run's output: `leg` is `C` (candidate) or `B` (base).
fn run(at: usize, leg: char, ops: u64, cpus: &str) -> Run {
    run_read(at, leg, ops, cpus, ("1", "1"), "")
}

/// A run whose head and end read `turbo`'s `no_turbo`, its row carrying
/// `extra` (` smoke`).
fn run_read(at: usize, leg: char, ops: u64, cpus: &str, turbo: (&str, &str), extra: &str) -> Run {
    let leg = if leg == 'C' { "candidate" } else { "base" };
    let text = format!(
        "# index_admit leg={leg} no_turbo={}\nrow={ROW} leg={leg} pair_ns=500.0 ops={ops} \
         fill=10 cpus={cpus}{extra} verdict=LIVE\nrow=run_end no_turbo={} cpus={cpus}\n",
        turbo.0, turbo.1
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

/// `order eight`'s runs, read as a claim: the warm-up dropped, the control's
/// three at the start, middle and end, three a leg between them.
#[test]
fn the_control_bracketing_alternated_legs_is_a_claim() {
    let letter = |(_, leg): &(Slot, &str)| if *leg == "base" { 'B' } else { 'C' };
    assert_eq!(claim::eight_order().iter().map(letter).collect::<String>(), ORDER);
    let runs = runs(ORDER);
    let claim = Claim::try_of(&runs, ROW, &SAME).expect("a claim");
    let at = |read: &[&Run]| -> Vec<usize> {
        read.iter().map(|run| runs.iter().position(|of| std::ptr::eq(of, *run)).unwrap()).collect()
    };
    assert_eq!(at(&claim.controls), [1, 5, 9]);
    assert_eq!(at(&claim.base), [2, 4, 7]);
    assert_eq!(at(&claim.candidate), [3, 6, 8]);
}

/// Three base runs then three candidate runs hold the counts a claim does,
/// but a drift between the blocks falls on one leg: refused.
#[test]
fn three_base_runs_then_three_candidate_runs_are_refused() {
    let why = refusal(&runs("CCBBBCCCCC"));
    assert!(why.contains("`order eight` is"), "{why}");
    assert!(refusal(&runs("CCBCCBCBCC")).contains("`order eight` is"));
}

/// The control is the candidate's, and a claim is `order eight`'s ten runs:
/// the order before (eight, no warm-up, the A/A first) is refused.
#[test]
fn a_control_of_another_leg_or_a_short_claim_is_refused() {
    assert!(refusal(&runs("CBBCBCCBCC")).contains("`order eight` is"));
    assert!(refusal(&runs("CCBCBCBC")).contains("8 runs"));
    assert!(refusal(&runs("CCBCBCCBCCB")).contains("11 runs"));
}

/// A run at another count, or on another CPU, is another workload: refused,
/// naming the run and the field.
#[test]
fn a_claim_mixing_counts_or_cpus_is_refused() {
    let mut mixed = runs(ORDER);
    mixed[5] = run(5, 'C', 1_000, "4");
    let why = refusal(&mixed);
    assert!(why.contains("run5: row=admit_common ops=1000, the first run's ops=200"), "{why}");
    let mut moved = runs(ORDER);
    moved[2] = run(2, 'B', 200, "0-23");
    assert!(refusal(&moved).contains("cpus=0-23"));
    let mut bare = runs(ORDER);
    bare[8] = Run::parse("run8", &format!("row={ROW} leg=candidate ops=200 fill=10\n"));
    assert!(refusal(&bare).contains("run8: row=admit_common has no cpus"));
}

/// One gate for both readers: a smoke row and a run not on exactly one CPU
/// are refused; turbo read on at a run's start or its end voids the claim.
#[test]
fn the_gate_refuses_a_smoke_or_unpinned_run_and_reads_turbo() {
    let mut smoke = runs(ORDER);
    smoke[3] = run_read(3, 'C', 200, "4", ("1", "1"), " smoke");
    assert!(refusal(&smoke).contains("run3: row=admit_common is a smoke's"));
    let unpinned: Vec<Run> =
        ORDER.chars().enumerate().map(|(at, leg)| run(at, leg, 200, "0-23")).collect();
    assert!(refusal(&unpinned).contains("cpus=0-23, not one CPU"));
    assert!(claim::one_cpu("4") && claim::one_cpu("4-4"));
    assert!(!claim::one_cpu("4-5") && !claim::one_cpu("4,5") && !claim::one_cpu("unknown"));
    let read = |runs: &[Run]| Claim::try_of(runs, ROW, &SAME).expect("a claim").turbo_off;
    assert!(read(&runs(ORDER)), "every run read turbo off");
    for turbo in [("0", "1"), ("1", "0"), ("unknown", "1")] {
        let mut hot = runs(ORDER);
        hot[4] = run_read(4, 'B', 200, "4", turbo, "");
        assert!(!read(&hot), "{turbo:?} reads turbo on");
    }
}

/// A judged figure is one line's and finite, or the run is refused.
#[test]
fn a_judged_figure_is_of_one_line_and_finite() {
    // nextest-clock: a field's name over planted rows; no time is measured here.
    let read = |rows: &str| Run::parse("run0", rows).figure(ROW, "pair_ns");
    assert_eq!(read("row=admit_common pair_ns=500.5\nrow=run_end"), Ok(500.5));
    assert_eq!(read("row=admit_common pair_ns=-3.0"), Ok(-3.0), "a difference of two sweeps");
    let twice = read("row=admit_common pair_ns=500.5\nrow=admit_common pair_ns=400.0");
    assert_eq!(twice, Err("run0: 2 lines of row=admit_common".to_string()));
    for none in ["NaN", "-nan", "inf", "-infinity", "", "fast"] {
        let why = format!("run0: row=admit_common pair_ns={none} is no figure");
        assert_eq!(read(&format!("row=admit_common pair_ns={none}")), Err(why));
    }
    assert_eq!(read("row=run_end"), Err("run0: no row=admit_common".to_string()));
}

/// A control reads its widest pair: a late run apart voids where the first
/// two alone would not.
#[test]
fn the_control_reads_its_widest_pair() {
    assert!(claim::aa_of(&[100.0, 100.5], 0.01).steady);
    assert!(!claim::aa_of(&[100.0, 100.5, 105.0], 0.01).steady);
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

/// The shift's upper bound is the 173rd smallest of the 256 differences,
/// the lower bound's rank from the top: on figures with no tie at either
/// rank, neither neighbour is read.
#[test]
fn the_upper_bound_reads_the_173rd_difference() {
    assert_eq!(claim::SHIFT_UPPER_RANK, 173);
    let base: Vec<f64> = (0..SEEDS).map(|n| (n as f64).powf(1.5)).collect();
    let candidate: Vec<f64> = (0..SEEDS).map(|n| 10.0 + (n as f64).sqrt() * 3.1).collect();
    let mut all: Vec<f64> =
        candidate.iter().flat_map(|c| base.iter().map(move |b| c - b)).collect();
    all.sort_by(f64::total_cmp);
    assert!(all[171] < all[172] && all[172] < all[173], "the fixture has no tie at the rank");
    let at = shift(&candidate, &base);
    assert_eq!(at.upper, all[172]);
    assert!(at.lower <= at.estimate && at.estimate <= at.upper);
}

/// A leg's 16 figures from `at`, a hundredth apart.
fn leg(at: f64) -> Vec<f64> {
    (0..SEEDS).map(|n| at + n as f64 * 0.01).collect()
}

/// A row whose passes read alike: `figures` the base's, the candidate's and
/// a sized plant's with its tax and without.
fn timed(figures: [&[f64]; 4], line: claim::Line) -> claim::TimedJudged {
    let [base, candidate, on, off] = figures;
    passes([[base; 2], [candidate; 2]], Some(claim::Plant::Sized { on, off }), line)
}

fn passes(
    legs: [[&[f64]; 2]; 2],
    plant: Option<claim::Plant>,
    line: claim::Line,
) -> claim::TimedJudged {
    of_a_family(1, legs, plant, line)
}

/// `passes` for a row read with `family` rows as one family.
fn of_a_family(
    family: usize,
    [base, candidate]: [[&[f64]; 2]; 2],
    plant: Option<claim::Plant>,
    line: claim::Line,
) -> claim::TimedJudged {
    claim::judge_timed(&claim::TimedRow {
        base,
        candidate,
        plant,
        time_over: 0.02,
        line,
        family,
        control_rank: claim::control_rank(1),
    })
}

const SAVING: claim::Line = claim::Line::Saving { offset_on_file: 3.0 };

/// A seeded claim's 97 runs: one warm-up, then the whole order twice; the
/// tax in the first pass at the odd seeds and in the second at the even, so
/// each link of the plant runs once with it and once without.
#[test]
fn a_seeded_claim_runs_every_link_twice_and_taxes_the_plant_once() {
    let order = claim::seeded_order(true);
    assert_eq!(order.len(), 97);
    assert_eq!((order[0].slot, order[0].pass), (Slot::Warmup, 0));
    let bare = |at: &claim::Place| (at.leg, at.seed);
    let (first, second): (Vec<_>, Vec<_>) =
        (order[1..49].iter().map(bare).collect(), order[49..].iter().map(bare).collect());
    assert_eq!(first, second);
    assert!(order[1..49].iter().all(|at| at.pass == 1));
    assert!(order[49..].iter().all(|at| at.pass == 2));
    for seed in 1..=SEEDS {
        let taxes: Vec<Option<bool>> = order
            .iter()
            .filter(|at| at.leg == "plant" && at.seed == seed)
            .map(|at| at.tax)
            .collect();
        assert_eq!(taxes, [Some(seed % 2 == 1), Some(seed % 2 == 0)], "seed {seed}");
    }
    assert!(order.iter().all(|at| at.leg == "plant" || at.tax.is_none()));
    assert!(claim::seeded_order(false).iter().all(|at| at.tax.is_none()), "a fixed plant");
}

/// Each line reads its word on both sides of its edge; a guard and a budget
/// that hold their line inside their bounds read `UNRESOLVED`, neither held.
#[test]
fn each_timed_line_reads_its_word() {
    let base = leg(100.0);
    let word = |at: f64, line: claim::Line| {
        let candidate = leg(at);
        timed([&base, &candidate, &leg(at + 10.0), &candidate], line).word
    };
    assert_eq!(word(90.0, SAVING), "MERGED");
    assert_eq!(word(98.0, SAVING), "UNRESOLVED", "a saving under the margin");
    assert_eq!(word(110.0, SAVING), "REJECTED");
    assert_eq!(word(98.0, claim::Line::Size), "MERGED", "two cfgs of one commit take no margin");
    assert_eq!(word(100.0, claim::Line::Guard), "HOLDS");
    assert_eq!(word(101.0, claim::Line::Guard), "REJECTED", "past zero, under δ");
    assert_eq!(word(110.0, claim::Line::Ceiling(9.0)), "LOST");
    assert_eq!(word(110.0, claim::Line::Ceiling(11.0)), "HELD");
    assert_eq!(word(110.0, claim::Line::Ceiling(10.0)), "UNRESOLVED");
    assert_eq!(word(101.0, claim::Line::Delta), "PASS");
    assert_eq!(word(103.0, claim::Line::Delta), "REJECT");
    // A guard its noise hides: the bounds hold zero and δ both.
    let wide: Vec<f64> = (0..SEEDS).map(|n| 90.0 + n as f64 * 1.4).collect();
    let row = timed([&base, &wide, &leg(200.0), &leg(100.0)], claim::Line::Guard);
    assert!(row.shift.lower <= 0.0 && row.shift.upper > row.delta_ns);
    assert_eq!(row.word, "UNRESOLVED");
}

/// Two builds of equal work read apart by their layout: a sized plant is read
/// on against off, so an offset hides no tax and is none; the margin is the
/// larger of this claim's offset and the one on file.
#[test]
fn a_builds_offset_is_no_tax_and_no_saving() {
    let (base, candidate) = (leg(100.0), leg(95.0));
    for offset in [-12.0, 12.0] {
        let (off, on) = (leg(95.0 + offset), leg(100.0 + offset));
        let row = timed([&base, &candidate, &on, &off], SAVING);
        assert!(row.plant_sees, "the tax over an offset of {offset}");
        let read = row.offset.expect("a sized plant's offset").estimate;
        assert!((read - offset).abs() < 1e-6, "{read}");
        assert!((row.margin_ns - 12.0).abs() < 1e-6);
        assert_eq!(row.word, "UNRESOLVED", "5 ns saved under an offset of {offset}");
        let blind = timed([&base, &candidate, &on, &on], SAVING);
        assert!(!blind.plant_sees, "the tax in both passes");
    }
    let on_file = timed([&base, &leg(98.0), &leg(120.0), &leg(98.0)], SAVING);
    assert_eq!((on_file.margin_ns, on_file.word), (3.0, "UNRESOLVED"), "no offset drawn");
}

/// A leg read against itself: a second pass that moved leaves zero out, and
/// one whose links' two runs lie too far apart is past δ though its interval
/// holds zero; either voids every row, on the base and on the candidate alike.
#[test]
fn a_control_that_moved_or_is_wide_voids_the_claim() {
    let (base, slow) = (leg(100.0), leg(101.0));
    let plant = |on, off| Some(claim::Plant::Sized { on, off });
    let (on, off) = (leg(120.0), leg(100.0));
    let steady = passes([[&base; 2], [&base; 2]], plant(&on, &off), SAVING);
    assert!(claim::timed_voids(&[steady], true).is_empty());
    for legs in [[[&base[..], &slow[..]], [&base[..]; 2]], [[&base[..]; 2], [&slow[..], &base[..]]]]
    {
        let row = passes(legs, plant(&on, &off), SAVING);
        assert!(!row.controls.iter().any(|control| control.wide), "1 ns is under δ");
        let voids = claim::timed_voids(&[row], true);
        assert_eq!(voids.iter().map(|at| at.0).collect::<Vec<_>>(), [claim::Void::Control]);
    }
    let spread =
        |step: f64| -> Vec<f64> { (0..SEEDS).map(|n| 100.0 + (n as f64 - 7.5) * step).collect() };
    // The links' own spread is in both passes and voids nothing.
    let links = spread(2.0);
    let row = passes([[&links; 2], [&base; 2]], plant(&on, &off), SAVING);
    assert!(!row.controls[0].moved && row.controls[0].spread_ns == 0.0);
    assert!(claim::timed_voids(&[row], true).is_empty());
    // Every link 3 ns up or down in its second run, on links 30 ns apart.
    let swung = |ns: f64| -> Vec<f64> {
        links.iter().enumerate().map(|(n, at)| at + if n % 2 == 0 { ns } else { -ns }).collect()
    };
    let row = passes([[&links, &swung(3.0)], [&base; 2]], plant(&on, &off), SAVING);
    assert!(!row.controls[0].moved && row.controls[0].wide && !row.controls[1].wide);
    let voids = claim::timed_voids(&[row], true);
    assert_eq!(voids.iter().map(|at| at.0).collect::<Vec<_>>(), [claim::Void::Control]);
    // Either bound past δ is enough: eight links 3 ns up, or eight down, and the rest unmoved. A
    // row of fourteen is wide from six, whose 21 averages are past its 18th and not a row's 36th.
    let first = |up: usize, ns: f64| -> Vec<f64> {
        links.iter().enumerate().map(|(n, at)| at + if n < up { ns } else { 0.0 }).collect()
    };
    let control = |family: usize, second: &[f64]| {
        let row = of_a_family(family, [[&links, second], [&base; 2]], plant(&on, &off), SAVING);
        (row.controls[0].moved, row.controls[0].wide)
    };
    for (family, up, wide) in [(1, 8, true), (1, 7, false), (14, 6, true), (14, 5, false)] {
        for ns in [3.0, -3.0] {
            assert_eq!(control(family, &first(up, ns)), (false, wide), "{family}: {up} at {ns}");
        }
    }
    assert_eq!(claim::control_rank(1), claim::family_lower_rank(4));
}

/// `VOID` before `VACUOUS` before a row's own word; a plant that does not
/// see, sized or fixed, and a turbo read void every row.
#[test]
fn a_blind_plant_and_a_turbo_read_void_every_row() {
    let (base, faster, taxed) = (leg(100.0), leg(90.0), leg(120.0));
    let row = || timed([&base, &faster, &taxed, &faster], SAVING);
    let undone = |plant: &[f64]| {
        let plant = Some(claim::Plant::Undone([plant; 2]));
        passes([[&base; 2], [&faster; 2]], plant, claim::Line::Guard).plant_sees
    };
    assert!(undone(&base) && !undone(&faster));
    let words = |rows: &[claim::TimedJudged], turbo_off, live| {
        let voids = claim::timed_voids(rows, turbo_off);
        (claim::timed_words(rows, &voids, &live), voids.first().map(|at| at.0))
    };
    assert_eq!(words(&[row()], true, Ok(())), (vec!["MERGED"], None));
    let blind = timed([&base, &faster, &faster, &faster], SAVING);
    let plant = Some(claim::Void::Plant);
    assert_eq!(words(&[row(), blind], true, Ok(())), (vec!["VOID"; 2], plant));
    let dead = || Err("a run is VACUOUS".to_string());
    assert_eq!(words(&[row()], true, dead()), (vec!["VACUOUS"], None));
    let turbo = Some(claim::Void::Box);
    assert_eq!(words(&[row()], false, dead()), (vec!["VOID"], turbo));
}

/// S04's budget by its links: `HELD` where the twelfth of 16 is within it,
/// `LOST` where the fifth is past it, else neither; a change is rejected
/// where it takes the median across it, not where its base was past it.
#[test]
fn a_budget_reads_its_links_and_a_change_may_not_cross_it() {
    let at = |ns: f64| -> Vec<f64> { (1..=SEEDS).map(|n| ns + n as f64).collect() };
    let held = |ns: f64| claim::budget_word(claim::Budget::Held(600.0), &at(0.0), &at(ns));
    assert_eq!((held(588.0), held(588.5)), ("HELD", "UNRESOLVED"), "the twelfth");
    assert_eq!((held(595.0), held(595.5)), ("UNRESOLVED", "LOST"), "the fifth");
    let crossed =
        |from: f64, to: f64| claim::budget_word(claim::Budget::Crossed(600.0), &at(from), &at(to));
    assert_eq!(crossed(580.0, 595.0), "REJECTED");
    assert_eq!((crossed(580.0, 590.0), crossed(595.0, 640.0)), ("HOLDS", "HOLDS"));
}

/// The claim's word: what cannot be shown is neither merged nor held.
#[test]
fn a_claims_word_is_its_worst_rows() {
    let word = claim::claim_word;
    assert_eq!(word(&["MERGED", "HOLDS"]), "MERGED");
    assert_eq!(word(&["MERGED", "UNRESOLVED"]), "UNRESOLVED");
    assert_eq!(word(&["HELD", "UNRESOLVED"]), "UNRESOLVED");
    assert_eq!(word(&["UNRESOLVED", "REJECTED", "MERGED"]), "REJECTED");
    assert_eq!((word(&["HELD", "HELD"]), word(&["HELD", "LOST"])), ("HELD", "LOST"));
    assert_eq!((word(&["HOLDS"]), word(&["PASS"])), ("HOLDS", "PASS"));
    assert_eq!(word(&["LOST", "VOID"]), "VOID");
}

/// Falsifier 18 reports (r) and judges (e) and (p): an (r) past row 2's
/// line reads `REPORTED`, never `REJECT`, and the claim's word is (e)'s and
/// (p)'s alone; the same figures on a judged row reject.
#[test]
fn a_removal_past_the_line_is_reported_and_the_claim_reads_e_and_p() {
    use claim::{CapFigures, CapPart, cap_word, f18_word};
    let pass = CapFigures {
        t_add: 1.0e6,
        t_apply: 3.0e6,
        aa_difference: 1.0e4,
        count_over_half_apply: false,
        counted_over_4x_draw: false,
        steady: true,
        vacuous: false,
    };
    let past = CapFigures { t_add: 9.0e6, ..pass };
    assert_eq!(cap_word(&pass, CapPart::Judged), "PASS");
    assert_eq!(cap_word(&past, CapPart::Judged), "REJECT");
    assert_eq!(cap_word(&past, CapPart::Reported), "REPORTED");
    // (r)'s liveness and spread are still read: a report that measured
    // nothing says so.
    assert_eq!(cap_word(&CapFigures { vacuous: true, ..past }, CapPart::Reported), "VACUOUS");
    assert_eq!(cap_word(&CapFigures { steady: false, ..past }, CapPart::Reported), "VOID");
    // Falsifier 18's two lines, each its own red on a judged row and read
    // on no reported one.
    for line in [
        CapFigures { count_over_half_apply: true, ..pass },
        CapFigures { counted_over_4x_draw: true, ..pass },
    ] {
        assert_eq!(cap_word(&line, CapPart::Judged), "REJECT");
        assert_eq!(cap_word(&line, CapPart::Reported), "REPORTED");
    }
    // (r)'s liveness is falsifier 18's (no bracket counted): its `VACUOUS`
    // is the claim's; its spread and line are its own.
    let judged = (CapPart::Judged, cap_word(&pass, CapPart::Judged));
    for (removal, claim) in
        [("REPORTED", "PASS"), ("VACUOUS", "VACUOUS"), ("VOID", "PASS"), ("REJECT", "PASS")]
    {
        let rows = [judged, judged, judged, (CapPart::Reported, removal), judged];
        assert_eq!(f18_word(&rows), claim, "(r) reads {removal}");
    }
    let rejected = (CapPart::Judged, cap_word(&past, CapPart::Judged));
    assert_eq!(f18_word(&[judged, rejected, (CapPart::Reported, "REPORTED")]), "REJECT");
    assert_eq!(f18_word(&[(CapPart::Judged, "VOID"), rejected]), "VOID");
}

/// The shift read link by link: a box slower by 3 ns between the passes reads
/// 3 on links 30 ns apart, where 16 against 16 reads those 30 too; its bounds
/// are the 36th of the 136 averages from each end.
#[test]
fn a_paired_shift_drops_the_links_own_spread() {
    let links: Vec<f64> = (0..SEEDS).map(|n| 100.0 + n as f64 * 2.0).collect();
    let slower: Vec<f64> = links.iter().map(|at| at + 3.0).collect();
    let rank = claim::paired_lower_rank(1);
    let paired = claim::paired_shift_at(&slower, &links, rank);
    assert_eq!((paired.lower, paired.estimate, paired.upper), (3.0, 3.0, 3.0));
    assert!(claim::shift(&slower, &links).lower < 0.0);
    // `up` links 4 ns slower: up (up + 1) / 2 averages of two of them read 4.
    let apart = |up: usize, ns: f64| {
        let second: Vec<f64> =
            links.iter().enumerate().map(|(n, at)| at + if n < up { ns } else { 0.0 }).collect();
        claim::paired_shift_at(&second, &links, rank)
    };
    assert_eq!((apart(7, 4.0).upper, apart(8, 4.0).upper), (2.0, 4.0), "28 averages and 36");
    assert_eq!((apart(7, -4.0).lower, apart(8, -4.0).lower), (-2.0, -4.0));
    assert_eq!(apart(8, 4.0).lower, 0.0);
}

#[test]
fn a_familys_rank_keeps_its_chance_of_a_move_within_five_percent() {
    // The exact null at 16 and 16: P(U ≤ 83) = 0.0469 for one row;
    // P(U ≤ 63) = 0.0068, seven times 4.75 %; P(U ≤ 57) = 0.0033, fourteen
    // times 4.62 %, where P(U ≤ 58) = 0.0037 would be 5.24 %.
    assert_eq!(claim::family_lower_rank(1), claim::SHIFT_LOWER_RANK);
    assert_eq!(claim::family_lower_rank(7), 64);
    assert_eq!(claim::family_lower_rank(14), 58);
    // The signed rank of 16: P(W ≤ 35) = 0.0467 and P(W ≤ 36) = 0.0523 for one
    // row; P(W ≤ 17) = 0.0031, fourteen times 4.4 %, and P(W ≤ 18) = 0.0038.
    assert_eq!(claim::paired_lower_rank(1), 36);
    assert_eq!(claim::paired_lower_rank(14), 18);
    assert_eq!(claim::paired_lower_rank(4), 26);
}

/// The side rows' words, each size on two schemes, `UNRESOLVED` but where
/// `set` names `(size, scheme, word)`.
fn side_words(set: &[(u32, usize, &'static str)]) -> Vec<(u32, &'static str)> {
    let word = |size: u32, scheme: usize| {
        let named = set.iter().find(|(at, of, _)| (*at, *of) == (size, scheme));
        named.map_or("UNRESOLVED", |(_, _, word)| *word)
    };
    let sizes = [1, 2, 3, 4, 5, 6, 8];
    (0..2).flat_map(|scheme| sizes.map(|size| (size, word(size, scheme)))).collect()
}

#[test]
fn the_size_moves_by_its_rule_over_both_schemes() {
    use claim::{Size, size_by_rule};
    let at = |set: &[(u32, usize, &'static str)], now| size_by_rule(&side_words(set), now);
    assert_eq!(at(&[], 2), Size::Stays(2));
    // Size 1 is the control: its win lowers nothing.
    assert_eq!(at(&[(1, 0, "MERGED")], 2), Size::Stays(2));
    // A loss on either scheme at or past the size raises it past the last.
    assert_eq!(at(&[(2, 1, "REJECTED")], 2), Size::Raised(3));
    assert_eq!(at(&[(2, 0, "REJECTED"), (4, 1, "REJECTED")], 2), Size::Raised(5));
    assert_eq!(at(&[(8, 0, "REJECTED")], 2), Size::PastLast(8));
    assert_eq!(Size::PastLast(8).word(), "past_8");
    // A win under the size lowers it where no scheme loses there.
    assert_eq!(at(&[(3, 0, "MERGED")], 4), Size::Lowered(3));
    assert_eq!(at(&[(3, 0, "MERGED"), (3, 1, "REJECTED")], 4), Size::Stays(4));
    // A loss under the size moves nothing.
    assert_eq!(at(&[(2, 1, "REJECTED")], 4), Size::Stays(4));
    assert!(!Size::Stays(2).moved());
    assert!(Size::Raised(3).moved() && Size::Lowered(3).moved());
}
