//! One query leg on a node: the client's side of it, the counters it moved on
//! each cell, and what makes it no reading.

use std::fmt;
use std::num::NonZeroU64;

use crate::load::split::Placement;
use crate::m45rows::ql_load::{PIPELINE, QueryLoad, QueryReport, Turns, TurnsRead, run_beside};
use crate::m45rows::ql_talk::{Ask, Order, QueryClass, Stored};

use super::*;

/// The connections of a leg whose rate, not latency, is read, and of a page
/// leg on eight cells: eight a cell.
pub(super) const WIDE: usize = 64;

/// How far a cell's share of a page leg's statements may stand from the mean.
const COORDINATED_PERCENT: f64 = 10.0;

/// The pages of a leg a cell must have run a leg for, in percent, where every
/// page asks every cell: a cell that answered a few took no part.
const PARTICIPATION_PERCENT: u64 = 90;

/// How far under their offered rate the writes beside a leg may fall.
const LIGHT_WRITES_PERCENT: f64 = 5.0;

/// The counters a query leg is read against, on each cell.
const MOVED: [&str; 8] = [
    "query_statements",
    "query_pages",
    "query_legs",
    "query_cache_hits",
    "query_cache_misses",
    "idx_maint_inserts",
    "scan_legs",
    "scan_restarts_epoch",
];

/// How far one cell's counters moved over a leg.
#[derive(Clone, Copy, Debug, Default)]
pub(super) struct CellMoved {
    pub(super) statements: u64,
    pub(super) pages: u64,
    pub(super) legs: u64,
    pub(super) hits: u64,
    pub(super) misses: u64,
    pub(super) inserts: u64,
    pub(super) scan_legs: u64,
    pub(super) restarts_epoch: u64,
}

/// What a query leg runs.
#[derive(Clone, Copy)]
pub(super) struct Leg {
    pub(super) ask: Ask,
    /// Requests a second offered; `None` closes the loop.
    pub(super) offered: Option<u64>,
    pub(super) connections: usize,
    pub(super) placement: Placement,
    /// The leg's latencies are read.
    pub(super) timed: bool,
    /// Whose slot is whose, turn by turn.
    pub(super) turns: Turns,
    /// The gate's write mix beside it, in ops a second offered.
    pub(super) writes: Option<u64>,
    pub(super) duration: Duration,
}

pub(super) struct QueryRead {
    pub(super) report: QueryReport,
    pub(super) writes: Option<WriteReport>,
    pub(super) cells: Vec<CellMoved>,
    pub(super) node_cores: f64,
    pub(super) loops: LoadWindow,
    /// RSS, `sum(domains)` and the index trees, which it has no row for.
    pub(super) bytes: [u64; 3],
}

impl Node {
    pub(super) fn query(&mut self, leg: Leg) -> Result<QueryRead, String> {
        let slot = self.slot();
        if leg.ask.reads_ranges() && self.order.is_none() {
            self.order = Some(Order::of(&self.corpus, self.documents));
        }
        let before = self.counters(MOVED)?;
        let loops_before = self.scraper.fresh()?;
        let (began, ticks_before) = (Instant::now(), self.process()?.cpu_ticks());
        let queries = QueryLoad {
            port: self.guard.port,
            cells: self.cells,
            placement: leg.placement,
            connections: leg.connections,
            ask: leg.ask,
            offered: leg.offered.and_then(NonZeroU64::new),
            timed: leg.timed,
            turns: leg.turns,
            stored: Stored {
                corpus: &self.corpus,
                documents: self.documents,
                touched: &self.touched,
                order: self.order.as_ref(),
            },
            stream: slot,
        };
        let writes = leg.writes.map(|offered| WriteLoad {
            port: self.guard.port,
            cells: self.cells,
            namespace: "docs",
            connections: leg.connections,
            warmup: self.size.warmup,
            duration: leg.duration,
            stream: &self.stream,
            mix: WriteMix::GATE,
            slot,
            offered: NonZeroU64::new(offered),
            touched: Some(&self.touched),
        });
        let (report, writes) =
            run_beside(&queries, writes.as_ref(), (self.size.warmup, leg.duration))?;
        let (after, elapsed_s) = (self.process()?, began.elapsed().as_secs_f64());
        let loops = LoadWindow::between(&loops_before, &self.scraper.fresh()?)?;
        let cells = moved(&before, &self.counters(MOVED)?)?;
        let infos = self.scraper.info(&[])?;
        let ticks = (after.cpu_ticks() - ticks_before) as f64;
        Ok(QueryRead {
            report,
            writes,
            cells,
            node_cores: ticks / CLOCK_TICKS_PER_S as f64 / elapsed_s,
            loops,
            bytes: [
                after.rss_bytes(),
                attributed_bytes(&infos),
                sum_field(&infos, "idx_tree_bytes"),
            ],
        })
    }

