//! `inf-bench fork-cost` — what the command table's fork costs a command
//! the registry holds. A name the registry's `lookup` misses is looked up in
//! the command table on that miss arm, so a registry hit pays at most one
//! branch for the table (ADR-0143 A1.5). This instrument reads that rule
//! from the wire: one build of `infinityd` (the candidate) against another
//! (the base), interleaved in one session.
//!
//! The instrument is specified before it measures:
//!
//! - **Estimator and scope.** Throughput, acknowledged replies a second, of
//!   the M0 `GET`/`SET` point rows as `gate-run m0` drives them (one `SET` to
//!   ten `GET`s over 10⁶ keys of 16 B, 64 B values): `pipelined`, 64
//!   connections at depth 16 for 10 s, and `unpipelined`, 512 connections at
//!   depth 1 for 5 s, each after a 1 s warm-up its count excludes. M1's rows
//!   of these commands are M0's re-passed, so they add no shape. A row's
//!   reading is its candidate median over its base median, signed, in
//!   percent.
//! - **Interleaving.** Each replicate runs every row, and each row four legs:
//!   base, candidate, candidate, base on an even replicate and candidate,
//!   base, base, candidate on an odd one, so neither arm always runs first.
//!   Every leg boots a fresh node of `--cells` cells (and `--pin-start`, the
//!   same CPUs for both arms) and ends it: each leg starts from an empty
//!   keyspace, and one node runs at a time.
//! - **Resolution: 0.5 %.** A difference under it is read as none. A leg
//!   counts replies one by one, so its own step is one reply in its window;
//!   a leg of fewer than 200 replies cannot resolve 0.5 % and voids the run.
//! - **Spread, with a same-binary control leg.** An arm's legs on a row are
//!   its A/A: their largest less their smallest, over their median, must be
//!   within 2 %, else the run is `VOID` and the instrument is the finding. A
//!   regression counts only outside both arms' spreads and the resolution;
//!   a candidate faster by as much is disclosed as a finding to explain.
//! - **Liveness, with its planted red.** Before any load leg, a control leg
//!   boots the candidate, sends one table command (`--control-command`, by
//!   default `BENCH_FIXTURE`, the row a node built with `bench-fixture`
//!   holds) and reads every cell's `table_commands_resolved_cell`. Unless
//!   their sum rose above zero, no command reached the table lane, nothing
//!   the legs read judges the fork, and the run is `VACUOUS` with no load
//!   leg run. A candidate built without `bench-fixture`, or with
//!   `--cfg inf_canary_bench_fixture_dropped` (the planted-bug canaries' row),
//!   reads `VACUOUS`. The base is not read: a base from before the table
//!   holds no lane.
//! - **Both sides of the load.** The generator's own CPU over each leg
//!   (`utime + stime` of this process from `/proc`, warm-up included, in
//!   cores) is printed beside its throughput; a leg whose generator used
//!   more than half of the CPUs it may run on is not server capacity and
//!   voids the run. Run the binary under `taskset -c <loadgen cpus>`.
//!
//! The first check that fails decides, in the order: the host (Linux, for
//! `/proc`), the arguments, the environment (`env-check`, unless
//! `--unsafe-env`), the liveness, every leg run without an error reply, the
//! generator, the resolution, the spreads, then the readings. The verdict
//! line is `FORK-COST-PASS:` (exit 0), `FORK-COST-REJECT:` or
//! `FORK-COST-VACUOUS:` (exit 1), or `FORK-COST-VOID:`, `NO VERDICT:` or
//! `WITHHELD:` (exit 2). Those three codes are its only ones.

use std::time::{Duration, Instant};

use crate::blobset::GENERATOR_CPU_BAR_PERCENT;
use crate::cli::Flags;
use crate::gaterun::{CLOCK_TICKS_PER_S, env_gate, read_proc, scrape_cells, spawn_infinityd};
use crate::load::{LoadSpec, run_checked};
use crate::resp::{connect, request};

