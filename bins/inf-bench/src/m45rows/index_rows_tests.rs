//! The verdict's order, each of its rows read by a planted reading, and the
//! rules a leg is judged by: its faults and what its index counters owe.

use std::io::{Read, Write};

use super::*;
use crate::load::split::Split;

const BAR: Bar = Bar { side: Side::AtLeast, threshold: 0.70 };

fn clean(value: f64) -> Reading {
    let (control, range) = (Control::Pair([1.002, 0.998]), [value, value]);
    Reading { fault: None, short: None, lifted: None, lowered: None, control, value, range }
}

fn read(reading: &Reading) -> Verdict {
    verdict(reading, BAR, PLAIN_LEGS_PERCENT)
}

/// Every condition holds at once, and each is lifted in the table's order:
/// a verdict that asks two of them the other way round names the wrong one.
#[test]
fn each_verdict_row_decides() {
    let mut reading = Reading {
        fault: Some("an error reply".into()),
        short: Some("no insert".into()),
        lifted: Some("the generator".into()),
        lowered: None,
        control: Control::Pair([1.02, 0.98]),
        value: 0.40,
        range: [0.40, 0.40],
    };
    assert_eq!(read(&reading), Verdict::Invalid("an error reply".into()));
    reading.fault = None;
    assert_eq!(read(&reading), Verdict::Vacuous("no insert".into()));
    reading.short = None;
    let apart = "the control pair reads 4.08 % apart, budget 1 %";
    assert_eq!(read(&reading), Verdict::Void(apart.into()));
    reading.control = Control::Pair([1.002, 0.998]);
    assert_eq!(read(&reading), Verdict::Red, "a bound generator only lifts the ratio");
    for value in [0.70, 0.75] {
        reading.value = value;
        assert_eq!(read(&reading), Verdict::Void("the generator".into()), "{value}");
    }
    reading.lifted = None;
    reading.value = 0.70;
    assert_eq!(read(&reading), Verdict::Unresolved);
    reading.value = 0.75;
    assert_eq!(read(&reading), Verdict::Pass);
}

/// What lowers a reading voids a red one, which may be its own, and what lifts
/// it does not: a red beside both is no red.
#[test]
fn a_cause_that_lowers_a_reading_voids_the_red_it_may_have_made() {
    let why = |name: &str| Some(name.to_owned());
    let at = |lifted, lowered, value| read(&Reading { lifted, lowered, ..clean(value) });
    assert_eq!(at(why("light"), None, 0.40), Verdict::Red);
    assert_eq!(at(why("light"), None, 0.75), Verdict::Void("light".into()));
    for value in [0.40, 0.75] {
        assert_eq!(at(None, why("slow"), value), Verdict::Void("slow".into()));
        assert_eq!(at(why("light"), why("slow"), value), Verdict::Void("slow".into()));
    }
}

/// A control with one side has a bar of its own, and the reading's budget
/// moves neither.
#[test]
fn a_ceiling_voids_at_its_bar() {
    let at = |read| Reading { control: Control::Ceiling { read, most: 1.0 }, ..clean(0.90) };
    assert_eq!(read(&at(0.99)), Verdict::Pass);
    let void = "the control reads 1.000 with nothing built, its bar 1";
    assert_eq!(read(&at(1.0)), Verdict::Void(void.into()));
    assert_eq!(read(&at(f64::NAN)), Verdict::Invalid("a missing sample".into()));
}

/// The budget is the margin, on both sides of a bar and of either sense: a
/// reading inside it is no pass and no red, whatever the pair read.
#[test]
fn the_budget_is_the_margin_that_decides() {
    for (value, expected) in [
        (0.6929, Verdict::Red),
        (0.6932, Verdict::Unresolved),
        (0.7069, Verdict::Unresolved),
        (0.7072, Verdict::Pass),
    ] {
        assert_eq!(read(&clean(value)), expected, "{value}");
        let lucky = Reading { control: Control::Pair([1.0, 1.0]), ..clean(value) };
        assert_eq!(read(&lucky), expected, "{value} under a pair that reads alike");
    }
    // At the margin itself on either side, by numbers a float holds whole,
    // under a pair as far apart as the budget lets one stand.
    let even = |value| {
        let bar = Bar { side: Side::AtLeast, threshold: 2.0 };
        verdict(&Reading { control: Control::Pair([1.5, 1.0]), ..clean(value) }, bar, 50.0)
    };
    assert_eq!([even(0.5), even(3.5)], [Verdict::Red, Verdict::Pass]);
    // The reading at the limit less its budget passes, and the one at the
    // limit and its budget is no red (ADR-0270 D2.3).
    assert_eq!([even(1.0), even(3.0)], [Verdict::Unresolved, Verdict::Pass]);
    let at_most = Bar { side: Side::AtMost, threshold: 5.0 };
    let judge = |value| verdict(&clean(value), at_most, 5.0);
    assert_eq!(
        [judge(4.7), judge(4.8), judge(5.2), judge(5.3)],
        [Verdict::Pass, Verdict::Unresolved, Verdict::Unresolved, Verdict::Red]
    );
}

