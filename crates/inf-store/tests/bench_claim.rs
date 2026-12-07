#![allow(clippy::disallowed_methods, reason = "the benches' combiner reads its runs' files")]
//! The falsifier benches' combiner (`benches/index_sweep/claim.rs`): a claim
//! is the candidate's A/A, then base and candidate alternated, three each,
//! every run on the first run's counts and CPUs. Any other set of runs is
//! refused, so no verdict is printed over it.

#[allow(dead_code, reason = "the readers the benches call and these tests do not")]
#[path = "../benches/index_sweep/claim.rs"]
mod claim;

use claim::{Claim, Run, aa};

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
