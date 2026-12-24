//! The build rows, on a node of four cells: `INF.IDX CREATE` over a populated
//! namespace while a foreground runs on another.
//!
//! The foreground is the storm rows' ([`super::super::scan_storm`]): 90 %
//! `JSON.GET` and 10 % `JSON.SET` on an open loop at 10⁴ a second a cell. A
//! build's rate is its slowest cell's documents over the time from the
//! `CREATE` to the poll that found them all, polls 10 ms apart. The
//! foreground's p99.9 is over every request whose slot fell inside a build,
//! all builds pooled: a build is shorter than a percentile needs.
//!
//! Planted in every session: the foreground with no `CREATE` read as a build,
//! `VACUOUS`; and an index over arrays of 16,384 integers, whose document is
//! milliseconds of inserts in one turn, against the p99.9's bar.

use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering::Relaxed;

use crate::blobset::generator_cpu_ticks;
use crate::finehist::FineHistogram;
use crate::index_corpus::push_array;
use crate::load::{LoadReport, LoadSpec, run};
use crate::m45rows::ql_load::quoted;
use crate::m45rows::scan_storm::foreground_spec;

use super::query_leg::{Judge, expect, note_rows, until_decided, vacuous_for};
use super::*;

const FOREGROUND_A_CELL: u64 = 10_000;
const FOREGROUND_CONNECTIONS_A_CELL: usize = 8;
const FILL_DOCUMENT_BYTES: usize = 200;
/// How far apart the builds' rates may stand, and how far from its bar a
/// reading must.
const BUILD_BUDGET_PERCENT: f64 = 10.0;
/// The foreground runs this long before an episode, or its warm-up is read, and
/// this long past it.
const LEAD: Duration = Duration::from_millis(250);
const POLL: Duration = Duration::from_millis(10);

/// The foreground over one episode: a build's, or as long with none.
struct Foreground {
    /// The requests due inside the episode, in microseconds from their slots.
    inside: FineHistogram,
    fault: Option<String>,
    generator_cores: f64,
}

/// One build beside the foreground.
struct Build {
    foreground: Foreground,
    /// The documents each cell indexed, and how long after the `CREATE` a poll
    /// found them all.
    cells: Vec<(u64, Duration)>,
    documents: u64,
    /// What the index answered in place of a document it holds, once built.
    unserved: Option<String>,
}

impl Build {
    /// The slowest cell's entries a second.
    fn per_s(&self) -> f64 {
        self.cells
            .iter()
            .map(|(documents, took)| *documents as f64 / took.as_secs_f64())
            .fold(f64::INFINITY, f64::min)
    }

    /// What the episode lacks to be a build under a foreground.
    fn short(&self, size: &Size) -> Option<String> {
        let indexed: u64 = self.cells.iter().map(|(documents, _)| documents).sum();
        if indexed != self.documents {
            return Some(format!("{indexed} of {} documents indexed", self.documents));
        }
        if let Some(cell) = self.cells.iter().position(|(documents, _)| *documents == 0) {
            return Some(format!("cell {cell} indexed nothing"));
        }
        if let Some(reply) = &self.unserved {
            return Some(format!("the index was built and answers {reply}"));
        }
        let requests = self.foreground.inside.count();
        (requests < size.build_requests).then(|| {
            format!("{requests} requests inside the build, the row needs {}", size.build_requests)
        })
    }
}

impl fmt::Display for Build {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let cells: Vec<String> = self
            .cells
            .iter()
            .map(|(documents, took)| format!("{documents} in {} ms", took.as_millis()))
            .collect();
        write!(
            f,
            "{:.0} entries/s on the slowest cell ({}) · {}",
            self.per_s(),
            cells.join(", "),
            self.foreground
        )
    }
}

impl fmt::Display for Foreground {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let [p50, p99, p999] = [50.0, 99.0, 99.9].map(|p| self.inside.percentile(p));
        write!(
            f,
            "foreground {} inside, p50/p99/p99.9/max {p50}/{p99}/{p999}/{} us · generator {:.2} \
             of {} CPUs",
            self.inside.count(),
            self.inside.max(),
            self.generator_cores,
            generator_cpus()
        )
    }
}