#[test]
fn a_missing_sample_is_invalid() {
    let missing = Verdict::Invalid("a missing sample".into());
    for value in [f64::NAN, f64::INFINITY, 0.0] {
        assert_eq!(read(&clean(value)), missing, "{value}");
        let pair = Reading { control: Control::Pair([1.0, value]), ..clean(0.75) };
        assert_eq!(read(&pair), missing, "a pair of 1 and {value}");
    }
    let unbuilt = Reading { short: Some("nothing built".into()), ..clean(0.0) };
    assert_eq!(read(&unbuilt), Verdict::Vacuous("nothing built".into()));
}

#[test]
fn the_generator_is_the_limit_by_its_cpus_or_by_its_connections() {
    assert_eq!(generator_limit(8.0, 16, 4.9, 1.0), None);
    assert!(generator_limit(8.1, 16, 0.0, 1.0).is_some_and(|why| why.contains("8.10 cores")));
    let by_connections = generator_limit(1.0, 16, 5.0, 1.0).expect("5 % is the generator's");
    assert!(by_connections.contains("96 connections read +5.0 % over 64"), "{by_connections}");
    assert_eq!(generator_limit(1.0, 16, 24.0, 25.0), None, "inside a smoke's noise");
}

/// A leg of `ops` writes a second that moved its counters by `moved`.
fn leg(arm: Arm, ops: f64, acked: Acked, moved: IndexMoved) -> LegRead {
    LegRead {
        arm,
        connections: CONNECTIONS,
        report: WriteReport {
            offered: None,
            mix: WriteMix::GATE,
            ops_per_s: ops,
            acked,
            latency: crate::m45rows::ql_load::ClassLatency::new(),
            errors: 0,
            first_error: None,
            past_slot: false,
            split: Split::new(vec![16; 4]).expect("four cells"),
            generator_cores: 0.5,
        },
        node_cores: 4.0,
        rss_bytes: 0,
        attributed_bytes: 0,
        index_tree_bytes: 0,
        loops: LoadWindow { cells: Vec::new(), sqes_per_submit: 16.0, p999_us: 1 },
        moved,
    }
}

/// A million writes of the gate's mix.
const ACKED: Acked =
    Acked { documents: 500_000, indexed: [62_400, 61_000, 62_000, 63_000], unindexed: 251_600 };

fn inserts(inserts: u64) -> IndexMoved {
    IndexMoved { inserts, removes: inserts, prunes: 0, bracket_commits: inserts }
}

/// An index owes one insert a whole document and one a path write to its own
/// field; a twin owes only once it is indexed.
#[test]
fn an_arm_owes_its_own_inserts() {
    assert_eq!(Arm::Zero.owes(&ACKED), 0);
    assert_eq!(Arm::One.owes(&ACKED), 562_400);
    assert_eq!(Arm::Four.owes(&ACKED), 2_248_400);
    assert_eq!(Arm::Eight.owes(&ACKED), 4_500_000);
}

#[test]
fn an_index_that_did_not_move_is_vacuous() {
    let short = |arm, moved| leg(arm, 1.0, ACKED, moved).short_of(arm).is_some();
    assert!(!short(Arm::Zero, IndexMoved::default()));
    assert!(short(Arm::Zero, IndexMoved { prunes: 1, ..IndexMoved::default() }));
    assert!(short(Arm::Zero, IndexMoved { bracket_commits: 1, ..IndexMoved::default() }));
    let in_flight = (CONNECTIONS * PIPELINE) as u64;
    assert!(!short(Arm::One, inserts(562_400)));
    assert!(!short(Arm::One, inserts(562_400 - in_flight)));
    assert!(short(Arm::One, inserts(562_400 - in_flight - 1)));
    assert!(short(Arm::One, inserts(562_400 + in_flight + 1)));
    assert!(!short(Arm::Four, inserts(2_248_400 * 98 / 100)));
    assert!(short(Arm::Four, inserts(2_248_400 * 98 / 100 - 1)));
    let kept = IndexMoved { removes: 0, ..inserts(562_400) };
    assert!(short(Arm::One, kept), "an index that keeps every old entry");
    let twins = Acked { unindexed: 9, ..Acked::default() };
    let unpruned = leg(Arm::Four, 1.0, twins, IndexMoved::default());
    assert!(unpruned.short_of(Arm::Four).is_some(), "no write reached an index");
    let unindexed = leg(Arm::Zero, 1.0, ACKED, IndexMoved::default());
    assert!(unindexed.short_of(Arm::One).is_some(), "docs0 read as docs1");
}

