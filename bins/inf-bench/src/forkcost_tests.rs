//! The judgement on hand-made legs: each check decides in its order, each
//! verdict carries its exit code, and the liveness clause reads a dead lane
//! as `VACUOUS` whatever the reply.

use super::*;

/// Legs of every row: two replicates, so each arm's four rates in leg
/// order, with replies and the generator well inside their bars.
fn legs(base: [f64; 4], candidate: [f64; 4]) -> Vec<Leg> {
    let mut legs = Vec::new();
    for row in 0..ROWS.len() {
        for (arm, rates) in [(Arm::Base, base), (Arm::Candidate, candidate)] {
            for (index, rate) in rates.into_iter().enumerate() {
                legs.push(Leg {
                    row,
                    arm,
                    replicate: index / 2,
                    replies: 1_000_000,
                    replies_per_s: rate,
                    generator_cores: 1.0,
                    generator_cpus: 8,
                });
            }
        }
    }
    legs
}

fn verdict(legs: &[Leg]) -> Outcome {
    judge(legs, &summarize(legs))
}

const FLAT: [f64; 4] = [1000.0, 1000.0, 1000.0, 1000.0];

#[test]
fn each_verdict_has_its_one_exit_code() {
    let codes = [
        (Outcome::Admitted(String::new()), 0),
        (Outcome::Pass(String::new()), 0),
        (Outcome::Reject(String::new()), 1),
        (Outcome::Vacuous(String::new()), 1),
        (Outcome::Void(String::new()), 2),
        (Outcome::NoVerdict(String::new()), 2),
        (Outcome::Withheld(String::new()), 2),
    ];
    for (verdict, code) in codes {
        assert_eq!(verdict.exit_code(), code, "{}", verdict.line());
    }
    assert!(Outcome::Vacuous("x".into()).line().starts_with("FORK-COST-VACUOUS: "));
    assert!(Outcome::Void("x".into()).line().starts_with("FORK-COST-VOID: "));
}

/// The same binary against itself reads within; each row's reading is 0.
#[test]
fn equal_arms_pass() {
    let legs = legs(FLAT, FLAT);
    let summaries = summarize(&legs);
    assert_eq!(summaries.len(), ROWS.len());
    for summary in &summaries {
        assert_eq!(summary.reading_percent(), 0.0);
        assert_eq!(summary.threshold_percent(), resolution_percent());
    }
    assert!(matches!(verdict(&legs), Outcome::Pass(_)), "{:?}", verdict(&legs));
}

/// A 1 % regression with quiet arms is outside the 0.5 % resolution; a
/// 0.4 % one is under it, so it reads as none.
#[test]
fn a_regression_outside_the_resolution_rejects_and_one_under_it_passes() {
    let slower = [990.0, 990.0, 990.0, 990.0];
    let reject = verdict(&legs(FLAT, slower));
    assert!(matches!(&reject, Outcome::Reject(why) if why.contains("-1.00 %")), "{reject:?}");
    let barely = [996.0, 996.0, 996.0, 996.0];
    assert!(matches!(verdict(&legs(FLAT, barely)), Outcome::Pass(_)));
}

/// A regression inside an arm's own spread is no regression: the base's
/// legs spread 1.5 %, so a 1 % lower candidate median counts as none, and
/// a 2 % lower one rejects.
#[test]
fn a_regression_counts_only_outside_both_spreads() {
    let spread_base = [1000.0, 1015.0, 1000.0, 1000.0];
    let inside = verdict(&legs(spread_base, [990.0, 990.0, 990.0, 990.0]));
    assert!(matches!(inside, Outcome::Pass(_)), "{inside:?}");
    let outside = verdict(&legs(spread_base, [980.0, 980.0, 980.0, 980.0]));
    assert!(matches!(outside, Outcome::Reject(_)), "{outside:?}");
}

/// A faster candidate outside the threshold passes, disclosed.
#[test]
fn a_faster_candidate_passes_as_a_finding() {
    let faster = verdict(&legs(FLAT, [1020.0, 1020.0, 1020.0, 1020.0]));
    assert!(matches!(&faster, Outcome::Pass(why) if why.contains("a finding")), "{faster:?}");
}

