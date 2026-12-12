//! The `.SCAN` foreground storm: every cell's loop-iteration p99.9 stays
//! under 2 ms while consented full scans run beside a foreground load
//! (ADR-0241 D6, as its A2.1 reads it: for a residual whose records each
//! pay within a leg). One node of 8 cells, its namespaces in memory, so no
//! log barrier stands in an iteration; each cell's histogram read on its
//! own connection over a loaded window (ADR-0136 D4, D5: the rank is
//! ⌈0.999 n⌉, the reading a bucket's upper bound).
//!
//! Seven legs a session, one binary, in order: `control` (no scan), `live`
//! (8 `COUNT(*)` drains over 10⁷ records, no residual), `fuel` (a record at
//! the cap in fuel and meter), `price` (the worst shape of ADR-0241 A2.2's probe,
//! a record of a leg's quota less 2 units), `meter` (failed hops whose
//! meter part passes a leg: printed on a `scan-storm-deviation:` line and
//! gated by none, ADR-0245 D7.6), `expired` (every record's deadline the
//! drains' start, no index) and `control′`. The A/A pair's p99.9 a cell
//! more than one bucket apart makes the instrument the finding. The
//! foreground offered rate R is the highest of a sweep at which every
//! cell's control p99.9 is under the 500 µs tripwire, the generator not
//! saturated; three sessions, the verdict their maximum.
//!
//! `inf-bench scan-storm --base <plain> --candidate <planted> --leg <leg>`
//! runs one leg at its canary size on each node, for a planted binary row:
//! `scan-storm-red:` a gated leg's scanned cell over the bar on the
//! candidate alone; `scan-storm-vacuous:` the `meter` leg's pushed
//! intervals 0 on the candidate where the base's push once a leg, the
//! candidate starting more legs. Exit 0 within, 1 caught, 2 no verdict.
//! Every request's hang bound is 64 s: a request past it fails the run.

use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::net::TcpStream;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Barrier};
use std::thread::JoinHandle;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use inf_foundation::LogHistogram;

use crate::gaterun::loop_scrape::LoopScraper;
use crate::gaterun::{ServerGuard, spawn_infinityd};
use crate::load::split::{CellSplit, Placement};
use crate::load::{LoadReport, LoadSpec, run_checked};
use crate::loop_histogram::{Snapshot, window_counts};
use crate::resp::{connect, encode_command, reply_len, request_bounded};

/// The node's cells.
const CELLS: u16 = 8;
/// Drains a scan leg runs, begun together: under the 64 legs a cell parks.
const DRAINS: usize = 8;
/// The most drains a row may ask (`--drains`): 63 parked and one walking.
const DRAINS_MAX: usize = 63;
const WINDOW: Duration = Duration::from_secs(30);
/// A request's hang bound: twice the longest wait a parked leg may meet
/// behind 7 `meter` legs, 8 × (1 + 2,049) pace intervals of 2 ms.
const HANG: Duration = Duration::from_secs(64);
/// The bar, loop-iteration p99.9 a cell (ADR-0241 D6).
const BAR_US: u64 = 2_000;
/// The tripwire the control's R keeps every cell under, strictly (ADR-0136 D5).
const TRIPWIRE_US: u64 = 500;
const SESSIONS: usize = 3;
/// The foreground: 10⁴ keys of 1 KiB documents, 90 % reads.
const FOREGROUND_KEYS: u64 = 10_000;
const FOREGROUND_BYTES: usize = 1_024;
/// The sweep: offered rates 10⁴ × 2ᵏ ops a second, 10 s a point.
const SWEEP_FROM: u64 = 10_000;
const SWEEP_POINTS: u32 = 8;
const SWEEP_WINDOW: Duration = Duration::from_secs(10);
/// A canary run's offered rate: the sweep's first point.
const CANARY_RATE: u64 = SWEEP_FROM;
/// A leg's work quota and the residual's scale, as `inf_query::limits`
/// builds them (ADR-0241 D7 with A2.2): this generator links no engine
/// crate but `inf-foundation`, so a node whose residual cap is not `CAP`
/// is refused before any dataset is sized (`cap_matches`).
const QUOTA: u64 = 2_048;
const SCALE: u64 = 4;
const CAP: u64 = (QUOTA - 2) * SCALE;
/// The command meter's charges (ADR-0217 D6).
const METER_B: u64 = 1 << 22;
/// `meter`'s object: 2¹⁶ keys, a failed hop passing each.
const METER_KEYS: u64 = 1 << 16;
/// `price`'s record: the worst shape of ADR-0241 A2.2's probe, `a[*].b` over
/// objects, of the most objects whose record charges at most `QUOTA` − 2
/// units at `SCALE` (the probe's `storm size walk-hop` line at
/// scale 4: 8,071 steps of a record's 8,184).
const PRICE_OBJECTS: u64 = 2_017;
/// A scan leg's reap cap (`IDX_READ_REAPS_MAX`).
const REAP_CAP: u64 = 256;
const SECTIONS: [&[u8]; 2] = [b"stats", b"tripwires"];
const PAGE_BYTES_MAX: usize = 1 << 16;

/// The datasets' sizes, in records.
#[derive(Clone, Copy)]
struct Sizes {
    live: u64,
    fuel: u64,
    price: u64,
    meter: u64,
    expired: u64,
}

const FULL: Sizes =
    Sizes { live: 10_000_000, fuel: 1 << 14, price: 1 << 14, meter: 64, expired: 1_000_000 };
/// A canary leg's: a cell of whole legs.
const CANARY: Sizes = Sizes { live: 100_000, fuel: 1 << 12, price: 1 << 12, meter: 64, expired: 0 };

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Leg {
    Control,
    Live,
    Fuel,
    Price,
    Meter,
    Expired,
    ControlAgain,
}