#[test]
fn a_leg_with_a_fault_is_named() {
    let good = || leg(Arm::Zero, 1.0, ACKED, IndexMoved::default());
    assert_eq!(good().fault(), None);
    let mut refused = good();
    (refused.report.errors, refused.report.first_error) = (2, Some("-BUSY".into()));
    let mut past = good();
    past.report.past_slot = true;
    let mut uneven = good();
    uneven.report.split = Split::new(vec![17, 15, 16, 16]).expect("four cells");
    let mut unbatched = good();
    unbatched.loops.sqes_per_submit = 7.9;
    for (leg, said) in [
        (refused, "2 error replies, the first: -BUSY"),
        (past, "the end of its op slot"),
        (uneven, "cell 0 holds 17 connections"),
        (unbatched, "sqes/submit 7.9, under 8"),
    ] {
        let fault = leg.fault().expect("a fault");
        assert!(fault.contains(said), "{fault}");
    }
}

/// Two sessions' rates and the prices ADR-0270 worked from them by hand.
#[test]
fn a_price_is_the_decisions_own_arithmetic() {
    for (plain, share, pairs, arm, expected_ns) in [
        (1_485_700.0, 0.722, 0.5624, Arm::One, 1_840.0),
        (1_485_700.0, 0.381_243, 2.2376, Arm::Four, 1_952.0),
        (1_307_058.0, 0.739, 0.5624, Arm::One, 1_924.0),
        (1_307_058.0, 0.400, 2.2376, Arm::Four, 2_051.0),
    ] {
        let control = plain_leg(plain);
        let writes = 1_000_000.0;
        let arm = leg(arm, plain * share, ACKED, inserts((pairs * writes) as u64));
        let priced = Compared::beside_one(&control, &arm).pair_ns(Pairs::Counted);
        assert!((priced - expected_ns).abs() < 5.0, "{priced:.1} for {expected_ns}");
    }
    let [control, idle] = [plain_leg(1.0e6), leg(Arm::One, 1.1e6, ACKED, inserts(0))];
    let priced = Compared::beside_one(&control, &idle).pair_ns(Pairs::Counted);
    assert!(priced.is_nan(), "{priced}: no pair moved, so there is no price");
    for none in [f64::NAN, 0.0, -10.0] {
        assert_eq!(PRICES[0].owed(2_000.0, none), 2_000.0, "{none} earns no limit");
    }
}

fn plain_leg(ops: f64) -> LegRead {
    leg(Arm::Zero, ops, ACKED, IndexMoved::default())
}

/// A leg of `arm` whose every pair costs `pair_ns` over a plain write at
/// `plain` a second: the price's own formula, solved for the rate. The pairs
/// are the mix's own.
fn priced_leg(arm: Arm, plain: f64, pair_ns: f64) -> LegRead {
    let pairs = match arm {
        Arm::Zero => 0.0,
        Arm::One => PRICES[0].pairs_a_write,
        Arm::Four => PRICES[1].pairs_a_write,
        Arm::Eight => 4.496,
    };
    let ops = 1.0 / (1.0 / plain + pair_ns * pairs / 4.0e9);
    leg(arm, ops, ACKED, inserts((pairs * 1_000_000.0) as u64))
}

/// Replicates whose rows read `one` and `four` ns, their plain legs at 1.4
/// million a second.
fn read_at(prices: &[[f64; 2]]) -> Vec<Replicate> {
    let plain = 1_400_000.0;
    let one = |[one, four]: &[f64; 2]| Replicate {
        control: [plain_leg(plain), plain_leg(plain)],
        arms: [priced_leg(Arm::One, plain, *one), priced_leg(Arm::Four, plain, *four)],
    };
    prices.iter().map(one).collect()
}

const LIMITS: [Bar; 2] = [Bar { side: Side::AtMost, threshold: 2_000.0 }; 2];

