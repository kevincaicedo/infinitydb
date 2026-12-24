//! The indexed rows on the wire, over one seeded corpus. This file holds what
//! every row shares, the node, the verdict and the report, and the first row:
//! what maintaining an index costs a write, as the rate of one write stream
//! over an indexed namespace against the same stream over an unindexed one,
//! on one node of four cells. The others are its children: a point's latency
//! and rate ([`points`]), a page under writes and a mix of statements
//! ([`pages`]), a build under a foreground ([`backfill`]) and a cold boot
//! ([`boot`]).
//!
//! Three namespaces of one corpus, in memory, hold 0, 1 and 4 indexes. In
//! memory because an index writes no log record: a durable namespace adds the
//! same bytes to every arm, can only raise the ratio, and its device could
//! saturate before the cells do. A replicate runs the gate's mix on the
//! unindexed namespace, on the two indexed ones and on the unindexed one
//! again, every other replicate in the opposite order; a row reads the median
//! over its replicates of its arm over the mean of that replicate's two
//! control legs. The two pure classes, whole documents and path writes, are
//! printed beside it and gated by nothing.
//!
//! [`verdict`] reads a row in one order, the first condition that holds
//! deciding: a fault, an index that did not move as the acknowledged writes
//! owe, a generator that was the limit, a control pair apart by more than the
//! budget, and only then the bar. The budget is fixed here, before a reading;
//! the pair's own difference never decides, or one lucky pair would.
//!
//! Every session reads two planted reds: whole documents under eight indexes,
//! which must be `RED` against the four-index bar, and the unindexed leg read
//! as the one-index one, which must be `VACUOUS`. No row passes beside one that
//! reads otherwise.
//!
//! `--smoke` runs every leg small, beside other work, and gives no verdict.

mod backfill;
mod boot;
mod pages;
mod points;
mod query_leg;

use std::collections::BTreeMap;
use std::fmt;
use std::num::NonZeroUsize;
use std::ops::Range;
use std::time::{Duration, Instant};

use crate::blobset::GENERATOR_CPU_BAR_PERCENT;
use crate::cli::Flags;
use crate::contention::PIN_STRIDE;
use crate::gaterun::loop_scrape::LoopScraper;
use crate::gaterun::saturation::{SENSITIVITY_PERCENT, probe_connections};
use crate::gaterun::{
    CLOCK_TICKS_PER_S, Measurements, ProcSample, ServerGuard, attributed_bytes, median,
    spawn_serving, sum_field,
};
use crate::gates::Gate;
use crate::index_corpus::{
    Corpus, DOCUMENT_BYTES, FIELDS, Field, INDEXED, RowHeader, SEED, WriteClass, WriteMix,
    WriteStream,
};
use crate::load::split_line;
use crate::loop_histogram::LoadWindow;

use super::ql_load::{Acked, PIPELINE, WriteLoad, WriteReport, fill};
use super::ql_talk::Touched;
use super::scan_storm::{HANG, call, create_ns, field};

const CELLS: NonZeroUsize = NonZeroUsize::new(4).expect("cells");
/// Every node's first cell is on CPU 0 and the next two CPUs on: a performance
/// core a cell, its sibling idle.
pub(super) const NODE_PINS: [&str; 4] = ["--pin-start", "0", "--pin-stride", "2"];
const CONNECTIONS: usize = 64;
/// `sqes/submit` under this on a closed-loop leg is a red tripwire.
const SQES_PER_SUBMIT_MIN: f64 = 8.0;
/// The write rows' budget: how far apart the control pair may read, and how
/// far from its bar a row must read to decide.
const WRITE_BUDGET_PERCENT: f64 = 1.0;
/// The index inserts a leg owes, less the zipf values a write repeats, which
/// move nothing: about 1 % of a zipf field's.
const INSERTS_OWED_PERCENT: u64 = 98;

/// The entries a cell's builds inserted, and its builds not yet over, by the
/// state each is in.
const OPEN_BUILDS: [&str; 5] = [
    "idx_backfill_inserted",
    "idx_backfill_queued",
    "idx_backfill_walking",
    "idx_backfill_parked",
    "idx_backfill_published",
];
/// The sections the index and statement counters are in.
const COUNTERS: [&[u8]; 2] = [b"stats", b"tripwires"];

/// The gates these rows bind, by their arm.
const WRITE_GATES: [(&str, Arm); 2] = [("idx_write_1", Arm::One), ("idx_write_4", Arm::Four)];

/// What a session runs.
struct Size {
    /// Documents of a namespace on a node of several cells, and on the node
    /// of one.
    documents: u64,
    documents_one_cell: u64,
    /// Documents of the namespace a build indexes, and of the arrays its
    /// planted red does.
    fill_documents: u64,
    array_documents: u64,
    /// Documents of the booted image under its checkpoint and after it, and of
    /// the small one with no index.
    boot_documents: u64,
    boot_tail: u64,
    boot_plant_documents: u64,
    warmup: Duration,
    leg: Duration,
    /// A page leg on eight cells and on one, by the pages its percentile
    /// needs past its rank.
    pages_leg: Duration,
    page_one_cell_leg: Duration,
    replicates: usize,
    /// Replicates of a row gated by nothing beside the write row, and of
    /// every query row.
    pure_replicates: usize,
    builds: usize,
    /// Foreground requests a build must hold inside it.
    build_requests: u64,
    /// Statements that must compile, in percent, where every text is new.
    misses_percent: u64,
    /// The most times a plant is read whose verdict decides nothing.
    plant_readings: usize,
    /// The foreground's p99.9 with nothing built, in milliseconds, at which a
    /// build's rows are void.
    idle_p999_ms_max: f64,
    /// A shared box's noise in a smoke, `None` in a pass: it stands for every
    /// row's budget.
    noise_percent: Option<f64>,
}

impl Size {
    /// A row's budget: its own, but in a smoke.
    fn budget(&self, row_percent: f64) -> f64 {
        self.noise_percent.unwrap_or(row_percent)
    }
}