/// The verdict lines' token: `FORK-COST-PASS:`, `FORK-COST-VACUOUS:`.
const TOKEN: &str = "FORK-COST";
/// The resolution as a count: one reply in this many is 0.5 %, so a leg
/// with fewer replies cannot resolve it.
const RESOLUTION_REPLIES: u64 = 200;
/// The spread budget of an arm's legs on a row, in percent of their median.
const SPREAD_BUDGET_PERCENT: f64 = 2.0;
/// The liveness counter: table commands a cell resolved (cell scope).
const LIVENESS_FIELD: &str = "table_commands_resolved_cell";
/// Printed beside it: table commands whose handler ran (cell scope).
const HANDLERS_FIELD: &str = "table_handlers_run_cell";
/// The control leg's command when `--control-command` names none.
const CONTROL_COMMAND_DEFAULT: &str = "BENCH_FIXTURE";
/// The longest reply text a line quotes, in bytes.
const QUOTE_BYTES_MAX: usize = 120;

const FLAGS: (&[&str], &[&str]) = (
    &["allow-dirty", "unsafe-env"],
    &[
        "allow-dirty",
        "unsafe-env",
        "base",
        "candidate",
        "cells",
        "pin-start",
        "replicates",
        "duration-s",
        "warmup-s",
        "control-command",
    ],
);

/// One M0 point row's load shape; the mix, keys and values are
/// [`LoadSpec`]'s defaults, as `gate-run m0` runs them.
struct RowShape {
    name: &'static str,
    connections: usize,
    pipeline: usize,
    window_s: u64,
}

const ROWS: [RowShape; 2] = [
    RowShape { name: "pipelined", connections: 64, pipeline: 16, window_s: 10 },
    RowShape { name: "unpipelined", connections: 512, pipeline: 1, window_s: 5 },
];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Arm {
    Base,
    Candidate,
}

impl Arm {
    fn name(self) -> &'static str {
        match self {
            Arm::Base => "base",
            Arm::Candidate => "candidate",
        }
    }
}

/// The legs of one row in one replicate: each arm twice, the first arm
/// alternating with the replicate.
const EVEN_ORDER: [Arm; 4] = [Arm::Base, Arm::Candidate, Arm::Candidate, Arm::Base];
const ODD_ORDER: [Arm; 4] = [Arm::Candidate, Arm::Base, Arm::Base, Arm::Candidate];

struct Options {
    base: String,
    candidate: String,
    cells: u16,
    pin_start: Option<String>,
    replicates: usize,
    window: Option<Duration>,
    warmup: Duration,
    control: Vec<Vec<u8>>,
}

impl Options {
    fn binary(&self, arm: Arm) -> &str {
        match arm {
            Arm::Base => &self.base,
            Arm::Candidate => &self.candidate,
        }
    }

    fn server_extra(&self) -> Vec<&str> {
        match &self.pin_start {
            Some(start) => vec!["--pin-start", start],
            None => Vec::new(),
        }
    }

    fn window(&self, row: &RowShape) -> Duration {
        self.window.unwrap_or(Duration::from_secs(row.window_s))
    }
}

/// One load leg's reading.
#[derive(Clone, Debug, PartialEq)]
struct Leg {
    row: usize,
    arm: Arm,
    replicate: usize,
    replies: u64,
    replies_per_s: f64,
    generator_cores: f64,
    generator_cpus: usize,
}

impl Leg {
    fn generator_share_percent(&self) -> f64 {
        self.generator_cores * 100.0 / self.generator_cpus.max(1) as f64
    }
}

/// How a run ends: its line and its exit code.
#[derive(Clone, Debug, PartialEq)]
enum Outcome {
    /// `--preflight` alone, on a host in scope.
    Admitted(String),
    Pass(String),
    Reject(String),
    Vacuous(String),
    Void(String),
    NoVerdict(String),
    Withheld(String),
}

impl Outcome {
    fn line(&self) -> String {
        match self {
            Outcome::Admitted(why) => format!("fork-cost: {why}"),
            Outcome::Pass(why) => format!("{TOKEN}-PASS: {why}"),
            Outcome::Reject(why) => format!("{TOKEN}-REJECT: {why}"),
            Outcome::Vacuous(why) => format!("{TOKEN}-VACUOUS: {why}"),
            Outcome::Void(why) => format!("{TOKEN}-VOID: {why}"),
            Outcome::NoVerdict(why) => format!("NO VERDICT: {why}"),
            Outcome::Withheld(why) => format!("WITHHELD: {why}"),
        }
    }