    /// Runs `legs` in order, or in the opposite one in an odd replicate, and
    /// returns them in the order given.
    pub(super) fn queries<const N: usize>(
        &mut self,
        replicate: usize,
        legs: [Leg; N],
        log: &mut Log,
    ) -> Result<[QueryRead; N], String> {
        let mut read: [Option<QueryRead>; N] = std::array::from_fn(|_| None);
        for at in order(N, replicate) {
            let leg = self.query(legs[at])?;
            log.leg(&format!("replicate {replicate}"), &leg);
            read[at] = Some(leg);
        }
        Ok(read.map(|leg| leg.expect("every leg ran")))
    }
}

fn moved(before: &[[u64; 8]], after: &[[u64; 8]]) -> Result<Vec<CellMoved>, String> {
    before
        .iter()
        .zip(after)
        .map(|(before, after)| {
            let mut by = [0; MOVED.len()];
            for ((by, name), (after, before)) in
                by.iter_mut().zip(MOVED).zip(after.iter().zip(before))
            {
                *by = after.checked_sub(*before).ok_or_else(|| format!("{name} went back"))?;
            }
            let [statements, pages, legs, hits, misses, inserts, scan_legs, restarts_epoch] = by;
            Ok(CellMoved {
                statements,
                pages,
                legs,
                hits,
                misses,
                inserts,
                scan_legs,
                restarts_epoch,
            })
        })
        .collect()
}

impl QueryRead {
    pub(super) fn sum(&self, of: impl Fn(&CellMoved) -> u64) -> u64 {
        self.cells.iter().map(of).sum()
    }

    /// Answers of `class` inside the window, a second.
    pub(super) fn per_s(&self, class: QueryClass) -> f64 {
        self.report.tally.completed[class as usize] as f64 / self.report.seconds
    }

    /// A latency of `class` from its slot, in milliseconds.
    pub(super) fn ms(&self, class: QueryClass, percentile: f64) -> f64 {
        self.report.tally.latency[class as usize].percentile(percentile) as f64 / 1e6
    }

    /// The cells that ran a leg of the leg's pages.
    pub(super) fn participants(&self) -> usize {
        let owed = self.sum(|cell| cell.pages) * PARTICIPATION_PERCENT;
        self.cells.iter().filter(|cell| cell.legs > 0 && cell.legs * 100 >= owed).count()
    }

    /// The writes beside the leg that fell short of the rate offered: its
    /// pages were read under less than the row's load.
    pub(super) fn light_writes(&self, size: &Size) -> Option<String> {
        let writes = self.writes.as_ref()?;
        let offered = writes.offered?.get() as f64;
        let short = (1.0 - writes.ops_per_s / offered) * 100.0;
        let bound = size.budget(LIGHT_WRITES_PERCENT);
        (short > bound).then(|| {
            format!("the writes beside the pages: {:.0}/s of {offered} offered", writes.ops_per_s)
        })
    }

