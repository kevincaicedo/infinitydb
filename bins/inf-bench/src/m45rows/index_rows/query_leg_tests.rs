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
    tally.owed = 1;
    (tally.statements, tally.pages) = (statements * 8, statements * 8);
    let cell = CellMoved {
        statements,
        pages: statements,
        legs: statements * 8,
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
            turns: Some(TurnsRead { seed: Some(1), turns: 474, drawn: 474, apart_least: 49 }),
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

/// A write leg over connections `split` over the cells that read nothing.
pub(in crate::m45rows::index_rows) fn writes(split: Vec<usize>) -> WriteReport {
    WriteReport {
        mix: WriteMix::GATE,
        offered: NonZeroU64::new(80_000),
        ops_per_s: 0.0,
        acked: Acked::default(),
        latency: crate::m45rows::ql_load::ClassLatency::new(),
        errors: 0,
        first_error: None,
        past_slot: false,
        split: Split::new(split).expect("a split"),
        generator_cores: 0.1,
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
    assert_eq!(behind.fault_of_the_run(&PASS), None, "past capacity a cell turns at its own speed");
    let mut points = leg(Ask::Only(QueryClass::Key), QueryClass::Key, 8_000, 1.0);
    points.cells[7].statements /= 2;
    assert_eq!(points.fault(&PASS), None);
}

#[test]
fn a_page_leg_short_of_a_cell_a_write_or_a_count_is_vacuous() {
    let eight = NonZeroUsize::new(8).expect("cells");
    let short = |leg: &QueryRead| leg.short_of_pages(eight, &PASS).unwrap_or_default();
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
    let mut seldom = pages();
    seldom.cells[5].legs = 26_999;
    assert_eq!(short(&seldom), "7 cells ran a leg, the row's node has 8", "of 30,000 pages");
    seldom.cells[5].legs = 27_000;
    assert_eq!(short(&seldom), "");
    let mut blind = pages();
    blind.report.tally.owed = 0;
    assert_eq!(short(&blind), "no page was read against the corpus");
    assert_eq!(blind.short_of_pages(eight, &SMOKE), None);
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
    let mut uncounted = leg(Ask::Only(QueryClass::Key), QueryClass::Key, 8_000, 1.0);
    uncounted.report.tally.statements += 1;
    let why = "$key: query_statements moved 40000, the client counts 40001";
    assert_eq!(uncounted.short_of_points(99).as_deref(), Some(why));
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
        let judge = |read: &[usize]| {
            vec![Row { gate: "a", reading: alike(1.0), verdict: verdict(read.len()) }]
        };
        let mut log = Log::default();
        let all = until_decided(3, &mut log, replicate, judge).expect("replicates");
        assert_eq!(all, ran, "every replicate is read, in order");
        assert_eq!(log.notes.len(), usize::from(all.len() > 3), "told where it ran once more");
        all.len()
    };
    assert_eq!(read(|_| Verdict::Unresolved), 6);
    assert_eq!(read(|_| Verdict::Red), 3);
    assert_eq!(read(|count| if count > 3 { Verdict::Pass } else { Verdict::Unresolved }), 6);
    // A smoke's one replicate decides no row, so it is not run again.
    let once = until_decided(
        1,
        &mut Log::default(),
        |at, _| Ok(at),
        |_| {
            let bar = Bar { side: Side::AtMost, threshold: 1.0 };
            vec![Judge::at("a", bar, 5.0).row(alike(1.0))]
        },
    );
    assert_eq!(once, Ok(vec![0]));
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

/// The writes beside a leg are part of it: what they were refused, or left
/// undone, is the leg's fault.
#[test]
fn a_fault_of_the_writes_beside_a_leg_is_the_legs() {
    let beside = |writes: WriteReport| {
        let mut leg = pages();
        leg.writes = Some(writes);
        leg.fault(&PASS)
    };
    let clean = || writes(vec![2; 8]);
    assert_eq!(beside(clean()), None);
    let refused = WriteReport { errors: 3, first_error: Some("-OOM".into()), ..clean() };
    let past = WriteReport { past_slot: true, ..clean() };
    let uneven = writes(vec![3, 1, 2, 2, 2, 2, 2, 2]);
    for (writes, said) in [
        (refused, "page, its writes: 3 refused: -OOM"),
        (past, "page, its writes: the end of the op slot"),
        (uneven, "page, its writes: cell 0 holds 3 connections, its share is 2"),
    ] {
        assert_eq!(beside(writes).as_deref(), Some(said));
    }
}

/// Writes under the rate the row offers them at are a lighter load than its
/// own; a closed write leg offers none.
#[test]
fn writes_short_of_their_rate_are_named() {
    let light = |ops_per_s, offered| {
        let mut leg = pages();
        let offered = NonZeroU64::new(offered);
        leg.writes = Some(WriteReport { ops_per_s, offered, ..writes(vec![2; 8]) });
        leg.light_writes(&PASS)
    };
    assert_eq!(light(76_100.0, 80_000), None);
    let said = "the writes beside the pages: 75900/s of 80000 offered";
    assert_eq!(light(75_900.0, 80_000).as_deref(), Some(said));
    assert_eq!(light(1.0, 0), None);
    assert_eq!(pages().light_writes(&PASS), None);
}

/// A closed leg's batches are read at eight a submission, that one in.
#[test]
fn a_closed_legs_batches_are_read_at_their_bar() {
    let mut closed = leg(Ask::Only(QueryClass::Key), QueryClass::Key, 500_000, 0.1);
    closed.report.offered = None;
    closed.loops.sqes_per_submit = SQES_PER_SUBMIT_MIN;
    assert_eq!(closed.fault(&PASS), None);
}

/// A leg's line says how it was driven, a class that answered nothing is not
/// in it, and what its writes came to is.
#[test]
fn a_legs_line_says_what_was_asked_and_what_came() {
    let point = leg(Ask::Only(QueryClass::Key), QueryClass::Key, 500_000, 0.1).to_string();
    assert!(point.starts_with("$key, 64x16, 500000/s offered: 2500000 sent, 0 skipped"), "{point}");
    assert!(point.contains(" · $key 500000/s, p50/p99/p99.9 100.") && !point.contains("JSON.GET"));
    let mut page = pages();
    page.report.offered = None;
    page.writes = Some(writes(vec![2; 8]));
    let page = page.to_string();
    assert!(page.starts_with("page, 64x1, closed loop · page 6000/s"), "{page}");
    assert!(page.contains(" · writes 0/s · legs a cell 30000/30000/"), "{page}");
}

/// A reading of `value` whose control pair reads alike.
fn alike(value: f64) -> Reading {
    Reading {
        fault: None,
        short: None,
        lifted: None,
        lowered: None,
        control: Control::Pair([value; 2]),
        value,
        range: [value; 2],
    }
}

/// A plant that reads what it was made for is told and is no fault; one that
/// does not is a fault that names both. A row's line carries no verdict.
#[test]
fn a_plants_line_and_its_fault() {
    let bar = Bar { side: Side::AtMost, threshold: 5.0 };
    let judge = Judge::at("ql_page_p99_c8_ms", bar, 5.0);
    let red = |verdict: &Verdict| *verdict == Verdict::Red;
    let mut log = Log::default();
    assert_eq!(expect("a slow page", &judge.row(alike(9.0)), red, "RED", &mut log), None);
    let read = expect("a slow page", &judge.row(alike(1.0)), red, "RED", &mut log);
    assert_eq!(read.as_deref(), Some("planted: a slow page must read RED, read PASS"));
    note_rows(&[judge.row(alike(9.0))], &mut log);
    assert_eq!(
        log.notes,
        [
            "planted, a slow page: 9.0000, RED",
            "planted, a slow page: 1.0000, PASS",
            "ql_page_p99_c8_ms: 9.0000, 9.0000 to 9.0000, control pair 9.0000/9.0000",
        ]
    );
    // Past the bar and the budget, by a second a clock's noise cannot reach.
    assert_eq!(judge.past_bar(), Duration::from_millis(6_250));
    assert_eq!(judge.unpaired(20.0).past_bar(), Duration::from_secs(7));
}
