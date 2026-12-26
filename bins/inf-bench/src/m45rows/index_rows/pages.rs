//! The page rows: 100-item pages of a range over an indexed value, read while
//! the gate's write mix moves the same documents.
//!
//! A statement is followed for four pages by its cursor, so a connection has
//! one page in flight and the schedule's connections are many: a page's
//! latency counts from the slot it was due at. On eight cells every page is an
//! all-cell scatter; one cell has no peer to ask. Every page is read by the
//! generator's oracle ([`crate::m45rows::ql_talk`]).
//!
//! Engagement is the node's: `query_legs` moved on every cell the row's node
//! has, and so did the index's inserts. Planted in every session: the same leg
//! with no write beside it, and on a node of four cells, each `VACUOUS`; and a
//! leg whose connections stand where the kernel put them, `INVALID`.
//!
//! The mix, printed and gated by nothing: equalities, ranges and `.SCAN`
//! statements under the same writes, a latency a class, and the statements a
//! rebuilt table restarted.

use crate::load::split::Placement;
use crate::m45rows::ql_talk::{Ask, QueryClass};

use super::query_leg::{
    Judge, Leg, Paired, QueryRead, WIDE, expect, generator_of, note_rows, paired, until_decided,
    vacuous_for,
};
use super::*;

pub(super) const EIGHT_CELLS: NonZeroUsize = NonZeroUsize::new(8).expect("cells");
/// Pages, and writes beside them, a second offered: a hundredth over the bar.
const PAGES_EIGHT_CELLS: u64 = 6_060;
const WRITES_EIGHT_CELLS: u64 = 80_000;
const PAGES_ONE_CELL: u64 = 750;
const WRITES_ONE_CELL: u64 = 10_000;
/// Connections of the one-cell legs: a slot of each every 21 ms, ten times the
/// bar.
const NARROW: usize = 16;
/// The mix's requests a second, a page of a statement each: two thirds of the
/// page row's.
const MIX_RATE: u64 = 4_000;
const MIX: Ask = Ask::Mixed { equalities: 60, pages: 30 };
/// Statements a rebuilt table may restart, of a hundred.
const RESTARTS_PERCENT: u64 = 1;

const PAGES_BUDGET_PERCENT: f64 = 0.5;
const P99_BUDGET_PERCENT: f64 = 5.0;

/// The documents of the four-cell node the participants' plant reads.
const PLANT_DOCUMENTS_MAX: u64 = 100_000;

/// A page row's shape.
#[derive(Clone, Copy)]
struct Shape {
    /// The cells the row's node must have.
    cells: NonZeroUsize,
    leg: Leg,
}

impl Shape {
    fn eight_cells(size: &Size) -> Shape {
        let rates = (PAGES_EIGHT_CELLS, WRITES_EIGHT_CELLS);
        Shape { cells: EIGHT_CELLS, leg: page_leg(rates, WIDE, size.pages_leg) }
    }

    fn one_cell(size: &Size) -> Shape {
        let rates = (PAGES_ONE_CELL, WRITES_ONE_CELL);
        Shape { cells: NonZeroUsize::MIN, leg: page_leg(rates, NARROW, size.page_one_cell_leg) }
    }

    fn reading(
        self,
        read: &[[QueryRead; 2]],
        size: &Size,
        of: impl Fn(&QueryRead) -> f64,
    ) -> Reading {
        let legs = || read.iter().flatten();
        let pairs: Vec<[f64; 2]> =
            read.iter().map(|[first, second]| [of(first), of(second)]).collect();
        let Paired { value, control, range } = paired(&pairs);
        Reading {
            fault: legs().find_map(|leg| leg.fault(size)),
            short: legs().find_map(|leg| leg.short_of_pages(self.cells, size)),
            lifted: legs().find_map(|leg| leg.light_writes(size)),
            lowered: generator_of(legs()),
            control,
            value,
            range,
        }
    }

    /// One leg alone as this row reads it: a plant's.
    fn alone(self, leg: QueryRead, size: &Size) -> Reading {
        let value = pages_a_second(&leg);
        Reading {
            fault: leg.fault(size),
            short: leg.short_of_pages(self.cells, size),
            lifted: leg.light_writes(size),
            lowered: None,
            control: Control::Pair([value, value]),
            value,
            range: [value, value],
        }
    }
}