    /// Why an index's statements were read at their busiest coordinator.
    pub(super) fn unevenly_coordinated(&self, size: &Size) -> Option<String> {
        let why = self.off_the_mean(size.budget(COORDINATED_PERCENT))?;
        Some(format!("{}: {why}", self.report.ask.name()))
    }

    /// Why the leg is no reading at all.
    pub(super) fn fault(&self, size: &Size) -> Option<String> {
        self.fault_of_the_run(size).or_else(|| {
            let pages = self.report.ask == Ask::Only(QueryClass::Page);
            pages.then(|| self.unevenly_coordinated(size)).flatten()
        })
    }

    /// [`Self::fault`], but for how evenly the cells coordinated: past capacity
    /// each connection turns as fast as its cell, and no slot evens them out.
    /// How a closed leg batches is read of a box that runs nothing else.
    pub(super) fn fault_of_the_run(&self, size: &Size) -> Option<String> {
        let (tally, of) = (&self.report.tally, self.report.ask.name());
        if let Some(why) = &tally.first_error {
            return Some(format!("{of}: {} wrong answers, the first: {why}", tally.errors));
        }
        if let Some(uneven) = self.report.split.uneven() {
            return Some(format!("{of}: {uneven}"));
        }
        if let Some(writes) = &self.writes {
            if let Some(why) = &writes.first_error {
                return Some(format!("{of}, its writes: {} refused: {why}", writes.errors));
            }
            if writes.past_slot {
                return Some(format!("{of}, its writes: the end of the op slot"));
            }
            if let Some(uneven) = writes.split.uneven() {
                return Some(format!("{of}, its writes: {uneven}"));
            }
        }
        let (closed, quiet) = (self.report.offered.is_none(), size.noise_percent.is_none());
        if closed && quiet && self.loops.sqes_per_submit < SQES_PER_SUBMIT_MIN {
            let read = self.loops.sqes_per_submit;
            return Some(format!("{of}: sqes/submit {read:.1}, under {SQES_PER_SUBMIT_MIN}"));
        }
        None
    }

    /// The first cell whose statements stand past `percent` of the mean: a
    /// node whose coordinators are uneven is read at its busiest cell.
    fn off_the_mean(&self, percent: f64) -> Option<String> {
        let mean = self.sum(|cell| cell.statements) as f64 / self.cells.len() as f64;
        self.cells.iter().enumerate().find_map(|(at, cell)| {
            let off = (cell.statements as f64 / mean - 1.0) * 100.0;
            (off.abs() > percent).then(|| {
                format!("cell {at} coordinated {off:+.0} % of the mean, bound {percent} %")
            })
        })
    }

    /// The node's counters do not say what the client saw.
    fn miscounted(&self) -> Option<String> {
        let tally = &self.report.tally;
        for (name, moved, seen) in [
            ("query_statements", self.sum(|cell| cell.statements), tally.statements),
            ("query_pages", self.sum(|cell| cell.pages), tally.pages),
        ] {
            if moved != seen {
                return Some(format!("{name} moved {moved}, the client counts {seen}"));
            }
        }
        None
    }

    /// What a points leg lacks: its statements, a leg of each where it was to
    /// run, its texts new or repeated as its row says, and an answer.
    pub(super) fn short_of_points(&self, percent: u64) -> Option<String> {
        let of = self.report.ask.name();
        if let Some(why) = self.miscounted() {
            return Some(format!("{of}: {why}"));
        }
        let statements = self.sum(|cell| cell.statements);
        if self.report.ask.asks_every_cell() && self.participants() != self.cells.len() {
            let (ran, cells) = (self.participants(), self.cells.len());
            return Some(format!("{of}: {ran} of {cells} cells ran a leg of each statement"));
        }
        let legs = self.sum(|cell| cell.legs);
        if legs * 100 < statements * PARTICIPATION_PERCENT {
            return Some(format!("{of}: {legs} legs of {statements} statements"));
        }
        let (name, looked_up) = match self.report.ask {
            Ask::HotTexts => ("hits", self.sum(|cell| cell.hits)),
            Ask::Only(QueryClass::Equality | QueryClass::Key) => {
                ("misses", self.sum(|cell| cell.misses))
            }
            Ask::Only(
                QueryClass::Get | QueryClass::Page | QueryClass::Scan | QueryClass::Crowded,
            )
            | Ask::Mixed { .. } => ("", statements),
        };
        if looked_up * 100 < statements * percent {
            return Some(format!("{of}: {looked_up} cache {name} of {statements} statements"));
        }
        let none = self.report.tally.completed.iter().all(|&completed| completed == 0);
        none.then(|| format!("{of}: no answer in the window"))
    }