/// The estimator over its replicates and their probe: the median of the arm's
/// price against its own replicate's control, each control side by the same
/// rule.
#[test]
fn a_row_is_the_median_price_over_its_replicates() {
    let read = read_at(&[[1_800.0, 1_950.0], [1_860.0, 1_880.0], [1_700.0, 1_700.0]]);
    let probe = plain_leg(1_410_000.0);
    let rows = judge(&read, &probe, LIMITS, &PASS);
    for (row, (least, middle, most)) in
        rows.iter().zip([(1_700.0, 1_800.0, 1_860.0), (1_700.0, 1_880.0, 1_950.0)])
    {
        assert_eq!(row.verdict, Verdict::Pass, "{}", row.gate);
        assert!((row.reading.value - middle).abs() < 0.01, "{}", row.reading.value);
        for (read, expected) in row.reading.range.iter().zip([least, most]) {
            assert!((read - expected).abs() < 0.01, "{read}");
        }
        assert_eq!(row.reading.control, Control::Pair([1.0, 1.0]));
    }
    assert!((compared(&read, 1)[0].share() - 0.4).abs() < 0.02);
    // A generator that was the limit makes a price read low: no pass.
    let limited = judge(&read, &plain_leg(1_484_000.0), LIMITS, &PASS);
    assert!(matches!(&limited[0].verdict, Verdict::Void(why) if why.contains("+6.0 %")));
    let mut other = plain_leg(1_400_000.0);
    other.report.mix = WriteMix::DOCUMENTS;
    let [mixed, _] = judge(&read, &other, LIMITS, &PASS);
    assert!(matches!(&mixed.verdict, Verdict::Invalid(why) if why.contains("two mixes")));
    let compared = compared(&read, 1);
    let vacuous = reading(&compared, (Arm::One, Pairs::Counted), Some(&probe), &PASS);
    assert!(vacuous.short.is_some(), "four indexes' inserts are not one's");
}

/// Either plain leg slower moves the price, so both stand in its base.
#[test]
fn a_price_stands_on_the_mean_of_its_plain_legs() {
    let four = priced_leg(Arm::Four, 1_400_000.0, 2_000.0);
    let legs = [plain_leg(1_300_000.0), plain_leg(1_500_000.0)];
    let both = Compared { control: [&legs[0], &legs[1]], arm: &four };
    assert!((both.pair_ns(Pairs::Counted) - 2_000.0).abs() < 0.01);
    let [slow, fast] = [0, 1].map(|at| Compared::beside_one(&legs[at], &four));
    assert!(slow.pair_ns(Pairs::Counted) < 1_950.0);
    assert!(fast.pair_ns(Pairs::Counted) > 2_040.0);
}

/// Each edge by its own unit: the last reading that passes, the first that
/// decides nothing, the last such and the first red (ADR-0270 D2.3).
#[test]
fn a_price_reads_its_word_at_each_edge() {
    let expected = [Verdict::Pass, Verdict::Unresolved, Verdict::Unresolved, Verdict::Red];
    for (price, at) in PRICES
        .iter()
        .zip([[1_900.0, 1_901.0, 2_100.0, 2_101.0], [1_940.0, 1_941.0, 2_060.0, 2_061.0]])
    {
        let word = |reading: Reading| verdict(&reading, LIMITS[0], price.budget(&PASS));
        assert_eq!(at.map(|ns| word(clean(ns))), expected, "{}", price.gate);
        for none in [f64::NAN, f64::INFINITY, 0.0, -1.0] {
            let missing = Verdict::Invalid("a missing sample".into());
            assert_eq!(word(clean(none)), missing, "{} at {none}", price.gate);
        }
        let short = Some("no insert".to_owned());
        let unmoved = Reading { short, ..clean(f64::NAN) };
        assert_eq!(word(unmoved), Verdict::Vacuous("no insert".into()));
        // A dearer reading never has a better word.
        let rank = |ns: u32| match word(clean(f64::from(ns))) {
            Verdict::Pass => 0,
            Verdict::Unresolved => 1,
            Verdict::Red => 2,
            other => panic!("{other} at {ns}"),
        };
        assert!((1_200..3_000).map(rank).is_sorted(), "{}", price.gate);
    }
}