fn page_leg((pages, writes): (u64, u64), connections: usize, duration: Duration) -> Leg {
    Leg {
        ask: Ask::Only(QueryClass::Page),
        offered: Some(pages),
        connections,
        placement: Placement::Balance,
        timed: true,
        writes: Some(writes),
        duration,
    }
}

fn pages_a_second(leg: &QueryRead) -> f64 {
    leg.per_s(QueryClass::Page)
}

fn page_p99_ms(leg: &QueryRead) -> f64 {
    leg.ms(QueryClass::Page, 99.0)
}

/// Node B: points on the corpus as it was filled, then pages under writes,
/// then the mix, and the plants of each.
pub(super) fn queries_session(run: &Run<'_>, dir: &str, log: &mut Log) -> Result<Session, String> {
    let size = run.size;
    let shape = Shape::eight_cells(size);
    let rate = Judge::of(run, "ql_pages_c8", PAGES_BUDGET_PERCENT)?;
    let p99 = Judge::of(run, "ql_page_p99_c8_ms", P99_BUDGET_PERCENT)?;
    let mut node =
        Node::launch(run.infinityd, &format!("{dir}/b"), (EIGHT_CELLS, size.documents), size)?;
    node.namespace("docs", &FIELDS[..INDEXED], log)?;
    let Session { mut rows, mut faults, mut planted } = points::rows(run, &mut node, log)?;
    let judge = |read: &[[QueryRead; 2]]| {
        vec![
            rate.row(shape.reading(read, size, pages_a_second)),
            p99.row(shape.reading(read, size, page_p99_ms)),
        ]
    };
    let read = until_decided(
        size.pure_replicates,
        log,
        |at, log| node.queries(at, [shape.leg, shape.leg], log),
        judge,
    )?;
    let pages = judge(&read);
    note_rows(&pages, log);
    rows.extend(pages);
    faults.extend(mix(&mut node, size, log)?);
    planted.extend(mix_without_scans(&mut node, size, log)?);
    planted.extend(still_and_skewed(&mut node, size, (shape, rate), log)?);
    drop(node);
    planted.extend(too_narrow(run, dir, (shape, rate), log)?);
    Ok(Session { rows, faults, planted })
}

/// Node C: pages on one cell, and the leg with no write beside it.
pub(super) fn one_cell_session(run: &Run<'_>, dir: &str, log: &mut Log) -> Result<Session, String> {
    let size = run.size;
    let shape = Shape::one_cell(size);
    let p99 = Judge::of(run, "ql_page_p99_c1_ms", P99_BUDGET_PERCENT)?;
    let documents = size.documents_one_cell;
    let mut node = Node::launch(run.infinityd, dir, (shape.cells, documents), size)?;
    node.namespace("docs", &FIELDS[..1], log)?;
    let judge = |read: &[[QueryRead; 2]]| vec![p99.row(shape.reading(read, size, page_p99_ms))];
    let read = until_decided(
        size.pure_replicates,
        log,
        |at, log| node.queries(at, [shape.leg, shape.leg], log),
        judge,
    )?;
    let rows = judge(&read);
    note_rows(&rows, log);
    let still = still(&mut node, size, shape, log)?;
    let planted = expect("one cell, no write", &p99.row(still), no_write, "VACUOUS", log);
    Ok(Session { rows, faults: Vec::new(), planted: planted.into_iter().collect() })
}

/// `VACUOUS` for the pages no write stood beside.
fn no_write(verdict: &Verdict) -> bool {
    vacuous_for(verdict, "no index moved")
}

/// `shape`'s leg with no write beside it, for as long as a point's.
fn still(node: &mut Node, size: &Size, shape: Shape, log: &mut Log) -> Result<Reading, String> {
    let [still] = node.queries(0, [Leg { writes: None, duration: size.leg, ..shape.leg }], log)?;
    Ok(shape.alone(still, size))
}

fn still_and_skewed(
    node: &mut Node,
    size: &Size,
    (shape, judge): (Shape, Judge),
    log: &mut Log,
) -> Result<Vec<String>, String> {
    let still = judge.row(still(node, size, shape, log)?);
    let leg = Leg { placement: Placement::Observe, duration: size.leg, ..shape.leg };
    let [skewed] = node.queries(0, [leg], log)?;
    let skewed = judge.row(shape.alone(skewed, size));
    let uneven =
        |verdict: &Verdict| matches!(verdict, Verdict::Invalid(why) if why.contains("its share"));
    let faults = [
        expect("pages with no write", &still, no_write, "VACUOUS", log),
        expect("connections where the kernel put them", &skewed, uneven, "INVALID", log),
    ];
    Ok(faults.into_iter().flatten().collect())
}

