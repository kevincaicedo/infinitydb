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
    verdict(reading, BAR, WRITE_BUDGET_PERCENT)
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
    assert_eq!([even(1.0), even(3.0)], [Verdict::Unresolved, Verdict::Unresolved]);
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

const ACKED: Acked =
    Acked { documents: 500_000, indexed: [60_000, 61_000, 62_000, 63_000], unindexed: 250_000 };

fn inserts(inserts: u64) -> IndexMoved {
    IndexMoved { inserts, removes: inserts, prunes: 0, bracket_commits: inserts }
}

/// An index owes one insert a whole document and one a path write to its own
/// field; a twin owes only once it is indexed.
#[test]
fn an_arm_owes_its_own_inserts() {
    assert_eq!(Arm::Zero.owes(&ACKED), 0);
    assert_eq!(Arm::One.owes(&ACKED), 560_000);
    assert_eq!(Arm::Four.owes(&ACKED), 2_246_000);
    assert_eq!(Arm::Eight.owes(&ACKED), 4_496_000);
}

#[test]
fn an_index_that_did_not_move_is_vacuous() {
    let short = |arm, moved| leg(arm, 1.0, ACKED, moved).short_of(arm).is_some();
    assert!(!short(Arm::Zero, IndexMoved::default()));
    assert!(short(Arm::Zero, IndexMoved { prunes: 1, ..IndexMoved::default() }));
    assert!(short(Arm::Zero, IndexMoved { bracket_commits: 1, ..IndexMoved::default() }));
    let in_flight = (CONNECTIONS * PIPELINE) as u64;
    assert!(!short(Arm::One, inserts(560_000)));
    assert!(!short(Arm::One, inserts(560_000 - in_flight)));
    assert!(short(Arm::One, inserts(560_000 - in_flight - 1)));
    assert!(short(Arm::One, inserts(560_000 + in_flight + 1)));
    assert!(!short(Arm::Four, inserts(2_246_000 * 98 / 100)));
    assert!(short(Arm::Four, inserts(2_246_000 * 98 / 100 - 1)));
    let kept = IndexMoved { removes: 0, ..inserts(560_000) };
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

/// The estimator over two replicates and their probe: the arm's median over
/// its own replicate's control, each control side by the same rule.
#[test]
fn a_row_is_its_arm_over_its_replicates_control() {
    let control = |ops| leg(Arm::Zero, ops, ACKED, IndexMoved::default());
    let four = |ops| leg(Arm::Four, ops, ACKED, inserts(2_246_000));
    let legs = [
        [control(100.0), four(66.0), control(100.0)],
        [control(201.0), four(140.0), control(199.0)],
        [control(50.0), four(34.0), control(50.0)],
    ];
    let compared: Vec<Compared<'_>> =
        legs.iter().map(|[first, arm, last]| Compared { control: [first, last], arm }).collect();
    let read = reading(&compared, Arm::Four, &control(101.0), &PASS);
    assert_eq!((read.fault, read.short, read.lifted), (None, None, None));
    assert!((read.value - 0.68).abs() < 1e-9, "{}", read.value);
    assert_eq!(read.range, [0.66, 0.70]);
    assert_eq!(read.control, Control::Pair([1.0, 1.0]));
    let limited = reading(&compared, Arm::Four, &control(106.0), &PASS);
    assert!(limited.lifted.is_some_and(|why| why.contains("+6.0 %")));
    let mut other = control(101.0);
    other.report.mix = WriteMix::DOCUMENTS;
    let mixed = reading(&compared, Arm::Four, &other, &PASS);
    assert!(mixed.fault.is_some_and(|why| why.contains("two mixes")));
    let vacuous = reading(&compared, Arm::One, &control(101.0), &PASS);
    assert!(vacuous.short.is_some(), "four indexes' inserts are not one's");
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
        let mut m = Measurements::new();
        let rows = WRITE_GATES.map(|(gate, _)| Row {
            gate,
            reading: clean(value),
            verdict: verdict.clone(),
        });
        publish(&Session { rows: rows.into(), faults: Vec::new(), planted: Vec::new() }, &mut m);
        for (gate, _) in WRITE_GATES {
            assert_eq!(m.measured(&source(gate)), set.then_some(value), "{verdict}");
            assert_eq!(m.failures().iter().any(|why| why.contains(gate)), fails, "{verdict}");
        }
    }
}

/// A pass stands only beside planted reds that read red; a red one stands.
#[test]
fn a_planted_red_that_read_green_withholds_a_pass() {
    let row = |(gate, _), verdict| Row { gate, reading: clean(0.9), verdict };
    let rows = || [row(WRITE_GATES[0], Verdict::Pass), row(WRITE_GATES[1], Verdict::Red)];
    let mut kept = rows();
    withhold(&mut kept, &[]);
    assert_eq!(kept.map(|row| row.verdict), [Verdict::Pass, Verdict::Red]);
    let mut withheld = rows();
    withhold(&mut withheld, &["planted: read PASS".into()]);
    let invalid = Verdict::Invalid("planted: read PASS".into());
    assert_eq!(withheld.map(|row| row.verdict), [invalid, Verdict::Red]);
}

/// The gates file states each bar this module binds, by the source it sets.
#[test]
fn the_gates_file_states_the_write_bars() {
    let path = concat!(env!("CARGO_MANIFEST_DIR"), "/../../docs/milestones/m4.5-gates.toml");
    let gates = crate::gates::load(path).expect("the gates file parses");
    for ((id, _), threshold) in WRITE_GATES.into_iter().zip([0.85, 0.70]) {
        let bar = Bar::of(&gates, id).expect("a write gate");
        assert_eq!((bar.side, bar.threshold), (Side::AtLeast, threshold), "{id}");
        let gate = gates.iter().find(|gate| gate.id == id).expect("a write gate");
        assert_eq!(gate.source, source(id));
        assert_eq!(gate.tier, "linux-reference-box");
        assert!(!gate.informational, "{id} binds");
    }
    assert!(Bar::of(&gates, "idx_write_3").is_err());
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
        ("idx_write_1", Side::AtLeast, 0.85),
        ("idx_write_4", Side::AtLeast, 0.70),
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
    let bound = gates.iter().filter(|gate| gate.source.starts_with("index-rows:")).count();
    assert_eq!(bound, bars.len(), "no gate waits for a row this harness has not");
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