/// The plain legs have 1 % of their own, whatever the price's margin is and
/// whatever the price reads.
#[test]
fn a_price_is_void_by_its_plain_legs_own_budget() {
    for price in PRICES {
        for ns in [1_200.0, 1_950.0, 2_900.0] {
            let word = |pair| {
                let reading = Reading { control: Control::Pair(pair), ..clean(ns) };
                verdict(&reading, LIMITS[0], price.budget(&PASS))
            };
            assert!(!matches!(word([101.0, 100.0]), Verdict::Void(_)), "{} {ns}", price.gate);
            for apart in [[101.01, 100.0], [100.0, 102.5], [104.0, 100.0]] {
                let void = word(apart);
                let budget = "budget 1 %";
                assert!(matches!(&void, Verdict::Void(why) if why.contains(budget)), "{void}");
            }
        }
    }
}

/// The node counted the pairs, and the mix says how many they are: a leg whose
/// counters are what its writes owe, but of another mix, is no price.
#[test]
fn a_price_over_the_wrong_pairs_is_no_price() {
    let probe = plain_leg(1_400_000.0);
    let judged = |acked: Acked, moved: IndexMoved| {
        let mut read = read_at(&[[1_800.0, 1_800.0], [1_800.0, 1_800.0], [1_800.0, 1_800.0]]);
        read[1].arms[0] = leg(Arm::One, read[1].arms[0].report.ops_per_s, acked, moved);
        let [one, _] = judge(&read, &probe, LIMITS, &PASS);
        one.verdict
    };
    // A million writes that owe the one index `owed` pairs.
    let owing = |owed: u64| {
        let documents = owed - ACKED.indexed[0];
        Acked { documents, unindexed: 1_000_000 - 248_400 - documents, ..ACKED }
    };
    for (owed, off) in [(556_800, false), (568_000, false), (556_700, true), (568_100, true)] {
        let word = judged(owing(owed), inserts(owed));
        let invalid = matches!(&word, Verdict::Invalid(why) if why.contains("pairs a write"));
        assert_eq!((invalid, word == Verdict::Pass), (off, !off), "{owed}: {word}");
    }
    let unmoved = judged(ACKED, IndexMoved::default());
    assert!(matches!(&unmoved, Verdict::Vacuous(why) if why.contains(": 0 index inserts")));
}

/// A row that decided keeps its word when its neighbour's replicates run once
/// more; the undecided one takes the longer reading, and may stay undecided.
#[test]
fn twice_the_replicates_decide_only_what_was_undecided() {
    let row = |verdict: &Verdict| Row { gate: "a", reading: clean(1.0), verdict: verdict.clone() };
    let void = || Verdict::Void("apart".into());
    let after = |first: [Verdict; 2], again: [Verdict; 2]| {
        settled(first.each_ref().map(row), again.each_ref().map(row)).map(|row| row.verdict)
    };
    use Verdict::{Pass, Red, Unresolved};
    assert_eq!(after([Red, Unresolved], [Pass, Pass]), [Red, Pass]);
    assert_eq!(after([void(), Unresolved], [Pass, Red]), [void(), Red]);
    assert_eq!(after([Unresolved, Pass], [Unresolved, Red]), [Unresolved, Pass]);
}

/// Two margins over the reading, up to the next 10 ns, never over the limit.
#[test]
fn a_pass_leaves_its_row_the_limit_it_earned() {
    let [one, four] = PRICES;
    for (price, limit, read_ns, owed) in [
        (one, 2_000.0, 1_000.0, 1_100.0),
        (one, 2_000.0, 1_001.0, 1_110.0),
        (one, 2_000.0, 1_809.0, 1_990.0),
        (one, 2_000.0, 1_810.0, 2_000.0),
        (four, 2_000.0, 1_877.0, 1_990.0),
        (four, 2_000.0, 1_886.0, 2_000.0),
        (four, 1_990.0, 1_930.0, 1_990.0),
        (four, 2_000.0, f64::NAN, 2_000.0),
        (four, 2_000.0, -1.0, 2_000.0),
    ] {
        assert_eq!(price.owed(limit, read_ns), owed, "{} at {read_ns}", price.gate);
    }
}

/// The path writes read 1.18 to 1.22 times the four-index row, which is no
/// cheaper than the one-index row by more than a tenth. However cheap a tree
/// becomes, they are red at the limit its session would leave either row.
#[test]
fn the_sized_plant_is_red_however_cheap_the_tree() {
    for four in (1_200..=2_060).step_by(5).map(f64::from) {
        for dearer in 100..=110 {
            for share in [1.18, 1.20, 1.22] {
                let rows = [four * 100.0 / f64::from(dearer), four];
                for (price, read_ns) in PRICES.iter().zip(rows) {
                    let bar = Bar { threshold: price.owed(2_000.0, read_ns), ..LIMITS[0] };
                    let word = verdict(&clean(four * share), bar, price.budget(&PASS));
                    assert_eq!(word, Verdict::Red, "{} at {read_ns:.0}, {share}", price.gate);
                }
            }
        }
    }
}