/// An A/A spread over 2 % on either arm voids the run, even where the
/// reading would reject.
#[test]
fn an_arm_spread_over_the_budget_voids_before_the_reading() {
    let noisy = [1000.0, 1030.0, 1000.0, 1000.0];
    let void = verdict(&legs(FLAT, noisy));
    assert!(matches!(&void, Outcome::Void(why) if why.contains("candidate arm")), "{void:?}");
    let void = verdict(&legs(noisy, [900.0, 900.0, 900.0, 900.0]));
    assert!(matches!(&void, Outcome::Void(why) if why.contains("base arm")), "{void:?}");
}

/// The generator decides before every reading: a saturated generator's
/// rate is its own, not the node's.
#[test]
fn a_saturated_generator_voids_first() {
    let mut legs = legs(FLAT, [900.0, 900.0, 900.0, 900.0]);
    legs[3].generator_cores = 4.5;
    let void = verdict(&legs);
    assert!(matches!(&void, Outcome::Void(why) if why.contains("generator")), "{void:?}");
    legs[3].generator_cores = 4.0;
    assert!(matches!(verdict(&legs), Outcome::Reject(_)));
}

/// A leg of fewer than 200 replies cannot resolve 0.5 %.
#[test]
fn a_leg_below_the_resolution_count_voids() {
    let mut legs = legs(FLAT, FLAT);
    legs[0].replies = RESOLUTION_REPLIES - 1;
    let void = verdict(&legs);
    assert!(matches!(&void, Outcome::Void(why) if why.contains("cannot resolve")), "{void:?}");
    legs[0].replies = RESOLUTION_REPLIES;
    assert!(matches!(verdict(&legs), Outcome::Pass(_)));
}

/// A row with no leg on one arm is no reading, never a pass.
#[test]
fn a_row_missing_an_arm_is_no_verdict() {
    let legs: Vec<Leg> = legs(FLAT, FLAT)
        .into_iter()
        .filter(|leg| !(leg.row == 1 && leg.arm == Arm::Base))
        .collect();
    assert!(matches!(verdict(&legs), Outcome::NoVerdict(_)));
}

/// An even count's median is the mean of its middle two; the spread is
/// the range over it.
#[test]
fn an_arms_median_and_spread() {
    let mut legs = legs([1000.0, 1010.0, 990.0, 1004.0], FLAT);
    legs.retain(|leg| leg.row == 0);
    let base = arm_summary(&legs, 0, Arm::Base).expect("four legs");
    assert_eq!(base.legs, 4);
    assert_eq!(base.median, 1002.0);
    assert!((base.spread_percent - 20.0 * 100.0 / 1002.0).abs() < 1e-9);
}

/// Every replicate runs each arm twice on a row, the first arm alternating.
#[test]
fn each_replicate_runs_each_arm_twice_and_alternates_the_first() {
    for order in [EVEN_ORDER, ODD_ORDER] {
        for arm in [Arm::Base, Arm::Candidate] {
            assert_eq!(order.iter().filter(|a| **a == arm).count(), 2);
        }
    }
    assert_ne!(EVEN_ORDER[0], ODD_ORDER[0]);
}

const SUMS_ZERO: CellSums = CellSums { resolved: Some(0), handlers: Some(0) };
const CONTROL: &[u8] = b"BENCH_FIXTURE";

/// The liveness clause reads the counter's rise, never the reply: a dead
/// lane is `VACUOUS` though the reply names the command, and a build
/// before the table, which prints no counter, is `VACUOUS` too.
#[test]
fn the_liveness_clause_reads_the_counters_rise() {
    let control = vec![CONTROL.to_vec()];
    let reply = b"-ERR 'bench_fixture' is not served by this build\r\n";
    let live = CellSums { resolved: Some(1), handlers: Some(1) };
    let line = liveness(&control, reply, SUMS_ZERO, live).expect("live");
    assert!(line.contains("by 1 over"), "{line}");
    let dead = liveness(&control, reply, SUMS_ZERO, SUMS_ZERO);
    assert!(matches!(&dead, Err(Outcome::Vacuous(why)) if why.contains("no command")), "{dead:?}");
    let absent = CellSums { resolved: None, handlers: None };
    let before_table = liveness(&control, b"-ERR unknown command\r\n", absent, absent);
    assert!(matches!(before_table, Err(Outcome::Vacuous(_))));
}

#[test]
fn a_quoted_reply_is_bounded_and_printable() {
    assert_eq!(quote(b"+OK\r\n"), "`+OK..`");
    let long = vec![b'x'; QUOTE_BYTES_MAX + 1];
    assert!(quote(&long).ends_with("…`"));
}
