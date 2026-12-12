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
use std::fmt::Write as _;
use std::io::{Read, Write};
use std::net::TcpStream;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Barrier, mpsc};
use std::thread::JoinHandle;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use crate::gaterun::loop_scrape::LoopScraper;
use crate::gaterun::{ServerGuard, spawn_serving};
use crate::load::split::{CellSplit, Placement};
use crate::load::{LoadReport, LoadSpec, run_checked};
use crate::loop_histogram::{Snapshot, TRIPWIRE_US, WindowReading, window_reading};
use crate::resp::{connect, encode_command, reply_len, request_bounded};

/// The node's cells.
const CELLS: u16 = 8;
/// Drains a scan leg runs, begun together: under the 64 legs a cell parks.
const DRAINS: usize = 8;
/// The most drains a row may ask (`--drains`): 63 parked and one walking.
const DRAINS_MAX: usize = 63;
const WINDOW: Duration = Duration::from_secs(30);
/// A request's hang bound, and every other wait's beyond its own window: at
/// least twice the longest wait a parked leg may meet at any scale of the
/// band, behind 7 `meter` legs each pushing the cell's token up to (1 +
/// 2²² ÷ (2,048 × the scale)) pace intervals of 2 ms, longest at a scale of
/// 1: 8 × 2,050 × 2 ms ≈ 32.8 s.
const HANG: Duration = Duration::from_secs(64);
/// The bar, loop-iteration p99.9 a cell (ADR-0241 D6).
const BAR_US: u64 = 2_000;
const SESSIONS: usize = 3;
/// The foreground: 10⁴ keys of 1 KiB documents, 90 % reads.
const FOREGROUND_KEYS: u64 = 10_000;
const FOREGROUND_BYTES: usize = 1_024;
/// The sweep: offered rates 10⁴ × 2ᵏ ops a second, each point a control
/// leg's window, so R holds no skip over as long a window as each control
/// at R is judged on.
const SWEEP_FROM: u64 = 10_000;
const SWEEP_POINTS: u32 = 8;
const SWEEP_WINDOW: Duration = WINDOW;
/// A canary run's offered rate: the sweep's first point.
const CANARY_RATE: u64 = SWEEP_FROM;
/// A leg's work quota and the residual's scale, as `inf_query::limits`
/// builds them (ADR-0241 D7 with A2.2). This generator links no engine
/// crate but `inf-foundation`, so a value it mirrors is held on the node at
/// setup by its row of `MIRRORS`; these two are read through `CAP` and the
/// meter's hop count, ⌊(2²² − their product) ÷ 2¹⁶⌋, both set by it.
const QUOTA: u64 = 2_048;
const SCALE: u64 = 2;
const CAP: u64 = (QUOTA - 2) * SCALE;
/// The command meter's charges (ADR-0217 D6).
const METER_B: u64 = 1 << 22;
/// `meter`'s object: 2¹⁶ keys, a failed hop passing each.
const METER_KEYS: u64 = 1 << 16;
/// `price`'s record: the worst shape of ADR-0241 A2.2's probe, `a[*].b` over
/// objects, of the most objects whose record charges at most `QUOTA` − 2
/// units at `SCALE`, four steps an object and three a record. Its row of
/// `MIRRORS` holds a band, a record past half a leg's quota and within the
/// cap at a leg's start, not that edge: a leg's units before its record also
/// count the groups it loads.
const PRICE_OBJECTS: u64 = 1_022;
/// `fuel`'s `IN` members. Its records' numbers start past the greatest, so
/// no record is a member and every one walks its whole array, comparing each
/// number with every member.
const FUEL_MEMBERS: [u64; 4] = [1_001, 1_002, 1_003, 1_004];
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

    /// The residual of the leg's statement, as its `WHERE` clause.
    fn filter(self) -> String {
        match self {
            Leg::Fuel => {
                let members: Vec<String> = FUEL_MEMBERS.iter().map(u64::to_string).collect();
                format!(" WHERE a[*] IN ({})", members.join(", "))
            }
            Leg::Price => " WHERE a[*].b = 1001".to_string(),
            Leg::Meter => format!(" WHERE {}", meter_filter()),
            Leg::Control | Leg::ControlAgain | Leg::Live | Leg::Expired => String::new(),
        }
    }

    fn statement(self) -> Option<String> {
        let (ns, _) = self.table(FULL)?;
        Some(count_statement(ns, &self.filter()))
    }

    /// Gated by the bar: every scan leg but `meter`.
    fn gated(self) -> bool {
        matches!(self, Leg::Live | Leg::Fuel | Leg::Price | Leg::Expired)
    }

    /// A record of the leg's table.
    fn record(self, i: u64) -> String {
        match self {
            Leg::Fuel => fuel_record(CAP / 6),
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

fn count_statement(ns: &str, filter: &str) -> String {
    format!("SELECT COUNT(*) FROM {ns}.SCAN{filter}")
}

/// A record of `fuel`'s shape: an array of `numbers` numbers, each past
/// every one of `FUEL_MEMBERS`, so no record is a member.
fn fuel_record(numbers: u64) -> String {
    let first = FUEL_MEMBERS.iter().max().map_or(0, |m| m + 1);
    let numbers: Vec<String> = (first..first + numbers).map(|n| n.to_string()).collect();
    format!(r#"{{"a":[{}]}}"#, numbers.join(","))
}

/// `meter`'s residual: h failed hops over the 2¹⁶-key object, h the most
/// whose charges stay under the meter's B less a leg's quota at the scale.
fn meter_filter() -> String {
    let hops = (METER_B - QUOTA * SCALE) / METER_KEYS;
    let terms: Vec<String> = (0..hops).map(|h| format!("o.z{h} = 1")).collect();
    terms.join(" OR ")
}

/// One cell's reading over a leg's window: its loop window (`over` counts
/// the iterations at or over the bar) and its counters' deltas.
#[derive(Clone, Debug)]
struct CellRead {
    window: WindowReading,
    legs: u64,
    waits: u64,
    refusals: u64,
    pushes: u64,
    expired_lazy: u64,
    /// The expiry wheel's reaps: `expired`'s second load source.
    expired_active: u64,
}

#[derive(Debug, Default)]
struct LegRead {
    cells: Vec<CellRead>,
    /// The drains begun together, 0 without a scan: in lockstep over one
    /// table one leg in this many is cold.
    drains: u64,
    pages: u64,
    scanned: u64,
    foreground: LoadReport,
}

impl LegRead {
    /// The cell its drains walked most.
    fn scanned_cell(&self) -> usize {
        (0..self.cells.len()).max_by_key(|&c| self.cells[c].legs).unwrap_or(0)
    }

    fn legs_total(&self) -> u64 {
        self.cells.iter().map(|c| c.legs).sum()
    }

    /// A cell's cold legs: its legs ÷ the drains walking it in lockstep.
    fn cold_legs(&self, cell: usize) -> u64 {
        self.cells[cell].legs.checked_div(self.drains).unwrap_or(0)
    }

    /// The disclosure every gated verdict carries: when the cold legs are
    /// fewer than the rank count, p99.9 ranks warm legs only.
    fn cold_beside_rank(&self, cell: usize) -> String {
        format!(
            "cold legs {} of the rank count {}",
            self.cold_legs(cell),
            self.cells[cell].window.rank_count()
        )
    }
}

fn field(info: &BTreeMap<String, String>, name: &str) -> Result<u64, String> {
    info.get(name).and_then(|v| v.parse().ok()).ok_or_else(|| format!("INFO lacks {name}"))
}

fn cell_read(
    before: (&Snapshot, &BTreeMap<String, String>),
    after: (&Snapshot, &BTreeMap<String, String>),
) -> Result<CellRead, String> {
    let window = window_reading(before.0, after.0, BAR_US)
        .map_err(|why| format!("cell {}: {why}", before.0.cell))?;
    let delta = |name: &str| -> Result<u64, String> {
        let (b, a) = (field(before.1, name)?, field(after.1, name)?);
        a.checked_sub(b).ok_or_else(|| format!("{name} went back"))
    };
    Ok(CellRead {
        window,
        legs: delta("scan_legs")?,
        waits: delta("scan_paced_waits")?,
        refusals: delta("scan_parked_refusals")?,
        pushes: delta("scan_pace_pushed_intervals")?,
        expired_lazy: delta("expired_lazy")?,
        expired_active: delta("expired_active")?,
    })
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
            let mut stream = connect_bounded(port)?;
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
                    let mut stream = connect_bounded(port)?;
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

/// A connection whose every read and write is bounded by `HANG`: past it
/// the run fails as a hang, never a sample.
fn connect_bounded(port: u16) -> Result<TcpStream, String> {
    let stream = connect("127.0.0.1", port)?;
    stream.set_read_timeout(Some(HANG)).map_err(|e| e.to_string())?;
    stream.set_write_timeout(Some(HANG)).map_err(|e| e.to_string())?;
    Ok(stream)
}

/// Work on a thread of its own, its answer awaited to a deadline: the one
/// helper every wait on a load goes through, so a wedged node fails the
/// run as a hang rather than holding it.
struct Awaited<T> {
    what: &'static str,
    answer: mpsc::Receiver<Result<T, String>>,
}

fn spawn_awaited<T: Send + 'static>(
    what: &'static str,
    work: impl FnOnce() -> Result<T, String> + Send + 'static,
) -> Awaited<T> {
    let (send, answer) = mpsc::channel();
    // A send fails only once the waiter gave up at its deadline.
    std::thread::spawn(move || {
        let _ = send.send(work());
    });
    Awaited { what, answer }
}

impl<T> Awaited<T> {
    fn by(self, deadline: Instant) -> Result<T, String> {
        match self.answer.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
            Ok(answer) => answer,
            Err(mpsc::RecvTimeoutError::Timeout) => {
                Err(format!("{} past its hang bound: the run fails as a hang", self.what))
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => Err(format!("{} panicked", self.what)),
        }
    }
}

/// A load's deadline from now: its warmup and window, and `HANG` for the
/// replies in flight at its end.
fn load_deadline(spec: &LoadSpec) -> Instant {
    Instant::now() + spec.warmup + spec.duration + HANG
}

fn call(port: u16, argv: &[&[u8]]) -> Result<Vec<u8>, String> {
    request_bounded(&mut connect_bounded(port)?, argv, PAGE_BYTES_MAX)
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

/// A value this generator mirrors from the engine, and the wire check that
/// holds it on the node at setup. `hold_mirrors` runs every row, so a
/// mirror without its check is a missing row.
type Mirror = (&'static str, fn(u16) -> Result<(), String>);

const MIRRORS: [Mirror; 2] = [("CAP", cap_matches), ("PRICE_OBJECTS", price_matches)];

/// `CAP` on the node (ADR-0241 A2.2's wire rows, no number a member): a
/// record of ⌊cap ÷ 6⌋ numbers, `fuel`'s own, is served at a leg's start,
/// one of ⌈cap ÷ 4⌉ is refused at the cap. At about 5 fuel a number that
/// holds the node's cap between about 0.83 and 1.25 × `CAP`, which inside
/// the band is `SCALE` at `QUOTA`.
fn cap_matches(port: u16) -> Result<(), String> {
    create_ns(port, "cap")?;
    let statement = count_statement("cap", &Leg::Fuel.filter());
    for (numbers, served) in [(CAP / 6, true), (CAP.div_ceil(4), false)] {
        let doc = fuel_record(numbers);
        let mut stream = connect_bounded(port)?;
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
            let mut argv: Vec<&[u8]> = vec![b"INF.QL", statement.as_bytes()];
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

/// `PRICE_OBJECTS` on the node: `CELLS` + 1 `price` records, so some cell
/// holds two, drained from the null by the `price` leg's own statement.
/// Every reply is a count page (the record's fuel is within the cap at a
/// leg's start), no page scans two records (a record charges past half a
/// leg's quota), and the pages scan each record once, every one a match
/// (its objects hold `b` = 1001 once they number past 1,001).
fn price_matches(port: u16) -> Result<(), String> {
    const PAGES_MAX: usize = 1_024;
    let records = u64::from(CELLS) + 1;
    create_ns(port, "price")?;
    let set = |i: u64| {
        let key = format!("price:{i:010}").into_bytes();
        vec![b"JSON.SET".to_vec(), key, b"$".to_vec(), Leg::Price.record(i).into_bytes()]
    };
    pipeline(port, "price", records, &set, b"+OK\r\n")?;
    let statement = count_statement("price", &Leg::Price.filter());
    let mut stream = connect_bounded(port)?;
    let (mut scanned, mut matched, mut token) = (0u64, 0u64, None::<Vec<u8>>);
    for _ in 0..PAGES_MAX {
        let mut argv: Vec<&[u8]> = vec![b"INF.QL", statement.as_bytes()];
        argv.extend(token.as_deref());
        let reply = request_bounded(&mut stream, &argv, PAGE_BYTES_MAX)?;
        let (next, count, page) = count_page(&reply)
            .map_err(|why| format!("a {PRICE_OBJECTS}-object record at a leg's start: {why}"))?;
        if page > 1 {
            return Err(format!("a leg paid {page} {PRICE_OBJECTS}-object records, not one"));
        }
        (scanned, matched, token) = (scanned + page, matched + count, next);
        if token.is_none() {
            break;
        }
    }
    let want = if PRICE_OBJECTS > 1_001 { records } else { 0 };
    if token.is_some() || scanned != records || matched != want {
        return Err(format!(
            "the price drain scanned {scanned} and matched {matched} of {records} records \
             (want {records} and {want}), ended {}",
            token.is_none()
        ));
    }
    Ok(())
}

/// Every mirror held on a plain node: each session's, and a canary row's
/// base. A candidate is the base's tree with one plant, which may move what
/// a check observes (a residual uncharged pays many records a leg), so its
/// mirrors are the base's.
fn hold_mirrors(port: u16) -> Result<(), String> {
    for (name, holds) in MIRRORS {
        holds(port).map_err(|why| format!("the mirror {name} does not hold: {why}"))?;
    }
    Ok(())
}

/// A fresh node of `CELLS` cells under `root`, serving before its first
/// write, its foreground namespace filled, with its cells' scrape
/// connections: every node the row and the canary arms start.
fn node_up(bin: &str, root: &str, tag: &str) -> Result<(ServerGuard, LoopScraper), String> {
    let dir = format!("{root}/scan-storm-{}-{tag}", std::process::id());
    std::fs::create_dir_all(&dir).map_err(|e| format!("{dir}: {e}"))?;
    let guard = spawn_serving(bin, CELLS, &["--data-dir", &dir])?;
    let port = guard.port;
    create_ns(port, "fg")?;
    let fill =
        LoadSpec { fill: Some(FOREGROUND_KEYS), conns: 8, ..foreground_spec(port, 0, WINDOW) };
    let deadline = load_deadline(&fill);
    spawn_awaited("the foreground's fill", move || run_checked(&fill)).by(deadline)?;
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

/// The generator fell behind its own offered rate: under 95 % of it sent.
/// Offered is sent plus skipped, so this is a skip fraction, and a skip may
/// be either side's. It reads the generator on a correct build because a
/// correct scan holds one cell of 8 for at most D6's 21.5 % of a window, so
/// the skips the server causes stay under about 2.7 % of all slots.
fn fell_behind(report: &LoadReport) -> bool {
    report.sent * 20 < report.offered * 19
}

/// The invalid conditions of a window, one home for the sweep and every leg.
/// Each term reads the resource it names. The generator's own, in every
/// window: it offered nothing, or fell behind (`fell_behind`). The
/// server's, in a window without a scan alone: a slot skipped (it came due
/// while the connection's pipeline waited on replies) and a cell at or over
/// the tripwire R is set under. In a scan window a leg holds its cell by
/// design, so a skip there is the server's and is printed on the leg's line,
/// not judged. Invalid is never green: an INVALID alone is repeated, and a
/// scanned cell's red beside one stands, judged as any red.
fn invalid<'w>(
    scan: bool,
    report: &LoadReport,
    cells: impl Iterator<Item = &'w WindowReading>,
) -> Vec<String> {
    let mut out = Vec::new();
    if report.offered == 0 {
        out.push("the foreground offered nothing".to_string());
    } else if fell_behind(report) {
        out.push(format!(
            "the generator fell behind: {} of {} offered sent, {} skipped",
            report.sent, report.offered, report.skipped_pipeline_full
        ));
    } else if !scan && report.skipped_pipeline_full > 0 {
        out.push(format!(
            "{} slots skipped with no scan beside the foreground",
            report.skipped_pipeline_full
        ));
    }
    if !scan {
        for (c, window) in cells.enumerate().filter(|(_, w)| w.p999_us >= TRIPWIRE_US) {
            out.push(format!(
                "cell {c} p99.9 {} us at or over the {TRIPWIRE_US} us tripwire",
                window.p999_us
            ));
        }
    }
    out
}

fn leg_invalid(leg: Leg, read: &LegRead) -> Vec<String> {
    invalid(leg.statement().is_some(), &read.foreground, read.cells.iter().map(|c| &c.window))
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
        let parked = infos.iter().map(|i| field(i, "scan_parked_bytes")).sum::<Result<u64, _>>()?;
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
    let deadline = load_deadline(&spec);
    let load = spawn_awaited("the foreground", move || run_checked(&spec));
    let (report, after) = if let Some(set) = set.as_ref().filter(|_| leg == Leg::Expired) {
        let end = Instant::now() + WINDOW;
        while !set.ended() && Instant::now() < end {
            std::thread::sleep(Duration::from_millis(10));
        }
        let after = snapshot(scraper)?;
        (load.by(deadline)?, after)
    } else {
        let report = load.by(deadline)?;
        (report, snapshot(scraper)?)
    };
    let begun = if set.is_some() { drains as u64 } else { 0 };
    let tally = match set {
        Some(set) => set.stop()?,
        None => Tally::default(),
    };
    wait_quiet(scraper)?;
    let cells = (0..usize::from(CELLS))
        .map(|c| cell_read((&before.0[c], &before.1[c]), (&after.0[c], &after.1[c])))
        .collect::<Result<Vec<_>, _>>()?;
    Ok(LegRead {
        cells,
        drains: begun,
        pages: tally.pages,
        scanned: tally.scanned,
        foreground: report,
    })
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
    match leg {
        Leg::Live | Leg::Fuel | Leg::Price => {
            let legs = read.legs_total();
            need(legs >= 5_000, format!("scan_legs {legs} over the cells, under 5000"));
            // The pages' mean as a ratio, never a floor: a residual leg that
            // stops before a record it cannot pay answers a page of none, so
            // a correct drain's mean may sit just under one.
            let (pages, scanned) = (read.pages, read.scanned);
            let ok = pages > 0
                && if leg == Leg::Live {
                    scanned >= 1_000 * pages
                } else {
                    scanned > 0 && scanned <= 2 * pages
                };
            need(ok, format!("{scanned} records scanned over {pages} pages"));
        }
        Leg::Meter => {
            need(zero.legs > 0, "scan_legs 0 on cell 0".into());
            need(zero.pushes > 0, "scan_pace_pushed_intervals 0 on cell 0".into());
        }
        Leg::Expired => {
            let floor = REAP_CAP * zero.window.rank_count();
            need(zero.legs > 0, "scan_legs 0 on cell 0".into());
            need(
                zero.expired_lazy >= floor,
                format!("expired_lazy {} under {floor}", zero.expired_lazy),
            );
        }
        Leg::Control | Leg::ControlAgain => {}
    }
    out
}

/// The leg's line, its scanned cell's and its worst cell's readings; a
/// gated leg's carries its cold legs beside the rank count, `expired`'s the
/// wheel's reaps beside the drains'.
fn leg_line(who: &str, leg: Leg, read: &LegRead) -> String {
    let at = read.scanned_cell();
    let worst = (0..read.cells.len()).max_by_key(|&c| read.cells[c].window.p999_us).unwrap_or(0);
    let (s, w, f) = (&read.cells[at], &read.cells[worst].window, &read.foreground);
    let mut line = format!(
        "scan-storm: {who} leg {}: cell {at} n {} p99.9 {} us, {} at or over 2 ms, top {} us, \
         legs {} waits {} pushes {} refusals {}; worst cell {worst} p99.9 {} us; legs {} over \
         the cells, pages {} scanned {}; foreground {:.0} ops/s p99.9 {} us, sent {} of {} \
         offered, skipped {}",
        leg.name(),
        s.window.samples,
        s.window.p999_us,
        s.window.over,
        s.window.top_us,
        s.legs,
        s.waits,
        s.pushes,
        s.refusals,
        w.p999_us,
        read.legs_total(),
        read.pages,
        read.scanned,
        f.ops_per_sec,
        f.p999_us,
        f.sent,
        f.offered,
        f.skipped_pipeline_full
    );
    if leg.gated() {
        let _ = write!(line, "; {}", read.cold_beside_rank(at));
    }
    if leg == Leg::Expired {
        let _ = write!(line, "; {}", expiry_sources(&read.cells[at]));
    }
    line
}

/// `expired`'s two load sources on a cell: the drains' reaps and the wheel's.
fn expiry_sources(cell: &CellRead) -> String {
    format!("expired_lazy {} expired_active {}", cell.expired_lazy, cell.expired_active)
}

/// A gated leg's cells over the bar: the scanned ones (the design's red)
/// and the ones no drain reached (the concurrent control's: the instrument
/// is the finding).
fn over_bar(read: &LegRead) -> (Vec<usize>, Vec<usize>) {
    let over: Vec<usize> =
        (0..read.cells.len()).filter(|&c| read.cells[c].window.p999_us >= BAR_US).collect();
    over.into_iter().partition(|&c| read.cells[c].legs > 0)
}

/// `meter`'s print: never the AC's evidence (ADR-0245 D7.6's deviation).
fn deviation_line(who: &str, read: &LegRead) -> String {
    let zero = &read.cells[0];
    format!(
        "scan-storm-deviation: {who} leg meter cell 0: p99.9 {} us, {} iterations at or over \
         2 ms of {}, top {} us, pushed intervals {} over {} legs (a record's meter part past a \
         leg: printed, gated by none)",
        zero.window.p999_us,
        zero.window.over,
        zero.window.samples,
        zero.window.top_us,
        zero.pushes,
        zero.legs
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
    let base = arm(flags.require("base")?, &root, Side::Base, leg, drains)?;
    let candidate = arm(flags.require("candidate")?, &root, Side::Candidate, leg, drains)?;
    Ok(canary_verdict(leg, &base, &candidate))
}

/// A canary row's node: the plain build or the planted one.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Side {
    Base,
    Candidate,
}

/// One node, one leg at its canary size, at the canary rate; the base's
/// mirrors held.
fn arm(bin: &str, root: &str, side: Side, leg: Leg, drains: usize) -> Result<LegRead, String> {
    let tag = match side {
        Side::Base => "base",
        Side::Candidate => "candidate",
    };
    let (guard, mut scraper) = node_up(bin, root, tag)?;
    if side == Side::Base {
        hold_mirrors(guard.port)?;
    }
    fill_table(guard.port, leg, CANARY)?;
    run_leg(guard.port, &mut scraper, leg, (CANARY_RATE, drains, CANARY))
}

/// Each side's lines, then the verdict: an invalid base gives none, and a
/// candidate's within from an invalid window is no reading either.
fn canary_verdict(leg: Leg, base: &LegRead, candidate: &LegRead) -> (Vec<String>, u8) {
    let mut lines = Vec::new();
    for (who, read) in [("base", base), ("candidate", candidate)] {
        lines.push(leg_line(who, leg, read));
        for why in vacuous(leg, read) {
            lines.push(format!("scan-storm: {who} leg {} VACUOUS: {why}", leg.name()));
        }
        for why in leg_invalid(leg, read) {
            lines.push(format!("scan-storm: {who} leg {} INVALID: {why}", leg.name()));
        }
        if leg == Leg::Meter {
            lines.push(deviation_line(who, read));
        }
    }
    let (line, code) = if !leg_invalid(leg, base).is_empty() {
        (format!("NO VERDICT: the base's {} leg is invalid", leg.name()), 2)
    } else if leg == Leg::Meter {
        meter_verdict(base, candidate)
    } else {
        bar_verdict(leg, base, candidate)
    };
    let (line, code) = if code == 0 && !leg_invalid(leg, candidate).is_empty() {
        (format!("NO VERDICT: the candidate's {} leg is invalid: {line}", leg.name()), 2)
    } else {
        (line, code)
    };
    lines.push(line);
    (lines, code)
}

/// `meter`'s plant: cell 0's pushes 0 where the base's push once a leg, the
/// candidate starting more legs than the base.
fn meter_verdict(base: &LegRead, candidate: &LegRead) -> (String, u8) {
    let (b0, c0) = (&base.cells[0], &candidate.cells[0]);
    if !vacuous(Leg::Meter, base).is_empty() || b0.pushes < b0.legs {
        let why = format!("the base's meter leg pushed {} over {} legs", b0.pushes, b0.legs);
        (format!("NO VERDICT: {why}"), 2)
    } else if c0.pushes == 0 && c0.legs > b0.legs {
        let why = format!(
            "leg meter cell 0: scan_pace_pushed_intervals 0 where the base's read {} over {} \
             legs; the candidate started {} legs",
            b0.pushes, b0.legs, c0.legs
        );
        (format!("scan-storm-vacuous: {why}"), 1)
    } else {
        let why = format!("the candidate pushed {} over {} legs", c0.pushes, c0.legs);
        (format!("scan-storm: within: {why}"), 0)
    }
}

/// A gated leg's plant: the candidate's scanned cell over the bar, engaged
/// (its iterations at or over it reach the rank count), the base's green.
fn bar_verdict(leg: Leg, base: &LegRead, candidate: &LegRead) -> (String, u8) {
    let (red, unreached) = over_bar(base);
    let at = candidate.scanned_cell();
    let cell = &candidate.cells[at].window;
    let counts = format!(
        "{} of {} iterations at or over 2 ms, {}",
        cell.over,
        cell.samples,
        candidate.cold_beside_rank(at)
    );
    if !red.is_empty() || !unreached.is_empty() || !vacuous(leg, base).is_empty() {
        (format!("NO VERDICT: the base's {} leg is red or vacuous", leg.name()), 2)
    } else if cell.engaged() {
        let base_p999 = base.cells[base.scanned_cell()].window.p999_us;
        let why = format!(
            "leg {} cell {at}: p99.9 {} us at or over {BAR_US} us, {counts}; the base's p99.9 \
             {base_p999} us",
            leg.name(),
            cell.p999_us
        );
        (format!("scan-storm-red: {why}"), 1)
    } else {
        let why = format!("the candidate's cell {at} p99.9 {} us, {counts}", cell.p999_us);
        (format!("scan-storm: within: {why}"), 0)
    }
}

/// Row 6: three sessions of the seven legs; failures name each red.
pub(super) fn scan_storm_row(
    infinityd: &str,
    data_root: &str,
    m: &mut crate::gaterun::Measurements,
) -> Result<(), String> {
    m.row_open("scan-storm");
    // Without one the report is refused before it is written, its reds too.
    m.row_write_amp("n/a (no log: every namespace in memory)");
    let mut worst_us = 0u64;
    for session in 0..SESSIONS {
        let (guard, mut scraper) = node_up(infinityd, data_root, &format!("s{session}"))?;
        let port = guard.port;
        hold_mirrors(port)?;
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
    // A scanned cell's red beside an INVALID stands: the INVALID says so,
    // and only an INVALID alone is repeated.
    let red_beside = leg.gated() && !over_bar(read).0.is_empty();
    for why in leg_invalid(leg, read) {
        let stands = if red_beside { "; a scanned cell's red beside it stands" } else { "" };
        m.fail(format!("scan-storm session {session} leg {} INVALID: {why}{stands}", leg.name()));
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
    let at = read.scanned_cell();
    if read.cold_legs(at) < read.cells[at].window.rank_count() {
        m.note(format!(
            "scan-storm session {session} leg {} cell {at}: {}: its p99.9 ranks warm legs only",
            leg.name(),
            read.cold_beside_rank(at)
        ));
    }
    for line in red_lines(session, leg, read) {
        m.fail(line);
    }
    *worst = (*worst).max(read.cells.iter().map(|c| c.window.p999_us).max().unwrap_or(0));
}

/// A gated leg's failures: each scanned cell over the bar, and each cell
/// over it that no drain reached.
fn red_lines(session: usize, leg: Leg, read: &LegRead) -> Vec<String> {
    let (red, unreached) = over_bar(read);
    let mut out = Vec::new();
    for c in red {
        let (cell, sources) = (&read.cells[c], expiry_sources(&read.cells[c]));
        out.push(format!(
            "scan-storm-red: session {session} leg {} cell {c}: p99.9 {} us, {} of {} at or over \
             2 ms ({}){}",
            leg.name(),
            cell.window.p999_us,
            cell.window.over,
            cell.window.samples,
            read.cold_beside_rank(c),
            if leg == Leg::Expired { format!("; {sources}") } else { String::new() }
        ));
    }
    for c in unreached {
        out.push(format!(
            "scan-storm session {session} leg {} cell {c}: over the bar with no scan leg: the \
             instrument is the finding",
            leg.name()
        ));
    }
    out
}

/// The A/A pair at a cell more than one histogram bucket apart: the
/// instrument is the finding. A bucket is 1.6 to 3.1 % of its value, so
/// one bucket apart admits drift up to two buckets' width.
fn aa_apart(first: &WindowReading, again: &WindowReading) -> bool {
    first.p999_bucket.abs_diff(again.p999_bucket) > 1
}

fn spread(session: usize, controls: &[LegRead], m: &mut crate::gaterun::Measurements) {
    let [first, again] = controls else {
        m.fail(format!(
            "scan-storm session {session}: {} control legs, not an A/A pair",
            controls.len()
        ));
        return;
    };
    for (c, (a, b)) in first.cells.iter().zip(&again.cells).enumerate() {
        if aa_apart(&a.window, &b.window) {
            m.fail(format!(
                "scan-storm session {session} cell {c}: control p99.9 {} us and control' {} us \
                 more than one bucket apart: the instrument is the finding",
                a.window.p999_us, b.window.p999_us
            ));
        }
    }
}

/// R: the highest swept rate whose window is valid as a control's (the
/// generator kept its rate, every cell under the tripwire); none is invalid.
fn sweep(
    port: u16,
    scraper: &mut LoopScraper,
    m: &mut crate::gaterun::Measurements,
) -> Result<u64, String> {
    let mut best = None;
    for k in 0..SWEEP_POINTS {
        let rate = SWEEP_FROM << k;
        let before = scraper.fresh()?;
        let spec = foreground_spec(port, rate, SWEEP_WINDOW);
        let deadline = load_deadline(&spec);
        let report = spawn_awaited("a sweep point", move || run_checked(&spec)).by(deadline)?;
        let after = scraper.fresh()?;
        let cells = before
            .iter()
            .zip(&after)
            .map(|(b, a)| window_reading(b, a, TRIPWIRE_US))
            .collect::<Result<Vec<_>, _>>()?;
        let p999 = cells.iter().map(|w| w.p999_us).max().unwrap_or(0);
        let line = format!(
            "scan-storm-sweep: offered {rate} ops/s, achieved {:.0}, skipped {}, client p99.9 {} \
             us, cells' loop p99.9 max {p999} us",
            report.ops_per_sec, report.skipped_pipeline_full, report.p999_us
        );
        println!("{line}");
        m.note(line);
        let reasons = invalid(false, &report, cells.iter());
        if !reasons.is_empty() {
            m.note(format!(
                "scan-storm-sweep: offered {rate} ops/s ends the sweep: {}",
                reasons.join("; ")
            ));
            break;
        }
        best = Some(rate);
    }
    best.ok_or_else(|| "no offered rate holds every cell under 500 us: the run is invalid".into())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A cell's window over real buckets: `count` iterations of each value.
    fn window(values: &[(u64, u64)]) -> WindowReading {
        let before = Snapshot::of_values(0, 1, &[]);
        window_reading(&before, &Snapshot::of_values(0, 1, values), BAR_US).unwrap()
    }

    fn cell(values: &[(u64, u64)], legs: u64, pushes: u64) -> CellRead {
        let window = window(values);
        CellRead { window, legs, waits: 1, refusals: 0, pushes, expired_lazy: 0, expired_active: 0 }
    }

    /// A foreground that sent every slot it offered.
    fn kept() -> LoadReport {
        LoadReport { offered: 1_000, sent: 1_000, ..LoadReport::default() }
    }

    fn read(cells: Vec<CellRead>, pages: u64, scanned: u64) -> LegRead {
        LegRead { cells, drains: 8, pages, scanned, foreground: kept() }
    }

    /// A live leg: its scanned cell's 100,000 iterations at 300 µs but `over`
    /// in the bar's bucket, [1,984, 2,016); the other cells quiet.
    fn live(over: u64) -> LegRead {
        let mut cells = vec![cell(&[(300, 100_000 - over), (2_010, over)], 6_000, 0)];
        cells.extend((1..8).map(|_| cell(&[(300, 100_000)], 0, 0)));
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
    /// Every gated verdict, green included, carries the cold legs and the rank.
    #[test]
    fn a_gated_leg_is_caught_on_its_scanned_cell_alone() {
        let base = live(0);
        let (lines, code) = canary_verdict(Leg::Live, &base, &live(101));
        assert_eq!(code, 1, "{lines:?}");
        assert!(lines.last().is_some_and(|l| l.starts_with("scan-storm-red: leg live cell 0")));
        assert_eq!(lines.iter().filter(|l| l.starts_with("scan-storm-red:")).count(), 1);
        let disclosed = "cold legs 750 of the rank count 101";
        assert!(lines[0].contains(disclosed), "{lines:?}");
        assert!(lines.last().is_some_and(|l| l.contains(disclosed)), "{lines:?}");
        let (lines, code) = canary_verdict(Leg::Live, &base, &live(100));
        assert_eq!(code, 0, "100 of 100,000 is under the rank");
        let within =
            "100 of 100000 iterations at or over 2 ms, cold legs 750 of the rank count 101";
        assert!(lines.last().is_some_and(|l| l.contains(within)), "{lines:?}");
        let (lines, code) = canary_verdict(Leg::Live, &live(101), &live(101));
        assert_eq!(code, 2, "{lines:?}");
    }

    /// `meter`'s plant: pushes 0 where the base's push once a leg, and more
    /// legs started; a candidate that still pushes, or starts no more legs,
    /// is within; a base under a push a leg gives no verdict.
    #[test]
    fn the_meter_leg_is_caught_by_its_pushes_and_its_legs() {
        let meter = |legs, pushes| {
            let mut cells = vec![cell(&[(300, 49_600), (3_100, 400)], legs, pushes)];
            cells.extend((1..8).map(|_| cell(&[(300, 50_000)], 0, 0)));
            read(cells, 30, 30)
        };
        let (lines, code) = canary_verdict(Leg::Meter, &meter(7, 3_500), &meter(900, 0));
        assert_eq!(code, 1, "{lines:?}");
        assert!(lines.last().is_some_and(|l| l.starts_with("scan-storm-vacuous: leg meter")));
        assert!(lines.iter().any(|l| l.starts_with("scan-storm-deviation: base")));
        let (_, code) = canary_verdict(Leg::Meter, &meter(7, 3_500), &meter(7, 3_500));
        assert_eq!(code, 0);
        let (_, code) = canary_verdict(Leg::Meter, &meter(7, 3_500), &meter(7, 0));
        assert_eq!(code, 0, "pushes 0 without more legs than the base catch nothing");
        let (_, code) = canary_verdict(Leg::Meter, &meter(7, 0), &meter(900, 0));
        assert_eq!(code, 2, "a base that never pushes gives no verdict");
        let (_, code) = canary_verdict(Leg::Meter, &meter(7, 3), &meter(900, 0));
        assert_eq!(code, 2, "a base pushing under once a leg gives no verdict");
    }

    /// Liveness: a live leg's pages scan a leg's records, a residual leg's
    /// at most two on average, a mean just under one live (a page that stops
    /// before a record scans none); `expired`'s legs are read on cell 0; a
    /// cell no drain reached over the bar is the instrument's.
    #[test]
    fn liveness_and_the_unreached_cell() {
        assert!(vacuous(Leg::Live, &live(0)).is_empty());
        assert!(!vacuous(Leg::Fuel, &live(0)).is_empty(), "2,000 records a page");
        let mut one = live(0);
        (one.pages, one.scanned) = (15_944, 15_936);
        assert!(vacuous(Leg::Price, &one).is_empty(), "8 pages of none: a mean under one");
        (one.pages, one.scanned) = (15_944, 0);
        assert!(!vacuous(Leg::Price, &one).is_empty(), "no record scanned");
        (one.pages, one.scanned) = (0, 0);
        assert!(!vacuous(Leg::Live, &one).is_empty(), "no page");
        let mut expired = live(0);
        (expired.cells[0].legs, expired.cells[1].legs) = (0, 9);
        expired.cells[0].expired_lazy = 1 << 20;
        assert_eq!(vacuous(Leg::Expired, &expired), vec!["scan_legs 0 on cell 0".to_string()]);
        let mut quiet = live(0);
        quiet.cells[3] = cell(&[(300, 99_000), (2_010, 1_000)], 0, 0);
        assert_eq!(over_bar(&quiet), (vec![], vec![3]));
        assert_eq!((METER_B - QUOTA * SCALE) / METER_KEYS, 63, "the meter leg's hops");
    }

    /// The invalid conditions, one home for the sweep and every leg: the
    /// generator offered nothing or fell behind, in every window; a slot
    /// skipped or a cell at the tripwire, in a window without a scan alone.
    /// A scan window's skip is the server's holding its cell: printed on the
    /// leg's line, not judged. A canary's base invalid, or its candidate's
    /// within from an invalid window, is no verdict; a planted red stands.
    #[test]
    fn an_invalid_window_is_never_green() {
        let behind = LoadReport { offered: 1_000, sent: 940, ..LoadReport::default() };
        let skipped = LoadReport { skipped_pipeline_full: 1, ..kept() };
        let quiet = [window(&[(300, 1_000)])];
        assert!(invalid(true, &kept(), quiet.iter()).is_empty());
        for report in [LoadReport::default(), behind.clone()] {
            assert_eq!(invalid(true, &report, quiet.iter()).len(), 1, "{report:?}");
            assert_eq!(invalid(false, &report, quiet.iter()).len(), 1, "{report:?}");
        }
        assert!(invalid(true, &skipped, quiet.iter()).is_empty(), "a scan window's skip");
        assert_eq!(invalid(false, &skipped, quiet.iter()).len(), 1, "a control's skip");
        let mut skipping = live(0);
        skipping.foreground = skipped;
        assert!(
            leg_line("base", Leg::Live, &skipping)
                .ends_with("skipped 1; cold legs 750 of the rank count 101")
        );
        let tripped = [window(&[(300, 1_000)]), window(&[(500, 1_000)])];
        let reasons = invalid(false, &kept(), tripped.iter());
        assert!(reasons.len() == 1 && reasons[0].starts_with("cell 1 p99.9 503 us"), "{reasons:?}");
        assert!(invalid(true, &kept(), tripped.iter()).is_empty(), "a scan leg's cell may pass it");
        let mut invalid_live = live(0);
        invalid_live.foreground = behind.clone();
        assert_eq!(canary_verdict(Leg::Live, &invalid_live, &live(101)).1, 2, "an invalid base");
        let (lines, code) = canary_verdict(Leg::Live, &live(0), &invalid_live);
        assert_eq!(code, 2, "{lines:?}");
        assert!(lines.iter().any(|l| l.starts_with("scan-storm: candidate leg live INVALID")));
        let mut invalid_red = live(101);
        invalid_red.foreground = behind;
        assert_eq!(canary_verdict(Leg::Live, &live(0), &invalid_red).1, 1, "a planted red stands");
    }

    /// In the gate, a scanned cell's red beside an INVALID stands: both fail
    /// the row, and the INVALID line says the red stands, so it is never
    /// repeated away. An INVALID alone says nothing of a red.
    #[test]
    fn a_red_beside_an_invalid_stands() {
        let behind = LoadReport { offered: 1_000, sent: 940, ..LoadReport::default() };
        let judged = |read: &LegRead| {
            let mut m = crate::gaterun::Measurements::new();
            judge_leg(0, Leg::Live, read, &mut m, &mut 0);
            m.failures().to_vec()
        };
        let mut red = live(101);
        red.foreground = behind.clone();
        let failures = judged(&red);
        assert!(
            failures.iter().any(|f| f.starts_with("scan-storm-red: session 0 leg live cell 0"))
        );
        let invalid = failures.iter().find(|f| f.contains("INVALID")).expect("an INVALID line");
        assert!(invalid.ends_with("; a scanned cell's red beside it stands"), "{failures:?}");
        let mut alone = live(0);
        alone.foreground = behind;
        let failures = judged(&alone);
        assert_eq!(failures.len(), 1, "{failures:?}");
        assert!(!failures[0].contains("stands"), "{failures:?}");
    }

    /// `fuel`'s record holds ⌊cap ÷ 6⌋ numbers and none is a member of its
    /// filter's `IN`: read from the record and the statement, not the consts.
    #[test]
    fn no_fuel_record_is_a_member() {
        let record = Leg::Fuel.record(0);
        let inner = record.trim_start_matches(r#"{"a":["#).trim_end_matches("]}");
        let numbers: Vec<u64> = inner.split(',').map(|n| n.parse().expect("a number")).collect();
        let filter = Leg::Fuel.filter();
        let (_, list) = filter.split_once('(').expect("an IN list");
        let members: Vec<u64> =
            list.trim_end_matches(')').split(", ").map(|n| n.parse().expect("a member")).collect();
        assert_eq!(members.len(), 4, "{filter}");
        assert_eq!(numbers.len() as u64, CAP / 6, "{record:.40}");
        assert!(numbers.iter().all(|n| !members.contains(n)), "a member in {record:.80}");
    }

    /// The A/A pair reads p99.9's bucket: one bucket apart passes, two fail.
    #[test]
    fn the_aa_pair_fails_at_two_buckets_apart() {
        let at = |us| window(&[(us, 1_000)]);
        // 300 µs is in [296, 304), 305 in [304, 312), 313 in [312, 320).
        assert!(!aa_apart(&at(300), &at(300)));
        assert!(!aa_apart(&at(300), &at(305)), "one bucket apart passes");
        assert!(aa_apart(&at(300), &at(313)), "two buckets apart fails");
        assert!(aa_apart(&at(313), &at(300)));
    }
}
