#![allow(
    clippy::disallowed_methods,
    clippy::disallowed_types,
    reason = "test target: meters, processes and files outside cell code (ADR-0144 D5)"
)]
//! The workload bench's rules, where a check runs them: what its two legs
//! refuse, which dispositions its table can give, and that its points answer
//! as `serde_json` does. The bench itself is built by a check and never run.

#[allow(dead_code)] // the bench's command line uses the rest
#[path = "../benches/workload/points.rs"]
mod points;
#[allow(dead_code)]
#[path = "../benches/workload/reading.rs"]
mod reading;
#[allow(dead_code)]
#[path = "../benches/workload/verdict.rs"]
mod verdict;

#[allow(dead_code)] // shared generator also contains the bench CLI
#[path = "../../../bins/inf-bench/src/doc_corpus.rs"]
mod doc_corpus;

use inf_alloc::CountingAllocator;
use inf_doc::path::EntryMeter;

use points::{Point, Series, Spec, items, specs};
use reading::{Cost, Plant, Reading, Seen, Unit, Unread, Work, judge};

#[global_allocator]
static ALLOC: CountingAllocator = CountingAllocator::new();

const COMMAND: f64 = 9_600.0;

/// What each part of a point is said to cost.
#[derive(Copy, Clone)]
struct Costs {
    an_entry: f64,
    a_byte: f64,
    /// Bytes an append writes, of each it holds.
    written: f64,
}

fn readings(costs: Costs) -> Vec<Reading> {
    let read = |spec: Spec| {
        let Spec { series, width, at } = spec;
        let (entries, bytes) = match series {
            // Items are fewer bytes on the tape than in text, a string as many.
            Series::AppendPacked => (items(series, width), width * 3 / 4),
            Series::AppendPadded => (items(series, width), width),
            Series::Length | Series::Last | Series::Pop => (width, 0),
            Series::Member | Series::MemberAbsent | Series::ElementTape | Series::ElementTree => {
                (at, 0)
            }
        };
        let value = 1_000.0 + costs.an_entry * entries as f64 + costs.a_byte * bytes as f64;
        let written_bytes = (bytes as f64 * costs.written) as u64;
        let work = Work { entries, allocations: 0, requested_bytes: 0, written_bytes };
        let cost = Ok(Cost { value, control: 0.0, spread: 0.0 });
        Reading { spec, text_bytes: width, tape_bytes: width, work, cost }
    };
    specs().into_iter().map(read).collect()
}

/// Each row's disposition, by its curve's name.
fn dispositions(table: &str) -> Vec<(&str, &str)> {
    let rows = table.lines().filter(|line| line.starts_with("| ")).skip(1);
    rows.map(|row| {
        let mut cells = row.trim_matches('|').split('|').map(str::trim);
        (cells.next().expect("a name"), cells.next_back().expect("a disposition"))
    })
    .collect()
}

const REWRITTEN: Costs = Costs { an_entry: 48.0, a_byte: 0.0, written: 1.0 };

/// The rule must be able to say both: a walk of ten instructions an entry is
/// a budget at a thousand entries and one of nine is not, on every curve.
#[test]
fn a_walk_is_a_budget_or_none_by_what_an_entry_costs() {
    for (an_entry, said) in [(48.0, "budget: "), (10.0, "budget: "), (9.0, "non-issue: ")] {
        let read = readings(Costs { an_entry, ..REWRITTEN });
        for unit in [Unit::Instructions, Unit::Nanoseconds] {
            let table = verdict::table(unit, COMMAND, &read);
            let walks: Vec<_> = dispositions(&table)
                .into_iter()
                .filter(|(name, _)| *name != "append, bytes")
                .collect();
            assert_eq!(walks.len(), 7, "{table}");
            for (name, disposition) in walks {
                assert!(disposition.starts_with(said), "{an_entry}: {name}: {disposition}");
            }
        }
    }
    let table = verdict::table(Unit::Instructions, COMMAND, &readings(REWRITTEN));
    assert!(table.contains("| member lookup | 1000 + 48.00 per key |"), "{table}");
    assert!(table.contains("+0.0 % off the line"), "{table}");
    assert!(table.contains("budget: past 200 elements it costs a second command"), "{table}");
}

/// A document whose walk is gone charges no entry and has no width.
#[test]
fn a_walk_that_costs_nothing_is_no_issue() {
    let table = verdict::table(
        Unit::Instructions,
        COMMAND,
        &readings(Costs { an_entry: 0.0, ..REWRITTEN }),
    );
    for (name, disposition) in dispositions(&table) {
        let expected = if name == "append, bytes" { "budget: " } else { "non-issue: " };
        assert!(disposition.starts_with(expected), "{name}: {disposition}");
    }
}