/// `row`'s leg for a node of half its cells, at a quarter of its load: past
/// their capacity the cells coordinate unevenly, which is named before the
/// cells that are missing.
fn lightly(row: Leg, duration: Duration) -> Leg {
    let quarter = |per_s: Option<u64>| per_s.map(|per_s| per_s / 4);
    Leg { offered: quarter(row.offered), writes: quarter(row.writes), duration, ..row }
}

/// The eight-cell row read on a node of four: every page asks every cell it
/// has, and they are half of the row's.
fn too_narrow(
    run: &Run<'_>,
    dir: &str,
    (shape, judge): (Shape, Judge),
    log: &mut Log,
) -> Result<Option<String>, String> {
    let size = run.size;
    let documents = size.documents.min(PLANT_DOCUMENTS_MAX);
    let mut node = Node::launch(run.infinityd, &format!("{dir}/four"), (CELLS, documents), size)?;
    node.namespace("docs", &FIELDS[..1], log)?;
    let [narrow] = node.queries(0, [lightly(shape.leg, size.leg)], log)?;
    let narrow = judge.row(shape.alone(narrow, size));
    let four = |verdict: &Verdict| vacuous_for(verdict, "4 cells ran a leg");
    Ok(expect("the eight-cell row on four", &narrow, four, "VACUOUS", log))
}

/// A leg of the mix under the page row's writes.
fn mix_leg(ask: Ask, duration: Duration) -> Leg {
    Leg { ask, ..page_leg((MIX_RATE, WRITES_EIGHT_CELLS), WIDE, duration) }
}

/// Scans of the mix that a rebuilt table sent back to their start, past the
/// share a table that grows may cost.
fn too_often_restarted(restarts: u64, statements: u64) -> Option<String> {
    (restarts * 100 > statements * RESTARTS_PERCENT)
        .then(|| format!("the mix: {restarts} of {statements} statements restarted"))
}

/// The mix's legs: why one is no reading, and one whose statements a rebuilt
/// table restarted too often.
fn mix(node: &mut Node, size: &Size, log: &mut Log) -> Result<Vec<String>, String> {
    let mut faults = Vec::new();
    for at in 0..size.pure_replicates {
        let [leg] = node.queries(at, [mix_leg(MIX, size.pages_leg)], log)?;
        let restarts = leg.sum(|cell| cell.restarts_epoch);
        faults.extend(too_often_restarted(restarts, leg.sum(|cell| cell.statements)));
        let broken = leg.fault(size).or_else(|| leg.short_of_mix());
        faults.extend(broken.map(|why| format!("the mix: {why}")));
    }
    Ok(faults)
}

/// The mix's plant: a class left out must be missed.
fn mix_without_scans(
    node: &mut Node,
    size: &Size,
    log: &mut Log,
) -> Result<Option<String>, String> {
    let without = Ask::Mixed { equalities: 60, pages: 40 };
    let [leg] = node.queries(0, [mix_leg(without, size.leg)], log)?;
    let short = leg.short_of_mix();
    let shown = short.as_deref().unwrap_or("nothing short");
    log.note(format!("planted, the mix with no .SCAN: {shown}"));
    let missed = short.is_some_and(|why| why.contains(QueryClass::Scan.name()));
    Ok((!missed).then(|| "planted: the mix with no .SCAN must be short of it".to_owned()))
}

#[cfg(test)]
mod tests {
    use super::super::query_leg::tests::leg;
    use super::*;

    fn page(per_s: u64, ms: f64) -> QueryRead {
        leg(Ask::Only(QueryClass::Page), QueryClass::Page, per_s, ms)
    }

    fn judged(reading: &Reading, side: Side, threshold: f64, budget: f64) -> Verdict {
        verdict(reading, Bar { side, threshold }, budget)
    }