const PASS: Size = Size {
    documents: 2_000_000,
    documents_one_cell: 500_000,
    fill_documents: 8_000_000,
    array_documents: 400,
    boot_documents: 10_000_000,
    boot_tail: 200_000,
    boot_plant_documents: 100_000,
    warmup: Duration::from_secs(1),
    leg: Duration::from_secs(5),
    pages_leg: Duration::from_secs(10),
    page_one_cell_leg: Duration::from_secs(20),
    replicates: 5,
    pure_replicates: 3,
    builds: 5,
    build_requests: 10_000,
    misses_percent: 99,
    plant_readings: 2,
    idle_p999_ms_max: 1.0,
    noise_percent: None,
};

/// Every leg once, small, on a box others use. Its budget and its idle bar are
/// that box's noise: they decide the planted reds alone, which stand further
/// from their bars. A thousand documents repeat a leg's texts, so none of them
/// need compile.
const SMOKE: Size = Size {
    documents: 1_000,
    documents_one_cell: 1_000,
    fill_documents: 1_000,
    array_documents: 200,
    boot_documents: 1_000,
    boot_tail: 100,
    boot_plant_documents: 1_000,
    warmup: Duration::from_millis(250),
    leg: Duration::from_millis(500),
    pages_leg: Duration::from_millis(500),
    page_one_cell_leg: Duration::from_millis(500),
    replicates: 1,
    pure_replicates: 1,
    builds: 1,
    build_requests: 1,
    misses_percent: 0,
    plant_readings: 5,
    idle_p999_ms_max: 1_000.0,
    noise_percent: Some(40.0),
};

/// The indexes a leg's namespace holds.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Arm {
    Zero,
    One,
    Four,
    /// The four-index namespace, its unindexed twins indexed too: the plant.
    Eight,
}

impl Arm {
    fn indexes(self) -> usize {
        match self {
            Arm::Zero => 0,
            Arm::One => 1,
            Arm::Four => INDEXED,
            Arm::Eight => FIELDS.len(),
        }
    }

    fn namespace(self) -> &'static str {
        match self {
            Arm::Zero => "docs0",
            Arm::One => "docs1",
            Arm::Four | Arm::Eight => "docs4",
        }
    }

    /// The index inserts `acked` owes a namespace of this arm.
    fn owes(self, acked: &Acked) -> u64 {
        let paths: u64 = acked.indexed.iter().take(self.indexes()).sum();
        let twins = if self == Arm::Eight { acked.unindexed } else { 0 };
        acked.documents * self.indexes() as u64 + paths + twins
    }
}

/// How far the index counters moved over a leg, summed over the cells.
#[derive(Clone, Copy, Debug, Default)]
struct IndexMoved {
    inserts: u64,
    removes: u64,
    prunes: u64,
    bracket_commits: u64,
}

/// One leg: the client's side and the node's.
struct LegRead {
    arm: Arm,
    connections: usize,
    report: WriteReport,
    node_cores: f64,
    rss_bytes: u64,
    attributed_bytes: u64,
    /// The index trees, which `sum(domains)` has no row for.
    index_tree_bytes: u64,
    loops: LoadWindow,
    moved: IndexMoved,
}

impl LegRead {
    /// Why the leg is no reading at all.
    fn fault(&self) -> Option<String> {
        let report = &self.report;
        let of = self.arm.namespace();
        if let Some(reply) = &report.first_error {
            return Some(format!("{of}: {} error replies, the first: {reply}", report.errors));
        }
        if report.past_slot {
            return Some(format!("{of}: a connection reached the end of its op slot"));
        }
        if let Some(uneven) = report.split.uneven() {
            return Some(format!("{of}: {uneven}"));
        }
        if self.loops.sqes_per_submit < SQES_PER_SUBMIT_MIN {
            let read = self.loops.sqes_per_submit;
            return Some(format!("{of}: sqes/submit {read:.1}, under {SQES_PER_SUBMIT_MIN}"));
        }
        None
    }

    /// What the index counters lack for a leg of `arm`: the writes the client
    /// had acknowledged say what they owe, so an index that is not there, or
    /// that maintains nothing, is no reading of its cost.
    fn short_of(&self, arm: Arm) -> Option<String> {
        let IndexMoved { inserts, removes, prunes, bracket_commits } = self.moved;
        let of = self.arm.namespace();
        let owed = arm.owes(&self.report.acked);
        let in_flight = (self.connections * PIPELINE) as u64;
        let floor = match arm {
            Arm::Zero => {
                let moved = inserts + removes + prunes + bracket_commits;
                return (moved > 0).then(|| format!("{of}: {moved} index counts, none owed"));
            }
            Arm::One => owed.saturating_sub(in_flight),
            Arm::Four | Arm::Eight => owed * INSERTS_OWED_PERCENT / 100,
        };
        // Every document holds every field, so an entry in is an entry out: an
        // index that keeps its old entries does half of the work it is read for.
        for (moved, what) in [(inserts, "inserts"), (removes, "removals")] {
            if !(floor..=owed + in_flight).contains(&moved) {
                return Some(format!("{of}: {moved} index {what} of {owed} owed"));
            }
        }
        (owed == 0 && prunes == 0).then(|| format!("{of}: no write reached its indexes"))
    }

    fn line(&self) -> String {
        let report = &self.report;
        let latency: Vec<String> = WriteClass::ALL
            .into_iter()
            .map(|class| (class, report.latency.of(class)))
            .filter(|(_, histogram)| histogram.count() > 0)
            .map(|(class, histogram)| {
                let [p50, p99, p999] = [50.0, 99.0, 99.9].map(|p| histogram.percentile(p));
                format!("{} p50/p99/p99.9 {p50}/{p99}/{p999} us", class.name())
            })
            .collect();
        let IndexMoved { inserts, removes, prunes, bracket_commits } = self.moved;
        format!(
            "{} (indexes: {}) {}x{PIPELINE}: {:.0} ops/s · {} · node {:.2} cores · generator \
             {:.2} of {} CPUs · sqes/submit {:.1} · loop p99.9 {} us · inserts {inserts} of {} \
             owed, removes {removes}, prunes {prunes}, bracket commits {bracket_commits} · RSS {} \
             MiB, sum(domains) {} MiB and index trees {} MiB · split {} · errors {}",
            self.arm.namespace(),
            self.arm.indexes(),
            self.connections,
            report.ops_per_s,
            latency.join(", "),
            self.node_cores,
            report.generator_cores,
            generator_cpus(),
            self.loops.sqes_per_submit,
            self.loops.p999_us,
            self.arm.owes(&report.acked),
            self.rss_bytes >> 20,
            self.attributed_bytes >> 20,
            self.index_tree_bytes >> 20,
            split_line(&report.split),
            report.errors,
        )
    }
}