    /// 0 admitted or within, 1 a regression or a dead lane, 2 no reading.
    fn exit_code(&self) -> u8 {
        match self {
            Outcome::Admitted(_) | Outcome::Pass(_) => 0,
            Outcome::Reject(_) | Outcome::Vacuous(_) => 1,
            Outcome::Void(_) | Outcome::NoVerdict(_) | Outcome::Withheld(_) => 2,
        }
    }
}

/// The subcommand: prints its verdict line and returns its exit code.
pub(crate) fn cmd_fork_cost(args: &[String]) -> u8 {
    let verdict = run(args);
    println!("{}", verdict.line());
    verdict.exit_code()
}

fn run(args: &[String]) -> Outcome {
    if let Err(why) = preflight() {
        return Outcome::Withheld(why);
    }
    if args.iter().any(|arg| arg == "--preflight") {
        if args.len() == 1 {
            return Outcome::Admitted("host admitted (Linux, /proc/self/stat read)".into());
        }
        return Outcome::NoVerdict("--preflight runs alone".into());
    }
    let flags = match Flags::parse(args, FLAGS.0, FLAGS.1) {
        Ok(flags) => flags,
        Err(why) => return Outcome::NoVerdict(why),
    };
    let options = match parse(&flags) {
        Ok(options) => options,
        Err(why) => return Outcome::NoVerdict(why),
    };
    let env_ok = match env_gate(&flags) {
        Ok(env_ok) => env_ok,
        Err(why) => return Outcome::NoVerdict(why),
    };
    print_session(&options, env_ok);
    match control_leg(&options) {
        Ok(line) => println!("{line}"),
        Err(verdict) => return verdict,
    }
    match run_legs(&options) {
        Ok(legs) => {
            let summaries = summarize(&legs);
            for summary in &summaries {
                println!("{}", summary.line());
            }
            judge(&legs, &summaries)
        }
        Err(why) => Outcome::NoVerdict(format!("a leg failed: {why}")),
    }
}

/// The host: the generator's CPU is read from `/proc`.
fn preflight() -> Result<(), String> {
    if !cfg!(target_os = "linux") {
        return Err("the generator's CPU is read from /proc: Linux only".into());
    }
    generator_cpu_ticks().map(|_| ())
}

fn parse(flags: &Flags) -> Result<Options, String> {
    let base = executable(flags, "base")?;
    let candidate = executable(flags, "candidate")?;
    let cells = flags.u16_or("cells", 4)?;
    let replicates = flags.usize_or("replicates", 5)?;
    if cells == 0 || replicates == 0 {
        return Err("--cells and --replicates are at least 1".into());
    }
    let window = match flags.get("duration-s") {
        None => None,
        Some(_) => Some(Duration::from_secs(flags.u64_or("duration-s", 0)?)),
    };
    if window == Some(Duration::ZERO) {
        return Err("--duration-s is at least 1".into());
    }
    let warmup = Duration::from_secs(flags.u64_or("warmup-s", 1)?);
    let control: Vec<Vec<u8>> = flags
        .str_or("control-command", CONTROL_COMMAND_DEFAULT)
        .split_ascii_whitespace()
        .map(|word| word.as_bytes().to_vec())
        .collect();
    if control.is_empty() {
        return Err("--control-command names no command".into());
    }
    let pin_start = flags.get("pin-start").map(str::to_string);
    Ok(Options { base, candidate, cells, pin_start, replicates, window, warmup, control })
}

/// A path that is a file with an execute bit.
fn executable(flags: &Flags, name: &str) -> Result<String, String> {
    use std::os::unix::fs::PermissionsExt as _;
    let path = flags.get(name).ok_or_else(|| format!("--{name} is required"))?;
    let runs = std::fs::metadata(path)
        .is_ok_and(|meta| meta.is_file() && meta.permissions().mode() & 0o111 != 0);
    if runs { Ok(path.to_string()) } else { Err(format!("--{name} {path} is not an executable")) }
}