/// The plants of a session whose rows read one index's and four's price and
/// whose path writes the third: what they say, and the faults they leave.
fn planted(prices: [f64; 3], smoke: bool) -> (Vec<String>, Vec<String>) {
    let [one, four, paths] = prices;
    let plain = 1_400_000.0;
    let mut read = read_at(&[[one, four]]);
    // A session whose plain legs are apart is void, and its harness is whole.
    read[0].control[1] = plain_leg(plain * 0.96);
    let acked = Acked { indexed: [250_000; 4], ..Acked::default() };
    let ops = 1.0 / (1.0 / plain + paths / 4.0e9);
    let paths = [[plain_leg(plain), leg(Arm::Four, ops, acked, inserts(1_000_000))]];
    let bars = LIMITS;
    let plants = Plants { bars, read_ns: [one, four], replicates: &read, paths: &paths, smoke };
    let eight = leg(
        Arm::Eight,
        1.0 / (1.0 / plain + four * 8.0 / 4.0e9),
        Acked { documents: 100_000, ..Acked::default() },
        inserts(800_000),
    );
    let mut log = Log::default();
    let faults = plants.judged(&[plain_leg(plain), eight], &mut log);
    (log.notes, faults)
}

/// Every plant reads its word by the rows' own estimator, on the tree of today
/// and on one a third cheaper, and each is told by a name of its own.
#[test]
fn every_plant_of_the_price_rows_reads_its_word() {
    for (one, four) in [(1_840.0, 1_952.0), (1_250.0, 1_300.0)] {
        let (notes, faults) = planted([one, four, four * 1.19], false);
        assert_eq!(faults, [""; 0], "{one} and {four}");
        let told: Vec<&str> =
            notes.iter().filter_map(|note| note.strip_prefix("planted, ")).collect();
        let reds = told.iter().filter(|note| note.ends_with(", RED")).count();
        let vacuous = told.iter().filter(|note| note.contains(", VACUOUS (docs0: 0 index")).count();
        assert_eq!((reds, vacuous, told.len()), (4, 1, 5), "{told:?}");
        let names: std::collections::BTreeSet<&str> =
            told.iter().filter_map(|note| note.split(": ").next()).collect();
        assert_eq!(names.len(), 5, "a name a plant: {names:?}");
        assert!(notes.iter().any(|note| note.contains("1.190 of idx_pair_ns_4")), "{notes:?}");
    }
    let (notes, faults) = planted([1_840.0, 1_952.0, 1_952.0], false);
    assert_eq!(faults.len(), 2, "path writes at the row's own price: {faults:?}");
    assert!(faults.iter().all(|fault| fault.contains("path writes")), "{faults:?}");
    assert!(notes.iter().any(|note| note.contains("1.000 of idx_pair_ns_4")), "{notes:?}");
    // A smoke's one index costs more a pair than its four: the share decides.
    let (_, faults) = planted([2_016.0, 1_314.0, 1_990.0], true);
    assert_eq!(faults, [""; 0]);
    let (_, faults) = planted([2_016.0, 1_314.0, 1_460.0], true);
    let cheap = "planted: path writes must read 1.12 of idx_pair_ns_4, read 1.111";
    assert_eq!(faults, [cheap]);
    let (_, faults) = planted([2_016.0, f64::NAN, 1_990.0], true);
    assert!(faults.iter().any(|fault| fault.ends_with("read NaN")), "no price: {faults:?}");
}

#[test]
fn every_other_replicate_runs_in_the_opposite_order() {
    assert_eq!([order(4, 0), order(4, 1), order(4, 2)], [[0, 1, 2, 3], [3, 2, 1, 0], [0, 1, 2, 3]]);
}