/// The foreground's load until `over` is raised. The episode is its window: a
/// warm-up would hold most of a build, its misses counted nowhere and its
/// refusals apart.
fn episode_spec(port: u16, cells: NonZeroUsize, over: Arc<AtomicBool>) -> LoadSpec {
    let rate = FOREGROUND_A_CELL * cells.get() as u64;
    LoadSpec {
        conns: FOREGROUND_CONNECTIONS_A_CELL * cells.get(),
        warmup: Duration::ZERO,
        episode: Some(over),
        ..foreground_spec(port, cells.get() as u16, rate, HANG)
    }
}

impl Foreground {
    /// Runs the foreground around `episode`, which returns when it began and
    /// ended.
    fn around<T>(
        port: u16,
        cells: NonZeroUsize,
        episode: impl FnOnce() -> Result<(T, [Instant; 2]), String>,
    ) -> Result<(T, Foreground), String> {
        let over = Arc::new(AtomicBool::new(false));
        let spec = episode_spec(port, cells, Arc::clone(&over));
        let (ticks, began) = (generator_cpu_ticks()?, Instant::now());
        std::thread::scope(|scope| {
            let load = scope.spawn(|| run(&spec).map_err(|e| format!("the foreground: {e}")));
            #[allow(clippy::disallowed_methods)] // a bench driver's thread, no cell's
            let lead = || std::thread::sleep(LEAD);
            lead();
            let ended = episode();
            // The slots past the episode's end are what says it was covered.
            lead();
            // Raised on a failure too, or the leg runs to its hang bound.
            over.store(true, Relaxed);
            let report = load.join().expect("the foreground");
            let (value, window) = ended?;
            let report = report?;
            let ticks = generator_cpu_ticks()?.saturating_sub(ticks) as f64;
            let cores = ticks / CLOCK_TICKS_PER_S as f64 / began.elapsed().as_secs_f64();
            Ok((value, Foreground::read(&report, window, cores)))
        })
    }

    fn read(report: &LoadReport, [from, to]: [Instant; 2], generator_cores: f64) -> Foreground {
        let mut inside = FineHistogram::new();
        for sample in &report.samples {
            if sample.intended >= from && sample.intended < to {
                inside.record(sample.micros);
            }
        }
        // A refused request is no sample, so an engine that sheds its
        // foreground under a build would read fast.
        let refused = || report.require_no_errors().err().map(|e| format!("the foreground: {e}"));
        let missed =
            || (report.nils > 0).then(|| format!("the foreground: {} misses", report.nils));
        let uneven = || {
            let uneven = report.split.as_ref().and_then(|split| split.uneven())?;
            Some(format!("the foreground: {uneven}"))
        };
        // A leg whose last slot came before the episode's end read a part of it.
        let covered = report.samples.iter().any(|sample| sample.intended >= to);
        let ended = (!covered).then(|| "the foreground ended before the episode".to_owned());
        let fault = refused().or_else(missed).or_else(uneven).or(ended);
        Foreground { inside, fault, generator_cores }
    }
}

impl Node {
    /// Builds one index beside the foreground, `create` or none, over
    /// `documents` documents, polling each cell until it has them all.
    fn build(
        &mut self,
        create: Option<(&str, (&str, &str, &str))>,
        documents: u64,
    ) -> Result<Build, String> {
        let (port, cells) = (self.guard.port, self.cells);
        let idle = self.size.leg;
        let (cells, foreground) = Foreground::around(port, cells, || {
            let before = self.counters(["idx_backfill_inserted"])?;
            let began = Instant::now();
            let Some((namespace, index)) = create else {
                #[allow(clippy::disallowed_methods)] // a bench driver's thread, no cell's
                std::thread::sleep(idle);
                let none = vec![(0, idle); before.len()];
                return Ok((none, [began, Instant::now()]));
            };
            create_index(port, namespace, index)?;
            let cells = self.indexed(&before, documents, began)?;
            Ok((cells, [began, Instant::now()]))
        })?;
        Ok(Build { foreground, cells, documents, unserved: None })
    }

    /// What an equality on `$.u_num`'s value in the corpus's first document
    /// answers in `namespace`, where that is not the document.
    fn unserved(&self, namespace: &str) -> Result<Option<String>, String> {
        let value = self.corpus.integer(&FIELDS[0], 0);
        let text = format!("SELECT * FROM {namespace} WHERE u_num = {value}");
        let reply = call(self.guard.port, &[b"INF.QL", text.as_bytes()])?;
        Ok((!holds_first(&reply)).then(|| quoted(&reply)))
    }