fn print_session(options: &Options, env_ok: bool) {
    println!("fork-cost: base {}", options.base);
    println!("fork-cost: candidate {}", options.candidate);
    let pin = options.pin_start.as_deref().unwrap_or("unpinned");
    let windows: Vec<String> = ROWS
        .iter()
        .map(|row| format!("{} {} s", row.name, options.window(row).as_secs()))
        .collect();
    println!(
        "fork-cost: {} cells, pin-start {pin}, {} replicates, warm-up {} s, windows {}, \
         generator on {} CPUs, env-check {}",
        options.cells,
        options.replicates,
        options.warmup.as_secs(),
        windows.join(", "),
        generator_cpus(),
        if env_ok { "passed" } else { "FAILED (--unsafe-env): not citable" }
    );
}

// ---- The liveness leg -------------------------------------------------------

/// Boots the candidate, sends the control command once, and reads the sum
/// of every cell's liveness counter before and after it.
fn control_leg(options: &Options) -> Result<String, Outcome> {
    let leg_failed = |why: String| Outcome::NoVerdict(format!("the control leg failed: {why}"));
    let server = spawn_infinityd(&options.candidate, options.cells, &options.server_extra())
        .map_err(leg_failed)?;
    let before = cell_sums(server.port, options.cells).map_err(leg_failed)?;
    let argv: Vec<&[u8]> = options.control.iter().map(Vec::as_slice).collect();
    let mut stream = connect("127.0.0.1", server.port).map_err(leg_failed)?;
    let reply = request(&mut stream, &argv).map_err(leg_failed)?;
    let after = cell_sums(server.port, options.cells).map_err(leg_failed)?;
    liveness(&options.control, &reply, before, after)
}

/// The cells' sums of the liveness counter and the handlers counter;
/// `None` for a field some cell does not print (a build before the table).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct CellSums {
    resolved: Option<u64>,
    handlers: Option<u64>,
}

fn cell_sums(port: u16, cells: u16) -> Result<CellSums, String> {
    let infos = scrape_cells(port, cells)?;
    let sum = |field: &str| -> Option<u64> {
        infos.iter().map(|info| info.get(field)?.parse::<u64>().ok()).sum()
    };
    Ok(CellSums { resolved: sum(LIVENESS_FIELD), handlers: sum(HANDLERS_FIELD) })
}

/// The liveness clause: the counter's sum rose above zero across the one
/// control command.
fn liveness(
    control: &[Vec<u8>],
    reply: &[u8],
    before: CellSums,
    after: CellSums,
) -> Result<String, Outcome> {
    let command = String::from_utf8_lossy(&control.join(&b' ')).into_owned();
    let quoted = quote(reply);
    let (Some(resolved_before), Some(resolved_after)) = (before.resolved, after.resolved) else {
        return Err(Outcome::Vacuous(format!(
            "a cell of the candidate prints no {LIVENESS_FIELD}, so no table lane is read \
             (`{command}` answered {quoted})"
        )));
    };
    let resolved = resolved_after.saturating_sub(resolved_before);
    if resolved == 0 {
        return Err(Outcome::Vacuous(format!(
            "{LIVENESS_FIELD} summed over the candidate's cells read {resolved_before} before \
             and {resolved_after} after one `{command}` (answered {quoted}): no command \
             reached the table lane, so no load leg ran"
        )));
    }
    let handlers = match (before.handlers, after.handlers) {
        (Some(was), Some(now)) => now.saturating_sub(was).to_string(),
        (None, _) | (_, None) => "absent".into(),
    };
    Ok(format!(
        "liveness: one `{command}` raised {LIVENESS_FIELD} by {resolved} over the candidate's \
         cells ({HANDLERS_FIELD} by {handlers}; answered {quoted})"
    ))
}

/// A reply's text for a line: control bytes shown as `.`, bounded.
fn quote(reply: &[u8]) -> String {
    let shown = &reply[..reply.len().min(QUOTE_BYTES_MAX)];
    let text: String = shown
        .iter()
        .map(|byte| if byte.is_ascii_graphic() || *byte == b' ' { char::from(*byte) } else { '.' })
        .collect();
    let more = if reply.len() > QUOTE_BYTES_MAX { "…" } else { "" };
    format!("`{text}{more}`")
}

// ---- The load legs ----------------------------------------------------------