/// Only a verdict that decides reaches a gate, and all but a pass fail the
/// run: a reading over its bar that decided nothing is no pass.
#[test]
fn a_verdict_that_decides_nothing_leaves_its_gate_unmeasured() {
    for (verdict, value, set, fails) in [
        (Verdict::Pass, 0.90, true, false),
        (Verdict::Red, 0.60, true, true),
        (Verdict::Unresolved, 0.855, false, true),
        (Verdict::Void("apart".into()), 0.90, false, true),
        (Verdict::Vacuous("short".into()), 0.90, false, true),
        (Verdict::Invalid("fault".into()), 0.90, false, true),
    ] {
        let mut m = Measurements::owing(crate::gates::Reader::ALL);
        let rows = PRICES.map(|price| Row {
            gate: price.gate,
            reading: clean(value),
            verdict: verdict.clone(),
        });
        publish(&Session { rows: rows.into(), faults: Vec::new(), planted: Vec::new() }, &mut m);
        for Price { gate, .. } in PRICES {
            assert_eq!(m.measured(&source(gate)), set.then_some(value), "{verdict}");
            assert_eq!(m.failures().iter().any(|why| why.contains(gate)), fails, "{verdict}");
        }
    }
}

/// A pass stands only beside planted reds that read red; a red one stands.
#[test]
fn a_planted_red_that_read_green_withholds_a_pass() {
    let row = |gate, verdict| Row { gate, reading: clean(0.9), verdict };
    let rows = || {
        PRICES.map(|price| price.gate).map(|gate| match gate {
            "idx_pair_ns_1" => row(gate, Verdict::Pass),
            _ => row(gate, Verdict::Red),
        })
    };
    let mut kept = rows();
    withhold(&mut kept, &[]);
    assert_eq!(kept.map(|row| row.verdict), [Verdict::Pass, Verdict::Red]);
    let mut withheld = rows();
    withhold(&mut withheld, &["planted: read PASS".into()]);
    let invalid = Verdict::Invalid("planted: read PASS".into());
    assert_eq!(withheld.map(|row| row.verdict), [invalid, Verdict::Red]);
}

#[test]
fn a_cpu_list_reads_as_the_kernel_prints_it() {
    assert_eq!(cpu_list("8-23,30"), Some(vec![8..24, 30..31]));
    assert_eq!(cpu_list("0,2,4-7"), Some(vec![0..1, 2..3, 4..8]));
    for bad in ["", "8-", "7-3", "a"] {
        assert_eq!(cpu_list(bad), None, "{bad:?}");
    }
}

/// A plant that its control voids is read again, a bounded number of times;
/// one that decides is read once.
#[test]
fn a_plant_is_read_until_it_decides() {
    let read = |verdicts: &[Verdict]| {
        let mut ran = 0;
        let one = |at: usize| {
            ran += 1;
            Ok(verdicts[at].clone())
        };
        let last = decided(&PASS, one, |verdict| verdict).expect("a reading");
        (last, ran)
    };
    let void = || Verdict::Void("apart".into());
    assert_eq!(read(&[Verdict::Red, void()]), (Verdict::Red, 1));
    assert_eq!(read(&[Verdict::Pass, void()]), (Verdict::Pass, 1));
    assert_eq!(read(&[void(), Verdict::Red]), (Verdict::Red, 2));
    assert_eq!(read(&[Verdict::Unresolved, void()]), (void(), 2));
}

/// The parts a run takes, and the node whose CPUs it is judged by.
#[test]
fn parts_are_named_and_the_boot_only_by_name() {
    let of = |args: &[&str]| {
        let args: Vec<String> = args.iter().map(|arg| (*arg).to_owned()).collect();
        Part::of(&Flags::parse(&args, &[], &["parts"]).expect("flags"))
    };
    let every = of(&[]).expect("the default");
    assert_eq!(every, [Part::Writes, Part::Backfill, Part::Queries, Part::OneCell]);
    assert_eq!(of(&["--parts", "boot,writes"]), Ok(vec![Part::Boot, Part::Writes]));
    let unknown = of(&["--parts", "writes,point"]).expect_err("no such part");
    assert!(unknown.starts_with("--parts point: the parts are writes, "), "{unknown}");
    assert_eq!([Part::widest(&every), Part::widest(&[Part::OneCell])], [8, 1]);
}

/// The generator stands past its node and past four cells beside a narrower
/// one, never on a cell's core or its sibling.
#[test]
fn the_generator_starts_past_its_node() {
    let from = |cells| generator_from(NonZeroUsize::new(cells).expect("cells"));
    assert_eq!([from(1), from(4), from(8)], [8, 8, 16]);
}