    /// Polls until the cells hold `documents` more entries between them and no
    /// build is open: each cell's own, and when a poll first found them all.
    fn indexed(
        &mut self,
        before: &[[u64; 1]],
        documents: u64,
        began: Instant,
    ) -> Result<Vec<(u64, Duration)>, String> {
        let mut cells = vec![(0, Duration::ZERO); before.len()];
        loop {
            let counters = self.counters(OPEN_BUILDS)?;
            let took = began.elapsed();
            for ((cell, [before]), [inserted, ..]) in cells.iter_mut().zip(before).zip(&counters) {
                if inserted - before != cell.0 {
                    *cell = (inserted - before, took);
                }
            }
            let indexed: u64 = cells.iter().map(|(documents, _)| documents).sum();
            let open: u64 = counters.iter().flat_map(|[_, open @ ..]| open).sum();
            if open == 0 && indexed >= documents {
                return Ok(cells);
            }
            if took >= HANG {
                return Err(format!("{indexed} of {documents} entries built, open {open}"));
            }
            #[allow(clippy::disallowed_methods)] // a bench driver's thread, no cell's
            std::thread::sleep(POLL);
        }
    }

    /// Drops an index and waits until its entries are reclaimed: the next
    /// build shares its turns with nothing.
    fn drop_index(&mut self, name: &str, namespace: &str) -> Result<(), String> {
        acknowledged(self.guard.port, &["INF.IDX", "DROP", name, "ON", namespace])?;
        let began = Instant::now();
        loop {
            let [entries] = self.sums(["idx_reclaim_entries"])?;
            if entries == 0 {
                return Ok(());
            }
            if began.elapsed() >= HANG {
                return Err(format!("{name}: {entries} dropped entries still held"));
            }
            #[allow(clippy::disallowed_methods)] // a bench driver's thread, no cell's
            std::thread::sleep(POLL);
        }
    }
}

/// A page that holds the corpus's first document.
fn holds_first(reply: &[u8]) -> bool {
    let first = crate::index_corpus::key(0);
    reply.starts_with(b"*2\r\n") && reply.windows(first.len()).any(|at| at == first.as_bytes())
}

/// The two rows of this module.
#[derive(Clone, Copy)]
struct Judges {
    rate: Judge,
    foreground: Judge,
}

fn pooled_p999_ms(builds: &[Build]) -> f64 {
    let mut pool = FineHistogram::new();
    for build in builds {
        pool.merge(&build.foreground.inside);
    }
    pool.percentile(99.9) as f64 / 1e3
}

impl Judges {
    /// The rows over `builds`, beside the foreground with nothing built.
    fn rows(self, builds: &[Build], idle: &Foreground, size: &Size) -> Vec<Row> {
        let mut rates: Vec<f64> = builds.iter().map(Build::per_s).collect();
        let least = rates.iter().copied().reduce(f64::min).unwrap_or(f64::NAN);
        let most = rates.iter().copied().reduce(f64::max).unwrap_or(f64::NAN);
        let legs = || builds.iter().map(|build| &build.foreground).chain([idle]);
        let fault = legs().find_map(|leg| leg.fault.clone());
        let short = builds.iter().find_map(|build| build.short(size));
        let cores = legs().map(|leg| leg.generator_cores).fold(0.0, f64::max);
        let generator = generator_took(cores, generator_cpus());
        let rate = Reading {
            fault: fault.clone(),
            short: short.clone(),
            // It offers a build less to share its cells with.
            lifted: generator.clone(),
            lowered: None,
            control: Control::Pair([least, most]),
            value: median(&mut rates),
            range: [least, most],
        };
        let each: Vec<f64> =
            builds.iter().map(|b| b.foreground.inside.percentile(99.9) as f64 / 1e3).collect();
        let idle_ms = idle.inside.percentile(99.9) as f64 / 1e3;
        let foreground = Reading {
            fault,
            short,
            lifted: None,
            lowered: generator,
            control: Control::Ceiling { read: idle_ms, most: size.idle_p999_ms_max },
            value: pooled_p999_ms(builds),
            range: [
                each.iter().copied().reduce(f64::min).unwrap_or(f64::NAN),
                each.iter().copied().reduce(f64::max).unwrap_or(f64::NAN),
            ],
        };
        vec![self.rate.row(rate), self.foreground.row(foreground)]
    }
}