fn run_legs(options: &Options) -> Result<Vec<Leg>, String> {
    let mut legs = Vec::new();
    for replicate in 0..options.replicates {
        let order = if replicate.is_multiple_of(2) { EVEN_ORDER } else { ODD_ORDER };
        for row in 0..ROWS.len() {
            for arm in order {
                let leg = run_leg(options, row, arm, replicate)?;
                println!("{}", leg_line(&leg));
                legs.push(leg);
            }
        }
    }
    Ok(legs)
}

fn run_leg(options: &Options, row: usize, arm: Arm, replicate: usize) -> Result<Leg, String> {
    let shape = &ROWS[row];
    let label = format!("{} {} r{replicate}", shape.name, arm.name());
    let server = spawn_infinityd(options.binary(arm), options.cells, &options.server_extra())
        .map_err(|why| format!("{label}: {why}"))?;
    let spec = LoadSpec {
        port: server.port,
        conns: shape.connections,
        pipeline: shape.pipeline,
        duration: options.window(shape),
        warmup: options.warmup,
        ..LoadSpec::default()
    };
    let ticks_before = generator_cpu_ticks().map_err(|why| format!("{label}: {why}"))?;
    let started = Instant::now();
    let report = run_checked(&spec).map_err(|why| format!("{label}: {why}"))?;
    let elapsed_s = started.elapsed().as_secs_f64();
    let ticks_after = generator_cpu_ticks().map_err(|why| format!("{label}: {why}"))?;
    drop(server);
    let ticks = ticks_after.saturating_sub(ticks_before);
    Ok(Leg {
        row,
        arm,
        replicate,
        replies: report.ops,
        replies_per_s: report.ops_per_sec,
        generator_cores: ticks as f64 / CLOCK_TICKS_PER_S as f64 / elapsed_s.max(f64::EPSILON),
        generator_cpus: generator_cpus(),
    })
}

fn leg_line(leg: &Leg) -> String {
    format!(
        "leg r{} {} {}: {:.0} replies/s ({} replies), generator {:.2} of {} CPUs",
        leg.replicate,
        ROWS[leg.row].name,
        leg.arm.name(),
        leg.replies_per_s,
        leg.replies,
        leg.generator_cores,
        leg.generator_cpus
    )
}

/// This process's `utime + stime`, in clock ticks: the generator's side.
fn generator_cpu_ticks() -> Result<u64, String> {
    read_proc(std::process::id(), None)
        .map(|sample| sample.cpu_ticks())
        .map_err(|e| format!("the generator's /proc/self/stat: {e}"))
}

/// The CPUs the generator may run on (its affinity mask).
fn generator_cpus() -> usize {
    std::thread::available_parallelism().map_or(1, usize::from)
}

// ---- The judgement ----------------------------------------------------------

/// One arm's legs on one row.
#[derive(Clone, Copy, Debug, PartialEq)]
struct ArmSummary {
    legs: usize,
    median: f64,
    spread_percent: f64,
}

/// One row's two arms and its reading.
#[derive(Clone, Copy, Debug, PartialEq)]
struct RowSummary {
    row: usize,
    base: ArmSummary,
    candidate: ArmSummary,
}

impl RowSummary {
    /// The candidate's median over the base's, signed, in percent.
    fn reading_percent(&self) -> f64 {
        (self.candidate.median - self.base.median) * 100.0 / self.base.median
    }

    /// The least difference that counts: outside both spreads and the
    /// resolution.
    fn threshold_percent(&self) -> f64 {
        resolution_percent().max(self.base.spread_percent).max(self.candidate.spread_percent)
    }

    fn line(&self) -> String {
        format!(
            "row {}: base {:.0} replies/s (spread {:.2} %, {} legs), candidate {:.0} \
             replies/s (spread {:.2} %, {} legs): reading {:+.2} %, threshold {:.2} %",
            ROWS[self.row].name,
            self.base.median,
            self.base.spread_percent,
            self.base.legs,
            self.candidate.median,
            self.candidate.spread_percent,
            self.candidate.legs,
            self.reading_percent(),
            self.threshold_percent()
        )
    }
}

fn resolution_percent() -> f64 {
    100.0 / RESOLUTION_REPLIES as f64
}

/// Each row with legs on both arms.
fn summarize(legs: &[Leg]) -> Vec<RowSummary> {
    (0..ROWS.len())
        .filter_map(|row| {
            let base = arm_summary(legs, row, Arm::Base)?;
            let candidate = arm_summary(legs, row, Arm::Candidate)?;
            Some(RowSummary { row, base, candidate })
        })
        .collect()
}

