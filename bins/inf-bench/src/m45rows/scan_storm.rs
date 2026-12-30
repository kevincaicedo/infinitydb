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
//! drains' start, no index: printed with its reaps, gated by none, since its
//! legs never reach p99.9's rank) and `control′`. The A/A pair's p99.9 a
//! cell more than 32 µs apart, one bucket at the bar, makes the instrument
//! the finding; each session prints its widest cell. The foreground's offered
//! rate R is 10⁴ ops a second in every session, where each gated leg's legs on
//! its scanned cell reach p99.9's rank count, else the leg is `VACUOUS`;
//! session 0 first sweeps offered rates 10⁴ × 2ᵏ, the load-response curve,
//! printed and deciding nothing.
//! A gated leg is held to the pace's own rate too, on every cell: a leg takes
//! one token and each interval it pushes is one more, and a cell that spent
//! over 1 % more than one token an interval of 2 ms, over the time from before
//! its first scrape to after its last, is `scan-storm-rate:`, read before the
//! bar and beside any `VACUOUS` or `INVALID`: p99.9 can stay under the bar
//! with the pace gone. `fuel`'s and `price`'s drains stay on one cell the
//! whole window, so those two hold the pace: under 90 % of it they are
//! `VACUOUS`. `live`'s leave each cell within the window, and its rate is no
//! evidence for the pace there.
//! Every window prints the box: its load average, and its other processes'
//! CPU (`/proc/stat` less the node's and this generator's), past 2 cores on
//! `--reference-box` an invalid window; a window under 10 s, too short for
//! those ticks, is `VACUOUS`, but `expired`'s, which its drains end and whose
//! box is printed, judged by none. Each session reads env-check's
//! throttle counters and governors at its two ends: a probe that read
//! nothing, a governor off `performance`, or a counter moved or read at one
//! end alone is invalid. Three sessions, the verdict their maximum.
//!
//! `inf-bench scan-storm --base <plain> --candidate <planted> --leg <leg>`
//! runs one leg at its canary size on each node, for a planted binary row:
//! `scan-storm-rate:` a gated leg's cell over the pace's tokens on the
//! candidate alone; `scan-storm-red:` its scanned cell over the bar on the
//! candidate alone, each printed when both are; `scan-storm-vacuous:` the
//! `meter` leg's pushed intervals 0 on the candidate where the base's push
//! once a leg, the candidate starting more legs. Exit 0 within, 1 caught, 2 no verdict.
//! Every request's hang bound is 64 s: a request past it fails the run.

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::io::{Read, Write};
use std::net::TcpStream;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Barrier, mpsc};
use std::thread::JoinHandle;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use crate::envcheck::{CpufreqGovernor, Probe, ProbeResult, Reading, collect};
use crate::gaterun::loop_scrape::LoopScraper;
use crate::gaterun::{CLOCK_TICKS_PER_S, Measurements, ServerGuard, read_proc, spawn_serving};
use crate::load::split::{CellSplit, Placement};
use crate::load::{LoadReport, LoadSpec, run_checked};
use crate::loop_histogram::{Snapshot, TRIPWIRE_US, WindowReading, window_reading};
use crate::node::NodeFile;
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
pub(super) const HANG: Duration = Duration::from_secs(64);
/// The bar, loop-iteration p99.9 a cell (ADR-0241 D6).
const BAR_US: u64 = 2_000;
const SESSIONS: usize = 3;
/// The foreground: 10⁴ keys of 1 KiB documents, 90 % reads.
pub(super) const FOREGROUND_KEYS: u64 = 10_000;
const FOREGROUND_BYTES: usize = 1_024;
/// The sweep, session 0's alone: offered rates 10⁴ × 2ᵏ ops a second, each
/// point a control leg's window, the load-response curve printed.
const SWEEP_FROM: u64 = 10_000;
const SWEEP_POINTS: u32 = 8;
const SWEEP_WINDOW: Duration = WINDOW;
/// The foreground's offered rate R, every session and every canary arm: the
/// sweep's first point. p99.9 ranks a scanned cell's legs only when they
/// reach its rank count, which grows with the loop's iterations and so with
/// R, while the paced legs do not: the least R is the strictest reading.
const RATE: u64 = SWEEP_FROM;
/// The A/A budget, µs a cell between control and control′: one histogram
/// bucket at the bar, [1,024, 2,048) µs, the least drift that moves a
/// verdict read at 2 ms across it.
const AA_BUDGET_US: u64 = 32;
/// The most CPU a window admits from the box's other processes on
/// `--reference-box`, cores: past it the window is invalid.
const FOREIGN_CORES_MAX: f64 = 2.0;
/// The shortest window whose box is judged, seconds: a CPU tick a CPU and
/// two a process read, (24 + 4) × 10 ms, are 0.028 cores over it, 1.4 % of
/// `FOREIGN_CORES_MAX`, and 0.35 cores over `expired`'s 0.8 s.
const BOX_SECONDS_MIN: f64 = 10.0;
/// The scan pace's token interval, as `inf-server` builds it (ADR-0241 D6):
/// a cell starts one leg an interval. No row of `MIRRORS` holds it: the rate
/// it sets does, both ways. A shorter one on the node reads over
/// `PACE_SLACK_PERCENT`, one over 2.2 ms under `PACE_HELD_PERCENT`.
const PACE_INTERVAL: Duration = Duration::from_millis(2);
/// The most a cell's tokens may pass the pace's, percent: the share ADR-0241
/// D6 leaves has 1.4 % to spare. Past it the leg is `scan-storm-rate:`.
const PACE_SLACK_PERCENT: u128 = 1;
/// The least of the pace's tokens the scanned cell of `fuel` and `price`
/// spends in a session, percent. Under it the cell was not held at its pace,
/// so its rate is no reading: `VACUOUS`.
const PACE_HELD_PERCENT: u128 = 90;
/// A leg's work quota and the residual's scale, as `inf_query::limits`
/// builds them (ADR-0241 D7 with A2.2). This generator links no engine
/// crate but `inf-foundation`, so a value it mirrors is held on the node at
/// setup by its row of `MIRRORS`, but for `PACE_INTERVAL`, held by the rate;
/// these two are read through `CAP` and the meter's hop count,
/// ⌊(2²² − their product) ÷ 2¹⁶⌋, both set by it.
const QUOTA: u64 = 2_048;
const SCALE: u64 = 2;
const CAP: u64 = (QUOTA - 2) * SCALE;
/// The command meter's charges (ADR-0217 D6).
const METER_B: u64 = 1 << 22;
/// `meter`'s object: 2¹⁶ keys, a failed hop passing each.
const METER_KEYS: u64 = 1 << 16;
/// `price`'s record: the worst shape of ADR-0241 A2.2's probe, `a[*].b` over
/// objects, of the most objects whose record charges at most `QUOTA` − 2
/// units less the four its filter's reading takes (ADR-0245 A1.1: one, a
/// path, a constant and its bytes), at `SCALE`, four steps an object and
/// three a record: a leg that pays one stays within its quota, so it keeps
/// the pace's whole rate. Its row of `MIRRORS` holds a band, a record past
/// half a leg's quota and within the cap at a leg's start, not that edge: a
/// leg's units before its record also count the groups it loads.
const PRICE_OBJECTS: u64 = 1_020;
/// `fuel`'s `IN` members. Its records' numbers start past the greatest, so
/// no record is a member and every one walks its whole array, comparing each
/// number with every member.
const FUEL_MEMBERS: [u64; 4] = [1_001, 1_002, 1_003, 1_004];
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

    /// Gated by the bar: `live`, `fuel` and `price`. `meter` prints a
    /// deviation (ADR-0245 D7.6) and `expired` its reaps: neither's legs
    /// reach p99.9's rank, so a gate on them could not go red.
    fn gated(self) -> bool {
        matches!(self, Leg::Live | Leg::Fuel | Leg::Price)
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
            Leg::Meter => meter_record(METER_KEYS),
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

/// `meter`'s hops: the most whose charges stay under the meter's B less a
/// leg's quota at the scale.
fn meter_hops() -> u64 {
    (METER_B - QUOTA * SCALE) / METER_KEYS
}

/// `hops` failed hops over the 2¹⁶-key object, each passing every key.
fn hop_terms(hops: u64) -> String {
    let terms: Vec<String> = (0..hops).map(|h| format!("o.z{h} = 1")).collect();
    terms.join(" OR ")
}

/// `meter`'s residual: `meter_hops` failed hops.
fn meter_filter() -> String {
    hop_terms(meter_hops())
}

/// A record of `meter`'s shape: one object of `keys` keys, `k00000` on,
/// each of which a failed hop passes.
fn meter_record(keys: u64) -> String {
    let keys: Vec<String> = (0..keys).map(|k| format!(r#""k{k:05}":0"#)).collect();
    format!(r#"{{"o":{{{}}}}}"#, keys.join(","))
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

impl CellRead {
    /// The tokens the cell's pace spent: one a leg, and one an interval a
    /// leg pushed, which no other leg gets (ADR-0241 A2.1).
    fn tokens(&self) -> u64 {
        self.legs + self.pushes
    }
}

#[derive(Clone, Debug, Default)]
struct LegRead {
    cells: Vec<CellRead>,
    /// From before the first scrape's first request to after the last one's
    /// last reply: every token a cell's counters moved by was spent inside
    /// it, but the one of a leg started just before.
    scraped: Duration,
    /// The drains begun together, 0 without a scan: in lockstep over one
    /// table one leg in this many is cold.
    drains: u64,
    pages: u64,
    scanned: u64,
    foreground: LoadReport,
    host: HostWindow,
}

/// The box at an instant: `/proc/stat`'s idle ticks
/// (idle and iowait) and its softirq, its CPUs, the node's and this
/// generator's CPU ticks (`/proc/<pid>/stat`), the load average, the clock.
/// The box's busy is its CPUs over the window less that idle: a tickless
/// kernel counts idle and iowait exactly, while its busy fields are tick
/// samples that miss a bursty loop's short runs (a dev box read them up to
/// 0.9 cores under the node's own exact CPU).
struct HostAt {
    idle: u64,
    softirq: u64,
    cpus: u64,
    node: u64,
    own: u64,
    load: String,
    at: Instant,
}

/// `/proc/stat`'s `cpu` line, idle and iowait ticks and softirq ticks, and
/// its CPU count.
fn proc_stat_ticks(text: &str) -> Option<(u64, u64, u64)> {
    let line = text.lines().find(|l| l.starts_with("cpu "))?;
    let ticks: Vec<u64> = line.split_whitespace().skip(1).map_while(|v| v.parse().ok()).collect();
    let idle = ticks.get(3)? + ticks.get(4)?;
    let is_cpu = |l: &&str| l.strip_prefix("cpu").is_some_and(|n| n.starts_with(char::is_numeric));
    let cpus = text.lines().filter(is_cpu).count() as u64;
    Some((idle, *ticks.get(6)?, cpus))
}

fn host_at(node_pid: u32) -> Result<HostAt, String> {
    let stat = std::fs::read_to_string("/proc/stat").map_err(|e| format!("/proc/stat: {e}"))?;
    let (idle, softirq, cpus) = proc_stat_ticks(&stat).ok_or("/proc/stat's cpu line")?;
    let ticks = |pid: u32, whose: &str| {
        read_proc(pid, None).map(|p| p.cpu_ticks()).map_err(|e| format!("{whose} /proc stat: {e}"))
    };
    let (node, own) = (ticks(node_pid, "the node's")?, ticks(std::process::id(), "my")?);
    let load = std::fs::read_to_string("/proc/loadavg").map_err(|e| format!("loadavg: {e}"))?;
    let load = load.split_whitespace().take(3).collect::<Vec<_>>().join(" ");
    Ok(HostAt { idle, softirq, cpus, node, own, load, at: Instant::now() })
}

/// The box over a window, in cores: busy, its softirq, the node's and this
/// generator's CPU; the load average at its two ends; the CPUs.
#[derive(Clone, Debug, Default, PartialEq)]
struct HostWindow {
    seconds: f64,
    busy: f64,
    softirq: f64,
    node: f64,
    own: f64,
    cpus: u64,
    load_begin: String,
    load_end: String,
}

impl HostWindow {
    /// The box's other processes' CPU: its busy less the node's and mine.
    /// Loopback softirq no pid owns reads here too, printed apart.
    fn foreign(&self) -> f64 {
        self.busy - self.node - self.own
    }

    /// Past `FOREIGN_CORES_MAX` on the reference tier: not alone.
    fn not_alone(&self, tier: Tier) -> bool {
        tier == Tier::Reference && self.foreign() > FOREIGN_CORES_MAX
    }

    /// Its liveness clauses that failed: the window is long enough for the
    /// ticks it reads, the node ran, and the box's busy is at least the
    /// node's and mine, within a tick a CPU.
    fn vacuous(&self) -> Vec<String> {
        let mut out = Vec::new();
        if self.seconds < BOX_SECONDS_MIN {
            out.push(format!(
                "the box read over {:.2} s, under {BOX_SECONDS_MIN:.0} s",
                self.seconds
            ));
        }
        if self.node <= 0.0 {
            out.push("the node's CPU over the window 0".to_string());
        }
        let tick = self.cpus as f64 / CLOCK_TICKS_PER_S as f64 / self.seconds.max(f64::EPSILON);
        if self.busy + tick < self.node + self.own {
            out.push(format!(
                "the box's busy {:.2} cores under the node's {:.2} and mine {:.2}",
                self.busy, self.node, self.own
            ));
        }
        out
    }

    fn line(&self) -> String {
        format!(
            "box load {} -> {}, foreign {:.2} cores (softirq {:.2} apart), busy {:.2}, node {:.2}, \
             generator {:.2}",
            self.load_begin,
            self.load_end,
            self.foreign(),
            self.softirq,
            self.busy,
            self.node,
            self.own
        )
    }
}

fn host_window(before: &HostAt, after: &HostAt) -> HostWindow {
    let seconds = after.at.duration_since(before.at).as_secs_f64();
    let cores = |b: u64, a: u64| a.saturating_sub(b) as f64 / CLOCK_TICKS_PER_S as f64 / seconds;
    HostWindow {
        seconds,
        busy: after.cpus as f64 - cores(before.idle, after.idle),
        softirq: cores(before.softirq, after.softirq),
        node: cores(before.node, after.node),
        own: cores(before.own, after.own),
        cpus: after.cpus,
        load_begin: before.load.clone(),
        load_end: after.load.clone(),
    }
}

/// Where the row runs: `--reference-box` judges the box's foreign CPU; a dev
/// tier and every canary arm print it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Tier {
    Reference,
    Dev,
}

impl LegRead {
    /// The box a verdict reads: every leg's but `expired`'s, whose window its
    /// drains end after about a second and whose box line is printed alone.
    fn judged_host(&self, leg: Leg) -> Option<&HostWindow> {
        (leg != Leg::Expired).then_some(&self.host)
    }

    /// The cell its drains walked most.
    fn scanned_cell(&self) -> usize {
        (0..self.cells.len()).max_by_key(|&c| self.cells[c].legs).unwrap_or(0)
    }

    /// The cell whose pace spent the most tokens.
    fn paced_cell(&self) -> usize {
        (0..self.cells.len()).max_by_key(|&c| self.cells[c].tokens()).unwrap_or(0)
    }

    /// The pace's tokens over the scraped time, `percent` of them: one an
    /// interval, rounded down.
    fn pace_tokens(&self, percent: u128) -> u128 {
        percent * self.scraped.as_nanos() / (100 * PACE_INTERVAL.as_nanos())
    }

    /// The most tokens a cell may spend: the pace's and its slack.
    fn tokens_max(&self) -> u128 {
        self.pace_tokens(100 + PACE_SLACK_PERCENT)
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

    /// A cell's tokens beside the most the pace admits: what every line of
    /// the rate's term says.
    fn tokens_beside_pace(&self, cell: usize) -> String {
        let cell = &self.cells[cell];
        format!(
            "{} tokens ({} legs, {} pushed intervals), the pace's at most {} in {:.3} s",
            cell.tokens(),
            cell.legs,
            cell.pushes,
            self.tokens_max(),
            self.scraped.as_secs_f64()
        )
    }
}

pub(super) fn field(info: &BTreeMap<String, String>, name: &str) -> Result<u64, String> {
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

pub(super) fn call(port: u16, argv: &[&[u8]]) -> Result<Vec<u8>, String> {
    request_bounded(&mut connect_bounded(port)?, argv, PAGE_BYTES_MAX)
}

pub(super) fn create_ns(port: u16, ns: &str) -> Result<(), String> {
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

const MIRRORS: [Mirror; 3] =
    [("CAP", cap_matches), ("PRICE_OBJECTS", price_matches), ("METER_B", meter_matches)];

/// The cap's refusal, a statement's typed error (ADR-0241 A2.2).
const FUEL_REFUSAL: &[u8] = b"-ERR predicate fuel exhausted\r\n";
/// The meter's refusal, a statement's typed error (ADR-0217 D11).
const METER_REFUSAL: &[u8] = b"-ERR path examined too many entries\r\n";

/// One record under `key` of `ns`, on a connection bound to `ns`.
fn one_record(port: u16, ns: &str, record: &str) -> Result<TcpStream, String> {
    let mut stream = connect_bounded(port)?;
    let set: [&[u8]; 4] = [b"JSON.SET", b"one", b"$", record.as_bytes()];
    for argv in [&[&b"INF.NS"[..], b"USE", ns.as_bytes()][..], &set[..]] {
        let reply = request_bounded(&mut stream, argv, PAGE_BYTES_MAX)?;
        if reply != b"+OK\r\n" {
            return Err(format!("{ns}'s record: {}", String::from_utf8_lossy(&reply)));
        }
    }
    Ok(stream)
}

/// Drains `statement` from the null on `stream`, at most 64 pages: whether a
/// page answered `refusal`; every other reply is a count page.
fn drain_refused(stream: &mut TcpStream, statement: &str, refusal: &[u8]) -> Result<bool, String> {
    let mut token: Option<Vec<u8>> = None;
    for _ in 0..64 {
        let mut argv: Vec<&[u8]> = vec![b"INF.QL", statement.as_bytes()];
        argv.extend(token.as_deref());
        let reply = request_bounded(stream, &argv, PAGE_BYTES_MAX)?;
        if reply == refusal {
            return Ok(true);
        }
        token = count_page(&reply)?.0;
        if token.is_none() {
            return Ok(false);
        }
    }
    Err(format!("{statement:.60}: no end in 64 pages"))
}

/// `CAP` on the node (ADR-0241 A2.2's wire rows, no number a member): a
/// record of ⌊cap ÷ 6⌋ numbers, `fuel`'s own, is served at a leg's start,
/// one of ⌈cap ÷ 4⌉ is refused at the cap. At about 5 fuel a number that
/// holds the node's cap between about 0.83 and 1.25 × `CAP`, which inside
/// the band is `SCALE` at `QUOTA`.
fn cap_matches(port: u16) -> Result<(), String> {
    create_ns(port, "cap")?;
    let statement = count_statement("cap", &Leg::Fuel.filter());
    for (numbers, served) in [(CAP / 6, true), (CAP.div_ceil(4), false)] {
        let mut stream = one_record(port, "cap", &fuel_record(numbers))?;
        if drain_refused(&mut stream, &statement, FUEL_REFUSAL)? == served {
            return Err(format!(
                "the node's residual cap is not this generator's {CAP} (scale {SCALE}): \
                 {numbers} numbers {}",
                if served { "refused" } else { "served" }
            ));
        }
    }
    Ok(())
}

/// `METER_B` on the node (the command meter's B, ADR-0217 D6): under
/// `meter`'s own statement, a `meter` record is answered count pages, and a
/// record wider by two hops' charges spread over its hops is answered the
/// meter's typed error. So the node's B lies within two hops, 2¹⁷ charges,
/// above this generator's `meter` records, and a `meter` leg's record passes
/// a leg's units yet is never refused. The hops stay one statement's, under
/// its 64 distinct paths.
fn meter_matches(port: u16) -> Result<(), String> {
    create_ns(port, "meter_b")?;
    let statement = count_statement("meter_b", &Leg::Meter.filter());
    let wider = METER_KEYS + (2 * METER_KEYS).div_ceil(meter_hops());
    for (keys, served) in [(METER_KEYS, true), (wider, false)] {
        let mut stream = one_record(port, "meter_b", &meter_record(keys))?;
        if drain_refused(&mut stream, &statement, METER_REFUSAL)? == served {
            return Err(format!(
                "the node's meter is not this generator's B {METER_B}: {} hops over {keys} keys \
                 {}",
                meter_hops(),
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
fn node_up(bin: &NodeFile, root: &str, tag: &str) -> Result<(ServerGuard, LoopScraper), String> {
    let dir = format!("{root}/scan-storm-{}-{tag}", std::process::id());
    std::fs::create_dir_all(&dir).map_err(|e| format!("{dir}: {e}"))?;
    let guard = spawn_serving(bin, CELLS, &["--data-dir", &dir])?;
    let port = guard.port;
    create_ns(port, "fg")?;
    let fill = LoadSpec { fill: Some(FOREGROUND_KEYS), ..foreground_spec(port, CELLS, 0, WINDOW) };
    let deadline = load_deadline(&fill);
    spawn_awaited("the foreground's fill", move || run_checked(&fill)).by(deadline)?;
    let scraper = LoopScraper::connect(port, CELLS)?;
    Ok((guard, scraper))
}

/// The foreground: a connection a cell, an open loop at `rate`, 90 %
/// `JSON.GET` and 10 % `JSON.SET` of 1 KiB over 10⁴ keys of `fg`, which no
/// drain reads; latency from each intended send.
pub(super) fn foreground_spec(port: u16, cells: u16, rate: u64, duration: Duration) -> LoadSpec {
    let cells = std::num::NonZeroUsize::new(usize::from(cells)).expect("cells");
    LoadSpec {
        port,
        conns: cells.get(),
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
/// correct scan holds one cell of 8 for at most ADR-0241 D6's 21.5 % of a
/// window, so the skips the server causes stay under about 2.7 % of all
/// slots.
fn fell_behind(report: &LoadReport) -> bool {
    report.sent * 20 < report.offered * 19
}

/// The invalid conditions of a window, one home for the sweep and every leg.
/// Each term reads the resource it names. The generator's own, in every
/// window: it offered nothing, or fell behind (`fell_behind`). The
/// server's, in a window without a scan alone: a slot skipped (it came due
/// while the connection's pipeline waited on replies) and a cell at or over
/// the tripwire. In a scan window a leg holds its cell by design, so a skip
/// there is the server's and is printed on the leg's line, not judged. The
/// box's, on the reference tier in every window that judges it (`host`):
/// its other processes past `FOREIGN_CORES_MAX`. Invalid is never green: an
/// INVALID alone is repeated, and a scanned cell's red beside one stands,
/// judged as any red.
fn invalid<'w>(
    scan: bool,
    report: &LoadReport,
    cells: impl Iterator<Item = &'w WindowReading>,
    host: Option<&HostWindow>,
    tier: Tier,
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
    if let Some(host) = host.filter(|host| host.not_alone(tier)) {
        out.push(format!("the box was not alone, past {FOREIGN_CORES_MAX} cores: {}", host.line()));
    }
    out
}

fn leg_invalid(leg: Leg, read: &LegRead, tier: Tier) -> Vec<String> {
    let cells = read.cells.iter().map(|c| &c.window);
    invalid(leg.statement().is_some(), &read.foreground, cells, read.judged_host(leg), tier)
}

/// Every cell's loop snapshot and its counters, in cell order, and the
/// instants before the scrape's first request and after its last reply.
struct CellsAt {
    loops: Vec<Snapshot>,
    infos: Vec<BTreeMap<String, String>>,
    begun: Instant,
    ended: Instant,
}

fn snapshot(scraper: &mut LoopScraper) -> Result<CellsAt, String> {
    let begun = Instant::now();
    let loops = scraper.fresh()?;
    let infos = scraper.info(&SECTIONS)?;
    Ok(CellsAt { loops, infos, begun, ended: Instant::now() })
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

/// A node's port and pid: what a window reads it by.
#[derive(Clone, Copy)]
struct Node {
    port: u16,
    pid: u32,
}

impl Node {
    fn of(guard: &ServerGuard) -> Node {
        Node { port: guard.port, pid: guard.pid() }
    }
}

/// One leg's window: its drains begun together, the cells and the box read
/// before and after the foreground's window (the drains' end for
/// `expired`), the drains stopped and every parked leg answered.
fn run_leg(
    node: Node,
    scraper: &mut LoopScraper,
    leg: Leg,
    (rate, drains, sizes): (u64, usize, Sizes),
) -> Result<LegRead, String> {
    let port = node.port;
    if leg == Leg::Expired {
        expire_all(port, sizes.expired)?;
    }
    let set = match leg.statement() {
        Some(statement) => Some(Drains::start(port, &statement, drains, leg != Leg::Expired)?),
        None => None,
    };
    let before = snapshot(scraper)?;
    let host_before = host_at(node.pid)?;
    let spec = foreground_spec(port, CELLS, rate, WINDOW);
    let deadline = load_deadline(&spec);
    let load = spawn_awaited("the foreground", move || run_checked(&spec));
    let (report, after, host_after) =
        if let Some(set) = set.as_ref().filter(|_| leg == Leg::Expired) {
            let end = Instant::now() + WINDOW;
            while !set.ended() && Instant::now() < end {
                std::thread::sleep(Duration::from_millis(10));
            }
            let (after, host_after) = (snapshot(scraper)?, host_at(node.pid)?);
            (load.by(deadline)?, after, host_after)
        } else {
            let report = load.by(deadline)?;
            (report, snapshot(scraper)?, host_at(node.pid)?)
        };
    let begun = if set.is_some() { drains as u64 } else { 0 };
    let tally = match set {
        Some(set) => set.stop()?,
        None => Tally::default(),
    };
    wait_quiet(scraper)?;
    let cells = (0..usize::from(CELLS))
        .map(|c| {
            cell_read((&before.loops[c], &before.infos[c]), (&after.loops[c], &after.infos[c]))
        })
        .collect::<Result<Vec<_>, _>>()?;
    Ok(LegRead {
        cells,
        scraped: after.ended.duration_since(before.begun),
        drains: begun,
        pages: tally.pages,
        scanned: tally.scanned,
        foreground: report,
        host: host_window(&host_before, &host_after),
    })
}

/// The leg's liveness clauses that failed (cell 0 unless named), the box's
/// in every window that judges it: its `VACUOUS` reasons. A gated leg's engagement is a
/// session's (`unengaged`), not here, which a canary's base reads.
fn vacuous(leg: Leg, read: &LegRead) -> Vec<String> {
    let mut out = read.judged_host(leg).map(HostWindow::vacuous).unwrap_or_default();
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
            need(zero.legs > 0, "scan_legs 0 on cell 0".into());
            need(zero.expired_lazy > 0, "expired_lazy 0 on cell 0".into());
        }
        Leg::Control | Leg::ControlAgain => {}
    }
    out
}

/// A gated leg's engagement in a session, each reason it is `VACUOUS`. A
/// paced leg is one loop iteration, so p99.9 ranks a leg's hold only when the
/// scanned cell's legs reach its rank count, ⌊n ÷ 1,000⌋ + 1. `fuel`'s and
/// `price`'s drains stay on one cell the whole window, so its rate is the
/// pace's reading only when its tokens reach `PACE_HELD_PERCENT` of the
/// pace's; `live`'s leave a cell within the window. Never a canary arm's: a
/// canary's base is its plant's control.
fn unengaged(leg: Leg, read: &LegRead) -> Vec<String> {
    let mut out = Vec::new();
    if !leg.gated() {
        return out;
    }
    let at = read.scanned_cell();
    let cell = &read.cells[at];
    let (legs, rank) = (cell.legs, cell.window.rank_count());
    if legs < rank {
        out.push(format!(
            "cell {at} scan_legs {legs} under the rank count {rank}: p99.9 ranks no leg"
        ));
    }
    let (tokens, held) = (cell.tokens(), read.pace_tokens(PACE_HELD_PERCENT));
    if leg != Leg::Live && u128::from(tokens) < held {
        out.push(format!(
            "cell {at} spent {tokens} tokens, under {held}, {PACE_HELD_PERCENT} % of the pace's \
             over {:.3} s: not held at its pace",
            read.scraped.as_secs_f64()
        ));
    }
    out
}

/// The leg's line, its scanned cell's and its worst cell's readings, and
/// the box; a gated leg's carries its cold legs beside the rank count and its
/// most tokens a cell beside the pace's, `expired`'s its legs beside the rank
/// count and the wheel's reaps beside the drains'.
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
        let paced = read.paced_cell();
        let (cold, tokens) = (read.cold_beside_rank(at), read.tokens_beside_pace(paced));
        let _ = write!(line, "; {cold}; cell {paced}: {tokens}");
    }
    if leg == Leg::Expired {
        let rank = s.window.rank_count();
        let sources = expiry_sources(s);
        let _ = write!(line, "; legs {} beside the rank count {rank}; {sources}", s.legs);
    }
    let _ = write!(line, "; {}", read.host.line());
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

/// A gated leg's cells that spent more tokens than the pace admits over the
/// scraped time: legs the pace did not hold back. A count, so neither a slow
/// scrape, which only raises the bound, nor a generator behind crosses it.
/// `meter`'s last leg pushes its intervals past the window's end, so its
/// count is no rate; `expired`'s drains end within it.
fn over_pace(leg: Leg, read: &LegRead) -> Vec<usize> {
    let most = read.tokens_max();
    let over = |&c: &usize| leg.gated() && u128::from(read.cells[c].tokens()) > most;
    (0..read.cells.len()).filter(over).collect()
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

/// `inf-bench scan-storm`: the exit code a binary canary row reads. Its
/// lines go through `Lines`, printed as each is made, so an arm that fails
/// leaves every line before it shown beside its `NO VERDICT`.
pub(crate) fn cmd_scan_storm(args: &[String]) -> u8 {
    let mut kept = Measurements::owing(crate::gates::Reader::ALL);
    let mut lines = Lines(&mut kept);
    canary(args, &mut lines).unwrap_or_else(|why| {
        lines.note(format!("NO VERDICT: {why}"));
        2
    })
}

fn canary(args: &[String], lines: &mut Lines) -> Result<u8, String> {
    if !cfg!(target_os = "linux") {
        lines.note("WITHHELD: the storm reads a Linux node".into());
        return Ok(2);
    }
    if args.iter().any(|arg| arg == "--preflight") {
        if args.len() != 1 {
            return Err("--preflight runs alone".into());
        }
        lines.note("scan-storm: host admitted (Linux)".into());
        return Ok(0);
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
    let base = NodeFile::of(&flags, flags.require("base")?)?;
    let candidate = NodeFile::of(&flags, flags.require("candidate")?)?;
    lines.note(format!("base node: {}", base.label()));
    lines.note(format!("node: {}", candidate.label()));
    let run = |side| {
        let bin = match side {
            Side::Base => &base,
            Side::Candidate => &candidate,
        };
        arm(bin, &root, side, leg, drains)
    };
    canary_arms(leg, run, lines)
}

/// The two arms in order, each arm's lines printed as it ends, then the
/// verdict: a candidate arm that fails (a hang, a boot) leaves the base's
/// lines shown. A canary's lines decide nothing; its exit is the verdict.
fn canary_arms(
    leg: Leg,
    mut run: impl FnMut(Side) -> Result<LegRead, String>,
    lines: &mut Lines,
) -> Result<u8, String> {
    let base = run(Side::Base)?;
    arm_lines(Side::Base, leg, &base, lines);
    let candidate = run(Side::Candidate)?;
    arm_lines(Side::Candidate, leg, &candidate, lines);
    let (verdict, code) = canary_verdict(leg, &base, &candidate);
    for line in verdict {
        lines.note(line);
    }
    Ok(code)
}

/// A canary row's node: the plain build or the planted one.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Side {
    Base,
    Candidate,
}

impl Side {
    fn name(self) -> &'static str {
        match self {
            Side::Base => "base",
            Side::Candidate => "candidate",
        }
    }
}

/// One node, one leg at its canary size, at the canary rate; the base's
/// mirrors held.
fn arm(bin: &NodeFile, root: &str, side: Side, leg: Leg, drains: usize) -> Result<LegRead, String> {
    let (guard, mut scraper) = node_up(bin, root, side.name())?;
    if side == Side::Base {
        hold_mirrors(guard.port)?;
    }
    fill_table(guard.port, leg, CANARY)?;
    run_leg(Node::of(&guard), &mut scraper, leg, (RATE, drains, CANARY))
}

/// One arm's lines: its leg line, its `VACUOUS` and `INVALID` reasons, and
/// `meter`'s print. A canary arm is a dev tier's: its box is printed, not
/// judged.
fn arm_lines(side: Side, leg: Leg, read: &LegRead, lines: &mut Lines) {
    let who = side.name();
    lines.note(leg_line(who, leg, read));
    for why in vacuous(leg, read) {
        lines.note(format!("scan-storm: {who} leg {} VACUOUS: {why}", leg.name()));
    }
    for why in leg_invalid(leg, read, Tier::Dev) {
        lines.note(format!("scan-storm: {who} leg {} INVALID: {why}", leg.name()));
    }
    if leg == Leg::Meter {
        lines.note(deviation_line(who, read));
    }
}

/// The verdict over both arms, a line a red the candidate earns: an invalid
/// base gives none, and a candidate's within from an invalid window is no
/// reading either.
fn canary_verdict(leg: Leg, base: &LegRead, candidate: &LegRead) -> (Vec<String>, u8) {
    if !leg_invalid(leg, base, Tier::Dev).is_empty() {
        return (vec![format!("NO VERDICT: the base's {} leg is invalid", leg.name())], 2);
    }
    let (lines, code) = if leg == Leg::Meter {
        let (line, code) = meter_verdict(base, candidate);
        (vec![line], code)
    } else {
        gated_verdict(leg, base, candidate)
    };
    if code == 0 && !leg_invalid(leg, candidate, Tier::Dev).is_empty() {
        let within = lines.join("; ");
        let why = format!("the candidate's {} leg is invalid: {within}", leg.name());
        (vec![format!("NO VERDICT: {why}")], 2)
    } else {
        (lines, code)
    }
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

/// A gated leg's plant, over a base green by both terms: the candidate's
/// cell of the most tokens over the pace's, and its scanned cell over the
/// bar, engaged (its iterations at or over it reach the rank count). It
/// prints the line of each it earns, the rate's first.
fn gated_verdict(leg: Leg, base: &LegRead, candidate: &LegRead) -> (Vec<String>, u8) {
    let (red, unreached) = over_bar(base);
    let over_bar_or_pace =
        !red.is_empty() || !unreached.is_empty() || !over_pace(leg, base).is_empty();
    if over_bar_or_pace || !vacuous(leg, base).is_empty() {
        let why = format!("the base's {} leg is red, over its pace or vacuous", leg.name());
        return (vec![format!("NO VERDICT: {why}")], 2);
    }
    let at = candidate.scanned_cell();
    let cell = &candidate.cells[at].window;
    let counts = format!(
        "{} of {} iterations at or over 2 ms, {}",
        cell.over,
        cell.samples,
        candidate.cold_beside_rank(at)
    );
    let mut out = Vec::new();
    if !over_pace(leg, candidate).is_empty() {
        let (over, beside) = (candidate.paced_cell(), base.paced_cell());
        out.push(format!(
            "scan-storm-rate: leg {} cell {over}: {}; the base's cell {beside}: {}",
            leg.name(),
            candidate.tokens_beside_pace(over),
            base.tokens_beside_pace(beside)
        ));
    }
    if cell.engaged() {
        let base_p999 = base.cells[base.scanned_cell()].window.p999_us;
        out.push(format!(
            "scan-storm-red: leg {} cell {at}: p99.9 {} us at or over {BAR_US} us, {counts}; the \
             base's p99.9 {base_p999} us",
            leg.name(),
            cell.p999_us
        ));
    }
    if out.is_empty() {
        let why = format!("the candidate's cell {at} p99.9 {} us, {counts}", cell.p999_us);
        let paced = candidate.paced_cell();
        let tokens = candidate.tokens_beside_pace(paced);
        (vec![format!("scan-storm: within: {why}; cell {paced}: {tokens}")], 0)
    } else {
        (out, 1)
    }
}

/// The row's one way to its `Measurements`: `note` and `fail` print their
/// line before they keep it, so a run that ends in an `Err`, whose report is
/// never written, still shows every line before it. Every function of the
/// row takes this handle; none takes the `Measurements`.
pub(super) struct Lines<'m>(&'m mut Measurements);

impl Lines<'_> {
    fn note(&mut self, line: String) {
        println!("{line}");
        self.0.note(line);
    }

    fn fail(&mut self, line: String) {
        println!("{line}");
        self.0.fail(line);
    }
}

/// Row 6: three sessions of the seven legs; failures name each red. The
/// verdict's number, `s14_scan_storm_p999_us_max`, the most any cell read in
/// a gated leg, is printed at each session's end and the row's.
pub(super) fn scan_storm_row(
    infinityd: &NodeFile,
    data_root: &str,
    m: &mut Measurements,
    tier: Tier,
) -> Result<(), String> {
    m.row_open("scan-storm");
    // Without one the report is refused before it is written, its reds too.
    m.row_write_amp("n/a (no log: every namespace in memory)");
    let mut lines = Lines(m);
    let mut worst_us = 0u64;
    for session in 0..SESSIONS {
        let mut session_us = 0u64;
        run_session(session, (infinityd, data_root), tier, &mut lines, &mut session_us)?;
        worst_us = worst_us.max(session_us);
        lines.note(format!(
            "scan-storm session {session}: s14_scan_storm_p999_us_max {worst_us} us (this \
             session's {session_us} us)"
        ));
    }
    lines.0.set("s14_scan_storm_p999_us_max", worst_us as f64);
    lines.note(format!(
        "scan-storm: s14_scan_storm_p999_us_max {worst_us} us over {SESSIONS} sessions"
    ));
    Ok(())
}

/// One session on a fresh node: its mirrors held, its tables filled, the
/// sweep in session 0 alone, the seven legs at R, the A/A pair, and
/// env-check's drift probes read again at its end.
fn run_session(
    session: usize,
    (infinityd, data_root): (&NodeFile, &str),
    tier: Tier,
    lines: &mut Lines,
    worst: &mut u64,
) -> Result<(), String> {
    let env = EnvAt::read();
    let (guard, mut scraper) = node_up(infinityd, data_root, &format!("s{session}"))?;
    let node = Node::of(&guard);
    hold_mirrors(node.port)?;
    for leg in SESSION_LEGS {
        fill_table(node.port, leg, FULL)?;
    }
    if session == 0 {
        sweep(node, &mut scraper, lines, tier)?;
    }
    lines.note(format!("scan-storm session {session}: R {RATE} ops/s"));
    let mut controls = Vec::new();
    for leg in SESSION_LEGS {
        let read = run_leg(node, &mut scraper, leg, (RATE, DRAINS, FULL))?;
        judge_leg((session, tier), leg, &read, lines, worst);
        if matches!(leg, Leg::Control | Leg::ControlAgain) {
            controls.push(read);
        }
    }
    spread(session, &controls, lines);
    match env_judged(env, EnvAt::read()) {
        Ok(line) => lines.note(format!("scan-storm session {session}: {line}")),
        Err(reasons) => {
            for why in reasons {
                lines.fail(format!("scan-storm session {session} INVALID: {why}"));
            }
        }
    }
    Ok(())
}

fn judge_leg(
    (session, tier): (usize, Tier),
    leg: Leg,
    read: &LegRead,
    lines: &mut Lines,
    worst: &mut u64,
) {
    lines.note(leg_line(&format!("session {session}"), leg, read));
    // The rate's reds before any VACUOUS: a cell with no pace parks no leg,
    // so its waits read 0 beside its red.
    for line in rate_lines(session, leg, read) {
        lines.fail(line);
    }
    for why in vacuous(leg, read).into_iter().chain(unengaged(leg, read)) {
        lines.fail(format!("scan-storm session {session} leg {} VACUOUS: {why}", leg.name()));
    }
    // A scanned cell's red beside an INVALID stands: the INVALID says so,
    // and only an INVALID alone is repeated.
    let red_beside =
        !over_pace(leg, read).is_empty() || (leg.gated() && !over_bar(read).0.is_empty());
    for why in leg_invalid(leg, read, tier) {
        let stands = if red_beside { "; a scanned cell's red beside it stands" } else { "" };
        lines.fail(format!(
            "scan-storm session {session} leg {} INVALID: {why}{stands}",
            leg.name()
        ));
    }
    if read.cells.iter().any(|c| c.refusals > 0) {
        lines
            .fail(format!("scan-storm session {session} leg {}: a parked leg refused", leg.name()));
    }
    if leg == Leg::Meter {
        lines.note(deviation_line(&format!("session {session}"), read));
        return;
    }
    if !leg.gated() {
        return;
    }
    let at = read.scanned_cell();
    if read.cold_legs(at) < read.cells[at].window.rank_count() {
        lines.note(format!(
            "scan-storm session {session} leg {} cell {at}: {}: its p99.9 ranks warm legs only",
            leg.name(),
            read.cold_beside_rank(at)
        ));
    }
    for line in red_lines(session, leg, read) {
        lines.fail(line);
    }
    *worst = (*worst).max(read.cells.iter().map(|c| c.window.p999_us).max().unwrap_or(0));
}

/// A gated leg's failures by the pace: each cell over its tokens.
fn rate_lines(session: usize, leg: Leg, read: &LegRead) -> Vec<String> {
    let red = |c: usize| {
        let tokens = read.tokens_beside_pace(c);
        format!("scan-storm-rate: session {session} leg {} cell {c}: {tokens}", leg.name())
    };
    over_pace(leg, read).into_iter().map(red).collect()
}

/// A gated leg's failures by the bar: each scanned cell over it, and each
/// cell over it that no drain reached.
fn red_lines(session: usize, leg: Leg, read: &LegRead) -> Vec<String> {
    let (red, unreached) = over_bar(read);
    let mut out = Vec::new();
    for c in red {
        let cell = &read.cells[c];
        out.push(format!(
            "scan-storm-red: session {session} leg {} cell {c}: p99.9 {} us, {} of {} at or over \
             2 ms ({})",
            leg.name(),
            cell.window.p999_us,
            cell.window.over,
            cell.window.samples,
            read.cold_beside_rank(c)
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

/// The A/A pair, control and control′: a cell more than `AA_BUDGET_US` apart
/// makes the instrument the finding. The widest is printed whether it holds
/// or not: a session without the line compared nothing. The budget is
/// additive, one bucket at the bar: the controls read in the histogram's
/// 1 µs slots, where a relative rule fails on a drift the bar cannot see,
/// and a scaling drift is env-check's.
fn spread(session: usize, controls: &[LegRead], lines: &mut Lines) {
    let [first, again] = controls else {
        lines.fail(format!(
            "scan-storm session {session}: {} control legs, not an A/A pair",
            controls.len()
        ));
        return;
    };
    let (mut most_us, mut cells) = (0, 0);
    for (c, (a, b)) in first.cells.iter().zip(&again.cells).enumerate() {
        let (a_us, b_us) = (a.window.p999_us, b.window.p999_us);
        let apart_us = a_us.abs_diff(b_us);
        (most_us, cells) = (most_us.max(apart_us), c + 1);
        if apart_us > AA_BUDGET_US {
            lines.fail(format!(
                "scan-storm session {session} cell {c}: control p99.9 {a_us} us and control' \
                 {b_us} us more than {AA_BUDGET_US} us apart: the instrument is the finding"
            ));
        }
    }
    lines.note(format!(
        "scan-storm session {session}: control and control' at most {most_us} us apart over \
         {cells} cells"
    ));
}

/// env-check's two probes a scaling drift moves, as one end of a session
/// read them: the thermal-throttle counters by name and every CPU's
/// governor. Its one constructor refuses a probe that read nothing
/// (unavailable, or no file exposed), which would judge no drift, and a
/// governor off env-check's own rule, `performance` (its `CpufreqGovernor`
/// probe), so a session's two ends compare only probes that read.
struct EnvAt {
    throttle: BTreeMap<String, u64>,
    governors: Vec<(String, String)>,
}

impl EnvAt {
    fn read() -> Result<EnvAt, Vec<String>> {
        EnvAt::of(collect::thermal_throttle_counts(), collect::cpufreq_governors())
    }

    /// The two readings judged: each reason an end cannot stand.
    fn of(
        throttle: Reading<Vec<(String, u64)>>,
        governors: Reading<Vec<(String, String)>>,
    ) -> Result<EnvAt, Vec<String>> {
        let mut why = Vec::new();
        let throttle = match throttle {
            Reading::Value(counters) if !counters.is_empty() => counters.into_iter().collect(),
            Reading::Value(_) => {
                why.push("no thermal-throttle counter exposed".to_string());
                BTreeMap::new()
            }
            Reading::Unavailable(reason) => {
                why.push(format!("the thermal-throttle counters unread: {reason}"));
                BTreeMap::new()
            }
        };
        let probe = CpufreqGovernor { readings: governors };
        let governors = match (probe.check(), probe.readings) {
            (ProbeResult::Pass, Reading::Value(governors)) => governors,
            (ProbeResult::Fail(reason) | ProbeResult::Skipped(reason), _)
            | (ProbeResult::Pass, Reading::Unavailable(reason)) => {
                why.push(format!("the governors: {reason}"));
                Vec::new()
            }
        };
        if why.is_empty() { Ok(EnvAt { throttle, governors }) } else { Err(why) }
    }
}

/// A session's drift term over its two ends: the probes' line when both
/// stand and nothing moved, else each reason the session is invalid: an end
/// that cannot stand (`EnvAt::of`), a throttle counter moved or read at one
/// end alone (the names compared both ways), or the governed CPUs changed.
fn env_judged(
    begin: Result<EnvAt, Vec<String>>,
    end: Result<EnvAt, Vec<String>>,
) -> Result<String, Vec<String>> {
    let (begin, end) = match (begin, end) {
        (Ok(begin), Ok(end)) => (begin, end),
        (begin, end) => {
            let at = |which: &'static str, read: Result<EnvAt, Vec<String>>| {
                read.err()
                    .unwrap_or_default()
                    .into_iter()
                    .map(move |why| format!("at its {which}, {why}"))
            };
            return Err(at("start", begin).chain(at("end", end)).collect());
        }
    };
    let mut out = Vec::new();
    for (name, was) in &begin.throttle {
        match end.throttle.get(name) {
            Some(now) if now != was => {
                out.push(format!("at its end, the throttle counter {name} moved, {was} to {now}"));
            }
            Some(_) => {}
            None => {
                out.push(format!("at its end, the throttle counter {name} read at its start alone"))
            }
        }
    }
    for name in end.throttle.keys().filter(|name| !begin.throttle.contains_key(*name)) {
        out.push(format!("at its end, the throttle counter {name} read at its end alone"));
    }
    if begin.governors != end.governors {
        out.push(format!(
            "at its end, the governed CPUs changed: {} read, {} at its start",
            end.governors.len(),
            begin.governors.len()
        ));
    }
    if !out.is_empty() {
        return Err(out);
    }
    Ok(format!(
        "at its end, {} throttle counters unmoved and {} governors unchanged at performance",
        end.throttle.len(),
        end.governors.len()
    ))
}

/// A sweep point's reasons to end the sweep: a control's window's, its box
/// read nothing among them.
fn point_ends(
    report: &LoadReport,
    cells: &[WindowReading],
    host: &HostWindow,
    tier: Tier,
) -> Vec<String> {
    let mut out = host.vacuous();
    out.extend(invalid(false, report, cells.iter(), Some(host), tier));
    out
}

/// Session 0's load-response curve: offered rates 10⁴ × 2ᵏ, each a control
/// leg's window, printed with the box, deciding nothing. A point invalid as
/// a control's window, or whose box read nothing, ends the sweep, alone.
fn sweep(
    node: Node,
    scraper: &mut LoopScraper,
    lines: &mut Lines,
    tier: Tier,
) -> Result<(), String> {
    for k in 0..SWEEP_POINTS {
        let rate = SWEEP_FROM << k;
        let before = scraper.fresh()?;
        let host_before = host_at(node.pid)?;
        let spec = foreground_spec(node.port, CELLS, rate, SWEEP_WINDOW);
        let deadline = load_deadline(&spec);
        let report = spawn_awaited("a sweep point", move || run_checked(&spec)).by(deadline)?;
        let after = scraper.fresh()?;
        let host = host_window(&host_before, &host_at(node.pid)?);
        let cells = before
            .iter()
            .zip(&after)
            .map(|(b, a)| window_reading(b, a, TRIPWIRE_US))
            .collect::<Result<Vec<_>, _>>()?;
        let p999 = cells.iter().map(|w| w.p999_us).max().unwrap_or(0);
        lines.note(format!(
            "scan-storm-sweep: offered {rate} ops/s, achieved {:.0}, skipped {}, client p99.9 {} \
             us, cells' loop p99.9 max {p999} us; {}",
            report.ops_per_sec,
            report.skipped_pipeline_full,
            report.p999_us,
            host.line()
        ));
        let reasons = point_ends(&report, &cells, &host, tier);
        if !reasons.is_empty() {
            lines.note(format!(
                "scan-storm-sweep: offered {rate} ops/s ends the sweep: {}",
                reasons.join("; ")
            ));
            break;
        }
    }
    Ok(())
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

    /// A box over a 30 s window, the node at `node` cores, this generator at
    /// half a core, `foreign` cores of other processes.
    fn host(node: f64, foreign: f64) -> HostWindow {
        HostWindow {
            seconds: 30.0,
            busy: node + 0.5 + foreign,
            softirq: 0.0,
            node,
            own: 0.5,
            cpus: 24,
            load_begin: "1.00 1.00 1.00".into(),
            load_end: "1.00 1.00 1.00".into(),
        }
    }

    fn read(cells: Vec<CellRead>, pages: u64, scanned: u64) -> LegRead {
        LegRead {
            cells,
            scraped: Duration::from_secs(31),
            drains: 8,
            pages,
            scanned,
            foreground: kept(),
            host: host(2.0, 0.25),
        }
    }

    /// A canary over two arms already read: every line it printed, in order,
    /// and its exit.
    fn canary_of(leg: Leg, base: &LegRead, candidate: &LegRead) -> (Vec<String>, u8) {
        let mut m = Measurements::owing(crate::gates::Reader::ALL);
        let run = |side| match side {
            Side::Base => Ok(base.clone()),
            Side::Candidate => Ok(candidate.clone()),
        };
        let code = canary_arms(leg, run, &mut Lines(&mut m)).expect("both arms read");
        (m.notes, code)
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
        let (lines, code) = canary_of(Leg::Live, &base, &live(101));
        assert_eq!(code, 1, "{lines:?}");
        assert!(lines.last().is_some_and(|l| l.starts_with("scan-storm-red: leg live cell 0")));
        assert_eq!(lines.iter().filter(|l| l.starts_with("scan-storm-red:")).count(), 1);
        let disclosed = "cold legs 750 of the rank count 101";
        assert!(lines[0].contains(disclosed), "{lines:?}");
        assert!(lines.last().is_some_and(|l| l.contains(disclosed)), "{lines:?}");
        let (lines, code) = canary_of(Leg::Live, &base, &live(100));
        assert_eq!(code, 0, "100 of 100,000 is under the rank");
        let within =
            "100 of 100000 iterations at or over 2 ms, cold legs 750 of the rank count 101";
        assert!(lines.last().is_some_and(|l| l.contains(within)), "{lines:?}");
        let (lines, code) = canary_of(Leg::Live, &live(101), &live(101));
        assert_eq!(code, 2, "{lines:?}");
    }

    /// The engagement is a session's: a gated leg whose scanned
    /// cell's legs are one under its rank count is `VACUOUS`, at the rank
    /// count it is judged; 7,464 legs under a rank count of 7,992 are
    /// `VACUOUS`. A canary's base under its rank count still gives a verdict.
    #[test]
    fn a_gated_leg_under_its_rank_count_is_vacuous_in_a_session() {
        let judged = |legs: u64, samples: u64| {
            let mut leg = live(0);
            leg.cells[0] = cell(&[(300, samples)], legs, 0);
            let mut m = Measurements::owing(crate::gates::Reader::ALL);
            judge_leg((0, Tier::Dev), Leg::Live, &leg, &mut Lines(&mut m), &mut 0);
            m.failures().to_vec()
        };
        // 6,000 legs, the scan's 5,000 over the cells met: the rank count of
        // 6,000,000 iterations is 6,001, of 5,999,000 it is 6,000.
        let under = judged(6_000, 6_000_000);
        assert_eq!(under.len(), 1, "{under:?}");
        assert!(
            under[0].ends_with(
                "VACUOUS: cell 0 scan_legs 6000 under the rank count 6001: p99.9 ranks no leg"
            ),
            "{under:?}"
        );
        assert!(judged(6_000, 5_999_000).is_empty());
        assert_eq!(judged(7_464, 7_991_000).len(), 1, "7,464 legs under 7,992");
        assert!(
            unengaged(Leg::Meter, &live(0)).is_empty()
                && unengaged(Leg::Expired, &live(0)).is_empty()
        );
        let mut base = live(0);
        base.cells[0] = cell(&[(300, 6_000_000)], 6_000, 0);
        assert_eq!(canary_of(Leg::Live, &base, &live(101)).1, 1, "a canary's base");
    }

    /// A live leg whose cell `at` spent `legs` tokens on its legs and `pushes`
    /// on the intervals they pushed, over a scrape of 31.0 s: the pace's
    /// 15,500, at most 15,655.
    fn paced(at: usize, legs: u64, pushes: u64) -> LegRead {
        let mut leg = live(0);
        (leg.cells[at].legs, leg.cells[at].pushes) = (legs, pushes);
        leg
    }

    /// A session's failures of one leg, in the order it printed them.
    fn session_fails(leg: Leg, read: &LegRead) -> Vec<String> {
        let mut m = Measurements::owing(crate::gates::Reader::ALL);
        judge_leg((0, Tier::Dev), leg, read, &mut Lines(&mut m), &mut 0);
        m.failures().to_vec()
    }

    /// The pace's red: 15,655 tokens over 31.0 s are within and 15,656 are
    /// red, spent on legs alone or on legs and the intervals they pushed, on
    /// any cell. An honest `price` cell of 15,493 legs and 8 pushes is within:
    /// the foreground's 30 s would hold it to 15,150.
    #[test]
    fn a_cell_past_the_pace_is_red_by_its_legs_and_its_pushes() {
        for (within, over) in [((15_655, 0), (15_656, 0)), ((7_828, 7_827), (7_828, 7_828))] {
            for at in [0, 3] {
                let read = paced(at, within.0, within.1);
                let (lines, code) = canary_of(Leg::Live, &live(0), &read);
                assert_eq!(code, 0, "{lines:?}");
                assert!(session_fails(Leg::Live, &read).is_empty());
                let read = paced(at, over.0, over.1);
                let (lines, code) = canary_of(Leg::Live, &live(0), &read);
                assert_eq!(code, 1, "{lines:?}");
                let red = format!(
                    "cell {at}: 15656 tokens ({} legs, {} pushed intervals), the pace's at most \
                     15655 in 31.000 s",
                    over.0, over.1
                );
                let beside = "the base's cell 0: 6000 tokens (6000 legs, 0 pushed intervals), \
                              the pace's at most 15655 in 31.000 s";
                let caught = format!("scan-storm-rate: leg live {red}; {beside}");
                assert_eq!(lines.last(), Some(&caught));
                let stated = format!("scan-storm-rate: session 0 leg live {red}");
                assert_eq!(session_fails(Leg::Live, &read), vec![stated]);
            }
        }
        let mut honest = paced(0, 15_493, 8);
        (honest.pages, honest.scanned) = (15_944, 15_936);
        assert!(session_fails(Leg::Price, &honest).is_empty(), "an honest price leg");
    }

    /// The planted row's arms as a node read them: a base of 13,753 legs, a
    /// candidate of 179,558 whose generator fell behind, under the bar. The
    /// rate's red stands beside the arm's `INVALID` and its `VACUOUS` waits. A
    /// candidate over the bar too prints both lines, the rate's first; a base
    /// one token over its bound gives no verdict.
    #[test]
    fn a_cell_with_no_pace_is_caught_under_the_bar() {
        let base = paced(0, 13_753, 0);
        let mut planted = paced(0, 179_558, 0);
        planted.cells[0].waits = 0;
        (planted.foreground.sent, planted.foreground.offered) = (270_493, 299_995);
        let (lines, code) = canary_of(Leg::Live, &base, &planted);
        assert_eq!(code, 1, "{lines:?}");
        assert!(lines.last().is_some_and(|l| {
            l.starts_with("scan-storm-rate: leg live cell 0: 179558 tokens (179558 legs, ")
        }));
        for beside in ["candidate leg live INVALID: ", "candidate leg live VACUOUS: "] {
            let beside = format!("scan-storm: {beside}");
            assert!(lines.iter().any(|l| l.starts_with(&beside)), "{lines:?}");
        }
        let mut both = live(101);
        both.cells[0].legs = 179_558;
        let (lines, code) = canary_of(Leg::Live, &base, &both);
        assert_eq!(code, 1, "{lines:?}");
        let tokens: Vec<_> = lines[2..].iter().map(|l| l.split(':').next()).collect();
        assert_eq!(tokens, vec![Some("scan-storm-rate"), Some("scan-storm-red")]);
        let (lines, code) = canary_of(Leg::Live, &paced(0, 15_656, 0), &planted);
        assert_eq!(code, 2, "{lines:?}");
        assert!(lines.last().is_some_and(|l| l.starts_with("NO VERDICT: the base's live leg")));
    }

    /// In a session the rate's red comes first, ahead of its cell's `VACUOUS`
    /// waits, and an `INVALID` beside it says it stands, with no cell over the
    /// bar; the bar's red follows them.
    #[test]
    fn a_sessions_rate_red_is_first_and_stands_beside_an_invalid() {
        let mut leg = live(101);
        (leg.cells[0].legs, leg.cells[0].waits) = (179_558, 0);
        leg.foreground = LoadReport { offered: 1_000, sent: 940, ..LoadReport::default() };
        let fails = session_fails(Leg::Live, &leg);
        assert_eq!(fails.len(), 4, "{fails:?}");
        assert!(fails[0].starts_with("scan-storm-rate: session 0 leg live cell 0: 179558 tokens"));
        assert!(fails[1].contains(" VACUOUS: scan_paced_waits 0 on cell 0"), "{fails:?}");
        assert!(fails[2].contains(" INVALID: "), "{fails:?}");
        assert!(fails[3].starts_with("scan-storm-red: "), "{fails:?}");
        let mut under_bar = paced(0, 179_558, 0);
        under_bar.foreground = leg.foreground;
        let fails = session_fails(Leg::Live, &under_bar);
        assert_eq!(fails.len(), 2, "{fails:?}");
        assert!(fails[1].ends_with("; a scanned cell's red beside it stands"), "{fails:?}");
    }

    /// The pace held: `price`'s and `fuel`'s cell at 13,950 of 31.0 s's 15,500
    /// tokens is judged and at 13,949 is `VACUOUS`; `live`, whose drains leave
    /// a cell within the window, is held to no floor. `meter`'s last leg
    /// pushes past the window's end: 16 legs and 16,128 pushes are no rate.
    #[test]
    fn a_cell_not_held_at_its_pace_is_vacuous() {
        let held = |tokens| {
            let mut leg = paced(0, tokens, 0);
            (leg.pages, leg.scanned) = (tokens, tokens);
            leg
        };
        for leg in [Leg::Price, Leg::Fuel] {
            assert!(session_fails(leg, &held(13_950)).is_empty());
            let why = format!(
                "scan-storm session 0 leg {} VACUOUS: cell 0 spent 13949 tokens, under 13950, 90 \
                 % of the pace's over 31.000 s: not held at its pace",
                leg.name()
            );
            assert_eq!(session_fails(leg, &held(13_949)), vec![why]);
        }
        assert!(session_fails(Leg::Live, &paced(0, 7_472, 0)).is_empty());
        assert!(session_fails(Leg::Meter, &paced(0, 16, 16_128)).is_empty());
    }

    /// An arm's lines are printed as it ends: a candidate arm that fails
    /// (a hang, a boot) leaves the base's leg line kept before its error,
    /// which `cmd_scan_storm` prints beside `NO VERDICT`.
    #[test]
    fn a_failed_candidate_arm_leaves_the_base_lines() {
        let mut m = Measurements::owing(crate::gates::Reader::ALL);
        let run = |side| match side {
            Side::Base => Ok(live(0)),
            Side::Candidate => Err("the candidate's node hung".to_string()),
        };
        let failed = canary_arms(Leg::Live, run, &mut Lines(&mut m));
        assert_eq!(failed, Err("the candidate's node hung".to_string()));
        assert_eq!(m.notes.len(), 1, "{:?}", m.notes);
        assert!(m.notes[0].starts_with("scan-storm: base leg live: cell 0 "), "{:?}", m.notes);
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
        let (lines, code) = canary_of(Leg::Meter, &meter(7, 3_500), &meter(900, 0));
        assert_eq!(code, 1, "{lines:?}");
        assert!(lines.last().is_some_and(|l| l.starts_with("scan-storm-vacuous: leg meter")));
        assert!(lines.iter().any(|l| l.starts_with("scan-storm-deviation: base")));
        let (_, code) = canary_of(Leg::Meter, &meter(7, 3_500), &meter(7, 3_500));
        assert_eq!(code, 0);
        let (_, code) = canary_of(Leg::Meter, &meter(7, 3_500), &meter(7, 0));
        assert_eq!(code, 0, "pushes 0 without more legs than the base catch nothing");
        let (_, code) = canary_of(Leg::Meter, &meter(7, 0), &meter(900, 0));
        assert_eq!(code, 2, "a base that never pushes gives no verdict");
        let (_, code) = canary_of(Leg::Meter, &meter(7, 3), &meter(900, 0));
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
        (expired.cells[0].legs, expired.cells[0].expired_lazy) = (9, 0);
        assert_eq!(vacuous(Leg::Expired, &expired), vec!["expired_lazy 0 on cell 0".to_string()]);
        expired.cells[0].expired_lazy = 1;
        assert!(vacuous(Leg::Expired, &expired).is_empty(), "printed, never a floor");
        let mut edge = live(0);
        (edge.pages, edge.scanned) = (1_000, 2_000);
        assert!(vacuous(Leg::Price, &edge).is_empty(), "two records a page");
        edge.scanned = 2_001;
        assert!(!vacuous(Leg::Price, &edge).is_empty(), "past two a page");
        (edge.pages, edge.scanned) = (10, 9_999);
        assert!(!vacuous(Leg::Live, &edge).is_empty(), "under 1,000 a page");
        let mut quiet = live(0);
        quiet.cells[3] = cell(&[(300, 99_000), (2_010, 1_000)], 0, 0);
        assert_eq!(over_bar(&quiet), (vec![], vec![3]));
        assert_eq!(meter_hops(), 63, "the meter leg's hops");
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
        let alone = host(2.0, 0.25);
        let judge = |scan, report: &LoadReport, cells: &[WindowReading]| {
            invalid(scan, report, cells.iter(), Some(&alone), Tier::Reference)
        };
        assert!(judge(true, &kept(), &quiet).is_empty());
        for report in [LoadReport::default(), behind.clone()] {
            assert_eq!(judge(true, &report, &quiet).len(), 1, "{report:?}");
            assert_eq!(judge(false, &report, &quiet).len(), 1, "{report:?}");
        }
        assert!(judge(true, &skipped, &quiet).is_empty(), "a scan window's skip");
        assert_eq!(judge(false, &skipped, &quiet).len(), 1, "a control's skip");
        let mut skipping = live(0);
        skipping.foreground = skipped;
        let line = leg_line("base", Leg::Live, &skipping);
        assert!(
            line.contains(
                "skipped 1; cold legs 750 of the rank count 101; cell 0: 6000 tokens (6000 legs, \
                 0 pushed intervals), the pace's at most 15655 in 31.000 s; box load"
            ),
            "{line}"
        );
        let tripped = [window(&[(300, 1_000)]), window(&[(500, 1_000)])];
        let reasons = judge(false, &kept(), &tripped);
        assert!(reasons.len() == 1 && reasons[0].starts_with("cell 1 p99.9 503 us"), "{reasons:?}");
        assert!(judge(true, &kept(), &tripped).is_empty(), "a scan leg's cell may pass it");
        let mut invalid_live = live(0);
        invalid_live.foreground = behind.clone();
        assert_eq!(canary_of(Leg::Live, &invalid_live, &live(101)).1, 2, "an invalid base");
        let (lines, code) = canary_of(Leg::Live, &live(0), &invalid_live);
        assert_eq!(code, 2, "{lines:?}");
        assert!(lines.iter().any(|l| l.starts_with("scan-storm: candidate leg live INVALID")));
        let mut invalid_red = live(101);
        invalid_red.foreground = behind;
        assert_eq!(canary_of(Leg::Live, &live(0), &invalid_red).1, 1, "a planted red stands");
    }

    /// In the gate, a scanned cell's red beside an INVALID stands: both fail
    /// the row, and the INVALID line says the red stands, so it is never
    /// repeated away. An INVALID alone says nothing of a red.
    #[test]
    fn a_red_beside_an_invalid_stands() {
        let behind = LoadReport { offered: 1_000, sent: 940, ..LoadReport::default() };
        let judged = |read: &LegRead| {
            let mut m = Measurements::owing(crate::gates::Reader::ALL);
            judge_leg((0, Tier::Dev), Leg::Live, read, &mut Lines(&mut m), &mut 0);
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

    /// The A/A pair at the bar's bucket: 32 µs apart at a cell passes, 33
    /// fails, whichever control reads more, at the controls' few µs and in
    /// the bar's octave alike. Its line names the widest cell's reading and
    /// the cells compared, held or not; one control alone is no pair, and
    /// prints none.
    #[test]
    fn the_aa_pair_fails_past_32_us_and_prints_its_widest_cell() {
        let control = |cell_5_us| {
            let mut leg = live(0);
            for cell in &mut leg.cells {
                cell.window.p999_us = 8;
            }
            leg.cells[5].window.p999_us = cell_5_us;
            leg
        };
        let judged = |controls: &[LegRead]| {
            let mut m = Measurements::owing(crate::gates::Reader::ALL);
            spread(2, controls, &mut Lines(&mut m));
            (m.notes.clone(), m.failures().to_vec())
        };
        let line = |most_us| {
            format!(
                "scan-storm session 2: control and control' at most {most_us} us apart over 8 \
                 cells"
            )
        };
        for (first, again, most_us) in [(8, 8, 0), (14, 7, 7), (8, 40, 32), (1_000, 1_032, 32)] {
            let (notes, failures) = judged(&[control(first), control(again)]);
            assert_eq!(notes, vec![line(most_us)]);
            assert!(failures.is_empty(), "{failures:?}");
        }
        for (first, again) in [(8, 41), (41, 8), (1_000, 1_033)] {
            let (notes, failures) = judged(&[control(first), control(again)]);
            assert_eq!(notes, vec![line(33)]);
            assert_eq!(failures.len(), 1, "{failures:?}");
            assert!(failures[0].starts_with("scan-storm session 2 cell 5: control p99.9 "));
            assert!(failures[0].ends_with("us apart: the instrument is the finding"));
        }
        let (notes, failures) = judged(&[control(8)]);
        assert_eq!((notes.len(), failures.len()), (0, 1), "not a pair");
    }

    /// The box: its CPUs less `/proc/stat`'s idle, less the node's and this
    /// generator's; past 2 cores on the reference tier the window is invalid
    /// (2.01 is, 2.00 is not), a dev tier prints it; a node read at 0, or a
    /// box busy under the node and the generator, is `VACUOUS`.
    #[test]
    fn the_box_past_two_foreign_cores_is_invalid_on_the_reference_tier() {
        let stat =
            "cpu  100 5 50 9000 20 3 7 1 0 0\ncpu0 1 2 3 4 5 6 7 8 0 0\ncpu1 1 2 3 4 5 6 7 8 0 0\n";
        assert_eq!(proc_stat_ticks(stat), Some((9_020, 7, 2)));
        let quiet = [window(&[(300, 1_000)])];
        let judged =
            |host: &HostWindow, tier| invalid(false, &kept(), quiet.iter(), Some(host), tier);
        let not_alone = judged(&host(2.0, 2.01), Tier::Reference);
        assert!(
            not_alone.len() == 1 && not_alone[0].starts_with("the box was not alone"),
            "{not_alone:?}"
        );
        assert!(judged(&host(2.0, 2.0), Tier::Reference).is_empty());
        assert!(judged(&host(2.0, 9.0), Tier::Dev).is_empty(), "a dev tier prints it");
        assert!(host(2.0, 0.0).vacuous().is_empty());
        assert_eq!(host(0.0, 0.25).vacuous(), vec!["the node's CPU over the window 0".to_string()]);
        let mut short = host(2.0, 0.0);
        short.busy = 2.0;
        assert_eq!(short.vacuous().len(), 1, "busy under the node and the generator");
        let mut leg = live(0);
        leg.host = host(0.0, 0.0);
        assert!(vacuous(Leg::Control, &leg).iter().any(|w| w.contains("the node's CPU")));
    }

    /// The box's floor, keyed on the leg: a gated leg's window of 9.9 s is
    /// `VACUOUS` and one of 10 s judged, a sweep point's alike, which ends
    /// the sweep. `expired`'s, its drains' 0.8 s, is judged by none, whatever
    /// its box reads, and its line prints it.
    #[test]
    fn a_window_under_ten_seconds_is_vacuous_but_expireds() {
        let mut leg = live(0);
        leg.host.seconds = 9.9;
        let short = vec!["the box read over 9.90 s, under 10 s".to_string()];
        assert_eq!(vacuous(Leg::Live, &leg), short);
        assert_eq!(vacuous(Leg::ControlAgain, &leg), short);
        let quiet = [window(&[(300, 1_000)])];
        assert_eq!(point_ends(&kept(), &quiet, &leg.host, Tier::Dev), short, "a sweep point");
        leg.host.seconds = 10.0;
        assert!(vacuous(Leg::Live, &leg).is_empty());
        assert!(point_ends(&kept(), &quiet, &leg.host, Tier::Dev).is_empty());
        let mut expired = live(0);
        expired.cells[0].expired_lazy = 1;
        expired.host = HostWindow { seconds: 0.8, busy: 9.0, ..host(0.0, 9.0) };
        assert!(expired.host.not_alone(Tier::Reference) && expired.host.vacuous().len() == 2);
        assert!(vacuous(Leg::Expired, &expired).is_empty());
        assert!(leg_invalid(Leg::Expired, &expired, Tier::Reference).is_empty());
        let line = leg_line("session 0", Leg::Expired, &expired);
        assert!(
            line.contains("; box load 1.00 1.00 1.00 -> 1.00 1.00 1.00, foreign 8.50"),
            "{line}"
        );
        assert_eq!(leg_invalid(Leg::Live, &expired, Tier::Reference).len(), 1, "any other leg's");
    }

    /// A child process spinning 3 cores beside the node reads foreign: past
    /// 2 cores, invalid on the reference tier. Other load on the box only
    /// adds to what it reads, so the test can fail only on the estimator.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_child_spinning_three_cores_is_foreign() {
        struct Spinners(Vec<std::process::Child>);
        impl Drop for Spinners {
            fn drop(&mut self) {
                for child in &mut self.0 {
                    let _ = child.kill();
                    let _ = child.wait();
                }
            }
        }
        let spin = || {
            std::process::Command::new("sh")
                .args(["-c", "while :; do :; done"])
                .spawn()
                .expect("sh")
        };
        let spinners = Spinners((0..4).map(|_| spin()).collect());
        let node = spinners.0[0].id();
        let before = host_at(node).expect("the box");
        std::thread::sleep(Duration::from_secs(1));
        let seen = host_window(&before, &host_at(node).expect("the box"));
        drop(spinners);
        let read_long = HostWindow { seconds: BOX_SECONDS_MIN, ..seen.clone() };
        assert!(read_long.vacuous().is_empty(), "{seen:?}");
        assert!(seen.foreign() > FOREIGN_CORES_MAX, "{seen:?}");
        let quiet = [window(&[(300, 1_000)])];
        let reasons = invalid(false, &kept(), quiet.iter(), Some(&seen), Tier::Reference);
        assert!(reasons.iter().any(|r| r.starts_with("the box was not alone")), "{reasons:?}");
    }

    const CORE: &str = "cpu0/core_throttle_count";
    const PACKAGE: &str = "cpu0/package_throttle_count";

    /// One end of a session as env-check's probes read it: `counters` by
    /// name, and `cpus` CPUs each at `governor`.
    fn env(counters: &[(&str, u64)], cpus: usize, governor: &str) -> Result<EnvAt, Vec<String>> {
        EnvAt::of(
            Reading::Value(counters.iter().map(|&(name, n)| (name.to_string(), n)).collect()),
            Reading::Value((0..cpus).map(|c| (format!("cpu{c}"), governor.to_string())).collect()),
        )
    }

    /// env-check's drift probes at a session's two ends: two that read and
    /// agree give the one line; a throttle counter moved, or the governed
    /// CPUs changed, is invalid.
    #[test]
    fn a_moved_throttle_counter_or_governor_is_invalid() {
        let both = [(CORE, 3), (PACKAGE, 0)];
        let same = env_judged(env(&both, 2, "performance"), env(&both, 2, "performance"));
        let line =
            "at its end, 2 throttle counters unmoved and 2 governors unchanged at performance";
        assert_eq!(same, Ok(line.to_string()));
        let moved = env_judged(
            env(&both, 2, "performance"),
            env(&[(CORE, 4), (PACKAGE, 0)], 2, "performance"),
        );
        let why = format!("at its end, the throttle counter {CORE} moved, 3 to 4");
        assert_eq!(moved, Err(vec![why]));
        let fewer = env_judged(env(&both, 2, "performance"), env(&both, 1, "performance"));
        let why = "at its end, the governed CPUs changed: 1 read, 2 at its start";
        assert_eq!(fewer, Err(vec![why.to_string()]));
    }

    /// A counter read at one end alone is invalid, whichever end: the two
    /// ends' names are compared both ways.
    #[test]
    fn a_counter_read_at_one_end_alone_is_invalid() {
        let both = [(CORE, 3), (PACKAGE, 0)];
        let gone = env_judged(env(&both, 2, "performance"), env(&[(PACKAGE, 0)], 2, "performance"));
        let why = format!("at its end, the throttle counter {CORE} read at its start alone");
        assert_eq!(gone, Err(vec![why]));
        let new = env_judged(env(&[(PACKAGE, 0)], 2, "performance"), env(&both, 2, "performance"));
        let why = format!("at its end, the throttle counter {CORE} read at its end alone");
        assert_eq!(new, Err(vec![why]));
    }

    /// A probe that read nothing, unavailable or with no file exposed, is
    /// invalid at each end it read so, never `0 throttle counters unmoved`.
    #[test]
    fn a_probe_that_read_nothing_is_invalid() {
        let unread =
            || EnvAt::of(Reading::Unavailable("none".into()), Reading::Unavailable("none".into()));
        let reasons = env_judged(unread(), unread()).expect_err("read nothing");
        assert_eq!(reasons.len(), 4, "{reasons:?}");
        assert_eq!(reasons[0], "at its start, the thermal-throttle counters unread: none");
        assert_eq!(reasons[3], "at its end, the governors: none");
        let empty = || env(&[], 0, "performance");
        let reasons = env_judged(empty(), empty()).expect_err("no file exposed");
        assert_eq!(reasons.len(), 4, "{reasons:?}");
        assert_eq!(reasons[0], "at its start, no thermal-throttle counter exposed");
        assert!(
            reasons[1].starts_with("at its start, the governors: scaling_governor not exposed")
        );
        let reasons =
            env_judged(env(&[(CORE, 0)], 2, "performance"), empty()).expect_err("one end");
        assert_eq!(reasons.len(), 2, "{reasons:?}");
        assert!(reasons.iter().all(|why| why.starts_with("at its end, ")), "{reasons:?}");
    }

    /// A governor off env-check's `performance` is invalid at each end it
    /// reads so, unchanged or not: the value is judged, not only its change.
    #[test]
    fn a_governor_off_performance_is_invalid_unmoved() {
        let both = [(CORE, 0)];
        let off = env_judged(env(&both, 2, "powersave"), env(&both, 2, "powersave"));
        let reasons = off.expect_err("powersave at both ends");
        let why = "the governors: scaling_governor != performance on 2 cpus: cpu0=powersave, \
                   cpu1=powersave";
        assert_eq!(reasons, vec![format!("at its start, {why}"), format!("at its end, {why}")]);
        let reset = env_judged(env(&both, 2, "performance"), env(&both, 2, "powersave"));
        assert_eq!(reset, Err(vec![format!("at its end, {why}")]));
    }
}