pub(super) fn session(run: &Run<'_>, dir: &str, log: &mut Log) -> Result<Session, String> {
    let size = run.size;
    let judges = Judges {
        rate: Judge::of(run, "idx_backfill_rate", BUILD_BUDGET_PERCENT)?,
        foreground: Judge::of(run, "idx_backfill_fg_p999_ms", BUILD_BUDGET_PERCENT)?,
    };
    let mut node = Node::launch(run.infinityd, dir, (CELLS, size.documents), size)?;
    let port = node.guard.port;
    for namespace in ["fg", "fill", "arr"] {
        create_ns(port, namespace)?;
    }
    let keys = LoadSpec {
        fill: Some(crate::m45rows::scan_storm::FOREGROUND_KEYS),
        target_ops_per_sec: None,
        ..foreground_spec(port, CELLS.get() as u16, 0, HANG)
    };
    let filled = run_fill(&keys)?;
    node.store("fill", size.fill_documents, FILL_DOCUMENT_BYTES)?;
    fill(port, CELLS, "arr", size.array_documents, |index, _, tx| push_array(index, tx))?;
    log.note(format!(
        "a build over {} documents of {FILL_DOCUMENT_BYTES} B, a foreground of \
         {FOREGROUND_A_CELL}/s a cell over {filled} documents of 1 KiB",
        size.fill_documents
    ));

    let idle = node.build(None, size.fill_documents)?;
    log.leg("no build", &idle.foreground);
    let path = FIELDS[0].path();
    let build = |at: usize, log: &mut Log| {
        let index = ("built", path.as_str(), FIELDS[0].index_type());
        let build = node.build(Some(("fill", index)), size.fill_documents)?;
        let build = Build { unserved: node.unserved("fill")?, ..build };
        log.leg(&format!("build {at}"), &build);
        node.drop_index("built", "fill")?;
        Ok(build)
    };
    let builds = until_decided(size.builds, log, build, |builds| {
        judges.rows(builds, &idle.foreground, size)
    })?;
    let rows = judges.rows(&builds, &idle.foreground, size);
    note_rows(&rows, log);
    let planted = plants(&mut node, size, judges, idle, log)?;
    Ok(Session { rows, faults: Vec::new(), planted })
}

fn run_fill(spec: &LoadSpec) -> Result<u64, String> {
    let report = run(spec).map_err(|e| format!("the foreground's fill: {e}"))?;
    if report.errors > 0 {
        return Err(format!("the foreground's fill: {} errors", report.errors));
    }
    Ok(report.ops)
}

/// The planted reds. `idle` is the window that held no build.
fn plants(
    node: &mut Node,
    size: &Size,
    judges: Judges,
    idle: Build,
    log: &mut Log,
) -> Result<Vec<String>, String> {
    let mut control = None;
    let read = |at: usize| {
        if at > 0 {
            control = Some(node.build(None, size.fill_documents)?);
        }
        let idle = control.as_ref().unwrap_or(&idle);
        arrays(node, size, judges, &idle.foreground, log)
    };
    let arrays = decided(size, read, |row| &row.verdict)?;
    let red = |verdict: &Verdict| *verdict == Verdict::Red;
    let vacuous = |verdict: &Verdict| vacuous_for(verdict, "documents indexed");
    let mut faults: Vec<String> =
        expect("an index over 16,384-integer arrays", &arrays, red, "RED", log)
            .into_iter()
            .collect();
    for row in judges.rows(std::slice::from_ref(&idle), &idle.foreground, size) {
        faults.extend(expect("no CREATE", &row, vacuous, "VACUOUS", log));
    }
    Ok(faults)
}