fn generator_cpus() -> usize {
    std::thread::available_parallelism().map_or(1, usize::from)
}

/// A bar as the gates file states it.
#[derive(Clone, Copy, Debug)]
struct Bar {
    side: Side,
    threshold: f64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Side {
    AtLeast,
    AtMost,
}

impl Bar {
    fn of(gates: &[Gate], id: &str) -> Result<Bar, String> {
        let gate = gates.iter().find(|gate| gate.id == id);
        let gate = gate.ok_or_else(|| format!("the gates file holds no `{id}`"))?;
        let side = match gate.comparator.as_str() {
            ">=" | ">" => Side::AtLeast,
            "<=" | "<" => Side::AtMost,
            other => return Err(format!("{id}: comparator {other:?}")),
        };
        Ok(Bar { side, threshold: gate.threshold })
    }

    /// How far `value` stands on the bar's green side, as a share of the bar.
    fn margin(self, value: f64) -> f64 {
        let over = (value - self.threshold) / self.threshold;
        match self.side {
            Side::AtLeast => over,
            Side::AtMost => -over,
        }
    }
}

/// A row's readings, taken after its last leg ended.
#[derive(Clone, Debug)]
struct Reading {
    /// An error reply, a red tripwire, an uneven split, a leg that broke.
    fault: Option<String>,
    /// The engagement counter that is short of its count.
    short: Option<String>,
    /// How the generator, not the node, was the limit.
    generator: Option<String>,
    /// What a bound generator does to the reading.
    bound: Bound,
    control: Control,
    value: f64,
    /// The least and the most a replicate read: printed, it decides nothing.
    range: [f64; 2],
}

/// The side a generator that binds moves a reading to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Bound {
    /// Toward the bar's green side: it slows a ratio's control more than its
    /// arm, so a reading under the bar stays under it.
    Lifts,
    /// Toward its red side, as it does every absolute rate and latency: a red
    /// may be the generator's.
    Lowers,
}

/// What says the instrument holds still.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Control {
    /// The same-binary pair, each side by the row's own estimator: apart by
    /// more than the row's budget, the row is void.
    Pair([f64; 2]),
    /// A reading with nothing under test in it, void past `most`.
    Ceiling { read: f64, most: f64 },
}

impl Control {
    fn samples(self) -> [f64; 2] {
        match self {
            Control::Pair(pair) => pair,
            Control::Ceiling { read, most } => [read, most],
        }
    }

    /// Why nothing read beside this control decides.
    fn moved(self, budget_percent: f64) -> Option<String> {
        match self {
            Control::Pair([first, second]) => {
                let apart = (first - second).abs() / first.min(second) * 100.0;
                (apart > budget_percent).then(|| {
                    format!("the control pair reads {apart:.2} % apart, budget {budget_percent} %")
                })
            }
            Control::Ceiling { read, most } => (read >= most)
                .then(|| format!("the control reads {read:.3} with nothing built, its bar {most}")),
        }
    }
}

impl fmt::Display for Control {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Control::Pair([first, second]) => write!(f, "control pair {first:.4}/{second:.4}"),
            Control::Ceiling { read, most } => write!(f, "control {read:.4}, its bar {most}"),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum Verdict {
    Invalid(String),
    Vacuous(String),
    Void(String),
    Red,
    /// Within the budget of the bar: no pass.
    Unresolved,
    Pass,
}

impl fmt::Display for Verdict {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Verdict::Invalid(why) => write!(f, "INVALID ({why})"),
            Verdict::Vacuous(why) => write!(f, "VACUOUS ({why})"),
            Verdict::Void(why) => write!(f, "VOID ({why})"),
            Verdict::Red => f.write_str("RED"),
            Verdict::Unresolved => f.write_str("UNRESOLVED"),
            Verdict::Pass => f.write_str("PASS"),
        }
    }
}

/// A row's verdict: the first condition that holds, in this order, decides.
/// `budget_percent` bounds the control pair and is the margin the reading
/// must leave its bar by.
fn verdict(reading: &Reading, bar: Bar, budget_percent: f64) -> Verdict {
    let budget = budget_percent / 100.0;
    let [first, second] = reading.control.samples();
    let read = [first, second, reading.value];
    let missing = !read.iter().all(|value| value.is_finite() && *value > 0.0);
    // A sample missing because its path did not run is told by what did not.
    let missing = missing && reading.short.is_none();
    let fault = reading.fault.clone().or(missing.then(|| "a missing sample".to_owned()));
    let moved = reading.control.moved(budget_percent);
    let limited = |bound| reading.generator.as_ref().filter(|_| reading.bound == bound);
    let margin = bar.margin(reading.value);
    if let Some(why) = fault {
        Verdict::Invalid(why)
    } else if let Some(why) = &reading.short {
        Verdict::Vacuous(why.clone())
    } else if let Some(why) = moved.or_else(|| limited(Bound::Lowers).cloned()) {
        Verdict::Void(why)
    } else if margin < -budget {
        Verdict::Red
    } else if let Some(why) = limited(Bound::Lifts) {
        Verdict::Void(why.clone())
    } else if margin <= budget {
        Verdict::Unresolved
    } else {
        Verdict::Pass
    }
}

/// One replicate as one row reads it: its arm between its two control legs.
struct Compared<'a> {
    control: [&'a LegRead; 2],
    arm: &'a LegRead,
}

impl Compared<'_> {
    /// `ops` over the mean of the two control legs'.
    fn over_control(&self, ops: f64) -> f64 {
        let [first, second] = self.control.map(|leg| leg.report.ops_per_s);
        ops / ((first + second) / 2.0)
    }

    fn ratio(&self) -> f64 {
        self.over_control(self.arm.report.ops_per_s)
    }
}

