//! The judgement on hand-made legs: each check decides in its order, each
//! verdict carries its exit code, the two readings judge apart, the
//! placement refuses a node on the generator's CPUs, and the liveness
//! clause reads a dead lane as `VACUOUS` whatever the reply.

use super::*;

/// Legs of every row: two replicates, so each arm's four rates in leg
/// order, with replies and the generator well inside their bars.
fn legs(base: [f64; 4], fixture: [f64; 4], plain: [f64; 4]) -> Vec<Leg> {
    let mut legs = Vec::new();
    for row in 0..ROWS.len() {
        for (arm, rates) in [(Arm::Base, base), (Arm::Fixture, fixture), (Arm::Plain, plain)] {
            for (index, rate) in rates.into_iter().enumerate() {
                legs.push(Leg {
                    row,
                    arm,
                    replicate: index / 2,
                    replies: 1_000_000,
                    replies_per_s: rate,
                    nil_replies: 0,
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

/// `fork`'s and `shipped`'s regressions, in that order.
fn regressions(outcome: &Outcome) -> Vec<bool> {
    match outcome {
        Outcome::Read(readings) => readings.iter().map(|reading| reading.regressed).collect(),
        other => panic!("no reading: {other:?}"),
    }
}

const FLAT: [f64; 4] = [1000.0, 1000.0, 1000.0, 1000.0];
const SLOWER: [f64; 4] = [990.0, 990.0, 990.0, 990.0];

fn pass(why: &str) -> Reading {
    Reading { regressed: false, why: why.into() }
}

fn reject(why: &str) -> Reading {
    Reading { regressed: true, why: why.into() }
}

#[test]
fn each_verdict_has_its_one_exit_code() {
    let codes = [
        (Outcome::Admitted(String::new()), 0),
        (Outcome::Live(String::new()), 0),
        (Outcome::Read(vec![pass("f"), pass("s")]), 0),
        (Outcome::Read(vec![pass("f"), reject("s")]), 1),
        (Outcome::Read(vec![reject("f"), pass("s")]), 1),
        (Outcome::Vacuous(String::new()), 1),
        (Outcome::Void(String::new()), 2),
        (Outcome::NoVerdict(String::new()), 2),
        (Outcome::Withheld(String::new()), 2),
    ];
    for (verdict, code) in codes {
        assert_eq!(verdict.exit_code(), code, "{:?}", verdict.lines());
    }
    let lines = Outcome::Read(vec![pass("f"), reject("s")]).lines();
    assert_eq!(lines, ["FORK-COST-PASS: f", "FORK-COST-REJECT: s"]);
    assert_eq!(Outcome::Live("x".into()).lines(), ["FORK-COST-LIVE: x"]);
    assert_eq!(Outcome::Vacuous("x".into()).lines(), ["FORK-COST-VACUOUS: x"]);
    assert_eq!(Outcome::Void("x".into()).lines(), ["FORK-COST-VOID: x"]);
}

/// The same binary three times reads within on both lines; a PASS names
/// the regression it rules out, not a resolution it never measured.
#[test]
fn equal_arms_pass_on_both_lines() {
    let legs = legs(FLAT, FLAT, FLAT);
    let summaries = summarize(&legs);
    assert_eq!(summaries.len(), ROWS.len());
    for summary in &summaries {
        for comparison in COMPARISONS {
            assert_eq!(summary.reading_percent(comparison), 0.0);
            assert_eq!(summary.threshold_percent(comparison), RESOLUTION_PERCENT);
        }
    }
    let lines = verdict(&legs).lines();
    assert_eq!(lines.len(), 2, "{lines:?}");
    assert!(lines[0].starts_with("FORK-COST-PASS: fork (fixture over BASE"), "{lines:?}");
    assert!(lines[1].starts_with("FORK-COST-PASS: shipped (plain over BASE"), "{lines:?}");
    for line in &lines {
        assert!(line.contains("pipelined +0.00 %, no regression beyond 0.50 %"), "{line}");
    }
}

/// Each reading judges its own candidate: a slower fixture build rejects
/// `fork` alone, a slower plain build `shipped` alone, and either exits 1.
#[test]
fn each_reading_judges_its_own_candidate() {
    let fork = verdict(&legs(FLAT, SLOWER, FLAT));
    assert_eq!(regressions(&fork), [true, false], "{:?}", fork.lines());
    assert!(fork.lines()[0].contains("-1.00 %, a regression beyond 0.50 %"), "{:?}", fork.lines());
    assert_eq!(fork.exit_code(), 1);
    let shipped = verdict(&legs(FLAT, FLAT, SLOWER));
    assert_eq!(regressions(&shipped), [false, true], "{:?}", shipped.lines());
    assert_eq!(shipped.exit_code(), 1);
}

/// A 0.4 % regression with quiet arms is under the 0.5 % resolution, so it
/// reads as none.
#[test]
fn a_regression_under_the_resolution_passes() {
    let barely = [996.0, 996.0, 996.0, 996.0];
    let outcome = verdict(&legs(FLAT, barely, barely));
    assert_eq!(regressions(&outcome), [false, false], "{:?}", outcome.lines());
}

/// A regression inside an arm's own spread is no regression: the base's
/// legs spread 1.5 %, so a 1 % lower median counts as none, and a 2 % lower
/// one rejects.
#[test]
fn a_regression_counts_only_beyond_both_spreads() {
    let spread_base = [1000.0, 1015.0, 1000.0, 1000.0];
    let inside = verdict(&legs(spread_base, SLOWER, FLAT));
    assert_eq!(regressions(&inside), [false, false], "{:?}", inside.lines());
    let lower = [980.0, 980.0, 980.0, 980.0];
    let outside = verdict(&legs(spread_base, lower, FLAT));
    assert_eq!(regressions(&outside), [true, false], "{:?}", outside.lines());
}

/// A faster candidate beyond the threshold passes, disclosed.
#[test]
fn a_faster_candidate_passes_as_a_finding() {
    let faster = verdict(&legs(FLAT, [1020.0, 1020.0, 1020.0, 1020.0], FLAT));
    assert_eq!(regressions(&faster), [false, false]);
    assert!(faster.lines()[0].contains("a finding"), "{:?}", faster.lines());
    assert!(!faster.lines()[1].contains("a finding"), "{:?}", faster.lines());
}

/// An A/A spread over 2 % on any arm voids the run, even where a reading
/// would reject.
#[test]
fn an_arm_spread_over_the_budget_voids_before_the_reading() {
    let noisy = [1000.0, 1030.0, 1000.0, 1000.0];
    let void = verdict(&legs(FLAT, noisy, FLAT));
    assert!(matches!(&void, Outcome::Void(why) if why.contains("fixture arm")), "{void:?}");
    let void = verdict(&legs(FLAT, FLAT, noisy));
    assert!(matches!(&void, Outcome::Void(why) if why.contains("plain arm")), "{void:?}");
    let slow = [900.0, 900.0, 900.0, 900.0];
    let void = verdict(&legs(noisy, slow, slow));
    assert!(matches!(&void, Outcome::Void(why) if why.contains("BASE arm")), "{void:?}");
}

/// The generator decides before every reading: a saturated generator's
/// rate is its own, not the node's.
#[test]
fn a_saturated_generator_voids_first() {
    let mut legs = legs(FLAT, [900.0, 900.0, 900.0, 900.0], FLAT);
    legs[3].generator_cores = 4.5;
    let void = verdict(&legs);
    assert!(matches!(&void, Outcome::Void(why) if why.contains("generator")), "{void:?}");
    legs[3].generator_cores = 4.0;
    assert_eq!(regressions(&verdict(&legs)), [true, false]);
}

/// A leg under the 200-reply count floor cannot resolve 0.5 %.
#[test]
fn a_leg_under_the_count_floor_voids() {
    let mut legs = legs(FLAT, FLAT, FLAT);
    legs[0].replies = COUNT_FLOOR_REPLIES - 1;
    let void = verdict(&legs);
    assert!(matches!(&void, Outcome::Void(why) if why.contains("count floor")), "{void:?}");
    legs[0].replies = COUNT_FLOOR_REPLIES;
    assert_eq!(regressions(&verdict(&legs)), [false, false]);
}

/// A row with no leg on one arm is no reading, never a pass.
#[test]
fn a_row_missing_an_arm_is_no_verdict() {
    let legs: Vec<Leg> = legs(FLAT, FLAT, FLAT)
        .into_iter()
        .filter(|leg| !(leg.row == 1 && leg.arm == Arm::Plain))
        .collect();
    assert!(matches!(verdict(&legs), Outcome::NoVerdict(_)));
}

/// An even count's median is the mean of its middle two; the spread is
/// the range over it.
#[test]
fn an_arms_median_and_spread() {
    let mut legs = legs([1000.0, 1010.0, 990.0, 1004.0], FLAT, FLAT);
    legs.retain(|leg| leg.row == 0);
    let base = arm_summary(&legs, 0, Arm::Base).expect("four legs");
    assert_eq!(base.legs, 4);
    assert_eq!(base.median, 1002.0);
    assert!((base.spread_percent - 20.0 * 100.0 / 1002.0).abs() < 1e-9);
}

/// Every replicate runs each arm twice on a row at one mean position, so a
/// linear drift falls on every arm alike; the first arm rotates.
#[test]
fn each_replicate_runs_each_arm_twice_at_one_mean_position() {
    let firsts: Vec<Arm> = (0..ARMS.len()).map(|replicate| leg_order(replicate)[0]).collect();
    assert_eq!(firsts, ARMS);
    for replicate in 0..2 * ARMS.len() {
        let order = leg_order(replicate);
        for arm in ARMS {
            let at: Vec<usize> = (0..order.len()).filter(|&leg| order[leg] == arm).collect();
            assert_eq!(at.len(), 2, "{order:?}");
            assert_eq!(at[0] + at[1], order.len() - 1, "{order:?}");
        }
    }
}

/// The base prints `BASE` on its leg and row lines.
#[test]
fn the_base_prints_base() {
    let legs = legs(FLAT, FLAT, FLAT);
    let line = leg_line(&legs[0]);
    assert!(line.starts_with("leg r0 pipelined BASE: "), "{line}");
    let row = summarize(&legs)[0].line();
    assert!(row.starts_with("row pipelined: BASE 1000 replies/s"), "{row}");
}

const SUMS_ZERO: CellSums = CellSums { resolved: Some(0), handlers: Some(0) };
const CONTROL: &[u8] = b"BENCH_FIXTURE";

/// The liveness clause reads the counter's rise, never the reply: a dead
/// lane is `VACUOUS` though the reply names the command, and a build
/// before the table, which prints no counter, is `VACUOUS` too. A live
/// lane's line reads `LIVE`.
#[test]
fn the_liveness_clause_reads_the_counters_rise() {
    let control = vec![CONTROL.to_vec()];
    let reply = b"-ERR 'bench_fixture' is not served by this build\r\n";
    let live = CellSums { resolved: Some(1), handlers: Some(1) };
    let line = liveness(&control, reply, SUMS_ZERO, live).expect("live");
    assert!(line.contains("by 1 over"), "{line}");
    assert_eq!(Outcome::Live(line).lines()[0].split(' ').next(), Some("FORK-COST-LIVE:"));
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

/// A run's arguments: this test binary stands for every build.
fn flags(extra: &[&str]) -> Flags {
    let me = std::env::current_exe().expect("the test binary").display().to_string();
    let mut args: Vec<String> = ["--base", &me, "--candidate", &me, "--plain", &me]
        .iter()
        .map(|arg| (*arg).to_string())
        .collect();
    args.extend(extra.iter().map(|arg| (*arg).to_string()));
    Flags::parse(&args, FLAGS.0, FLAGS.1).expect("known flags")
}

const GENERATOR: [usize; 4] = [12, 13, 14, 15];

/// An unpinned node inherits the generator's mask, so a verdict refuses
/// it; `--liveness-only` reads no throughput and admits it.
#[test]
fn a_verdict_needs_pin_start() {
    let why = parse(&flags(&[]), &GENERATOR).err().expect("refused");
    assert!(why.contains("a verdict needs --pin-start"), "{why}");
    assert!(parse(&flags(&["--liveness-only"]), &GENERATOR).is_ok());
    let pinned = parse(&flags(&["--pin-start", "4"]), &GENERATOR).expect("apart");
    assert_eq!(pinned.load.as_ref().expect("a verdict's arms").cell_cpus, [4, 6, 8, 10]);
    assert_eq!(pinned.server_extra(), ["--pin-start", "4", "--pin-stride", "2"]);
}

/// A cell CPU inside the generator's mask is refused, at any cell.
#[test]
fn a_cell_cpu_inside_the_generators_mask_is_refused() {
    let why = parse(&flags(&["--pin-start", "8"]), &GENERATOR).err().expect("refused");
    assert!(why.contains("cell CPU 12 (cells on 8,10,12,14)"), "{why}");
    assert!(why.contains("affinity mask (12-15)"), "{why}");
    let stride = parse(&flags(&["--pin-start", "11", "--pin-stride", "4"]), &GENERATOR);
    assert!(stride.is_err(), "the last cell, 23, is apart but 15 is not");
    assert!(placement(Some((0, 1)), 12, &GENERATOR).is_ok());
    assert!(placement(Some((0, 1)), 13, &GENERATOR).is_err());
}

#[test]
fn a_cpu_list_parses_and_prints() {
    assert_eq!(parse_cpu_list("0-3,8,10-11").expect("a list"), [0, 1, 2, 3, 8, 10, 11]);
    assert!(parse_cpu_list("3-1").is_err());
    assert!(parse_cpu_list("").is_err());
    assert_eq!(cpu_list(&[0, 1, 2, 3, 8, 10, 11]), "0-3,8,10,11");
    assert_eq!(cpu_list(&[4, 6, 8, 10]), "4,6,8,10");
}

/// A session line's digest is `sha256sum`'s first word, 64 hex digits.
#[test]
fn a_build_is_named_by_its_sha256() {
    let digest = "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad";
    assert_eq!(sha256_digest(&format!("{digest}  /x/infinityd\n")).as_deref(), Some(digest));
    assert_eq!(sha256_digest("sha256sum: /x: No such file\n"), None);
    assert_eq!(sha256_digest(""), None);
}

/// Under a failed env-check every verdict line says so, not the session
/// line alone; a line that is no verdict is left as it is.
#[test]
fn every_verdict_line_under_unsafe_env_is_not_citable() {
    let outcomes = [
        Outcome::Read(vec![pass("f"), reject("s")]),
        Outcome::Live("x".into()),
        Outcome::Vacuous("x".into()),
        Outcome::Void("x".into()),
    ];
    for outcome in outcomes {
        for line in outcome.not_citable().lines() {
            assert!(line.starts_with("FORK-COST-") && line.contains("not citable"), "{line}");
        }
    }
    let no_verdict = Outcome::NoVerdict("x".into());
    assert_eq!(no_verdict.clone().not_citable(), no_verdict);
}