#[test]
fn an_appends_bytes_are_judged_by_the_image_or_by_the_clock() {
    let said = |unit, costs| {
        let table = verdict::table(unit, COMMAND, &readings(costs));
        let rows = dispositions(&table);
        let (_, said) = rows.iter().find(|(name, _)| *name == "append, bytes").expect("the row");
        said.split(':').next().expect("a word").to_string()
    };
    // 8 MiB written, or a sixty-fifth of it: 128 KiB and a little under.
    assert_eq!(said(Unit::Instructions, REWRITTEN), "budget");
    let patched = Costs { written: 1.0 / 65.0, ..REWRITTEN };
    assert_eq!(said(Unit::Instructions, patched), "non-issue");
    // One command at 1 MiB is 0.0092 a byte.
    assert_eq!(said(Unit::Nanoseconds, Costs { a_byte: 0.010, ..REWRITTEN }), "budget");
    assert_eq!(said(Unit::Nanoseconds, Costs { a_byte: 0.009, ..REWRITTEN }), "non-issue");
}

/// The packed document is the smaller image, so a clock's price of the bytes
/// it spares is no part of its walk's.
#[test]
fn an_appends_walk_is_priced_beside_as_many_bytes() {
    let read = readings(Costs { a_byte: 0.04, ..REWRITTEN });
    let table = verdict::table(Unit::Nanoseconds, COMMAND, &read);
    assert!(table.contains("| append, items | 48.00 per item walked |"), "{table}");
}

/// A curve with a point missing has no disposition, whichever point it is.
#[test]
fn a_point_with_no_cost_leaves_its_curve_unread() {
    let ends = |series, width, at| Spec { series, width, at };
    for (name, spec) in [
        ("member lookup", ends(Series::Member, 5_000, 2_500)),
        ("array length", ends(Series::Length, 100, 99)),
        ("pop of the last", ends(Series::Pop, 20_000, 19_999)),
        ("append, items", ends(Series::AppendPacked, 8 << 20, 8 << 20)),
        ("append, bytes", ends(Series::AppendPadded, 64 << 10, 64 << 10)),
    ] {
        let mut read = readings(REWRITTEN);
        read.iter_mut().find(|read| read.spec == spec).expect("a point").cost =
            Err(Unread::Answers);
        let table = verdict::table(Unit::Instructions, COMMAND, &read);
        let rows = dispositions(&table);
        let (_, said) = rows.iter().find(|(row, _)| *row == name).expect("the row");
        assert!(said.starts_with("UNREAD"), "{name}: {said}");
    }
}

/// Legs a twentieth apart are refused in both units, and so are samples that
/// spread: the plant of each run is held to the first check alone.
#[test]
fn legs_that_disagree_are_no_cost() {
    for unit in [Unit::Instructions, Unit::Nanoseconds] {
        let even = [1_000.0; 8];
        assert_eq!(judge(unit, &even, &even).expect("agreed").value, 1_000.0);
        assert!(matches!(judge(unit, &even, &[1_050.0; 8]), Err(Unread::Legs { .. })));
        let wide = [900.0, 900.0, 900.0, 1_000.0, 1_000.0, 1_100.0, 1_100.0, 1_100.0];
        assert!(matches!(judge(unit, &wide, &wide), Err(Unread::Spread { .. })));
        assert_eq!(judge(unit, &[0.0; 8], &[0.0; 8]).expect_err("nothing read"), Unread::NoCost);
    }
}

/// A plant is missed where both legs are steady and the control passed them;
/// legs that a loud box spreads say nothing of the control.
#[test]
fn a_plant_is_seen_missed_or_drowned() {
    let seen = |a: &[f64], b: &[f64]| Plant::slower(Unit::Nanoseconds, a, b).seen;
    let even = [1_000.0; 8];
    assert_eq!(seen(&even, &[1_050.0; 8]), Seen::Yes);
    assert_eq!(seen(&even, &even), Seen::No);
    let wide = [900.0, 900.0, 900.0, 1_000.0, 1_000.0, 1_100.0, 1_100.0, 1_100.0];
    assert_eq!(seen(&even, &wide), Seen::Loud);
    assert_eq!(seen(&wide, &even), Seen::Loud);
}

/// A missed plant is red whatever else was read; a loud box or a point with
/// no cost is no verdict.
#[test]
fn a_run_ends_red_unread_or_green() {
    let whole = readings(REWRITTEN);
    let mut short = readings(REWRITTEN);
    short[0].cost = Err(Unread::Answers);
    let plant = |seen| Plant { name: "a plant", seen, said: String::new() };
    let ends = |seen, read: &[Reading]| reading::exit_code(&[plant(Seen::Yes), plant(seen)], read);
    assert_eq!([ends(Seen::Yes, &whole), ends(Seen::Yes, &short)], [0, 2]);
    assert_eq!([ends(Seen::Loud, &whole), ends(Seen::Loud, &short)], [2, 2]);
    assert_eq!([ends(Seen::No, &whole), ends(Seen::No, &short)], [1, 1]);
}

/// The points under a mebibyte: the 8 MiB ones answer in each run of the
/// bench, whose readings hold every answer to the same parser.
#[test]
fn the_points_answer_as_serde_json_does() {
    let small = specs().into_iter().filter(|spec| spec.width < 1 << 20);
    for spec in small {
        let point = Point::build(spec);
        assert_eq!(point.run(&mut EntryMeter::new()).digest, point.expected, "{spec:?}");
    }
}