/// The write rows' estimator: the median over `replicates` of the arm's rate
/// over its replicate's control. `read_as` is the arm the engagement is read
/// against, the leg's own but for a plant; `probe` is the control at half as
/// many connections again, of the same mix: another mix's rate says nothing
/// of the generator.
fn reading(replicates: &[Compared<'_>], read_as: Arm, probe: &LegRead, size: &Size) -> Reading {
    let legs = || replicates.iter().flat_map(|r| [r.control[0], r.control[1], r.arm]);
    let engaged = |r: &Compared<'_>| {
        let control = r.control.iter().find_map(|leg| leg.short_of(Arm::Zero));
        control.or_else(|| r.arm.short_of(read_as))
    };
    let over = |read: &dyn Fn(&Compared<'_>) -> f64| {
        median(&mut replicates.iter().map(read).collect::<Vec<f64>>())
    };
    let control = [0, 1].map(|side: usize| {
        over(&|r: &Compared<'_>| r.over_control(r.control[side].report.ops_per_s))
    });
    let control_ops = over(&|r: &Compared<'_>| r.control[0].report.ops_per_s);
    let generator_cores =
        legs().map(|leg| leg.report.generator_cores).fold(0.0, |most, cores| cores.max(most));
    let mixed = legs().any(|leg| leg.report.mix != probe.report.mix);
    let mixed = mixed.then(|| "its legs and its probe ran two mixes".to_owned());
    Reading {
        fault: mixed.or_else(|| legs().chain([probe]).find_map(LegRead::fault)),
        short: replicates.iter().find_map(engaged),
        generator: generator_limit(
            generator_cores,
            generator_cpus(),
            (probe.report.ops_per_s / control_ops - 1.0) * 100.0,
            size.budget(WRITE_BUDGET_PERCENT),
        ),
        bound: Bound::Lifts,
        control: Control::Pair(control),
        value: over(&|r: &Compared<'_>| r.ratio()),
        range: [f64::min, f64::max]
            .map(|pick| replicates.iter().map(Compared::ratio).reduce(pick).unwrap_or(f64::NAN)),
    }
}

/// The generator was the limit: it took over half of its CPUs, or the control
/// served more to more connections. A change inside the budget is noise.
fn generator_limit(
    cores: f64,
    cpus: usize,
    change_percent: f64,
    budget_percent: f64,
) -> Option<String> {
    if let Some(why) = generator_took(cores, cpus) {
        return Some(why);
    }
    (change_percent >= SENSITIVITY_PERCENT.max(budget_percent)).then(|| {
        let more = probe_connections(CONNECTIONS);
        format!("the generator: {more} connections read {change_percent:+.1} % over {CONNECTIONS}")
    })
}

/// The generator took over half of its CPUs.
fn generator_took(cores: f64, cpus: usize) -> Option<String> {
    let bar = cpus as f64 * GENERATOR_CPU_BAR_PERCENT / 100.0;
    (cores > bar)
        .then(|| format!("the generator took {cores:.2} cores, its bar is {bar:.1} of {cpus}"))
}

/// What a session says, on the terminal as it happens and in the report.
#[derive(Default)]
struct Log {
    notes: Vec<String>,
    legs: String,
}

impl Log {
    fn note(&mut self, line: String) {
        println!("index-rows: {line}");
        self.notes.push(line);
    }

    fn leg(&mut self, what: &str, leg: impl fmt::Display) {
        let line = format!("{what}: {leg}");
        println!("  {line}");
        self.legs.push_str(&line);
        self.legs.push('\n');
    }
}

/// A node, its corpus and the op stream's next free slot.
struct Node {
    guard: ServerGuard,
    scraper: LoopScraper,
    cells: NonZeroUsize,
    /// Documents of each of the corpus's namespaces here.
    documents: u64,
    corpus: Corpus,
    stream: WriteStream,
    /// The documents a write beside the pages has named.
    touched: Touched,
    size: &'static Size,
    slots: u64,
}

impl Node {
    /// A node of `cells` pinned cells on a fresh directory, serving.
    fn launch(
        infinityd: &str,
        dir: &str,
        (cells, documents): (NonZeroUsize, u64),
        size: &'static Size,
    ) -> Result<Node, String> {
        std::fs::create_dir_all(dir).map_err(|e| format!("{dir}: {e}"))?;
        let mut args = vec!["--data-dir", dir];
        args.extend(NODE_PINS);
        Node::on(spawn_serving(infinityd, cells.get() as u16, &args)?, (cells, documents), size)
    }

    /// The node behind `guard`, which serves.
    fn on(
        guard: ServerGuard,
        (cells, documents): (NonZeroUsize, u64),
        size: &'static Size,
    ) -> Result<Node, String> {
        let scraper = LoopScraper::connect(guard.port, cells.get() as u16)?;
        let (corpus, stream) = (Corpus::new(SEED), WriteStream::new(SEED, documents));
        let touched = Touched::none(documents);
        Ok(Node { guard, scraper, cells, documents, corpus, stream, touched, size, slots: 0 })
    }

    /// The write row's node: its three namespaces.
    fn up(infinityd: &str, dir: &str, size: &'static Size, log: &mut Log) -> Result<Node, String> {
        let mut node = Node::launch(infinityd, dir, (CELLS, size.documents), size)?;
        for arm in [Arm::Zero, Arm::One, Arm::Four] {
            node.namespace(arm.namespace(), &FIELDS[..arm.indexes()], log)?;
        }
        Ok(node)
    }

    /// The corpus in a memory namespace of its own, with an index a field.
    fn namespace(&mut self, name: &str, fields: &[Field], log: &mut Log) -> Result<(), String> {
        let began = Instant::now();
        create_ns(self.guard.port, name)?;
        self.store(name, self.documents, DOCUMENT_BYTES)?;
        let filled_s = began.elapsed().as_secs_f64();
        self.index(name, fields, self.documents)?;
        log.note(format!(
            "{name}, {} cells: {} documents in {filled_s:.1} s; indexes: {}, built in {:.1} s",
            self.cells,
            self.documents,
            fields.len(),
            began.elapsed().as_secs_f64() - filled_s
        ));
        Ok(())
    }

    /// Stores the corpus's first `documents` in `namespace`, each `bytes` long.
    fn store(&self, namespace: &str, documents: u64, bytes: usize) -> Result<(), String> {
        let corpus = &self.corpus;
        let push = |index, scratch: &mut Vec<u8>, tx: &mut Vec<u8>| {
            corpus.push_fill(index, bytes, scratch, tx);
        };
        fill(self.guard.port, self.cells, namespace, documents, push)
    }

    /// A slot of the op stream no leg has run.
    fn slot(&mut self) -> u64 {
        self.slots += 1;
        self.slots - 1
    }

    /// `names`' counters on each cell, in cell order; a cell that prints one
    /// of them not at all fails the read.
    fn counters<const N: usize>(&mut self, names: [&str; N]) -> Result<Vec<[u64; N]>, String> {
        let infos = self.scraper.info(&COUNTERS)?;
        infos.iter().map(|info| read_fields(info, names)).collect()
    }

    /// `names`' counters, each summed over the cells.
    fn sums<const N: usize>(&mut self, names: [&str; N]) -> Result<[u64; N], String> {
        let cells = self.counters(names)?;
        Ok(std::array::from_fn(|at| cells.iter().map(|cell| cell[at]).sum()))
    }

    /// Declares an index a field and waits until each holds every document.
    fn index(&mut self, namespace: &str, fields: &[Field], documents: u64) -> Result<(), String> {
        let [before, ..] = self.sums(OPEN_BUILDS)?;
        for field in fields {
            let path = field.path();
            create_index(self.guard.port, namespace, (field.name, &path, field.index_type()))?;
        }
        let owed = documents * fields.len() as u64;
        let began = Instant::now();
        loop {
            let [inserted, open @ ..] = self.sums(OPEN_BUILDS)?;
            if open == [0; 4] && inserted - before >= owed {
                return Ok(());
            }
            if began.elapsed() >= HANG {
                let held = inserted - before;
                return Err(format!("{namespace}: {held} of {owed} entries built, open {open:?}"));
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    fn index_counts(&mut self) -> Result<[u64; 4], String> {
        self.sums([
            "idx_maint_inserts",
            "idx_maint_removes",
            "idx_maint_prunes",
            "idx_bracket_commits",
        ])
    }

    fn process(&self) -> Result<ProcSample, String> {
        self.guard.proc_sample().map_err(|e| format!("the node's /proc: {e}"))
    }

    fn leg(
        &mut self,
        arm: Arm,
        mix: WriteMix,
        connections: usize,
        slot: u64,
    ) -> Result<LegRead, String> {
        let counts_before = self.index_counts()?;
        let loops_before = self.scraper.fresh()?;
        let (began, ticks_before) = (Instant::now(), self.process()?.cpu_ticks());
        let load = WriteLoad {
            port: self.guard.port,
            cells: CELLS,
            namespace: arm.namespace(),
            connections,
            warmup: self.size.warmup,
            duration: self.size.leg,
            stream: &self.stream,
            mix,
            slot,
            offered: None,
            touched: None,
        };
        let report = load.run()?;
        let (after, elapsed_s) = (self.process()?, began.elapsed().as_secs_f64());
        let loops = LoadWindow::between(&loops_before, &self.scraper.fresh()?)?;
        let counts = self.index_counts()?;
        let mut moved = [0; 4];
        for ((moved, after), before) in moved.iter_mut().zip(counts).zip(counts_before) {
            *moved = after.checked_sub(before).ok_or("an index counter went back")?;
        }
        let infos = self.scraper.info(&[])?;
        let [inserts, removes, prunes, bracket_commits] = moved;
        Ok(LegRead {
            arm,
            connections,
            report,
            node_cores: (after.cpu_ticks() - ticks_before) as f64
                / CLOCK_TICKS_PER_S as f64
                / elapsed_s,
            rss_bytes: after.rss_bytes(),
            attributed_bytes: attributed_bytes(&infos),
            index_tree_bytes: sum_field(&infos, "idx_tree_bytes"),
            loops,
            moved: IndexMoved { inserts, removes, prunes, bracket_commits },
        })
    }

    /// The unindexed leg of `mix` at half as many connections again.
    fn probe(&mut self, mix: WriteMix, log: &mut Log) -> Result<LegRead, String> {
        let slot = self.slot();
        let probe = self.leg(Arm::Zero, mix, probe_connections(CONNECTIONS), slot)?;
        log.leg("generator probe", probe.line());
        Ok(probe)
    }

    /// Runs `legs` in order, or in the opposite one in an odd replicate, and
    /// returns them in the order given.
    fn mirrored<const N: usize>(
        &mut self,
        replicate: usize,
        legs: [(Arm, WriteMix, u64); N],
        log: &mut Log,
    ) -> Result<[LegRead; N], String> {
        let mut read: [Option<LegRead>; N] = std::array::from_fn(|_| None);
        for at in order(N, replicate) {
            let (arm, mix, slot) = legs[at];
            let leg = self.leg(arm, mix, CONNECTIONS, slot)?;
            log.leg(&format!("replicate {replicate}, slot {slot}"), leg.line());
            read[at] = Some(leg);
        }
        Ok(read.map(|leg| leg.expect("every leg ran")))
    }
}

fn read_fields<const N: usize>(
    info: &BTreeMap<String, String>,
    names: [&str; N],
) -> Result<[u64; N], String> {
    let mut read = [0; N];
    for (value, name) in read.iter_mut().zip(names) {
        *value = field(info, name)?;
    }
    Ok(read)
}

/// `INF.IDX CREATE <name> ON <namespace> PATH <path> TYPE <type>`.
fn create_index(
    port: u16,
    namespace: &str,
    (name, path, index_type): (&str, &str, &str),
) -> Result<(), String> {
    let words = ["INF.IDX", "CREATE", name, "ON", namespace, "PATH", path, "TYPE", index_type];
    acknowledged(port, &words)
}

/// A command that answers `+OK`.
fn acknowledged(port: u16, words: &[&str]) -> Result<(), String> {
    let argv: Vec<&[u8]> = words.iter().map(|word| word.as_bytes()).collect();
    let reply = call(port, &argv)?;
    if reply != b"+OK\r\n" {
        let reply = String::from_utf8_lossy(&reply).trim_end().to_owned();
        return Err(format!("{}: {reply}", words.join(" ")));
    }
    Ok(())
}

/// The order a replicate runs `legs` legs in: every other one in reverse, so a
/// drift over the session falls on both sides of an arm.
fn order(legs: usize, replicate: usize) -> Vec<usize> {
    let mut order: Vec<usize> = (0..legs).collect();
    if replicate % 2 == 1 {
        order.reverse();
    }
    order
}

/// One replicate of the gate's mix: its two control legs and an arm a gate.
struct Replicate {
    control: [LegRead; 2],
    arms: [LegRead; WRITE_GATES.len()],
}

/// Runs `count` replicates. The arms share the first control leg's ops; the
/// second control leg has a slot of its own, or it would store what the first
/// left there.
fn replicates(
    node: &mut Node,
    done: usize,
    count: usize,
    log: &mut Log,
) -> Result<Vec<Replicate>, String> {
    (done..done + count)
        .map(|replicate| {
            let (slot, second) = (node.slot(), node.slot());
            let [first, one, four, last] = node.mirrored(
                replicate,
                [
                    (Arm::Zero, WriteMix::GATE, slot),
                    (Arm::One, WriteMix::GATE, slot),
                    (Arm::Four, WriteMix::GATE, slot),
                    (Arm::Zero, WriteMix::GATE, second),
                ],
                log,
            )?;
            Ok(Replicate { control: [first, last], arms: [one, four] })
        })
        .collect()
}

/// A gate's row, read.
struct Row {
    gate: &'static str,
    reading: Reading,
    verdict: Verdict,
}

fn judge(
    replicates: &[Replicate],
    probe: &LegRead,
    bars: [Bar; WRITE_GATES.len()],
    size: &Size,
) -> [Row; WRITE_GATES.len()] {
    std::array::from_fn(|at| {
        let (gate, arm) = WRITE_GATES[at];
        let compared: Vec<Compared<'_>> = replicates
            .iter()
            .map(|r| Compared { control: [&r.control[0], &r.control[1]], arm: &r.arms[at] })
            .collect();
        let reading = reading(&compared, arm, probe, size);
        let verdict = verdict(&reading, bars[at], size.budget(WRITE_BUDGET_PERCENT));
        Row { gate, reading, verdict }
    })
}

/// What a session read.
struct Session {
    rows: Vec<Row>,
    /// The legs beside the rows, gated by nothing, that are no reading.
    faults: Vec<String>,
    /// The planted reds that did not read so.
    planted: Vec<String>,
}

fn write_session(
    infinityd: &str,
    dir: &str,
    gates: &[Gate],
    size: &'static Size,
    log: &mut Log,
) -> Result<Session, String> {
    let mut bars = [Bar { side: Side::AtLeast, threshold: 0.0 }; WRITE_GATES.len()];
    for (bar, (gate, _)) in bars.iter_mut().zip(WRITE_GATES) {
        *bar = Bar::of(gates, gate)?;
    }
    let mut node = Node::up(infinityd, dir, size, log)?;
    let mut read = replicates(&mut node, 0, size.replicates, log)?;
    let probe = node.probe(WriteMix::GATE, log)?;
    let mut rows = judge(&read, &probe, bars, size);
    if size.replicates > 1 && rows.iter().any(|row| row.verdict == Verdict::Unresolved) {
        log.note("a row reads within its budget of its bar: its replicates run once more".into());
        read.extend(replicates(&mut node, read.len(), size.replicates, log)?);
        rows = judge(&read, &probe, bars, size);
    }
    let header = RowHeader::of(&read[0].control[0].report.mix);
    log.note(format!(
        "write overhead: {header}; {CONNECTIONS} connections x {PIPELINE}, closed loop, {CELLS} \
         cells, {} documents, {} replicates",
        size.documents,
        read.len()
    ));
    for row in &rows {
        let Reading { value, control, range: [least, most], .. } = row.reading;
        log.note(format!(
            "{}: {value:.4} of the unindexed rate, {least:.4} to {most:.4} over the replicates, \
             {control}",
            row.gate
        ));
    }
    let faults = pure_classes(&mut node, log)?;
    let planted = plants(&mut node, bars, log)?;
    Ok(Session { rows: rows.into(), faults, planted })
}

/// A verdict that was not seen to go red passes nothing: a pass stands only
/// beside planted reds that read red.
fn withhold(rows: &mut [Row], planted: &[String]) {
    let Some(why) = planted.first() else { return };
    for row in rows.iter_mut().filter(|row| row.verdict == Verdict::Pass) {
        row.verdict = Verdict::Invalid(why.clone());
    }
}

/// The pure classes: each mix over an indexed namespace against the unindexed
/// one, printed beside the gate's mix and gated by nothing.
fn pure_classes(node: &mut Node, log: &mut Log) -> Result<Vec<String>, String> {
    let (documents, indexed, unindexed) =
        (WriteMix::DOCUMENTS, WriteMix::INDEXED_PATHS, WriteMix::UNINDEXED_PATHS);
    let mut read = Vec::new();
    for replicate in 0..node.size.pure_replicates {
        let slots = [node.slot(), node.slot(), node.slot()];
        let legs = [
            (Arm::Zero, documents, slots[0]),
            (Arm::One, documents, slots[0]),
            (Arm::Four, documents, slots[0]),
            (Arm::Zero, indexed, slots[1]),
            (Arm::Four, indexed, slots[1]),
            (Arm::Zero, unindexed, slots[2]),
            (Arm::Four, unindexed, slots[2]),
        ];
        read.push(node.mirrored(replicate, legs, log)?);
    }
    for (control, arm) in [(0, 1), (0, 2), (3, 4), (5, 6)] {
        let mut ratios: Vec<f64> = read
            .iter()
            .map(|legs| legs[arm].report.ops_per_s / legs[control].report.ops_per_s)
            .collect();
        log.note(format!(
            "gated by nothing, {}; indexes: {}; {:.4} of the unindexed rate",
            RowHeader::of(&read[0][arm].report.mix),
            read[0][arm].arm.indexes(),
            median(&mut ratios)
        ));
    }
    let faults = read.iter().flatten().filter_map(|leg| {
        leg.fault().or_else(|| leg.short_of(leg.arm)).map(|why| format!("a pure leg: {why}"))
    });
    Ok(faults.collect())
}

/// The planted reds, read by the rows' own estimator and verdict: whole
/// documents under eight indexes against the four-index bar, and the
/// unindexed leg read as the one-index one. The first indexes the twins of
/// the four-index namespace, so it runs last.
fn plants(
    node: &mut Node,
    bars: [Bar; WRITE_GATES.len()],
    log: &mut Log,
) -> Result<Vec<String>, String> {
    node.index(Arm::Eight.namespace(), &FIELDS[INDEXED..], node.documents)?;
    let [eight, unindexed] =
        decided(node.size, |at| planted(node, at, bars, log), |[eight, _]| eight)?;
    let mut faults = Vec::new();
    if eight != Verdict::Red {
        faults.push(format!("planted: eight indexes must read RED, read {eight}"));
    }
    if !matches!(unindexed, Verdict::Vacuous(_)) {
        faults.push(format!("planted: docs0 read as docs1 must read VACUOUS, read {unindexed}"));
    }
    Ok(faults)
}

/// Reads a plant until its verdict decides, [`Size::plant_readings`] times at
/// most. A plant is one replicate, so one that its control voids, or that
/// falls inside its budget, says nothing of the harness.
fn decided<T>(
    size: &Size,
    mut read: impl FnMut(usize) -> Result<T, String>,
    verdict: impl Fn(&T) -> &Verdict,
) -> Result<T, String> {
    let mut last = read(0)?;
    for at in 1..size.plant_readings {
        if !matches!(verdict(&last), Verdict::Void(_) | Verdict::Unresolved) {
            break;
        }
        last = read(at)?;
    }
    Ok(last)
}

/// One reading of the two plants, in [`plants`]' order.
fn planted(
    node: &mut Node,
    attempt: usize,
    [one_bar, four_bar]: [Bar; WRITE_GATES.len()],
    log: &mut Log,
) -> Result<[Verdict; 2], String> {
    let (slot, second) = (node.slot(), node.slot());
    let legs = [
        (Arm::Zero, WriteMix::DOCUMENTS, slot),
        (Arm::Eight, WriteMix::DOCUMENTS, slot),
        (Arm::Zero, WriteMix::DOCUMENTS, second),
    ];
    let [first, eight, last] = node.mirrored(attempt, legs, log)?;
    let probe = node.probe(WriteMix::DOCUMENTS, log)?;
    let read = |arm, read_as, bar| {
        let compared = [Compared { control: [&first, &last], arm }];
        let reading = reading(&compared, read_as, &probe, node.size);
        (reading.value, verdict(&reading, bar, node.size.budget(WRITE_BUDGET_PERCENT)))
    };
    let (value, red) = read(&eight, Arm::Eight, four_bar);
    log.note(format!("planted, whole documents under 8 indexes: {value:.4}, {red}"));
    let (_, vacuous) = read(&first, Arm::One, one_bar);
    log.note(format!("planted, docs0 read as docs1: {vacuous}"));
    Ok([red, vacuous])
}

/// A part of the session: the rows of one node, run alone or in turn.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Part {
    /// Node A, 4 cells: a write at 1 and 4 indexes.
    Writes,
    /// Node A again, its own directory: a build under a foreground.
    Backfill,
    /// Node B, 8 cells: points, then pages under writes, then the mix.
    Queries,
    /// Node C, one cell: pages under writes.
    OneCell,
    /// A durable node of 4 cells: its cold boot.
    Boot,
}

impl Part {
    const ALL: [Part; 5] = [Part::Writes, Part::Backfill, Part::Queries, Part::OneCell, Part::Boot];

    fn name(self) -> &'static str {
        match self {
            Part::Writes => "writes",
            Part::Backfill => "backfill",
            Part::Queries => "queries",
            Part::OneCell => "one-cell",
            Part::Boot => "boot",
        }
    }

    fn cells(self) -> NonZeroUsize {
        match self {
            Part::Writes | Part::Backfill | Part::Boot => CELLS,
            Part::Queries => pages::EIGHT_CELLS,
            Part::OneCell => NonZeroUsize::MIN,
        }
    }

    /// The parts `--parts` names; without it, all but the boot, which writes
    /// tens of gigabytes to the device and is asked for by its name.
    pub(super) fn of(flags: &Flags) -> Result<Vec<Part>, String> {
        let Some(named) = flags.get("parts") else {
            return Ok(Part::ALL.into_iter().filter(|part| *part != Part::Boot).collect());
        };
        named
            .split(',')
            .map(|name| {
                Part::ALL.into_iter().find(|part| part.name() == name).ok_or_else(|| {
                    let known = Part::ALL.map(Part::name).join(", ");
                    format!("--parts {name}: the parts are {known}")
                })
            })
            .collect()
    }

    /// The cells of the widest node `parts` start: the CPUs a run judges.
    pub(super) fn widest(parts: &[Part]) -> u16 {
        parts.iter().map(|part| part.cells().get() as u16).max().unwrap_or(1)
    }

    fn session(self, run: &Run<'_>, dir: &str, log: &mut Log) -> Result<Session, String> {
        match self {
            Part::Writes => write_session(run.infinityd, dir, run.gates, run.size, log),
            Part::Backfill => backfill::session(run, dir, log),
            Part::Queries => pages::queries_session(run, dir, log),
            Part::OneCell => pages::one_cell_session(run, dir, log),
            Part::Boot => boot::session(run, dir, log),
        }
    }
}

/// What every part of a run is given.
struct Run<'a> {
    flags: &'a Flags,
    infinityd: &'a str,
    data_root: &'a str,
    gates: &'a [Gate],
    size: &'static Size,
}

impl Run<'_> {
    /// One part in a directory of its own, removed when its node is gone.
    fn part(&self, part: Part, log: &mut Log) -> Result<Session, String> {
        let (name, id) = (part.name(), std::process::id());
        let dir = format!("{}/index-rows-{name}-{id}", self.data_root);
        let began = Instant::now();
        let ended = part.session(self, &dir, log).map(|mut session| {
            withhold(&mut session.rows, &session.planted);
            session
        });
        let _ = std::fs::remove_dir_all(&dir);
        log.note(format!("{name}: {:.0} s", began.elapsed().as_secs_f64()));
        ended
    }
}

/// The rows at their gated size, into the report. A part that breaks leaves
/// its gates unmeasured and the later parts run.
pub(super) fn index_rows(
    flags: &Flags,
    infinityd: &str,
    data_root: &str,
    gates: &[Gate],
    m: &mut Measurements,
) -> Result<(), String> {
    let parts = Part::of(flags)?;
    m.row_open("indexed-corpus");
    m.row_write_amp("n/a (no log: every namespace but the boot row's is in memory)");
    m.note(
        "a tree here holds 5 x 10^5 entries a cell, about one level fewer than 10^7 would: the \
         rows read an index a little cheaper than a full one",
    );
    let run = Run { flags, infinityd, data_root, gates, size: &PASS };
    for part in parts {
        let generator = generator_beside(part.cells())?;
        let mut log = Log::default();
        log.note(format!("{}: generator on CPUs {generator}", part.name()));
        let ended = run.part(part, &mut log);
        for note in log.notes {
            m.note(note);
        }
        m.raw_section(&format!("indexed rows, {}, a line a leg", part.name()), &log.legs);
        match ended {
            Ok(session) => publish(&session, m),
            Err(why) => {
                println!("index-rows-verdict: {}: INVALID ({why})", part.name());
                m.fail(format!("indexed rows, {}: INVALID ({why})", part.name()));
            }
        }
    }
    Ok(())
}

/// A session's verdicts into the report. A gate's key is set by a verdict
/// that decides, so a row with none leaves its gate unmeasured, and every
/// verdict but a pass is a failure of the run.
fn publish(session: &Session, m: &mut Measurements) {
    for Row { gate, reading, verdict } in &session.rows {
        let line = format!("{gate}: {:.4}, {verdict}", reading.value);
        println!("index-rows-verdict: {line}");
        match verdict {
            Verdict::Pass => m.set(source(gate), reading.value),
            Verdict::Red => {
                m.set(source(gate), reading.value);
                m.fail(line.clone());
            }
            Verdict::Invalid(_) | Verdict::Vacuous(_) | Verdict::Void(_) | Verdict::Unresolved => {
                m.fail(line.clone())
            }
        }
        m.note(line);
    }
    for fault in session.faults.iter().chain(&session.planted) {
        println!("index-rows-verdict: {fault}");
        m.fail(fault.clone());
    }
}

fn source(gate: &str) -> String {
    format!("index-rows:{gate}")
}

/// Every leg at the smoke's size: no verdict and no report. It fails on a
/// broken leg, a counter that did not move, or a planted red that read green.
pub(super) fn smoke(
    flags: &Flags,
    infinityd: &str,
    data_root: &str,
    gates: &[Gate],
) -> Result<(), String> {
    let parts = Part::of(flags)?;
    let run = Run { flags, infinityd, data_root, gates, size: &SMOKE };
    let mut broken = Vec::new();
    for &part in &parts {
        match run.part(part, &mut Log::default()) {
            Ok(session) => broken.extend(unfit(session)),
            Err(why) => broken.push(format!("{}: {why}", part.name())),
        }
    }
    if !broken.is_empty() {
        return Err(format!("index-rows smoke: {}", broken.join("; ")));
    }
    let ran: Vec<&str> = parts.iter().map(|part| part.name()).collect();
    println!(
        "index-rows smoke: {}: every leg ran, every planted red read so; no verdict",
        ran.join(", ")
    );
    Ok(())
}

/// What a smoke's session says of the harness: a small box's verdict on a bar
/// says nothing, a broken leg and a green plant do.
fn unfit(session: Session) -> Vec<String> {
    let rows = session.rows.iter().filter_map(|row| match &row.verdict {
        Verdict::Invalid(_) | Verdict::Vacuous(_) => Some(format!("{}: {}", row.gate, row.verdict)),
        Verdict::Void(_) | Verdict::Red | Verdict::Unresolved | Verdict::Pass => None,
    });
    rows.chain(session.faults).chain(session.planted).collect()
}

/// The generator's first CPU beside a node of `cells`: past the node's cells
/// and their siblings, and past those of four cells beside a smaller one, so
/// two parts are driven alike.
fn generator_from(cells: NonZeroUsize) -> usize {
    PIN_STRIDE * cells.max(CELLS).get()
}

/// Binds this process to the CPUs past a node of `cells` and says which: a
/// generator on a cell's core, or on its sibling, is measured with the cell,
/// and the parts' nodes differ in width. A kernel that keeps it elsewhere
/// refuses the part.
fn generator_beside(cells: NonZeroUsize) -> Result<String, String> {
    const ONLINE: &str = "/sys/devices/system/cpu/online";
    let online = std::fs::read_to_string(ONLINE).map_err(|e| format!("{ONLINE}: {e}"))?;
    let online = cpu_list(online.trim()).ok_or_else(|| format!("{ONLINE}: {online:?}"))?;
    let end = online.last().map_or(0, |range| range.end);
    let from = generator_from(cells);
    if end <= from {
        return Err(format!("a node of {cells} cells leaves the generator no CPU of {end}"));
    }
    let wanted = format!("{from}-{}", end - 1);
    let taskset = std::process::Command::new("taskset")
        .args(["-a", "-c", "-p", &wanted, &std::process::id().to_string()])
        .output()
        .map_err(|e| format!("taskset: {e}"))?;
    if !taskset.status.success() {
        let why = String::from_utf8_lossy(&taskset.stderr).trim().to_owned();
        return Err(format!("taskset {wanted}: {why}"));
    }
    let list = allowed_cpus()?;
    let allowed = cpu_list(&list).ok_or_else(|| format!("a CPU list: {list:?}"))?;
    if allowed.iter().any(|range| range.start < from) {
        return Err(format!("the generator may run on CPUs {list}, its first is {from}"));
    }
    Ok(list)
}

fn allowed_cpus() -> Result<String, String> {
    let status = std::fs::read_to_string("/proc/self/status")
        .map_err(|e| format!("/proc/self/status: {e}"))?;
    status
        .lines()
        .find_map(|line| line.strip_prefix("Cpus_allowed_list:"))
        .map(|list| list.trim().to_owned())
        .ok_or_else(|| "/proc/self/status names no Cpus_allowed_list".to_owned())
}

/// The kernel's list format: `8-23`, `0,2,4-7`.
fn cpu_list(text: &str) -> Option<Vec<Range<usize>>> {
    text.split(',')
        .map(|part| {
            let (first, last) = part.split_once('-').unwrap_or((part, part));
            let (first, last): (usize, usize) = (first.parse().ok()?, last.parse().ok()?);
            (first <= last).then_some(first..last + 1)
        })
        .collect()
}

#[cfg(test)]
#[path = "index_rows_tests.rs"]
mod tests;
