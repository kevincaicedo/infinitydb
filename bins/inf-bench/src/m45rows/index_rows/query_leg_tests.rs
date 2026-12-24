use crate::finehist::FineHistogram;
use crate::load::split::Split;
use crate::m45rows::ql_talk::Tally;

use super::*;

/// A leg of `ask` on eight cells that answered `per_s` requests of `class` a
/// second, each `ms` after its slot, and whose counters agree with it.
pub(in crate::m45rows::index_rows) fn leg(
    ask: Ask,
    class: QueryClass,
    per_s: u64,
    ms: f64,
) -> QueryRead {
    const SECONDS: u64 = 5;
    let mut tally = Tally::new();
    tally.completed[class as usize] = per_s * SECONDS;
    for _ in 0..1_000 {
        tally.latency[class as usize].record((ms * 1e6) as u64);
    }
    let statements = if class == QueryClass::Get { 0 } else { per_s * SECONDS / 8 };
    (tally.statements, tally.pages) = (statements * 8, statements * 8);
    let cell = CellMoved {
        statements,
        pages: statements,
        legs: 100,
        hits: 0,
        misses: statements,
        inserts: 100,
        scan_legs: 10,
        restarts_epoch: 0,
    };
    QueryRead {
        report: QueryReport {
            ask,
            offered: NonZeroU64::new(per_s),
            tally,
            seconds: SECONDS as f64,
            sent: per_s * SECONDS,
            skipped: 0,
            late: FineHistogram::new(),
            split: Split::new(vec![8; 8]).expect("eight cells"),
            generator_cores: 0.1,
        },
        writes: None,
        cells: vec![cell; 8],
        node_cores: 4.0,
        loops: LoadWindow { cells: Vec::new(), sqes_per_submit: 2.0, p999_us: 1 },
        bytes: [0; 3],
    }
}

fn pages() -> QueryRead {
    leg(Ask::Only(QueryClass::Page), QueryClass::Page, 6_000, 1.0)
}

#[test]
fn a_query_leg_with_a_fault_is_named() {
    assert_eq!(pages().fault(&PASS), None);
    let mut wrong = pages();
    (wrong.report.tally.errors, wrong.report.tally.first_error) = (3, Some("-BUSY".into()));
    let mut uneven = pages();
    uneven.report.split = Split::new(vec![9, 7, 8, 8, 8, 8, 8, 8]).expect("eight cells");
    let mut skewed = pages();
    skewed.cells[2].statements += skewed.cells[2].statements / 8;
    let mut unbatched = leg(Ask::Only(QueryClass::Key), QueryClass::Key, 500_000, 0.1);
    unbatched.report.offered = None;
    for (leg, said) in [
        (wrong, "3 wrong answers, the first: -BUSY"),
        (uneven, "cell 0 holds 9 connections"),
        (skewed, "cell 2 coordinated +11 % of the mean"),
        (unbatched, "sqes/submit 2.0, under 8"),
    ] {
        let fault = leg.fault(&PASS).expect("a fault");
        assert!(fault.contains(said), "{fault}");
    }
    let mut closed = leg(Ask::Only(QueryClass::Key), QueryClass::Key, 500_000, 0.1);
    closed.report.offered = None;
    assert_eq!(closed.fault(&SMOKE), None, "a shared box says nothing of its batches");
}

/// A cell's share is bounded on both sides, and a point's is not read: an
/// open loop's connections come to their cells evenly by the split alone.
#[test]
fn a_page_legs_cells_coordinate_evenly() {
    let mut behind = pages();
    behind.cells[7].statements -= behind.cells[7].statements / 8;
    assert!(behind.fault(&PASS).is_some_and(|why| why.contains("cell 7 coordinated -11 %")));
    let mut points = leg(Ask::Only(QueryClass::Key), QueryClass::Key, 8_000, 1.0);
    points.cells[7].statements /= 2;
    assert_eq!(points.fault(&PASS), None);
}

#[test]
fn a_page_leg_short_of_a_cell_a_write_or_a_count_is_vacuous() {
    let eight = NonZeroUsize::new(8).expect("cells");
    let short = |leg: &QueryRead| leg.short_of_pages(eight).unwrap_or_default();
    assert_eq!(short(&pages()), "");
    let mut narrow = pages();
    narrow.cells.truncate(4);
    for cell in &mut narrow.cells {
        (cell.statements, cell.pages) = (cell.statements * 2, cell.pages * 2);
    }
    assert_eq!(short(&narrow), "4 cells ran a leg, the row's node has 8");
    let mut idle = pages();
    idle.cells[5].legs = 0;
    assert_eq!(short(&idle), "7 cells ran a leg, the row's node has 8");
    let mut still = pages();
    still.cells[3].inserts = 0;
    assert_eq!(short(&still), "no index moved on cell 3 while the pages were read");
    let mut uncounted = pages();
    uncounted.report.tally.pages += 1;
    assert_eq!(short(&uncounted), "query_pages moved 30000, the client counts 30001");
    let mut unasked = pages();
    unasked.report.tally.statements -= 1;
    assert_eq!(short(&unasked), "query_statements moved 30000, the client counts 29999");
}