    /// What a page leg lacks: a leg of its pages on each of `cells` cells, an
    /// index that moved on each while they were read, and, but in a smoke whose
    /// few documents are soon all written, a document the corpus still vouches
    /// for: with none the pages were not read against it.
    pub(super) fn short_of_pages(&self, cells: NonZeroUsize, size: &Size) -> Option<String> {
        if let Some(why) = self.miscounted() {
            return Some(why);
        }
        let participants = self.participants();
        if participants != cells.get() {
            return Some(format!("{participants} cells ran a leg, the row's node has {cells}"));
        }
        if let Some(cell) = self.cells.iter().position(|cell| cell.inserts == 0) {
            return Some(format!("no index moved on cell {cell} while the pages were read"));
        }
        let blind = size.noise_percent.is_none() && self.report.tally.owed == 0;
        blind.then(|| "no page was read against the corpus".to_owned())
    }

    /// What the mix lacks: an answer of each class, and a scan leg.
    pub(super) fn short_of_mix(&self) -> Option<String> {
        let tally = &self.report.tally;
        let missing = [QueryClass::Equality, QueryClass::Page, QueryClass::Scan]
            .into_iter()
            .find(|&class| tally.completed[class as usize] == 0);
        if let Some(class) = missing {
            return Some(format!("no {} in the mix", class.name()));
        }
        let scans = self.sum(|cell| cell.scan_legs);
        (scans == 0).then(|| "no scan leg ran".to_owned())
    }
}

impl QueryRead {
    /// The order of the slots: what it was drawn from, so a leg can be offered
    /// again as it was, and that it was drawn.
    fn turns_line(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let Some(TurnsRead { seed: Some(seed), turns, drawn, apart_least }) = self.report.turns
        else {
            return Ok(());
        };
        write!(
            f,
            ", the slots' order drawn from seed {seed:#x} in {drawn} of {turns} turns, a \
             connection's {apart_least} apart or more"
        )
    }
}

impl fmt::Display for QueryRead {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let QueryReport { ask, offered, tally, seconds, sent, skipped, late, split, .. } =
            &self.report;
        let connections = split.conns();
        let depth = if ask.follows_cursors() { 1 } else { PIPELINE };
        write!(f, "{}, {connections}x{depth}", ask.name())?;
        match offered {
            Some(rate) => write!(
                f,
                ", {rate}/s offered: {sent} sent, {skipped} skipped, late p50/p99 {}/{} us",
                late.percentile(50.0) / 1_000,
                late.percentile(99.0) / 1_000
            )
            .and_then(|()| self.turns_line(f))?,
            None => f.write_str(", closed loop")?,
        }
        for class in QueryClass::ALL {
            let (count, read) = (tally.completed[class as usize], &tally.latency[class as usize]);
            if count == 0 && read.count() == 0 {
                continue;
            }
            let [p50, p99, p999] = [50.0, 99.0, 99.9].map(|p| read.percentile(p) as f64 / 1e3);
            let rate = count as f64 / seconds;
            let name = class.name();
            write!(f, " · {name} {rate:.0}/s, p50/p99/p99.9 {p50:.1}/{p99:.1}/{p999:.1} us")?;
        }
        if let Some(writes) = &self.writes {
            write!(f, " · writes {:.0}/s", writes.ops_per_s)?;
        }
        let legs: Vec<String> = self.cells.iter().map(|cell| cell.legs.to_string()).collect();
        let [rss, attributed, trees] = self.bytes.map(|bytes| bytes >> 20);
        write!(
            f,
            " · legs a cell {} · {} statements, cache hits {}, misses {} · compared {}, \
             owed {}, written {} · restarts {} · node {:.2} cores · generator {:.2} of {} CPUs · \
             sqes/submit {:.1} · loop p99.9 {} us · RSS {rss} MiB, sum(domains) {attributed} MiB \
             and index trees {trees} MiB · split {} · errors {}",
            legs.join("/"),
            self.sum(|cell| cell.statements),
            self.sum(|cell| cell.hits),
            self.sum(|cell| cell.misses),
            tally.checked,
            tally.owed,
            tally.written,
            tally.restarts,
            self.node_cores,
            self.report.generator_cores,
            generator_cpus(),
            self.loops.sqes_per_submit,
            self.loops.p999_us,
            split_line(split),
            tally.errors,
        )
    }
}