fn arrays(
    node: &mut Node,
    size: &Size,
    judges: Judges,
    idle: &Foreground,
    log: &mut Log,
) -> Result<Row, String> {
    let owed = size.array_documents * crate::index_corpus::ARRAY_INTEGERS;
    let index = ("elements", "$.a[*]", "i64");
    let build = node.build(Some(("arr", index)), owed)?;
    log.leg("planted, arrays", &build);
    node.drop_index("elements", "arr")?;
    let [_, foreground] = <[Row; 2]>::try_from(judges.rows(&[build], idle, size))
        .map_err(|rows| format!("{} build rows", rows.len()))?;
    Ok(foreground)
}

#[cfg(test)]
mod tests {
    use crate::load::Sample;

    use super::*;

    const BUDGET: f64 = BUILD_BUDGET_PERCENT;

    fn foreground(requests: u64, micros: u64) -> Foreground {
        let mut inside = FineHistogram::new();
        for _ in 0..requests {
            inside.record(micros);
        }
        Foreground { inside, fault: None, generator_cores: 0.1 }
    }

    /// A build of 8,000 documents on four cells, the slowest in `millis`.
    fn build(millis: u64, micros: u64) -> Build {
        let took = |ms| (2_000, Duration::from_millis(ms));
        let cells = vec![took(millis / 2), took(millis), took(millis / 2), took(millis / 2)];
        Build {
            foreground: foreground(PASS.build_requests, micros),
            cells,
            documents: 8_000,
            unserved: None,
        }
    }

    fn judges() -> Judges {
        let gate = |id, side, threshold| Judge::at(id, Bar { side, threshold }, BUDGET);
        Judges {
            rate: gate("idx_backfill_rate", Side::AtLeast, 500_000.0),
            foreground: gate("idx_backfill_fg_p999_ms", Side::AtMost, 2.0),
        }
    }

    fn verdicts(builds: &[Build], idle_us: u64) -> [Verdict; 2] {
        let rows = judges().rows(builds, &foreground(100, idle_us), &PASS);
        <[Row; 2]>::try_from(rows).map(|rows| rows.map(|row| row.verdict)).ok().expect("two rows")
    }

    #[test]
    fn a_builds_rate_is_its_slowest_cells() {
        assert_eq!(build(4, 100).per_s(), 500_000.0);
        assert_eq!(verdicts(&[build(2, 100)], 100), [Verdict::Pass, Verdict::Pass]);
        assert_eq!(verdicts(&[build(8, 100)], 100)[0], Verdict::Red);
    }

    /// The plant's red, and what voids it: the foreground with nothing built
    /// at its own bar, and builds that disagree.
    #[test]
    fn a_foreground_held_past_its_bar_reads_red_beside_a_quiet_idle() {
        assert_eq!(verdicts(&[build(2, 2_500)], 100)[1], Verdict::Red);
        assert!(matches!(verdicts(&[build(2, 2_500)], 1_000)[1], Verdict::Void(_)));
        let apart = [build(2, 100), build(4, 100)];
        assert!(matches!(verdicts(&apart, 100)[0], Verdict::Void(_)));
    }

    /// A build shorter than a percentile needs: every build's requests are
    /// one pool, where the median of three would hide the slow one.
    #[test]
    fn the_foregrounds_percentile_is_over_every_build() {
        let builds = [build(2, 100), build(2, 100), build(2, 3_000)];
        assert_eq!(pooled_p999_ms(&builds), 3.0);
        assert_eq!(verdicts(&builds, 100)[1], Verdict::Red);
    }

    /// The plant with no `CREATE`, and a build that is not whole.
    #[test]
    fn a_window_without_a_whole_build_is_vacuous() {
        let none = |cells: Vec<(u64, Duration)>| {
            let build = Build { cells, ..build(2, 100) };
            let [rate, foreground] = verdicts(&[build], 100);
            let vacuous = |verdict: &Verdict| matches!(verdict, Verdict::Vacuous(_));
            vacuous(&rate) && vacuous(&foreground)
        };
        let took = Duration::from_millis(2);
        assert!(none(vec![(0, took); 4]), "no index was built");
        assert!(none(vec![(2_000, took), (2_000, took), (2_000, took), (1_999, took)]));
        assert!(none(vec![(4_000, took), (4_000, took), (0, took), (0, took)]));
        let mut brief = build(2, 100);
        brief.foreground = foreground(PASS.build_requests - 1, 100);
        assert!(matches!(verdicts(&[brief], 100)[1], Verdict::Vacuous(_)));
        let unready = Build { unserved: Some("-ERR no access path".into()), ..build(2, 100) };
        assert!(matches!(verdicts(&[unready], 100)[0], Verdict::Vacuous(_)));
        assert!(holds_first(b"*2\r\n$-1\r\n*2\r\n$12\r\nd:0000000000\r\n$2\r\n{}\r\n"));
        assert!(!holds_first(b"*2\r\n$-1\r\n*0\r\n"), "an index that lost it");
        assert!(!holds_first(b"-ERR d:0000000000\r\n"), "a refusal");
    }