    /// The row's two gates are read of one pair of legs, each with its own
    /// budget: a pair 2 % apart in pages decides a p99 and no rate.
    #[test]
    fn a_page_leg_is_read_by_its_rate_and_by_its_p99() {
        let shape = Shape::eight_cells(&PASS);
        let read = |per_s: [u64; 2], ms| {
            let pair = per_s.map(|per_s| page(per_s, ms));
            [pages_a_second, page_p99_ms]
                .map(|of| shape.reading(std::slice::from_ref(&pair), &PASS, of))
        };
        let verdicts = |[rate, p99]: [Reading; 2]| {
            [
                judged(&rate, Side::AtLeast, 6_000.0, PAGES_BUDGET_PERCENT),
                judged(&p99, Side::AtMost, 5.0, P99_BUDGET_PERCENT),
            ]
        };
        assert!(shape.leg.timed, "a latency is read, so its slots are met by a spin");
        assert_eq!(verdicts(read([6_056, 6_056], 4.0)), [Verdict::Pass, Verdict::Pass]);
        assert_eq!(verdicts(read([5_000, 5_000], 6.0)), [Verdict::Red, Verdict::Red]);
        let [apart, p99] = verdicts(read([6_056, 5_936], 4.0));
        assert!(matches!(apart, Verdict::Void(_)), "{apart}");
        assert_eq!(p99, Verdict::Pass);
    }

    /// The plants: no write beside the pages, a node of four cells, and
    /// connections the kernel placed.
    /// Half the cells hold less than half the row's load: a page asks each of
    /// them for twice the items. Offered whole, half its slots are skipped.
    #[test]
    fn the_leg_of_too_few_cells_is_no_load_to_them() {
        let row = Shape::eight_cells(&PASS).leg;
        let Leg { offered, writes, connections, timed, duration, .. } = lightly(row, PASS.leg);
        assert_eq!((offered, writes), (Some(1_515), Some(20_000)));
        assert_eq!((connections, timed, duration), (row.connections, row.timed, PASS.leg));
        assert_eq!(lightly(Leg { writes: None, ..row }, PASS.leg).writes, None);
    }

    #[test]
    fn a_mix_restarts_one_statement_in_a_hundred_at_the_most() {
        assert_eq!(too_often_restarted(10, 1_000), None);
        let said = "the mix: 11 of 1000 statements restarted";
        assert_eq!(too_often_restarted(11, 1_000).as_deref(), Some(said));
        assert_eq!(too_often_restarted(0, 0), None);
    }

    #[test]
    fn a_leg_that_is_not_the_rows_reads_vacuous_or_invalid() {
        let shape = Shape::eight_cells(&PASS);
        let read =
            |leg| judged(&shape.alone(leg, &PASS), Side::AtLeast, 6_000.0, PAGES_BUDGET_PERCENT);
        assert_eq!(read(page(6_056, 4.0)), Verdict::Pass);
        let mut still = page(6_056, 4.0);
        for cell in &mut still.cells {
            cell.inserts = 0;
        }
        assert!(no_write(&read(still)));
        // Fewer writes than the row's flatter its pages: a red stands beside
        // them and a pass does not.
        let lightly = |per_s| {
            let mut leg = page(per_s, 4.0);
            let writes = super::super::query_leg::tests::writes(vec![8; 8]);
            leg.writes = Some(WriteReport { ops_per_s: 40_000.0, ..writes });
            leg
        };
        assert!(matches!(read(lightly(6_056)), Verdict::Void(_)));
        assert_eq!(read(lightly(5_000)), Verdict::Red);
        let of_a_pair = shape.reading(&[[page(6_056, 4.0), lightly(6_056)]], &PASS, page_p99_ms);
        let voided = judged(&of_a_pair, Side::AtMost, 5.0, P99_BUDGET_PERCENT);
        assert!(matches!(voided, Verdict::Void(_)), "{voided}");
        let mut skewed = page(6_056, 4.0);
        skewed.report.split =
            crate::load::split::Split::new(vec![9, 7, 8, 8, 8, 8, 8, 8]).expect("eight cells");
        let skewed = read(skewed);
        assert!(matches!(skewed, Verdict::Invalid(_)), "{skewed}");
        let one = Shape::one_cell(&PASS);
        let wide = one.alone(page(6_056, 4.0), &PASS);
        assert!(wide.short.is_some_and(|why| why.contains("8 cells ran a leg")));
    }
}