/// A row's estimator over a leg run twice a replicate: the median over the
/// replicates of the pair's mean, each side of the pair by the same rule.
pub(super) struct Paired {
    pub(super) value: f64,
    pub(super) control: Control,
    pub(super) range: [f64; 2],
}

pub(super) fn paired(pairs: &[[f64; 2]]) -> Paired {
    let mut means: Vec<f64> = pairs.iter().map(|[first, second]| (first + second) / 2.0).collect();
    let side = |at: usize| median(&mut pairs.iter().map(|pair| pair[at]).collect::<Vec<f64>>());
    let least = means.iter().copied().reduce(f64::min).unwrap_or(f64::NAN);
    let most = means.iter().copied().reduce(f64::max).unwrap_or(f64::NAN);
    Paired {
        value: median(&mut means),
        control: Control::Pair([side(0), side(1)]),
        range: [least, most],
    }
}

/// A row with two readings: each is judged beside its own control and its own
/// causes. What says one of them did not run is the row's; then a red decides,
/// whatever the other is, and a pass needs both. Alike, the worse is shown.
pub(super) fn both(judge: Judge, readings: [Reading; 2]) -> Row {
    let order = |row: &Row| match row.verdict {
        Verdict::Invalid(_) => 0,
        Verdict::Vacuous(_) => 1,
        Verdict::Red => 2,
        Verdict::Void(_) => 3,
        Verdict::Unresolved => 4,
        Verdict::Pass => 5,
    };
    let [first, second] = readings.map(|reading| judge.row(reading));
    let margin = |row: &Row| judge.bar.margin(row.reading.value);
    let of_first = order(&first).cmp(&order(&second));
    if of_first.then(margin(&first).total_cmp(&margin(&second))).is_le() { first } else { second }
}

/// The most of its CPUs the generator took in any of `legs`.
pub(super) fn generator_of<'a>(legs: impl Iterator<Item = &'a QueryRead>) -> Option<String> {
    let cores = legs.map(|leg| leg.report.generator_cores).fold(0.0, f64::max);
    generator_took(cores, generator_cpus())
}

/// Runs a row's replicates, and once more as many when a verdict of `judge`
/// stands within its budget of its bar.
pub(super) fn until_decided<R>(
    count: usize,
    log: &mut Log,
    mut replicate: impl FnMut(usize, &mut Log) -> Result<R, String>,
    judge: impl Fn(&[R]) -> Vec<Row>,
) -> Result<Vec<R>, String> {
    let mut read = (0..count).map(|at| replicate(at, log)).collect::<Result<Vec<R>, String>>()?;
    let unresolved = |read: &[R]| judge(read).iter().any(|row| row.verdict == Verdict::Unresolved);
    if count > 1 && unresolved(&read) {
        log.note("a row reads within its budget of its bar: its replicates run once more".into());
        for at in count..2 * count {
            read.push(replicate(at, log)?);
        }
    }
    Ok(read)
}