const SESSION_LEGS: [Leg; 7] =
    [Leg::Control, Leg::Live, Leg::Fuel, Leg::Price, Leg::Meter, Leg::Expired, Leg::ControlAgain];

impl Leg {
    fn name(self) -> &'static str {
        match self {
            Leg::Control => "control",
            Leg::Live => "live",
            Leg::Fuel => "fuel",
            Leg::Price => "price",
            Leg::Meter => "meter",
            Leg::Expired => "expired",
            Leg::ControlAgain => "control'",
        }
    }

    fn parse(name: &str) -> Option<Leg> {
        SESSION_LEGS.into_iter().find(|leg| leg.name() == name)
    }

    /// The namespace its drains read, and its records at `sizes`.
    fn table(self, sizes: Sizes) -> Option<(&'static str, u64)> {
        match self {
            Leg::Control | Leg::ControlAgain => None,
            Leg::Live => Some(("storm", sizes.live)),
            Leg::Fuel => Some(("storm_f", sizes.fuel)),
            Leg::Price => Some(("storm_p", sizes.price)),
            Leg::Meter => Some(("storm_m", sizes.meter)),
            Leg::Expired => Some(("storm_x", sizes.expired)),
        }
    }

    fn statement(self) -> Option<String> {
        let (ns, _) = self.table(FULL)?;
        let filter = match self {
            Leg::Fuel => " WHERE a[*] IN (1001, 1002, 1003, 1004)".to_string(),
            Leg::Price => " WHERE a[*].b = 1001".to_string(),
            Leg::Meter => format!(" WHERE {}", meter_filter()),
            Leg::Control | Leg::ControlAgain | Leg::Live | Leg::Expired => String::new(),
        };
        Some(format!("SELECT COUNT(*) FROM {ns}.SCAN{filter}"))
    }

    /// Gated by the bar: every scan leg but `meter`.
    fn gated(self) -> bool {
        matches!(self, Leg::Live | Leg::Fuel | Leg::Price | Leg::Expired)
    }

    /// A record of the leg's table.
    fn record(self, i: u64) -> String {
        match self {
            Leg::Fuel => {
                let numbers: Vec<String> = (0..CAP / 6).map(|n| n.to_string()).collect();
                format!(r#"{{"a":[{}]}}"#, numbers.join(","))
            }
            Leg::Price => {
                let objects: Vec<String> =
                    (0..PRICE_OBJECTS).map(|n| format!(r#"{{"b":{n}}}"#)).collect();
                format!(r#"{{"a":[{}]}}"#, objects.join(","))
            }
            Leg::Meter => {
                let keys: Vec<String> =
                    (0..METER_KEYS).map(|k| format!(r#""k{k:05}":0"#)).collect();
                format!(r#"{{"o":{{{}}}}}"#, keys.join(","))
            }
            Leg::Control | Leg::ControlAgain | Leg::Live | Leg::Expired => {
                format!(r#"{{"v":{i},"pad":"{}"}}"#, "x".repeat(104))
            }
        }
    }
}

/// `meter`'s residual: h failed hops over the 2¹⁶-key object, h the most
/// whose charges stay under the meter's B less a leg's quota at the scale.
fn meter_filter() -> String {
    let hops = (METER_B - QUOTA * SCALE) / METER_KEYS;
    let terms: Vec<String> = (0..hops).map(|h| format!("o.z{h} = 1")).collect();
    terms.join(" OR ")
}

/// One cell's reading over a leg's window.
#[derive(Clone, Debug, Default)]
struct CellRead {
    samples: u64,
    p999_us: u64,
    /// Iterations in buckets whose upper bound is at or over the bar.
    over: u64,
    top_us: u64,
    legs: u64,
    waits: u64,
    refusals: u64,
    pushes: u64,
    expired_lazy: u64,
}

impl CellRead {
    /// The least count over the bar at which p99.9 reads over it.
    fn engaged(&self) -> bool {
        self.over > self.samples / 1_000
    }
}

#[derive(Debug, Default)]
struct LegRead {
    cells: Vec<CellRead>,
    pages: u64,
    scanned: u64,
    foreground: Option<(f64, u64, u64)>,
}

impl LegRead {
    /// The cell its drains walked most.
    fn scanned_cell(&self) -> usize {
        (0..self.cells.len()).max_by_key(|&c| self.cells[c].legs).unwrap_or(0)
    }

    fn legs_total(&self) -> u64 {
        self.cells.iter().map(|c| c.legs).sum()
    }
}

fn field(info: &BTreeMap<String, String>, name: &str) -> Result<u64, String> {
    info.get(name).and_then(|v| v.parse().ok()).ok_or_else(|| format!("INFO lacks {name}"))
}

fn cell_read(
    before: (&Snapshot, &BTreeMap<String, String>),
    after: (&Snapshot, &BTreeMap<String, String>),
) -> Result<CellRead, String> {
    let counts = window_counts(before.0, after.0)?;
    let samples: u64 = counts.iter().sum();
    if samples == 0 {
        return Err(format!("cell {}: an empty loop window", before.0.cell));
    }
    let rank = (u128::from(samples) * 999).div_ceil(1000);
    let (mut seen, mut read) = (0u128, CellRead { samples, ..CellRead::default() });
    for (index, &count) in counts.iter().enumerate() {
        let upper = LogHistogram::bucket_upper_bound(index).unwrap_or(u64::MAX);
        seen += u128::from(count);
        if seen >= rank && read.p999_us == 0 {
            read.p999_us = upper;
        }
        if count > 0 {
            read.top_us = upper;
            if upper >= BAR_US {
                read.over += count;
            }
        }
    }
    let delta = |name: &str| -> Result<u64, String> {
        let (b, a) = (field(before.1, name)?, field(after.1, name)?);
        a.checked_sub(b).ok_or_else(|| format!("{name} went back"))
    };
    read.legs = delta("scan_legs")?;
    read.waits = delta("scan_paced_waits")?;
    read.refusals = delta("scan_parked_refusals")?;
    read.pushes = delta("scan_pace_pushed_intervals")?;
    read.expired_lazy = delta("expired_lazy")?;
    Ok(read)
}

/// A count page: its cursor, its count and the records it scanned.
fn count_page(reply: &[u8]) -> Result<(Option<Vec<u8>>, u64, u64), String> {
    let shown = || String::from_utf8_lossy(&reply[..reply.len().min(120)]).into_owned();
    let rest = reply.strip_prefix(b"*2\r\n").ok_or_else(|| format!("not a page: {}", shown()))?;
    let line_end = rest.iter().position(|&b| b == b'\n').ok_or("a page's cursor line")?;
    let (cursor, body) = match &rest[..line_end + 1] {
        b"$-1\r\n" | b"_\r\n" => (None, &rest[line_end + 1..]),
        line => {
            let len: usize = std::str::from_utf8(&line[1..line.len() - 2])
                .ok()
                .and_then(|v| v.parse().ok())
                .ok_or_else(|| format!("a cursor's length: {}", shown()))?;
            let start = line_end + 1;
            let token = rest.get(start..start + len).ok_or("a short cursor")?.to_vec();
            (Some(token), rest.get(start + len + 2..).ok_or("a short page")?)
        }
    };
    let text = std::str::from_utf8(body).map_err(|_| "a count page's body")?;
    let ints: Vec<u64> =
        text.split("\r\n").filter_map(|l| l.strip_prefix(':')?.parse().ok()).collect();
    match ints.as_slice() {
        [count, scanned] => Ok((cursor, *count, *scanned)),
        _ => Err(format!("a count page's two integers: {}", shown())),
    }
}

#[derive(Default)]
struct Tally {
    pages: u64,
    scanned: u64,
}

/// One drain's loop: a page, its cursor sent back unchanged; at the null,
/// again from the start when `again`, else done. Stops issuing at `stop`.
fn drain_loop(
    stream: &mut TcpStream,
    statement: &str,
    again: bool,
    stop: &AtomicBool,
) -> Result<Tally, String> {
    let mut tally = Tally::default();
    let mut token: Option<Vec<u8>> = None;
    while !stop.load(Ordering::Acquire) {
        let mut argv: Vec<&[u8]> = vec![b"INF.QL", statement.as_bytes()];
        argv.extend(token.as_deref());
        let reply = request_bounded(stream, &argv, PAGE_BYTES_MAX)
            .map_err(|e| format!("a drain's request past its hang bound or failed: {e}"))?;
        let (next, _, scanned) = count_page(&reply)?;
        tally.pages += 1;
        tally.scanned += scanned;
        token = next;
        if token.is_none() && !again {
            break;
        }
    }
    Ok(tally)
}

struct Drains {
    stop: Arc<AtomicBool>,
    handles: Vec<JoinHandle<Result<Tally, String>>>,
}

impl Drains {
    /// `n` drains of `statement`, begun together once each is connected.
    fn start(port: u16, statement: &str, n: usize, again: bool) -> Result<Drains, String> {
        let stop = Arc::new(AtomicBool::new(false));
        let begin = Arc::new(Barrier::new(n + 1));
        let mut handles = Vec::with_capacity(n);
        for _ in 0..n {
            let mut stream = connect("127.0.0.1", port)?;
            stream.set_read_timeout(Some(HANG)).map_err(|e| e.to_string())?;
            stream.set_write_timeout(Some(HANG)).map_err(|e| e.to_string())?;
            let (stop, begin, statement) = (stop.clone(), begin.clone(), statement.to_string());
            handles.push(std::thread::spawn(move || {
                begin.wait();
                drain_loop(&mut stream, &statement, again, &stop)
            }));
        }
        begin.wait();
        Ok(Drains { stop, handles })
    }

    fn ended(&self) -> bool {
        self.handles.iter().all(JoinHandle::is_finished)
    }

    /// Stops issuing and waits each page in flight: the drains' tallies.
    fn stop(self) -> Result<Tally, String> {
        self.stop.store(true, Ordering::Release);
        let mut sum = Tally::default();
        for handle in self.handles {
            let tally = handle.join().map_err(|_| "a drain panicked")??;
            sum.pages += tally.pages;
            sum.scanned += tally.scanned;
        }
        Ok(sum)
    }
}

/// Sends `command(i)` for every `i` below `count` over 8 connections bound
/// to `ns`, pipelined, each reply `want`.
fn pipeline(
    port: u16,
    ns: &str,
    count: u64,
    command: &(dyn Fn(u64) -> Vec<Vec<u8>> + Sync),
    want: &[u8],
) -> Result<(), String> {
    const CONNS: u64 = 8;
    const BATCH: u64 = 256;
    std::thread::scope(|scope| {
        let workers: Vec<_> = (0..CONNS)
            .map(|lane| {
                scope.spawn(move || -> Result<(), String> {
                    let mut stream = connect("127.0.0.1", port)?;
                    stream.set_read_timeout(Some(HANG)).map_err(|e| e.to_string())?;
                    let used =
                        request_bounded(&mut stream, &[b"INF.NS", b"USE", ns.as_bytes()], 64)?;
                    if used != b"+OK\r\n" {
                        return Err(format!("INF.NS USE {ns}: {}", String::from_utf8_lossy(&used)));
                    }
                    let mut i = lane;
                    while i < count {
                        let mut sent = 0;
                        let mut out = Vec::new();
                        while sent < BATCH && i < count {
                            let argv = command(i);
                            let argv: Vec<&[u8]> = argv.iter().map(Vec::as_slice).collect();
                            out.extend_from_slice(&encode_command(&argv));
                            (sent, i) = (sent + 1, i + CONNS);
                        }
                        stream.write_all(&out).map_err(|e| format!("write: {e}"))?;
                        expect_replies(&mut stream, sent, want)?;
                    }
                    Ok(())
                })
            })
            .collect();
        workers
            .into_iter()
            .try_for_each(|w| w.join().map_err(|_| "a filler panicked".to_string())?)
    })
}

fn expect_replies(stream: &mut TcpStream, mut count: u64, want: &[u8]) -> Result<(), String> {
    let (mut buf, mut chunk) = (Vec::new(), [0u8; 16_384]);
    while count > 0 {
        if let Some(n) = reply_len(&buf) {
            if &buf[..n] != want {
                return Err(format!("a fill reply: {}", String::from_utf8_lossy(&buf[..n])));
            }
            buf.drain(..n);
            count -= 1;
            continue;
        }
        let n = stream.read(&mut chunk).map_err(|e| format!("read: {e}"))?;
        if n == 0 {
            return Err("the node closed a filler".into());
        }
        buf.extend_from_slice(&chunk[..n]);
    }
    Ok(())
}

fn call(port: u16, argv: &[&[u8]]) -> Result<Vec<u8>, String> {
    let mut stream = connect("127.0.0.1", port)?;
    stream.set_read_timeout(Some(HANG)).map_err(|e| e.to_string())?;
    request_bounded(&mut stream, argv, PAGE_BYTES_MAX)
}

fn create_ns(port: u16, ns: &str) -> Result<(), String> {
    let reply = call(port, &[b"INF.NS", b"CREATE", ns.as_bytes(), b"MODE", b"memory"])?;
    if reply != b"+OK\r\n" {
        return Err(format!("INF.NS CREATE {ns}: {}", String::from_utf8_lossy(&reply)));
    }
    Ok(())
}

/// A leg's table, filled.
fn fill_table(port: u16, leg: Leg, sizes: Sizes) -> Result<(), String> {
    let Some((ns, count)) = leg.table(sizes) else { return Ok(()) };
    create_ns(port, ns)?;
    let set = |i: u64| {
        vec![
            b"JSON.SET".to_vec(),
            format!("{ns}:{i:010}").into_bytes(),
            b"$".to_vec(),
            leg.record(i).into_bytes(),
        ]
    };
    pipeline(port, ns, count, &set, b"+OK\r\n")
}

/// The node's residual cap is `CAP` (ADR-0241 A2.2's wire rows): a record
/// of ⌊cap ÷ 6⌋ numbers is served at a leg's start, one of ⌈cap ÷ 4⌉ is
/// refused at the cap.
fn cap_matches(port: u16) -> Result<(), String> {
    create_ns(port, "cap")?;
    let statement = b"SELECT COUNT(*) FROM cap.SCAN WHERE a[*] IN (1001, 1002, 1003, 1004)";
    for (numbers, served) in [(CAP / 6, true), (CAP.div_ceil(4), false)] {
        let members: Vec<String> = (0..numbers).map(|n| n.to_string()).collect();
        let doc = format!(r#"{{"a":[{}]}}"#, members.join(","));
        let mut stream = connect("127.0.0.1", port)?;
        stream.set_read_timeout(Some(HANG)).map_err(|e| e.to_string())?;
        for argv in
            [&[&b"INF.NS"[..], b"USE", b"cap"][..], &[b"JSON.SET", b"one", b"$", doc.as_bytes()]]
        {
            let reply = request_bounded(&mut stream, argv, PAGE_BYTES_MAX)?;
            if reply != b"+OK\r\n" {
                return Err(format!("the cap's record: {}", String::from_utf8_lossy(&reply)));
            }
        }
        let mut refused = false;
        let mut token: Option<Vec<u8>> = None;
        for _ in 0..64 {
            let mut argv: Vec<&[u8]> = vec![b"INF.QL", statement];
            argv.extend(token.as_deref());
            let reply = request_bounded(&mut stream, &argv, PAGE_BYTES_MAX)?;
            if reply == b"-ERR predicate fuel exhausted\r\n" {
                refused = true;
                break;
            }
            token = count_page(&reply)?.0;
            if token.is_none() {
                break;
            }
        }
        if refused == served {
            return Err(format!(
                "the node's residual cap is not this generator's {CAP} (scale {SCALE}): \
                 {numbers} numbers {}",
                if served { "refused" } else { "served" }
            ));
        }
    }
    Ok(())
}

/// A fresh node of `CELLS` cells under `root`, its foreground namespace
/// filled and its cap checked, with its cells' scrape connections.
fn node_up(bin: &str, root: &str, tag: &str) -> Result<(ServerGuard, LoopScraper), String> {
    let dir = format!("{root}/scan-storm-{}-{tag}", std::process::id());
    std::fs::create_dir_all(&dir).map_err(|e| format!("{dir}: {e}"))?;
    let guard = spawn_infinityd(bin, CELLS, &["--data-dir", &dir])?;
    let port = guard.port;
    cap_matches(port)?;
    create_ns(port, "fg")?;
    let fill =
        LoadSpec { fill: Some(FOREGROUND_KEYS), conns: 8, ..foreground_spec(port, 0, WINDOW) };
    run_checked(&fill)?;
    let scraper = LoopScraper::connect(port, CELLS)?;
    Ok((guard, scraper))
}

/// The foreground: 8 connections, one a cell, an open loop at `rate`, 90 %
/// `JSON.GET` and 10 % `JSON.SET` of 1 KiB over 10⁴ keys of `fg`, which no
/// drain reads; latency from each intended send.
fn foreground_spec(port: u16, rate: u64, duration: Duration) -> LoadSpec {
    let cells = std::num::NonZeroUsize::new(usize::from(CELLS)).expect("cells");
    LoadSpec {
        port,
        conns: 8,
        pipeline: 16,
        duration,
        set_weight: 1,
        get_weight: 9,
        keys: FOREGROUND_KEYS,
        key_prefix: "fg:".into(),
        value_size: FOREGROUND_BYTES,
        setup: vec![vec![b"INF.NS".to_vec(), b"USE".to_vec(), b"fg".to_vec()]],
        target_ops_per_sec: Some(rate),
        cell_split: Some(CellSplit { cells, placement: Placement::Balance }),
        json: true,
        ..LoadSpec::default()
    }
}

/// The generator kept its offered rate: no slot skipped, 95 % of it sent.
fn saturated(report: &LoadReport) -> bool {
    report.skipped_pipeline_full > 0 || report.sent * 20 < report.offered * 19
}

/// Every cell's loop snapshot and its counters, in cell order.
type CellsAt = (Vec<Snapshot>, Vec<BTreeMap<String, String>>);

fn snapshot(scraper: &mut LoopScraper) -> Result<CellsAt, String> {
    let snaps = scraper.fresh()?;
    let infos = scraper.info(&SECTIONS)?;
    Ok((snaps, infos))
}

/// Every cell's parked bytes 0: the next leg may begin.
fn wait_quiet(scraper: &mut LoopScraper) -> Result<(), String> {
    let deadline = Instant::now() + HANG;
    loop {
        let infos = scraper.info(&[b"tripwires"])?;
        let parked: u64 = infos.iter().map(|i| field(i, "scan_parked_bytes").unwrap_or(1)).sum();
        if parked == 0 {
            return Ok(());
        }
        if Instant::now() >= deadline {
            return Err("parked scan bytes past the hang bound after the drains stopped".into());
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// Every record of `storm_x` takes a deadline a few seconds ahead; the
/// answer is that instant, when the drains begin.
fn expire_all(port: u16, count: u64) -> Result<Instant, String> {
    const AHEAD: Duration = Duration::from_secs(20);
    let start = Instant::now();
    let unix = SystemTime::now().duration_since(UNIX_EPOCH).map_err(|e| e.to_string())?;
    let at = (unix + AHEAD).as_millis().to_string();
    let expire = |i: u64| {
        vec![
            b"PEXPIREAT".to_vec(),
            format!("storm_x:{i:010}").into_bytes(),
            at.clone().into_bytes(),
        ]
    };
    pipeline(port, "storm_x", count, &expire, b":1\r\n")?;
    let due = start + AHEAD;
    if Instant::now() >= due {
        return Err("the deadlines were set past their own instant".into());
    }
    std::thread::sleep(due - Instant::now());
    Ok(due)
}

/// One leg's window: its drains begun together, the cells read before
/// and after the foreground's window (the drains' end for `expired`), the
/// drains stopped and every parked leg answered.
fn run_leg(
    port: u16,
    scraper: &mut LoopScraper,
    leg: Leg,
    (rate, drains, sizes): (u64, usize, Sizes),
) -> Result<LegRead, String> {
    if leg == Leg::Expired {
        expire_all(port, sizes.expired)?;
    }
    let set = match leg.statement() {
        Some(statement) => Some(Drains::start(port, &statement, drains, leg != Leg::Expired)?),
        None => None,
    };
    let before = snapshot(scraper)?;
    let spec = foreground_spec(port, rate, WINDOW);
    let load = std::thread::spawn(move || run_checked(&spec));
    if let Some(set) = set.as_ref().filter(|_| leg == Leg::Expired) {
        let end = Instant::now() + WINDOW;
        while !set.ended() && Instant::now() < end {
            std::thread::sleep(Duration::from_millis(10));
        }
    } else {
        while !load.is_finished() {
            std::thread::sleep(Duration::from_millis(10));
        }
    }
    let after = snapshot(scraper)?;
    let report = load.join().map_err(|_| "the foreground panicked")??;
    let tally = match set {
        Some(set) => set.stop()?,
        None => Tally::default(),
    };
    wait_quiet(scraper)?;
    let cells = (0..usize::from(CELLS))
        .map(|c| cell_read((&before.0[c], &before.1[c]), (&after.0[c], &after.1[c])))
        .collect::<Result<Vec<_>, _>>()?;
    let foreground = Some((report.ops_per_sec, report.p999_us, report.skipped_pipeline_full));
    Ok(LegRead { cells, pages: tally.pages, scanned: tally.scanned, foreground })
}

/// The leg's liveness clauses that failed (cell 0 unless named): its
/// `VACUOUS` reasons.
fn vacuous(leg: Leg, read: &LegRead) -> Vec<String> {
    let mut out = Vec::new();
    let zero = &read.cells[0];
    let mut need = |ok: bool, what: String| {
        if !ok {
            out.push(what);
        }
    };
    if leg.statement().is_some() {
        need(zero.waits > 0, format!("scan_paced_waits {} on cell 0", zero.waits));
    }
    let per_page = read.scanned.checked_div(read.pages).unwrap_or(0);
    match leg {
        Leg::Live | Leg::Fuel | Leg::Price => {
            let legs = read.legs_total();
            need(legs >= 5_000, format!("scan_legs {legs} over the cells, under 5000"));
            let ok = if leg == Leg::Live { per_page >= 1_000 } else { (1..=2).contains(&per_page) };
            need(ok, format!("{per_page} records scanned a page"));
        }
        Leg::Meter => {
            need(zero.legs > 0, "scan_legs 0 on cell 0".into());
            need(zero.pushes > 0, "scan_pace_pushed_intervals 0 on cell 0".into());
        }
        Leg::Expired => {
            let floor = REAP_CAP * (zero.samples / 1_000 + 1);
            need(read.legs_total() > 0, "scan_legs 0".into());
            need(
                zero.expired_lazy >= floor,
                format!("expired_lazy {} under {floor}", zero.expired_lazy),
            );
        }
        Leg::Control | Leg::ControlAgain => {}
    }
    out
}

/// The leg's line, its scanned cell's and its worst cell's readings.
fn leg_line(who: &str, leg: Leg, read: &LegRead) -> String {
    let at = read.scanned_cell();
    let worst = (0..read.cells.len()).max_by_key(|&c| read.cells[c].p999_us).unwrap_or(0);
    let (s, w) = (&read.cells[at], &read.cells[worst]);
    let (ops, p999, skipped) = read.foreground.unwrap_or_default();
    format!(
        "scan-storm: {who} leg {}: cell {at} n {} p99.9 {} us, {} at or over 2 ms, top {} us, \
         legs {} waits {} pushes {} refusals {}; worst cell {worst} p99.9 {} us; legs {} over \
         the cells, pages {} scanned {}; foreground {ops:.0} ops/s p99.9 {p999} us skipped \
         {skipped}",
        leg.name(),
        s.samples,
        s.p999_us,
        s.over,
        s.top_us,
        s.legs,
        s.waits,
        s.pushes,
        s.refusals,
        w.p999_us,
        read.legs_total(),
        read.pages,
        read.scanned
    )
}

/// A gated leg's cells over the bar: the scanned ones (the design's red)
/// and the ones no drain reached (the concurrent control's: the instrument
/// is the finding).
fn over_bar(read: &LegRead) -> (Vec<usize>, Vec<usize>) {
    let over: Vec<usize> =
        (0..read.cells.len()).filter(|&c| read.cells[c].p999_us >= BAR_US).collect();
    over.into_iter().partition(|&c| read.cells[c].legs > 0)
}

/// `meter`'s print: never the AC's evidence (ADR-0245 D7.6's deviation).
fn deviation_line(who: &str, read: &LegRead) -> String {
    let zero = &read.cells[0];
    format!(
        "scan-storm-deviation: {who} leg meter cell 0: p99.9 {} us, {} iterations at or over \
         2 ms of {}, top {} us, pushed intervals {} over {} legs (a record's meter part past a \
         leg: printed, gated by none)",
        zero.p999_us, zero.over, zero.samples, zero.top_us, zero.pushes, zero.legs
    )
}

/// `inf-bench scan-storm`: the exit code a binary canary row reads.
pub(crate) fn cmd_scan_storm(args: &[String]) -> u8 {
    let (lines, code) = canary(args).unwrap_or_else(|why| (vec![format!("NO VERDICT: {why}")], 2));
    for line in lines {
        println!("{line}");
    }
    code
}

fn canary(args: &[String]) -> Result<(Vec<String>, u8), String> {
    if !cfg!(target_os = "linux") {
        return Ok((vec!["WITHHELD: the storm reads a Linux node".into()], 2));
    }
    if args.iter().any(|arg| arg == "--preflight") {
        if args.len() != 1 {
            return Err("--preflight runs alone".into());
        }
        return Ok((vec!["scan-storm: host admitted (Linux)".into()], 0));
    }
    let known = ["base", "candidate", "leg", "drains", "data-root"];
    let flags = crate::cli::Flags::parse(args, &[], &known)?;
    let leg = Leg::parse(flags.require("leg")?).ok_or("--leg is live, fuel, price or meter")?;
    if !matches!(leg, Leg::Live | Leg::Fuel | Leg::Price | Leg::Meter) {
        return Err("--leg is live, fuel, price or meter".into());
    }
    let drains = flags.usize_or("drains", DRAINS)?;
    if !(1..=DRAINS_MAX).contains(&drains) {
        return Err(format!("--drains is 1 to {DRAINS_MAX}"));
    }
    let root = flags.str_or("data-root", &std::env::temp_dir().to_string_lossy());
    let base = arm(flags.require("base")?, &root, "base", leg, drains)?;
    let candidate = arm(flags.require("candidate")?, &root, "candidate", leg, drains)?;
    Ok(canary_verdict(leg, &base, &candidate))
}

/// One node, one leg at its canary size, at the canary rate.
fn arm(bin: &str, root: &str, tag: &str, leg: Leg, drains: usize) -> Result<LegRead, String> {
    let (guard, mut scraper) = node_up(bin, root, tag)?;
    fill_table(guard.port, leg, CANARY)?;
    run_leg(guard.port, &mut scraper, leg, (CANARY_RATE, drains, CANARY))
}

fn canary_verdict(leg: Leg, base: &LegRead, candidate: &LegRead) -> (Vec<String>, u8) {
    let mut lines = Vec::new();
    for (who, read) in [("base", base), ("candidate", candidate)] {
        lines.push(leg_line(who, leg, read));
        for why in vacuous(leg, read) {
            lines.push(format!("scan-storm: {who} leg {} VACUOUS: {why}", leg.name()));
        }
        if leg == Leg::Meter {
            lines.push(deviation_line(who, read));
        }
    }
    let (b0, c0) = (&base.cells[0], &candidate.cells[0]);
    let (line, code) = if leg == Leg::Meter {
        if !vacuous(leg, base).is_empty() || b0.pushes < b0.legs {
            (
                format!(
                    "NO VERDICT: the base's meter leg pushed {} over {} legs",
                    b0.pushes, b0.legs
                ),
                2,
            )
        } else if c0.pushes == 0 && c0.legs > b0.legs {
            let why = format!(
                "leg meter cell 0: scan_pace_pushed_intervals 0 where the base's read {} over \
                 {} legs; the candidate started {} legs",
                b0.pushes, b0.legs, c0.legs
            );
            (format!("scan-storm-vacuous: {why}"), 1)
        } else {
            (
                format!(
                    "scan-storm: within: the candidate pushed {} over {} legs",
                    c0.pushes, c0.legs
                ),
                0,
            )
        }
    } else {
        let (red, unreached) = over_bar(base);
        let at = candidate.scanned_cell();
        let cell = &candidate.cells[at];
        if !red.is_empty() || !unreached.is_empty() || !vacuous(leg, base).is_empty() {
            (format!("NO VERDICT: the base's {} leg is red or vacuous", leg.name()), 2)
        } else if cell.engaged() {
            let why = format!(
                "leg {} cell {at}: p99.9 {} us at or over {BAR_US} us, {} of {} iterations at or \
                 over 2 ms; the base's p99.9 {} us",
                leg.name(),
                cell.p999_us,
                cell.over,
                cell.samples,
                base.cells[base.scanned_cell()].p999_us
            );
            (format!("scan-storm-red: {why}"), 1)
        } else {
            (format!("scan-storm: within: the candidate's cell {at} p99.9 {} us", cell.p999_us), 0)
        }
    };
    lines.push(line);
    (lines, code)
}

/// Row 6: three sessions of the seven legs; failures name each red.
pub(super) fn scan_storm_row(
    infinityd: &str,
    data_root: &str,
    m: &mut crate::gaterun::Measurements,
) -> Result<(), String> {
    m.row_open("scan-storm");
    let mut worst_us = 0u64;
    for session in 0..SESSIONS {
        let (guard, mut scraper) = node_up(infinityd, data_root, &format!("s{session}"))?;
        let port = guard.port;
        for leg in SESSION_LEGS {
            fill_table(port, leg, FULL)?;
        }
        let rate = sweep(port, &mut scraper, m)?;
        m.note(format!("scan-storm session {session}: R {rate} ops/s"));
        let mut controls = Vec::new();
        for leg in SESSION_LEGS {
            let read = run_leg(port, &mut scraper, leg, (rate, DRAINS, FULL))?;
            judge_leg(session, leg, &read, m, &mut worst_us);
            if matches!(leg, Leg::Control | Leg::ControlAgain) {
                controls.push(read);
            }
        }
        spread(session, &controls, m);
    }
    m.set("s14_scan_storm_p999_us_max", worst_us as f64);
    Ok(())
}

fn judge_leg(
    session: usize,
    leg: Leg,
    read: &LegRead,
    m: &mut crate::gaterun::Measurements,
    worst: &mut u64,
) {
    let line = leg_line(&format!("session {session}"), leg, read);
    println!("{line}");
    m.note(line);
    for why in vacuous(leg, read) {
        m.fail(format!("scan-storm session {session} leg {} VACUOUS: {why}", leg.name()));
    }
    if read.cells.iter().any(|c| c.refusals > 0) {
        m.fail(format!("scan-storm session {session} leg {}: a parked leg refused", leg.name()));
    }
    if leg == Leg::Meter {
        let line = deviation_line(&format!("session {session}"), read);
        println!("{line}");
        m.note(line);
        return;
    }
    if !leg.gated() {
        return;
    }
    let (red, unreached) = over_bar(read);
    for c in red {
        let cell = &read.cells[c];
        let cold = cell.legs / DRAINS as u64;
        m.fail(format!(
            "scan-storm-red: session {session} leg {} cell {c}: p99.9 {} us, {} of {} at or over \
             2 ms (cold legs {cold}, rank count {})",
            leg.name(),
            cell.p999_us,
            cell.over,
            cell.samples,
            cell.samples / 1_000 + 1
        ));
    }
    for c in unreached {
        m.fail(format!(
            "scan-storm session {session} leg {} cell {c}: over the bar with no scan leg: the \
             instrument is the finding",
            leg.name()
        ));
    }
    *worst = (*worst).max(read.cells.iter().map(|c| c.p999_us).max().unwrap_or(0));
}

/// The A/A pair a cell more than one histogram bucket apart (3 % at the
/// control's value, S11's spread): the instrument is the finding.
fn spread(session: usize, controls: &[LegRead], m: &mut crate::gaterun::Measurements) {
    let [first, again] = controls else { return };
    let index = |us: u64| {
        (0..LogHistogram::BUCKET_COUNT).find(|&i| LogHistogram::bucket_upper_bound(i) == Some(us))
    };
    for (c, (a, b)) in first.cells.iter().zip(&again.cells).enumerate() {
        let apart = match (index(a.p999_us), index(b.p999_us)) {
            (Some(i), Some(j)) => i.abs_diff(j) > 1,
            _ => true,
        };
        if apart {
            m.fail(format!(
                "scan-storm session {session} cell {c}: control p99.9 {} us and control' {} us \
                 more than one bucket apart: the instrument is the finding",
                a.p999_us, b.p999_us
            ));
        }
    }
}

/// R: the highest swept rate at which every cell's control p99.9 is under
/// the tripwire's 500 µs and the generator kept its rate; none is invalid.
fn sweep(
    port: u16,
    scraper: &mut LoopScraper,
    m: &mut crate::gaterun::Measurements,
) -> Result<u64, String> {
    let mut best = None;
    for k in 0..SWEEP_POINTS {
        let rate = SWEEP_FROM << k;
        let before = scraper.fresh()?;
        let report = run_checked(&foreground_spec(port, rate, SWEEP_WINDOW))?;
        let after = scraper.fresh()?;
        let mut p999 = 0;
        for (b, a) in before.iter().zip(&after) {
            let counts = window_counts(b, a)?;
            let samples: u64 = counts.iter().sum();
            let rank = samples.saturating_mul(999).div_ceil(1000);
            let mut seen = 0;
            let at = counts.iter().position(|&n| {
                seen += n;
                seen >= rank.max(1)
            });
            p999 = p999.max(at.and_then(LogHistogram::bucket_upper_bound).unwrap_or(u64::MAX));
        }
        let line = format!(
            "scan-storm-sweep: offered {rate} ops/s, achieved {:.0}, skipped {}, client p99.9 {} \
             us, cells' loop p99.9 max {p999} us",
            report.ops_per_sec, report.skipped_pipeline_full, report.p999_us
        );
        println!("{line}");
        m.note(line);
        if p999 >= TRIPWIRE_US || saturated(&report) {
            break;
        }
        best = Some(rate);
    }
    best.ok_or_else(|| "no offered rate holds every cell under 500 us: the run is invalid".into())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cell(samples: u64, p999_us: u64, over: u64, legs: u64, pushes: u64) -> CellRead {
        CellRead { samples, p999_us, over, legs, pushes, waits: 1, ..CellRead::default() }
    }

    fn read(cells: Vec<CellRead>, pages: u64, scanned: u64) -> LegRead {
        LegRead { cells, pages, scanned, foreground: None }
    }

    fn live(scanned_p999: u64, over: u64) -> LegRead {
        let mut cells = vec![cell(100_000, scanned_p999, over, 6_000, 0)];
        cells.extend((1..8).map(|_| cell(100_000, 300, 0, 0, 0)));
        read(cells, 10, 20_000)
    }

    /// A count page's cursor and integers, in RESP2 and RESP3, and a refusal.
    #[test]
    fn a_count_page_reads_its_cursor_and_counts() {
        let page = b"*2\r\n$4\r\nAAAA\r\n*2\r\n:3\r\n:1900\r\n";
        assert_eq!(count_page(page), Ok((Some(b"AAAA".to_vec()), 3, 1_900)));
        assert_eq!(count_page(b"*2\r\n_\r\n*2\r\n:0\r\n:7\r\n"), Ok((None, 0, 7)));
        assert_eq!(count_page(b"*2\r\n$-1\r\n*2\r\n:0\r\n:7\r\n"), Ok((None, 0, 7)));
        assert!(count_page(b"-TRYAGAIN scan capacity in use\r\n").is_err());
    }

    /// The bar's reds: the candidate's scanned cell over it, engaged, is caught;
    /// at the rank's count less one it reads within; a red base gives no verdict.
    #[test]
    fn a_gated_leg_is_caught_on_its_scanned_cell_alone() {
        let base = live(450, 0);
        let (lines, code) = canary_verdict(Leg::Live, &base, &live(2_032, 101));
        assert_eq!(code, 1, "{lines:?}");
        assert!(lines.last().is_some_and(|l| l.starts_with("scan-storm-red: leg live cell 0")));
        assert_eq!(lines.iter().filter(|l| l.starts_with("scan-storm-red:")).count(), 1);
        let (_, code) = canary_verdict(Leg::Live, &base, &live(1_984, 100));
        assert_eq!(code, 0, "100 of 100,000 is under the rank");
        let (lines, code) = canary_verdict(Leg::Live, &live(2_032, 101), &live(2_032, 101));
        assert_eq!(code, 2, "{lines:?}");
    }

    /// `meter`'s plant: pushes 0 where the base's push once a leg, and more
    /// legs started; a candidate that still pushes is within.
    #[test]
    fn the_meter_leg_is_caught_by_its_pushes_and_its_legs() {
        let meter = |legs, pushes| {
            let mut cells = vec![cell(50_000, 3_100, 400, legs, pushes)];
            cells.extend((1..8).map(|_| cell(50_000, 300, 0, 0, 0)));
            read(cells, 30, 30)
        };
        let (lines, code) = canary_verdict(Leg::Meter, &meter(7, 3_500), &meter(900, 0));
        assert_eq!(code, 1, "{lines:?}");
        assert!(lines.last().is_some_and(|l| l.starts_with("scan-storm-vacuous: leg meter")));
        assert!(lines.iter().any(|l| l.starts_with("scan-storm-deviation: base")));
        let (_, code) = canary_verdict(Leg::Meter, &meter(7, 3_500), &meter(7, 3_500));
        assert_eq!(code, 0);
        let (_, code) = canary_verdict(Leg::Meter, &meter(7, 0), &meter(900, 0));
        assert_eq!(code, 2, "a base that never pushes gives no verdict");
    }

    /// Liveness: a live leg's pages scan a leg's records, a residual leg's
    /// one or two; a cell no drain reached over the bar is the instrument's.
    #[test]
    fn liveness_and_the_unreached_cell() {
        assert!(vacuous(Leg::Live, &live(450, 0)).is_empty());
        assert!(!vacuous(Leg::Fuel, &live(450, 0)).is_empty(), "2,000 records a page");
        let mut quiet = live(450, 0);
        quiet.cells[3].p999_us = 2_032;
        assert_eq!(over_bar(&quiet), (vec![], vec![3]));
        assert_eq!((METER_B - QUOTA * SCALE) / METER_KEYS, 63, "the meter leg's hops");
    }
}