/// Every gate a row binds is in the gates file, on the reference tier and
/// under this harness's source, and every bar is one a verdict can read.
#[test]
fn every_rows_gate_is_in_the_gates_file() {
    let path = concat!(env!("CARGO_MANIFEST_DIR"), "/../../docs/milestones/m4.5-gates.toml");
    let gates = crate::gates::load(path).expect("the gates file");
    let bars = [
        ("ql_point_p50_x", Side::AtMost, 2.5),
        ("ql_point_p99_ms", Side::AtMost, 1.0),
        ("ql_point_rate", Side::AtLeast, 500_000.0),
        ("ql_equality_rate", Side::AtLeast, 24_000.0),
        ("ql_pages_c8", Side::AtLeast, 6_000.0),
        ("ql_page_p99_c8_ms", Side::AtMost, 5.0),
        ("ql_page_p99_c1_ms", Side::AtMost, 2.0),
        ("idx_backfill_rate", Side::AtLeast, 500_000.0),
        ("idx_backfill_fg_p999_ms", Side::AtMost, 2.0),
        ("idx_recovery_boot_s", Side::AtMost, 15.0),
    ];
    for (id, side, threshold) in bars {
        let bar = Bar::of(&gates, id).expect(id);
        assert_eq!((bar.side, bar.threshold), (side, threshold), "{id}");
        let gate = gates.iter().find(|gate| gate.id == id).expect(id);
        assert_eq!(
            (gate.source.as_str(), gate.tier.as_str()),
            (&*source(id), "linux-reference-box")
        );
    }
    // A price's limit only comes down, and its live number is the file's
    // alone (ADR-0270 D3.3).
    for price in PRICES {
        let gate = gates.iter().find(|gate| gate.id == price.gate).expect(price.gate);
        let bar = Bar::of(&gates, price.gate).expect(price.gate);
        assert_eq!(bar.side, Side::AtMost, "{}", price.gate);
        assert!(bar.threshold > 0.0 && bar.threshold <= 2_000.0, "{}", price.gate);
        assert_eq!(gate.source, source(price.gate));
        assert_eq!((gate.tier.as_str(), gate.informational), ("linux-reference-box", false));
    }
    let bound = gates.iter().filter(|gate| gate.source.starts_with("index-rows:")).count();
    let rows = bars.len() + PRICES.len();
    assert_eq!(bound, rows, "no gate waits for a row this harness has not");
    assert!(Bar::of(&gates, "idx_write_1").is_err(), "a share of the plain rate gates nothing");
}

/// A command the node does not answer `+OK` is told with its words.
#[test]
fn a_refused_command_is_told() {
    let answering = |reply: &'static [u8]| {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
        let port = listener.local_addr().expect("address").port();
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().expect("accept");
            let mut request = [0; 256];
            assert!(stream.read(&mut request).expect("a command") > 0);
            stream.write_all(reply).expect("a reply");
        });
        let read = acknowledged(port, &["INF.IDX", "DROP", "built"]);
        server.join().expect("server");
        read
    };
    assert_eq!(answering(b"+OK\r\n"), Ok(()));
    let refused = Err("INF.IDX DROP built: -ERR no such index".to_owned());
    assert_eq!(answering(b"-ERR no such index\r\n"), refused);
}

/// A session of the two price rows at 1,930.5 ns.
pub(super) fn price_session(verdicts: [Verdict; 2], planted: &[&str]) -> Session {
    let rows = PRICES.iter().zip(verdicts).map(|(price, verdict)| Row {
        gate: price.gate,
        reading: clean(1_930.5),
        verdict,
    });
    let planted = planted.iter().map(|why| (*why).to_owned()).collect();
    Session { rows: rows.collect(), faults: Vec::new(), planted }
}

/// A pass whose reading earns its row a lower limit says so; no other word
/// does.
#[test]
fn a_pass_tells_the_limit_it_owes() {
    let path = concat!(env!("CARGO_MANIFEST_DIR"), "/../../docs/milestones/m4.5-gates.toml");
    let mut gates = crate::gates::load(path).expect("the gates file");
    for gate in &mut gates {
        gate.threshold = 2_000.0;
    }
    let told = |verdicts, read_ns| {
        let mut session = price_session(verdicts, &[]);
        for row in &mut session.rows {
            row.reading.value = read_ns;
        }
        let mut m = Measurements::owing(crate::gates::Reader::ALL);
        count(&session, &gates, None, &mut m).expect("counted");
        m.notes.join("; ")
    };
    let owed = "LIMIT OWED idx_pair_ns_1 1980; LIMIT OWED idx_pair_ns_4 1910";
    assert_eq!(told([Verdict::Pass, Verdict::Pass], 1_800.0), owed);
    assert_eq!(told([Verdict::Pass, Verdict::Red], 1_890.0), "", "it owes none");
    assert_eq!(told([Verdict::Unresolved, Verdict::Red], 1_800.0), "", "no pass");
}