/// A gate this module's rows bind, its bar as the gates file states it, and
/// the budget its verdict is read by.
#[derive(Clone, Copy)]
pub(super) struct Judge {
    gate: &'static str,
    bar: Bar,
    budget_percent: f64,
    a_tail: bool,
}

impl Judge {
    pub(super) fn of(
        run: &Run<'_>,
        gate: &'static str,
        budget_percent: f64,
    ) -> Result<Judge, String> {
        Judge::exact(run, gate, run.size.budget(budget_percent))
    }

    /// A row whose readings are seconds: a smoke's noise is none of its
    /// budget.
    pub(super) fn exact(
        run: &Run<'_>,
        gate: &'static str,
        budget_percent: f64,
    ) -> Result<Judge, String> {
        Ok(Judge::at(gate, Bar::of(run.gates, gate)?, budget_percent))
    }

    pub(super) fn at(gate: &'static str, bar: Bar, budget_percent: f64) -> Judge {
        Judge { gate, bar, budget_percent, a_tail: false }
    }

    /// The judge of a tail, which two legs of tens of microseconds read apart
    /// by more than any budget: its pair voids a reading that twice its own
    /// distance would carry past the bar, and no other (ADR-0272 A1.6).
    pub(super) fn of_a_tail(self) -> Judge {
        Judge { a_tail: true, ..self }
    }

    fn stands_clear(self, reading: &Reading) -> bool {
        let clear = |apart| {
            let worse = self.bar.worse(reading.value, 2.0 * apart);
            self.bar.margin(worse) >= self.budget_percent / 100.0
        };
        self.a_tail && reading.control.apart_percent().is_some_and(clear)
    }

    /// The judge of a leg read alone: it has no pair for a smoke's noise to
    /// move apart, so its budget is the row's own.
    pub(super) fn unpaired(self, budget_percent: f64) -> Judge {
        Judge { budget_percent, ..self }
    }

    /// Seconds that a bar of seconds must read red.
    pub(super) fn past_bar(self) -> Duration {
        let over = 1.0 + self.budget_percent / 100.0;
        Duration::from_secs_f64(self.bar.threshold * over + 1.0)
    }

    pub(super) fn row(self, reading: Reading) -> Row {
        let margin_percent = self.budget_percent;
        let control_percent =
            if self.stands_clear(&reading) { f64::INFINITY } else { margin_percent };
        let verdict = verdict(&reading, self.bar, Budget { control_percent, margin_percent });
        Row { gate: self.gate, reading, verdict }
    }
}

/// The rows' readings. Their verdicts are the session's to publish: a smoke has
/// none.
pub(super) fn note_rows(rows: &[Row], log: &mut Log) {
    for Row { gate, reading, .. } in rows {
        let Reading { value, control, range: [least, most], .. } = reading;
        log.note(format!("{gate}: {value:.4}, {least:.4} to {most:.4}, {control}"));
    }
}

/// `VACUOUS`, and for `what` is short: a plant that lacks something else than
/// what was planted proves nothing.
pub(super) fn vacuous_for(verdict: &Verdict, what: &str) -> bool {
    matches!(verdict, Verdict::Vacuous(why) if why.contains(what))
}

/// A plant's fault line when its verdict is not the one it was made for.
pub(super) fn expect(
    what: &str,
    row: &Row,
    wanted: impl Fn(&Verdict) -> bool,
    name: &str,
    log: &mut Log,
) -> Option<String> {
    log.note(format!("planted, {what}: {:.4}, {}", row.reading.value, row.verdict));
    (!wanted(&row.verdict))
        .then(|| format!("planted: {what} must read {name}, read {}", row.verdict))
}

#[cfg(test)]
#[path = "query_leg_tests.rs"]
pub(super) mod tests;