    /// The first replies of a build's foreground are the build's: a node that
    /// lost its documents misses from the first on, and each miss is counted.
    #[test]
    fn a_foregrounds_first_misses_are_counted() {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
        let port = listener.local_addr().expect("address").port();
        let over = Arc::new(AtomicBool::new(false));
        let raise = Arc::clone(&over);
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().expect("accept");
            assert!(stream.read(&mut [0; 4_096]).expect("the namespace's choice") > 0);
            stream.write_all(b"+OK\r\n").expect("the namespace");
            assert!(stream.read(&mut [0; 4_096]).expect("a request") > 0);
            raise.store(true, Relaxed);
            stream.write_all(b"$-1\r\n").expect("a miss");
        });
        let one = NonZeroUsize::MIN;
        // One connection, wherever it lands, with one request in flight.
        let spec = episode_spec(port, one, over);
        let spec = LoadSpec { conns: 1, pipeline: 1, cell_split: None, ..spec };
        let report = run(&spec).expect("a load");
        server.join().expect("server");
        assert_eq!((report.sent, report.nils), (1, 1));
        let window = [Instant::now(); 2];
        let read = Foreground::read(&report, window, 0.1);
        assert_eq!(read.fault.as_deref(), Some("the foreground: 1 misses"));
    }

    /// A generator over its bar offers a build less to share its cells with: a
    /// slow build beside it is slow, and the foreground's latency may be its
    /// own.
    #[test]
    fn a_bound_generator_voids_no_slow_builds_red() {
        let with = |millis, micros| {
            let mut build = build(millis, micros);
            build.foreground.generator_cores = generator_cpus() as f64;
            verdicts(&[build], 100)
        };
        let [rate, foreground] = with(8, 2_500);
        assert_eq!(rate, Verdict::Red);
        assert!(matches!(foreground, Verdict::Void(_)), "{foreground}");
        assert!(matches!(with(2, 100)[0], Verdict::Void(_)), "a fast one proves nothing");
    }

    /// A request belongs to the build its slot fell in, whenever it was
    /// answered, and a foreground that ended first is no measure of it.
    #[test]
    fn the_requests_inside_are_those_due_inside() {
        let from = Instant::now();
        let at = |ms| from + Duration::from_millis(ms);
        let sample = |ms, micros| Sample { intended: at(ms), micros };
        let samples =
            vec![sample(9, 1), sample(10, 2), sample(19, 50_000), sample(20, 4), sample(21, 5)];
        let mut report = LoadReport { samples, ..LoadReport::default() };
        let read = Foreground::read(&report, [at(10), at(20)], 0.1);
        assert_eq!((read.inside.count(), read.inside.max(), read.fault), (2, 50_000, None));
        let read = Foreground::read(&report, [at(10), at(22)], 0.1);
        assert_eq!(read.fault.as_deref(), Some("the foreground ended before the episode"));
        let read = Foreground::read(&report, [at(10), at(21)], 0.1);
        assert_eq!(read.fault, None, "a slot due as the episode ended came after it");
        report.nils = 1;
        let read = Foreground::read(&report, [at(10), at(20)], 0.1);
        assert_eq!(read.fault.as_deref(), Some("the foreground: 1 misses"));
        // Refused before a window opened or in it: neither is a sample.
        for (errors, warmup_errors) in [(1, 0), (0, 1)] {
            let samples = vec![sample(10, 2), sample(20, 4)];
            let report = LoadReport { samples, errors, warmup_errors, ..LoadReport::default() };
            let read = Foreground::read(&report, [at(10), at(20)], 0.1);
            assert!(read.fault.is_some_and(|why| why.contains("error replies under load")));
        }
    }
}