/// A uniform leg's texts compile and a repeated one's do not; which of the
/// two a leg owes is its own.
#[test]
fn a_points_leg_owes_new_texts_or_repeated_ones() {
    let mut uniform = leg(Ask::Only(QueryClass::Equality), QueryClass::Equality, 8_000, 1.0);
    assert_eq!(uniform.short_of_points(99), None);
    let statements = uniform.cells[0].statements;
    for cell in &mut uniform.cells {
        (cell.misses, cell.hits) = (statements * 98 / 100, statements * 2 / 100);
    }
    let why = "equality: 39200 cache misses of 40000 statements";
    assert_eq!(uniform.short_of_points(99).as_deref(), Some(why));
    let mut hot = leg(Ask::HotTexts, QueryClass::Equality, 8_000, 1.0);
    assert!(hot.short_of_points(99).is_some_and(|why| why.contains("0 cache hits")));
    for cell in &mut hot.cells {
        (cell.misses, cell.hits) = (0, cell.statements);
    }
    assert_eq!(hot.short_of_points(99), None);
    let get = leg(Ask::Only(QueryClass::Get), QueryClass::Get, 8_000, 1.0);
    assert_eq!(get.short_of_points(99), None, "JSON.GET is no statement");
    let none = leg(Ask::Only(QueryClass::Get), QueryClass::Get, 0, 1.0);
    assert!(none.short_of_points(99).is_some_and(|why| why.contains("no answer")));
}

#[test]
fn a_mix_owes_each_class_and_a_scan_leg() {
    let ask = Ask::Mixed { equalities: 60, pages: 30 };
    let mut mix = leg(ask, QueryClass::Equality, 1_000, 1.0);
    let missing = |mix: &QueryRead| mix.short_of_mix().unwrap_or_default();
    assert_eq!(missing(&mix), "no page in the mix");
    mix.report.tally.completed[QueryClass::Page as usize] = 1;
    assert_eq!(missing(&mix), "no .SCAN page in the mix");
    mix.report.tally.completed[QueryClass::Scan as usize] = 1;
    assert_eq!(missing(&mix), "");
    for cell in &mut mix.cells {
        cell.scan_legs = 0;
    }
    assert_eq!(missing(&mix), "no scan leg ran");
}

/// The estimator over three replicates of a leg run twice.
#[test]
fn a_paired_row_is_the_median_of_its_pairs_means() {
    let Paired { value, control, range } = paired(&[[10.0, 12.0], [20.0, 30.0], [14.0, 12.0]]);
    assert_eq!((value, range), (13.0, [11.0, 25.0]));
    assert_eq!(control, Control::Pair([14.0, 12.0]));
}

/// A row inside its budget of its bar runs its replicates once more, beside
/// the first ones, and no more than once.
#[test]
fn an_unresolved_row_reads_twice_its_replicates() {
    let read = |verdict: fn(usize) -> Verdict| {
        let mut ran = Vec::new();
        let replicate = |at: usize, _: &mut Log| {
            ran.push(at);
            Ok(at)
        };
        let reading = Reading {
            fault: None,
            short: None,
            generator: None,
            bound: Bound::Lowers,
            control: Control::Pair([1.0, 1.0]),
            value: 1.0,
            range: [1.0, 1.0],
        };
        let judge = |read: &[usize]| {
            vec![Row { gate: "a", reading: reading.clone(), verdict: verdict(read.len()) }]
        };
        let all = until_decided(3, &mut Log::default(), replicate, judge).expect("replicates");
        assert_eq!(all, ran, "every replicate is read, in order");
        all.len()
    };
    assert_eq!(read(|_| Verdict::Unresolved), 6);
    assert_eq!(read(|_| Verdict::Red), 3);
    assert_eq!(read(|count| if count > 3 { Verdict::Pass } else { Verdict::Unresolved }), 6);
}

/// A counter that went back is a node that restarted under the leg.
#[test]
fn counters_move_a_cell_at_a_time_and_never_back() {
    let before = [[1, 2, 3, 4, 5, 6, 7, 8], [10; 8]];
    let after = [[2, 4, 6, 8, 10, 12, 14, 16], [10; 8]];
    let read = moved(&before, &after).expect("counters");
    let CellMoved { statements, pages, legs, hits, misses, inserts, scan_legs, restarts_epoch } =
        read[0];
    assert_eq!([statements, pages, legs, hits], [1, 2, 3, 4]);
    assert_eq!([misses, inserts, scan_legs, restarts_epoch], [5, 6, 7, 8]);
    assert_eq!(read[1].statements, 0);
    let back = moved(&after, &before).expect_err("a counter went back");
    assert_eq!(back, "query_statements went back");
}