fn arm_summary(legs: &[Leg], row: usize, arm: Arm) -> Option<ArmSummary> {
    let mut rates: Vec<f64> = legs
        .iter()
        .filter(|leg| leg.row == row && leg.arm == arm)
        .map(|leg| leg.replies_per_s)
        .collect();
    rates.sort_by(f64::total_cmp);
    let (&least, &most) = (rates.first()?, rates.last()?);
    let middle = rates.len() / 2;
    let median = if rates.len().is_multiple_of(2) {
        (rates[middle - 1] + rates[middle]) / 2.0
    } else {
        rates[middle]
    };
    if median <= 0.0 {
        return None;
    }
    Some(ArmSummary { legs: rates.len(), median, spread_percent: (most - least) * 100.0 / median })
}

/// The verdict on the legs, in the order: the generator, the resolution,
/// the spreads, the readings. A row missing an arm is no reading.
fn judge(legs: &[Leg], summaries: &[RowSummary]) -> Outcome {
    if summaries.len() != ROWS.len() {
        return Outcome::NoVerdict("a row has no leg on one of its arms".into());
    }
    if let Some(leg) =
        legs.iter().find(|leg| leg.generator_share_percent() > GENERATOR_CPU_BAR_PERCENT)
    {
        return Outcome::Void(format!(
            "{}: the generator used {:.2} of its {} CPUs ({:.0} %), over the {:.0} % bar: not \
             server capacity",
            leg_label(leg),
            leg.generator_cores,
            leg.generator_cpus,
            leg.generator_share_percent(),
            GENERATOR_CPU_BAR_PERCENT
        ));
    }
    if let Some(leg) = legs.iter().find(|leg| leg.replies < RESOLUTION_REPLIES) {
        return Outcome::Void(format!(
            "{}: {} replies cannot resolve {:.1} % (one reply in {RESOLUTION_REPLIES})",
            leg_label(leg),
            leg.replies,
            resolution_percent()
        ));
    }
    if let Some(void) = summaries.iter().find_map(spread_void) {
        return void;
    }
    readings(summaries)
}

fn leg_label(leg: &Leg) -> String {
    format!("row {} {} leg r{}", ROWS[leg.row].name, leg.arm.name(), leg.replicate)
}

fn spread_void(summary: &RowSummary) -> Option<Outcome> {
    let (arm, spread) = [(Arm::Base, summary.base), (Arm::Candidate, summary.candidate)]
        .into_iter()
        .map(|(arm, side)| (arm, side.spread_percent))
        .find(|(_, spread)| *spread > SPREAD_BUDGET_PERCENT)?;
    Some(Outcome::Void(format!(
        "row {}: the {} arm's A/A spread {spread:.2} % is over the {SPREAD_BUDGET_PERCENT:.0} % \
         budget: the instrument is the finding",
        ROWS[summary.row].name,
        arm.name()
    )))
}

fn readings(summaries: &[RowSummary]) -> Outcome {
    let regressed =
        summaries.iter().find(|summary| -summary.reading_percent() > summary.threshold_percent());
    if let Some(summary) = regressed {
        return Outcome::Reject(format!(
            "row {}: the candidate reads {:+.2} % against the base, outside the threshold \
             {:.2} % (the arms' spreads {:.2} % and {:.2} %, the resolution {:.1} %)",
            ROWS[summary.row].name,
            summary.reading_percent(),
            summary.threshold_percent(),
            summary.base.spread_percent,
            summary.candidate.spread_percent,
            resolution_percent()
        ));
    }
    let rows: Vec<String> = summaries
        .iter()
        .map(|summary| {
            let faster = summary.reading_percent() > summary.threshold_percent();
            format!(
                "{} {:+.2} % (threshold {:.2} %{})",
                ROWS[summary.row].name,
                summary.reading_percent(),
                summary.threshold_percent(),
                if faster { ", faster: a finding to explain" } else { "" }
            )
        })
        .collect();
    Outcome::Pass(format!("every row within: {}", rows.join(", ")))
}

#[cfg(test)]
#[path = "forkcost_tests.rs"]
mod forkcost_tests;
