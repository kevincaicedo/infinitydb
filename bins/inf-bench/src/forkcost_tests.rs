//! The judgement on hand-made legs: each check decides in its order, each
//! verdict carries its exit code, the two readings judge apart, the
//! placement refuses a node on the generator's CPUs, and the liveness
//! clause reads a dead lane as `VACUOUS` whatever the reply.

use std::collections::BTreeSet;

use super::*;

/// A leg at `at` reading `rate`, balanced, with replies and the generator
/// well inside their bars.
fn leg(at: LegAt, rate: f64) -> Leg {
    Leg {
        at,
        replies: 1_000_000,
        replies_per_s: rate,
        nil_replies: 0,
        generator_cores: 1.0,
        generator_cpus: 8,
        split: even(at.row),
    }
}

/// Legs of every row: two replicates, so each arm's four rates in leg
/// order.
fn legs(base: [f64; 4], fixture: [f64; 4], plain: [f64; 4]) -> Vec<Leg> {
    let mut legs = Vec::new();
    for row in 0..ROWS.len() {
        for (arm, rates) in [(Arm::Base, base), (Arm::Fixture, fixture), (Arm::Plain, plain)] {
            for (at, rate) in rates.into_iter().enumerate() {
                let at = LegAt { index: legs.len(), replicate: at / 2, row, arm };
                legs.push(leg(at, rate));
            }
        }
    }
    legs
}

/// A row's connections balanced over two cells.
fn even(row: usize) -> Split {
    let half = ROWS[row].connections / 2;
    Split::new(vec![half, half]).expect("two cells")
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

/// A leg whose cells hold other than their shares voids the run before
/// the generator, its own bar or any reading: the split, not the build,
/// decides it. Balanced again, the legs read.
#[test]
fn an_uneven_split_voids_before_the_generator() {
    let mut legs = legs(FLAT, FLAT, FLAT);
    legs[5].split = Split::new(vec![24, 40]).expect("two cells");
    legs[0].generator_cores = 7.0;
    let void = verdict(&legs);
    let expected = "leg 5 r0 pipelined fixture: its connections split 24/40 over the cells, \
                    cell 0 holds 24 connections, its share is 32";
    assert!(matches!(&void, Outcome::Void(why) if why.starts_with(expected)), "{void:?}");
    let line = leg_line(&legs[5]);
    assert!(line.ends_with("split 24/40 VOID: cell 0 holds 24 connections, its share is 32"));
    legs[5].split = Split::new(vec![33, 31]).expect("two cells");
    assert!(matches!(verdict(&legs), Outcome::Void(why) if why.contains("split 33/31")));
    legs[5].split = even(legs[5].at.row);
    assert!(leg_line(&legs[5]).ends_with("split 32/32 even"));
    let void = verdict(&legs);
    assert!(matches!(&void, Outcome::Void(why) if why.contains("generator")), "{void:?}");
    legs[0].generator_cores = 1.0;
    assert_eq!(regressions(&verdict(&legs)), [false, false]);
}

/// Every leg's split is judged, whatever its row, arm or replicate: on a run
/// of three replicates in the run's order, a split one connection off its
/// shares, then one short of its row's connections, then one over, planted
/// on each leg in turn, voids the run naming that leg, whose name no other
/// leg carries.
#[test]
fn every_legs_split_is_judged() {
    let run = in_run_order(3, |_| 1000.0);
    assert_eq!(regressions(&verdict(&run)), [false, false]);
    let names: BTreeSet<String> = run.iter().map(|leg| leg.at.name()).collect();
    assert_eq!(names.len(), run.len(), "{names:?}");
    for planted in 0..run.len() {
        let half = ROWS[run[planted].at.row].connections / 2;
        for (held, fault) in [
            ([half + 1, half - 1], "its share is"),
            ([half / 2, half / 2], "its row asks"),
            ([half + 1, half + 1], "its row asks"),
        ] {
            let mut legs = run.clone();
            legs[planted].split = Split::new(held.to_vec()).expect("two cells");
            let named = format!("{}: ", legs[planted].at.name());
            let void = verdict(&legs);
            let names_it = |why: &str| why.starts_with(&named) && why.contains(fault);
            assert!(
                matches!(&void, Outcome::Void(why) if names_it(why)),
                "planted on {named}{held:?}: {void:?}"
            );
        }
    }
}

/// A leg whose cells hold fewer connections than its row asks voids the run
/// though each cell holds its share of what they hold: 16/16 is even of 32,
/// and short of the pipelined row's 64.
#[test]
fn a_short_split_voids() {
    let mut legs = legs(FLAT, FLAT, FLAT);
    legs[0].split = Split::new(vec![16, 16]).expect("two cells");
    assert_eq!(legs[0].split.uneven(), None, "even of what the cells hold");
    let void = verdict(&legs);
    let expected = "leg 0 r0 pipelined BASE: its cells hold 32 connections (16/16), its row asks \
                    64: the leg ran another load than its row's";
    assert!(matches!(&void, Outcome::Void(why) if why == expected), "{void:?}");
}

/// The placement's planted red: under `--no-balance` a node that skews the
/// connections reads `VOID`; the same node balanced reads. The node is
/// scripted, every fourth connect on cell 1, so the draw is the test's.
#[test]
fn no_balance_is_the_placements_planted_red() {
    let generator = [0, 1, 2, 3];
    let parsed = |extra: &[&str]| {
        let options = parse(&flags(extra), &generator, &one_thread).expect("admitted");
        options.load.expect("a verdict's arms").split
    };
    let balanced = parsed(&["--cells", "2", "--pin-start", "4"]);
    let observed = parsed(&["--cells", "2", "--pin-start", "4", "--no-balance"]);
    assert_eq!(balanced.placement, Placement::Balance);
    assert_eq!(observed.placement, Placement::Observe);
    let skewed = |index: usize| usize::from(index.is_multiple_of(4));
    let leg_on = |split: CellSplit| {
        let node = crate::load::split::scripted_node(2, skewed);
        let connections = ROWS[0].connections;
        let placed = crate::load::split::connect_split("127.0.0.1", node, connections, split)
            .expect("the scripted node places");
        let mut legs = legs(FLAT, FLAT, FLAT);
        legs[0].split = placed.split;
        verdict(&legs)
    };
    let void = leg_on(observed);
    let expected = "its connections split 48/16 over the cells, cell 0 holds 48 connections";
    assert!(matches!(&void, Outcome::Void(why) if why.contains(expected)), "{void:?}");
    assert_eq!(regressions(&leg_on(balanced)), [false, false]);
    let refused = parse(&flags(&["--liveness-only", "--no-balance"]), &generator, &one_thread);
    assert!(refused.is_err_and(|why| why.contains("--no-balance places load legs")));
}

/// Each leg's load is its row's shape on its own node, its connections
/// placed as the run's arguments say: balanced by default, the kernel's
/// draw kept under `--no-balance`, over the run's cells either way. A leg
/// that dropped `--no-balance` would leave the planted red dead on the
/// real path while the parse still read it.
#[test]
fn each_legs_load_carries_the_runs_placement() {
    let cells = NonZeroUsize::new(usize::from(CELLS_DEFAULT)).expect("at least one cell");
    let default = LoadSpec::default();
    for (extra, placement) in [
        (&["--pin-start", "4"][..], Placement::Balance),
        (&["--pin-start", "4", "--no-balance"][..], Placement::Observe),
    ] {
        let options = parse(&flags(extra), &GENERATOR, &one_thread).expect("admitted");
        let load = options.load.as_ref().expect("a verdict's arms");
        for (row, shape) in ROWS.iter().enumerate() {
            let port = 7000 + u16::try_from(row).expect("two rows");
            let spec = leg_spec(&options, load, row, port);
            let context = format!("{extra:?}, row {}", shape.name);
            assert_eq!(spec.cell_split, Some(CellSplit { cells, placement }), "{context}");
            assert_eq!((spec.host.as_str(), spec.port), (default.host.as_str(), port));
            assert_eq!((spec.conns, spec.pipeline), (shape.connections, shape.pipeline));
            assert_eq!(spec.duration, Duration::from_secs(shape.window_s), "{context}");
            assert_eq!(spec.warmup, Duration::from_secs(1), "{context}");
            assert_eq!(
                (spec.set_weight, spec.get_weight),
                (default.set_weight, default.get_weight)
            );
            assert_eq!((spec.keys, spec.fill), (default.keys, None), "{context}");
        }
    }
    let timed = ["--pin-start", "4", "--duration-s", "2", "--warmup-s", "3"];
    let options = parse(&flags(&timed), &GENERATOR, &one_thread).expect("admitted");
    let load = options.load.as_ref().expect("a verdict's arms");
    for row in 0..ROWS.len() {
        let spec = leg_spec(&options, load, row, 7000);
        assert_eq!((spec.duration, spec.warmup), (Duration::from_secs(2), Duration::from_secs(3)));
    }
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
        .filter(|leg| !(leg.at.row == 1 && leg.at.arm == Arm::Plain))
        .collect();
    assert!(matches!(verdict(&legs), Outcome::NoVerdict(_)));
}

/// An even count's median is the mean of its middle two; the spread is
/// the range over it.
#[test]
fn an_arms_median_and_spread() {
    let mut legs = legs([1000.0, 1010.0, 990.0, 1004.0], FLAT, FLAT);
    legs.retain(|leg| leg.at.row == 0);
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

/// Legs of every row in the run's order over `replicates`, each at the rate
/// `rate` gives its place in the run.
fn in_run_order(replicates: usize, rate: fn(usize) -> f64) -> Vec<Leg> {
    let mut legs = Vec::new();
    for replicate in 0..replicates {
        for row in 0..ROWS.len() {
            for arm in leg_order(replicate) {
                let at = LegAt { index: legs.len(), replicate, row, arm };
                legs.push(leg(at, rate(at.index)));
            }
        }
    }
    legs
}

/// Each leg's rate its place in the run: a drift linear in time.
fn drifting(replicates: usize) -> Vec<Leg> {
    in_run_order(replicates, |index| 1000.0 + index as f64)
}

/// The reading is each arm's median, so a linear drift falls on every arm
/// alike only where their median positions agree: at an odd count of
/// replicates, which the arguments admit alone.
#[test]
fn a_linear_drift_falls_on_every_arms_median_at_an_odd_count_alone() {
    for replicates in 1..=6 {
        let summaries = summarize(&drifting(replicates));
        let medians: Vec<[f64; 3]> =
            summaries.iter().map(|summary| summary.arms.each_ref().map(|arm| arm.median)).collect();
        let balanced = medians.iter().all(|row| row.iter().all(|&median| median == row[0]));
        assert_eq!(balanced, replicates % 2 == 1, "{replicates} replicates: {medians:?}");
        let count = replicates.to_string();
        let parsed =
            parse(&flags(&["--pin-start", "4", "--replicates", &count]), &GENERATOR, &one_thread);
        assert_eq!(parsed.is_ok(), balanced, "{replicates} replicates: {:?}", parsed.err());
    }
}

/// The base prints `BASE` on its leg and row lines.
#[test]
fn the_base_prints_base() {
    let legs = legs(FLAT, FLAT, FLAT);
    let line = leg_line(&legs[0]);
    assert!(line.starts_with("leg 0 r0 pipelined BASE: "), "{line}");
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

/// A host without hyperthreads: each CPU its own core.
#[expect(clippy::unnecessary_wraps, reason = "the topology reader's signature")]
fn one_thread(cpu: usize) -> Result<Vec<usize>, String> {
    Ok(vec![cpu])
}

/// Two hyperthreads a core numbered as neighbours, the dev box's: 4 and 5.
#[expect(clippy::unnecessary_wraps, reason = "the topology reader's signature")]
fn neighbour_pairs(cpu: usize) -> Result<Vec<usize>, String> {
    Ok(vec![cpu & !1, cpu | 1])
}

/// Two hyperthreads a core numbered a half apart, of 24 CPUs: 0 and 12.
#[expect(clippy::unnecessary_wraps, reason = "the topology reader's signature")]
fn split_halves(cpu: usize) -> Result<Vec<usize>, String> {
    Ok(vec![cpu % 12, cpu % 12 + 12])
}

/// An unpinned node inherits the generator's mask, so a verdict refuses
/// it; `--liveness-only` reads no throughput and admits it.
#[test]
fn a_verdict_needs_pin_start() {
    let why = parse(&flags(&[]), &GENERATOR, &one_thread).err().expect("refused");
    assert!(why.contains("a verdict needs --pin-start"), "{why}");
    assert!(parse(&flags(&["--liveness-only"]), &GENERATOR, &one_thread).is_ok());
    let pinned = parse(&flags(&["--pin-start", "4"]), &GENERATOR, &one_thread).expect("apart");
    assert_eq!(pinned.load.as_ref().expect("a verdict's arms").cell_cpus, [4, 6]);
    assert_eq!(pinned.server_extra(), ["--pin-start", "4", "--pin-stride", "2"]);
}

/// A cell CPU inside the generator's mask is refused, at any cell.
#[test]
fn a_cell_cpu_inside_the_generators_mask_is_refused() {
    let four = ["--cells", "4", "--pin-start", "8"];
    let why = parse(&flags(&four), &GENERATOR, &one_thread).err().expect("refused");
    assert!(why.contains("cell CPU 12 (cells on 8,10,12,14)"), "{why}");
    assert!(why.contains("affinity mask (12-15)"), "{why}");
    let stride = ["--cells", "4", "--pin-start", "11", "--pin-stride", "4"];
    let stride = parse(&flags(&stride), &GENERATOR, &one_thread);
    assert!(stride.is_err(), "the last cell, 23, is apart but 15 is not");
    assert!(placement(Some((0, 1)), 12, &GENERATOR, &one_thread).is_ok());
    assert!(placement(Some((0, 1)), 13, &GENERATOR, &one_thread).is_err());
}

/// A cell whose core holds a CPU of the generator's mask is refused, though
/// no CPU is shared: cells 4, 6, 8, 10 against a generator on 5, 7, 9, 11.
/// The README's claim placement (cells 4 and 6, the generator on 0–3 and
/// 8–23) and its four-cell one (4–10 against 0–3 and 12–23) keep every core
/// apart, and a topology the host cannot read refuses a verdict, never a
/// liveness run.
#[test]
fn a_cell_sharing_a_core_with_the_generator_is_refused() {
    const ODD: [usize; 4] = [5, 7, 9, 11];
    assert!(placement(Some((4, 2)), 4, &ODD, &one_thread).is_ok());
    let why = placement(Some((4, 2)), 4, &ODD, &neighbour_pairs).expect_err("refused");
    assert!(why.contains("cell CPU 4's hyperthread sibling 5 (its core: 4,5)"), "{why}");
    assert!(why.contains("affinity mask (5,7,9,11)"), "{why}");
    let refused = parse(&flags(&["--pin-start", "4"]), &ODD, &neighbour_pairs);
    assert!(refused.is_err_and(|why| why.contains("share a physical core")));
    let claim: Vec<usize> = (0..4).chain(8..24).collect();
    assert!(placement(Some((4, 2)), 2, &claim, &neighbour_pairs).is_ok());
    assert!(placement(Some((4, 2)), 3, &claim, &neighbour_pairs).is_err(), "cell 2 on 8");
    let four: Vec<usize> = (0..4).chain(12..24).collect();
    assert!(placement(Some((4, 2)), 4, &four, &neighbour_pairs).is_ok());
    let why = placement(Some((0, 1)), 2, &[12, 13], &split_halves).expect_err("refused");
    assert!(why.contains("cell CPU 0's hyperthread sibling 12"), "{why}");
    let unread = |cpu: usize| Err(format!("cpu{cpu}: no topology"));
    assert!(placement(Some((4, 2)), 4, &ODD, &unread).is_err());
    assert!(parse(&flags(&["--liveness-only"]), &ODD, &unread).is_ok());
}

/// The README's claim command as its reader runs it: the generator's mask
/// from its one `taskset -c` line that runs `fork-cost`, and its flags
/// besides the three builds, through the shell's line continuations.
fn readme_claim() -> (Vec<usize>, Vec<String>) {
    const README: &str = include_str!("../README.md");
    let lines: Vec<&str> = README.lines().collect();
    let starts: Vec<usize> = (0..lines.len())
        .filter(|&at| lines[at].starts_with("taskset -c ") && lines[at].contains(" fork-cost "))
        .collect();
    assert_eq!(starts.len(), 1, "one claim command in the README");
    let mut command = String::new();
    for line in &lines[starts[0]..] {
        command.push_str(line.trim_end_matches('\\'));
        command.push(' ');
        if !line.ends_with('\\') {
            break;
        }
    }
    let mut words = command.split_whitespace().skip(2);
    let mask = parse_cpu_list(words.next().expect("the claim's mask")).expect("a CPU list");
    let mut words = words.skip_while(|word| *word != "fork-cost").skip(1);
    let mut claim = Vec::new();
    while let Some(word) = words.next() {
        if ["--base", "--candidate", "--plain"].contains(&word) {
            words.next();
        } else {
            claim.push(word.to_string());
        }
    }
    (mask, claim)
}

/// The README's claim command is admitted as written, two cells on 4 and 6
/// apart from every core of its generator's mask on the dev box's topology,
/// and the same command without `--cells` places alike: the default is the
/// claim's.
#[test]
fn the_readmes_claim_placement_is_the_default() {
    let (mask, claim) = readme_claim();
    assert_eq!(cpu_list(&mask), "0-3,8-23");
    let claim: Vec<&str> = claim.iter().map(String::as_str).collect();
    let written = parse(&flags(&claim), &mask, &neighbour_pairs).expect("the claim admitted");
    let cpus = written.load.as_ref().expect("a verdict's arms").cell_cpus.clone();
    assert_eq!((written.cells, cpus.as_slice()), (2, &[4, 6][..]), "{claim:?}");
    let mut bare = claim.clone();
    if let Some(at) = bare.iter().position(|word| *word == "--cells") {
        bare.drain(at..=at + 1);
    }
    let defaulted = parse(&flags(&bare), &mask, &neighbour_pairs).expect("the default admitted");
    assert_eq!(defaulted.cells, written.cells, "{bare:?}");
    assert_eq!(defaulted.load.expect("a verdict's arms").cell_cpus, cpus);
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
