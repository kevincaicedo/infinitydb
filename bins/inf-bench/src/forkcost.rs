//! `inf-bench fork-cost` — what the command table's fork costs a command
//! the registry holds. A name the registry's `lookup` misses is looked up in
//! the command table on that miss arm, so a registry hit pays at most one
//! branch for the table (ADR-0143 A1.5). This instrument reads that rule
//! from the wire over three builds of `infinityd`, interleaved in one
//! session: the base (`--base`, printed `BASE`), the candidate built with
//! `bench-fixture` (`--candidate`, whose table holds one fixture row) and
//! the same candidate tree built as it ships (`--plain`).
//!
//! The shipped build folds the empty table: with no row to find, the release
//! build reduces the table lookup on the miss arm to a constant miss, so the
//! plain candidate pays nothing for the fork. Two verdict lines read the two
//! shapes. `fork`, the fixture candidate over the base (the record's row),
//! reads the shape a non-empty table will have; `shipped`, the plain
//! candidate over the base, reads the node as it ships. Either REJECT is a
//! finding.
//!
//! The instrument is specified before it measures:
//!
//! - **Estimator and scope.** Throughput, acknowledged replies a second, of
//!   the M0 `GET`/`SET` point rows on a full keyspace (one `SET` to ten
//!   `GET`s over 10⁶ keys of 16 B, 64 B values, the mix `gate-run m0`
//!   drives): `pipelined`, 64 connections at depth 16 for 10 s, and
//!   `unpipelined`, 512 connections at depth 1 for 5 s, each after a 1 s
//!   warm-up its count excludes. Every leg boots a fresh node and fills the
//!   10⁶ keys before its warm-up, untimed, so a `GET` hits whatever the
//!   arm's speed. M1's rows of these commands are M0's re-passed, so they
//!   add no shape. A reading is a candidate's median over the base's,
//!   signed, in percent.
//! - **Interleaving.** Each replicate runs every row, and each row six legs:
//!   the three arms in an order the replicate rotates, then the same three
//!   mirrored (`BASE fixture plain plain fixture BASE`, then `fixture plain
//!   BASE BASE plain fixture`, …). An arm's two legs sit at the same mean
//!   position, and at an odd count of replicates its median sits at the same
//!   position as every other arm's, so a drift linear in time falls on every
//!   arm's reading alike; an even `--replicates` moves the medians apart and
//!   is refused. One node runs at a time.
//! - **Placement.** A verdict needs `--pin-start`: the node pins cell `i` at
//!   `pin-start + i × pin-stride`, and no cell CPU may fall inside the
//!   generator's affinity mask (run the binary under `taskset -c <loadgen
//!   cpus>`), nor share a physical core with one: a cell CPU's hyperthread
//!   siblings (its `topology/thread_siblings_list` in sysfs) lie outside the
//!   mask too. Unpinned, the node inherits that mask and shares the
//!   generator's CPUs, so the generator's bar below reads a shared machine.
//! - **Resolution: 0.5 %.** A difference under it is read as none. A leg of
//!   fewer than 200 replies (the count floor: one reply in 200 is 0.5 %)
//!   cannot resolve it and voids the run. Real legs clear the floor by
//!   orders of magnitude; the effective resolution is a row's printed
//!   threshold, the larger of 0.5 % and the two compared arms' spreads.
//! - **Spread, with a same-binary control leg.** An arm's legs on a row are
//!   its A/A: their largest less their smallest, over their median, must be
//!   within 2 %, else the run is `VOID` and the instrument is the finding. A
//!   regression counts only beyond the threshold; a candidate faster by as
//!   much is disclosed as a finding to explain.
//! - **Liveness, with its planted red.** Before any load leg, a control leg
//!   boots the fixture candidate, sends one table command
//!   (`--control-command`, by default `INF.QL x`, a statement the
//!   compiler refuses, so it changes nothing) and reads every cell's
//!   `table_commands_resolved_cell`. Unless their sum rose, no command
//!   reached the table lane, nothing the legs read judges the fork, and the
//!   run is `VACUOUS` with no load leg run; else its line reads `LIVE`. A
//!   candidate built with `--cfg inf_canary_bench_fixture_dropped` (the
//!   planted-bug canaries' row), whose table holds no `INF.QL`, reads
//!   `VACUOUS`. `--liveness-only` runs this leg alone,
//!   reads no throughput and so needs no placement: the canaries' control
//!   and plant. The base and the plain candidate hold no row and are not
//!   read.
//! - **Placement of the connections.** The cells share the port through a
//!   `SO_REUSEPORT` group, and the kernel hands each connection to a cell by
//!   a hash of its addresses and ports, drawn anew at every boot. On the
//!   pipelined row, whose commands cross cells, the cell holding more
//!   connections caps the node, so the draw would read as the build. Every
//!   leg therefore balances its connections before its warm-up, untimed:
//!   each asks `INFO server` for its `cell:`, and one whose cell already
//!   holds its share (the row's connections over the cells, the remainder
//!   one a cell from cell 0) is closed and made again, a bounded number of
//!   times; a leg that cannot balance fails. Each leg line prints its split,
//!   and a leg whose cells hold other than its row's connections, or on
//!   which any cell holds other than its share, is `VOID`.
//!   `--no-balance` keeps each connection where the kernel puts it: the
//!   placement's planted red, under which a skewed leg reads `VOID`.
//! - **Both sides of the load.** The generator's own CPU over each leg
//!   (`utime + stime` of this process from `/proc`, in cores, read from the
//!   end of the placement to the end of the window: the warm-up included,
//!   the fill and the placement not) is printed beside its throughput; a leg
//!   whose generator used more than half of the CPUs of its mask is not
//!   server capacity and voids the run.
//! - **Traceability.** The session lines name each build by path and by the
//!   sha256 of its bytes: the plain and fixture builds of one tree print the
//!   same `--version`.
//!
//! The first check that fails decides, in the order: the host (Linux, for
//! `/proc`), the arguments (the placement among them), the environment
//! (`env-check`, unless `--unsafe-env`, under which every verdict line says
//! "not citable"), the liveness, every leg run without an error reply, every
//! leg's split, the generator, the count floor, the spreads, then the
//! readings. A reading ends in two lines, `fork`'s and `shipped`'s, each
//! `FORK-COST-PASS:` or `FORK-COST-REJECT:`: exit 1 when either rejects,
//! else 0. Any other end is one line: `FORK-COST-LIVE:` (exit 0,
//! `--liveness-only`), `FORK-COST-VACUOUS:` (exit 1), or `FORK-COST-VOID:`,
//! `NO VERDICT:` or `WITHHELD:` (exit 2). Those three codes are its only
//! ones.

use std::num::NonZeroUsize;
use std::time::{Duration, Instant};

use crate::blobset::GENERATOR_CPU_BAR_PERCENT;
use crate::cli::Flags;
use crate::gaterun::{CLOCK_TICKS_PER_S, env_gate, read_proc, scrape_cells, spawn_infinityd};
use crate::load::split::{CellSplit, Placement, Split};
use crate::load::{LoadSpec, run_checked, split_line};
use crate::resp::{connect, request};

/// The verdict lines' token: `FORK-COST-PASS:`, `FORK-COST-VACUOUS:`.
const TOKEN: &str = "FORK-COST";
/// The resolution, in percent: a difference under it is read as none.
const RESOLUTION_PERCENT: f64 = 0.5;
/// A leg's count floor: with fewer replies, one reply is more than the
/// resolution. It bounds a leg's step; the resolution a row reads is its
/// threshold.
const COUNT_FLOOR_REPLIES: u64 = 200;
/// The spread budget of an arm's legs on a row, in percent of their median.
const SPREAD_BUDGET_PERCENT: f64 = 2.0;
/// The liveness counter: table commands a cell resolved (cell scope).
const LIVENESS_FIELD: &str = "table_commands_resolved_cell";
/// Printed beside it: table commands whose handler ran (cell scope).
const HANDLERS_FIELD: &str = "table_handlers_run_cell";
/// The control leg's command when `--control-command` names none.
const CONTROL_COMMAND_DEFAULT: &str = "INF.QL x";
/// The longest reply text a line quotes, in bytes.
const QUOTE_BYTES_MAX: usize = 120;
/// `infinityd`'s own default, passed explicitly: the placement checked is
/// the one the node boots.
const PIN_STRIDE_DEFAULT: usize = 2;
/// The claim placement's cell count: cells on 4 and 6 leave the generator
/// 0–3 and 8–23 on the dev box, where a third cell lands on 8, inside it.
const CELLS_DEFAULT: u16 = 2;
/// The fill's shape, `gate-run`'s RSS fill's, and its bound.
const FILL_CONNECTIONS: usize = 32;
const FILL_PIPELINE: usize = 64;
const FILL_BOUND: Duration = Duration::from_secs(120);
/// Every verdict line's marker under a failed `env-check`.
const NOT_CITABLE: &str = "not citable (env-check failed, --unsafe-env)";

const FLAGS: (&[&str], &[&str]) = (
    &["allow-dirty", "unsafe-env", "liveness-only", "no-balance"],
    &[
        "allow-dirty",
        "unsafe-env",
        "liveness-only",
        "no-balance",
        "base",
        "candidate",
        "plain",
        "cells",
        "pin-start",
        "pin-stride",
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
    Fixture,
    Plain,
}

const ARMS: [Arm; 3] = [Arm::Base, Arm::Fixture, Arm::Plain];

impl Arm {
    /// The base prints `BASE`: the side every reading is over.
    fn name(self) -> &'static str {
        match self {
            Arm::Base => "BASE",
            Arm::Fixture => "fixture",
            Arm::Plain => "plain",
        }
    }

    fn index(self) -> usize {
        match self {
            Arm::Base => 0,
            Arm::Fixture => 1,
            Arm::Plain => 2,
        }
    }
}

/// One row's legs in one replicate: the arms rotated by the replicate, then
/// mirrored, so each arm runs twice at the same mean position.
fn leg_order(replicate: usize) -> [Arm; 2 * ARMS.len()] {
    let mut order = [Arm::Base; 2 * ARMS.len()];
    for at in 0..ARMS.len() {
        let arm = ARMS[(replicate + at) % ARMS.len()];
        order[at] = arm;
        order[order.len() - 1 - at] = arm;
    }
    order
}

/// A verdict line's reading: a candidate over the base.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Comparison {
    Fork,
    Shipped,
}

const COMPARISONS: [Comparison; 2] = [Comparison::Fork, Comparison::Shipped];

impl Comparison {
    fn candidate(self) -> Arm {
        match self {
            Comparison::Fork => Arm::Fixture,
            Comparison::Shipped => Arm::Plain,
        }
    }

    fn name(self) -> &'static str {
        match self {
            Comparison::Fork => "fork",
            Comparison::Shipped => "shipped",
        }
    }

    fn heading(self) -> &'static str {
        match self {
            Comparison::Fork => "fork (fixture over BASE: a non-empty table's shape)",
            Comparison::Shipped => "shipped (plain over BASE: the node as it ships)",
        }
    }
}

struct Options {
    /// The fixture candidate: every run boots it.
    candidate: String,
    /// What a verdict reads beside it; `None` under `--liveness-only`.
    load: Option<LoadArms>,
    cells: u16,
    /// `--pin-start` and its stride.
    pin: Option<(usize, usize)>,
    replicates: usize,
    window: Option<Duration>,
    warmup: Duration,
    control: Vec<Vec<u8>>,
}

/// The base, the plain candidate, the cells' CPUs, apart from the
/// generator's, and how each leg places its connections over the cells.
struct LoadArms {
    base: String,
    plain: String,
    cell_cpus: Vec<usize>,
    split: CellSplit,
}

impl Options {
    fn binary<'a>(&'a self, load: &'a LoadArms, arm: Arm) -> &'a str {
        match arm {
            Arm::Base => &load.base,
            Arm::Fixture => &self.candidate,
            Arm::Plain => &load.plain,
        }
    }

    /// Each build the run boots, by arm.
    fn builds(&self) -> Vec<(Arm, &str)> {
        match &self.load {
            Some(load) => ARMS.iter().map(|&arm| (arm, self.binary(load, arm))).collect(),
            None => vec![(Arm::Fixture, &self.candidate)],
        }
    }

    fn server_extra(&self) -> Vec<String> {
        match self.pin {
            Some((start, stride)) => vec![
                "--pin-start".into(),
                start.to_string(),
                "--pin-stride".into(),
                stride.to_string(),
            ],
            None => Vec::new(),
        }
    }

    fn window(&self, row: &RowShape) -> Duration {
        self.window.unwrap_or(Duration::from_secs(row.window_s))
    }
}

/// Where a leg runs: its place in the run's order, from 0, its replicate, its
/// row and its arm. An arm runs twice a row a replicate, so the place alone
/// tells those two legs apart.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct LegAt {
    index: usize,
    replicate: usize,
    row: usize,
    arm: Arm,
}

impl LegAt {
    /// The leg's name on its line and in a verdict: `leg 7 r0 unpipelined
    /// fixture`.
    fn name(self) -> String {
        format!(
            "leg {} r{} {} {}",
            self.index,
            self.replicate,
            ROWS[self.row].name,
            self.arm.name()
        )
    }
}

/// One load leg's reading.
#[derive(Clone, Debug, PartialEq)]
struct Leg {
    at: LegAt,
    replies: u64,
    replies_per_s: f64,
    nil_replies: u64,
    generator_cores: f64,
    generator_cpus: usize,
    /// The leg's connections each cell held.
    split: Split,
}

impl Leg {
    fn generator_share_percent(&self) -> f64 {
        self.generator_cores * 100.0 / self.generator_cpus.max(1) as f64
    }
}

/// One verdict line of a reading.
#[derive(Clone, Debug, PartialEq)]
struct Reading {
    regressed: bool,
    why: String,
}

/// How a run ends: its lines and its exit code.
#[derive(Clone, Debug, PartialEq)]
enum Outcome {
    /// `--preflight` alone, on a host in scope.
    Admitted(String),
    /// `--liveness-only`, the lane reached.
    Live(String),
    /// `fork`'s line, then `shipped`'s.
    Read(Vec<Reading>),
    Vacuous(String),
    Void(String),
    NoVerdict(String),
    Withheld(String),
}

impl Outcome {
    fn lines(&self) -> Vec<String> {
        let one = match self {
            Outcome::Read(readings) => {
                return readings
                    .iter()
                    .map(|reading| {
                        let word = if reading.regressed { "REJECT" } else { "PASS" };
                        format!("{TOKEN}-{word}: {}", reading.why)
                    })
                    .collect();
            }
            Outcome::Admitted(why) => format!("fork-cost: {why}"),
            Outcome::Live(why) => format!("{TOKEN}-LIVE: {why}"),
            Outcome::Vacuous(why) => format!("{TOKEN}-VACUOUS: {why}"),
            Outcome::Void(why) => format!("{TOKEN}-VOID: {why}"),
            Outcome::NoVerdict(why) => format!("NO VERDICT: {why}"),
            Outcome::Withheld(why) => format!("WITHHELD: {why}"),
        };
        vec![one]
    }

    /// 0 admitted, live or within, 1 a regression or a dead lane, 2 no
    /// reading.
    fn exit_code(&self) -> u8 {
        match self {
            Outcome::Admitted(_) | Outcome::Live(_) => 0,
            Outcome::Read(readings) => u8::from(readings.iter().any(|reading| reading.regressed)),
            Outcome::Vacuous(_) => 1,
            Outcome::Void(_) | Outcome::NoVerdict(_) | Outcome::Withheld(_) => 2,
        }
    }

    /// Every verdict line carries the marker, not the session line alone.
    fn not_citable(self) -> Outcome {
        let mark = |why: String| format!("{why}; {NOT_CITABLE}");
        match self {
            Outcome::Live(why) => Outcome::Live(mark(why)),
            Outcome::Vacuous(why) => Outcome::Vacuous(mark(why)),
            Outcome::Void(why) => Outcome::Void(mark(why)),
            Outcome::Read(readings) => Outcome::Read(
                readings
                    .into_iter()
                    .map(|reading| Reading { why: mark(reading.why), ..reading })
                    .collect(),
            ),
            other @ (Outcome::Admitted(_) | Outcome::NoVerdict(_) | Outcome::Withheld(_)) => other,
        }
    }
}

/// The subcommand: prints its verdict lines and returns its exit code.
pub(crate) fn cmd_fork_cost(args: &[String]) -> u8 {
    let verdict = run(args);
    for line in verdict.lines() {
        println!("{line}");
    }
    verdict.exit_code()
}

fn run(args: &[String]) -> Outcome {
    if let Err(why) = preflight() {
        return Outcome::Withheld(why);
    }
    if args.iter().any(|arg| arg == "--preflight") {
        if args.len() == 1 {
            return Outcome::Admitted(
                "host admitted (Linux, /proc/self/stat and the affinity mask read)".into(),
            );
        }
        return Outcome::NoVerdict("--preflight runs alone".into());
    }
    let flags = match Flags::parse(args, FLAGS.0, FLAGS.1) {
        Ok(flags) => flags,
        Err(why) => return Outcome::NoVerdict(why),
    };
    let generator = match generator_affinity() {
        Ok(generator) => generator,
        Err(why) => return Outcome::Withheld(why),
    };
    let options = match parse(&flags, &generator, &thread_siblings) {
        Ok(options) => options,
        Err(why) => return Outcome::NoVerdict(why),
    };
    let env_ok = match env_gate(&flags) {
        Ok(env_ok) => env_ok,
        Err(why) => return Outcome::NoVerdict(why),
    };
    let outcome = measure(&options, &generator, env_ok);
    if env_ok { outcome } else { outcome.not_citable() }
}

/// The host: the generator's CPU and mask are read from `/proc`.
fn preflight() -> Result<(), String> {
    if !cfg!(target_os = "linux") {
        return Err("the generator's CPU is read from /proc: Linux only".into());
    }
    generator_cpu_ticks()?;
    generator_affinity().map(|_| ())
}

fn parse(flags: &Flags, generator: &[usize], siblings: Siblings<'_>) -> Result<Options, String> {
    let candidate = executable(flags, "candidate")?;
    let cells = flags.u16_or("cells", CELLS_DEFAULT)?;
    let replicates = flags.usize_or("replicates", 5)?;
    if cells == 0 || replicates == 0 {
        return Err("--cells and --replicates are at least 1".into());
    }
    if replicates.is_multiple_of(2) {
        return Err(format!(
            "--replicates {replicates} is even: a reading is each arm's median, and at an even \
             count a linear drift moves the arms' medians apart"
        ));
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
    let stride = flags.usize_or("pin-stride", PIN_STRIDE_DEFAULT)?;
    let pin = match flags.get("pin-start") {
        Some(_) => Some((flags.usize_or("pin-start", 0)?, stride)),
        None if flags.get("pin-stride").is_some() => {
            return Err("--pin-stride needs --pin-start".into());
        }
        None => None,
    };
    let load = if flags.bool("liveness-only") {
        if flags.bool("no-balance") {
            return Err("--no-balance places load legs; --liveness-only runs none".into());
        }
        None
    } else {
        Some(LoadArms {
            base: executable(flags, "base")?,
            plain: executable(flags, "plain")?,
            cell_cpus: placement(pin, cells, generator, siblings)?,
            split: cell_split(flags, cells)?,
        })
    };
    Ok(Options { candidate, load, cells, pin, replicates, window, warmup, control })
}

/// Each leg balances its connections over the cells, unless `--no-balance`
/// keeps the kernel's draw (the placement's planted red).
fn cell_split(flags: &Flags, cells: u16) -> Result<CellSplit, String> {
    let cells = NonZeroUsize::new(usize::from(cells)).ok_or("--cells is at least 1")?;
    let placement = if flags.bool("no-balance") { Placement::Observe } else { Placement::Balance };
    Ok(CellSplit { cells, placement })
}

/// A path that is a file with an execute bit.
fn executable(flags: &Flags, name: &str) -> Result<String, String> {
    use std::os::unix::fs::PermissionsExt as _;
    let path = flags.get(name).ok_or_else(|| format!("--{name} is required"))?;
    let runs = std::fs::metadata(path)
        .is_ok_and(|meta| meta.is_file() && meta.permissions().mode() & 0o111 != 0);
    if runs { Ok(path.to_string()) } else { Err(format!("--{name} {path} is not an executable")) }
}

/// A CPU's hyperthread siblings, itself among them: the host's topology, or a
/// test's.
type Siblings<'a> = &'a dyn Fn(usize) -> Result<Vec<usize>, String>;

/// The cells' CPUs for a verdict: pinned, and each outside the generator's
/// mask with every hyperthread sibling of its core, so the generator's bar
/// reads the generator alone.
fn placement(
    pin: Option<(usize, usize)>,
    cells: u16,
    generator: &[usize],
    siblings: Siblings<'_>,
) -> Result<Vec<usize>, String> {
    let Some((start, stride)) = pin else {
        return Err("a verdict needs --pin-start: an unpinned node inherits the generator's \
                    affinity and runs its cells on the generator's CPUs"
            .into());
    };
    if stride == 0 {
        return Err("--pin-stride is at least 1".into());
    }
    let cpus = (0..usize::from(cells))
        .map(|cell| cell.checked_mul(stride).and_then(|offset| start.checked_add(offset)))
        .collect::<Option<Vec<usize>>>()
        .ok_or("--pin-start/--pin-stride cell CPU overflow")?;
    if let Some(cpu) = cpus.iter().find(|cpu| generator.contains(cpu)) {
        return Err(format!(
            "cell CPU {cpu} (cells on {}) is inside the generator's affinity mask ({}): the \
             node and the generator would share CPUs",
            cpu_list(&cpus),
            cpu_list(generator)
        ));
    }
    for &cpu in &cpus {
        let core = siblings(cpu)?;
        if let Some(shared) = core.iter().find(|sibling| generator.contains(sibling)) {
            return Err(format!(
                "cell CPU {cpu}'s hyperthread sibling {shared} (its core: {}) is inside the \
                 generator's affinity mask ({}): the node and the generator would share a \
                 physical core",
                cpu_list(&core),
                cpu_list(generator)
            ));
        }
    }
    Ok(cpus)
}

/// The CPUs sharing `cpu`'s physical core, itself among them, as the kernel
/// lists them.
fn thread_siblings(cpu: usize) -> Result<Vec<usize>, String> {
    let path = format!("/sys/devices/system/cpu/cpu{cpu}/topology/thread_siblings_list");
    let list = std::fs::read_to_string(&path)
        .map_err(|e| format!("cell CPU {cpu}'s core is unread: {path}: {e}"))?;
    parse_cpu_list(list.trim())
}

/// The CPUs this process may run on, which its load threads inherit.
fn generator_affinity() -> Result<Vec<usize>, String> {
    let status = std::fs::read_to_string("/proc/self/status")
        .map_err(|e| format!("the generator's /proc/self/status: {e}"))?;
    let list = status
        .lines()
        .find_map(|line| line.strip_prefix("Cpus_allowed_list:"))
        .ok_or("the generator's /proc/self/status names no Cpus_allowed_list")?;
    parse_cpu_list(list.trim())
}

/// A kernel CPU list, `0-3,8,10-11`.
fn parse_cpu_list(list: &str) -> Result<Vec<usize>, String> {
    let number = |text: &str| {
        text.trim().parse::<usize>().map_err(|e| format!("the CPU list `{list}`: {e}"))
    };
    let mut cpus = Vec::new();
    for part in list.split(',') {
        let (low, high) = part.split_once('-').unwrap_or((part, part));
        let (low, high) = (number(low)?, number(high)?);
        if low > high {
            return Err(format!("the CPU list `{list}`: {low} over {high}"));
        }
        cpus.extend(low..=high);
    }
    Ok(cpus)
}

/// CPUs as a kernel list, runs of three or more as ranges.
fn cpu_list(cpus: &[usize]) -> String {
    let mut parts: Vec<String> = Vec::new();
    let mut at = 0;
    while at < cpus.len() {
        let mut end = at;
        while end + 1 < cpus.len() && cpus[end + 1] == cpus[end] + 1 {
            end += 1;
        }
        if end >= at + 2 {
            parts.push(format!("{}-{}", cpus[at], cpus[end]));
        } else {
            parts.extend(cpus[at..=end].iter().map(usize::to_string));
        }
        at = end + 1;
    }
    parts.join(",")
}

/// The session's head: each build by path and sha256, the placement and
/// the shapes. A build whose bytes cannot be hashed is no verdict.
fn session_lines(
    options: &Options,
    generator: &[usize],
    env_ok: bool,
) -> Result<Vec<String>, String> {
    let mut lines = Vec::new();
    for (arm, path) in options.builds() {
        lines.push(format!("fork-cost: {} {path} sha256 {}", arm.name(), sha256(path)?));
    }
    let cells = match (&options.load, options.pin) {
        (Some(load), Some((start, stride))) => {
            format!("on CPUs {} (pin-start {start}, stride {stride})", cpu_list(&load.cell_cpus))
        }
        (None, Some((start, stride))) => format!("pinned (pin-start {start}, stride {stride})"),
        (_, None) => "unpinned".into(),
    };
    lines.push(format!(
        "fork-cost: {} cells {cells}, generator mask {} ({} CPUs), env-check {}",
        options.cells,
        cpu_list(generator),
        generator.len(),
        if env_ok { "passed" } else { "FAILED (--unsafe-env): not citable" }
    ));
    if let Some(load) = &options.load {
        let windows: Vec<String> = ROWS
            .iter()
            .map(|row| format!("{} {} s", row.name, options.window(row).as_secs()))
            .collect();
        lines.push(format!(
            "fork-cost: {} replicates, each leg on a fresh node filled with {} keys (untimed), \
             warm-up {} s, windows {}",
            options.replicates,
            LoadSpec::default().keys,
            options.warmup.as_secs(),
            windows.join(", ")
        ));
        lines.push(placement_line(load.split.placement).into());
    }
    Ok(lines)
}

/// The session's line on how each leg places its connections.
fn placement_line(placement: Placement) -> &'static str {
    match placement {
        Placement::Balance => {
            "fork-cost: each leg's connections balanced over the cells, untimed; a leg on which a \
             cell holds other than its share is VOID"
        }
        Placement::Observe => {
            "fork-cost: each leg's connections where the kernel puts them (--no-balance, the \
             placement's planted red): a leg on which a cell holds other than its share is VOID"
        }
    }
}

/// The sha256 of a build's bytes, by `sha256sum`.
fn sha256(path: &str) -> Result<String, String> {
    let out = std::process::Command::new("sha256sum")
        .arg(path)
        .output()
        .map_err(|e| format!("sha256sum {path}: {e}"))?;
    if !out.status.success() {
        return Err(format!("sha256sum {path}: {}", out.status));
    }
    sha256_digest(&String::from_utf8_lossy(&out.stdout))
        .ok_or_else(|| format!("sha256sum {path} printed no digest"))
}

/// The digest `sha256sum` prints first: 64 hex digits.
fn sha256_digest(printed: &str) -> Option<String> {
    let digest = printed.split_whitespace().next()?;
    let hex = digest.len() == 64 && digest.bytes().all(|byte| byte.is_ascii_hexdigit());
    hex.then(|| digest.to_string())
}

fn measure(options: &Options, generator: &[usize], env_ok: bool) -> Outcome {
    match session_lines(options, generator, env_ok) {
        Ok(lines) => lines.iter().for_each(|line| println!("{line}")),
        Err(why) => return Outcome::NoVerdict(why),
    }
    let live = match control_leg(options) {
        Ok(live) => live,
        Err(verdict) => return verdict,
    };
    let Some(load) = &options.load else {
        return Outcome::Live(live);
    };
    println!("liveness: LIVE: {live}");
    match run_legs(options, load, generator.len()) {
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

// ---- The liveness leg -------------------------------------------------------

/// Boots the fixture candidate, sends the control command once, and reads
/// the sum of every cell's liveness counter before and after it.
fn control_leg(options: &Options) -> Result<String, Outcome> {
    let leg_failed = |why: String| Outcome::NoVerdict(format!("the control leg failed: {why}"));
    let extra = options.server_extra();
    let extra: Vec<&str> = extra.iter().map(String::as_str).collect();
    let server = spawn_infinityd(&options.candidate, options.cells, &extra).map_err(leg_failed)?;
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
/// control command. Its `Ok` is the `LIVE` line's text.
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
            "a cell of the fixture candidate prints no {LIVENESS_FIELD}, so no table lane is \
             read (`{command}` answered {quoted})"
        )));
    };
    let resolved = resolved_after.saturating_sub(resolved_before);
    if resolved == 0 {
        return Err(Outcome::Vacuous(format!(
            "{LIVENESS_FIELD} summed over the fixture candidate's cells read {resolved_before} \
             before and {resolved_after} after one `{command}` (answered {quoted}): no command \
             reached the table lane, so no load leg ran"
        )));
    }
    let handlers = match (before.handlers, after.handlers) {
        (Some(was), Some(now)) => now.saturating_sub(was).to_string(),
        (None, _) | (_, None) => "absent".into(),
    };
    Ok(format!(
        "one `{command}` raised {LIVENESS_FIELD} by {resolved} over the fixture candidate's \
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

fn run_legs(options: &Options, load: &LoadArms, generator_cpus: usize) -> Result<Vec<Leg>, String> {
    let mut legs = Vec::new();
    for replicate in 0..options.replicates {
        for row in 0..ROWS.len() {
            for arm in leg_order(replicate) {
                let at = LegAt { index: legs.len(), replicate, row, arm };
                let leg = run_leg(options, load, at, generator_cpus)?;
                println!("{}", leg_line(&leg));
                legs.push(leg);
            }
        }
    }
    Ok(legs)
}

fn run_leg(
    options: &Options,
    load: &LoadArms,
    at: LegAt,
    generator_cpus: usize,
) -> Result<Leg, String> {
    let label = at.name();
    let extra = options.server_extra();
    let extra: Vec<&str> = extra.iter().map(String::as_str).collect();
    let server = spawn_infinityd(options.binary(load, at.arm), options.cells, &extra)
        .map_err(|why| format!("{label}: {why}"))?;
    fill(server.port).map_err(|why| format!("{label}: {why}"))?;
    let spec = leg_spec(options, load, at.row, server.port);
    // Placed before the generator's CPU and clock are read: its bar covers
    // the warm-up and the window, not the connects the placement made.
    let connections = spec.connections().map_err(|why| format!("{label}: {why}"))?;
    let ticks_before = generator_cpu_ticks().map_err(|why| format!("{label}: {why}"))?;
    let started = Instant::now();
    let report = connections.run_checked().map_err(|why| format!("{label}: {why}"))?;
    let elapsed_s = started.elapsed().as_secs_f64();
    let ticks_after = generator_cpu_ticks().map_err(|why| format!("{label}: {why}"))?;
    drop(server);
    let ticks = ticks_after.saturating_sub(ticks_before);
    let split = report.split.ok_or_else(|| format!("{label}: the load read no split"))?;
    Ok(Leg {
        at,
        replies: report.ops,
        replies_per_s: report.ops_per_sec,
        nil_replies: report.nils,
        generator_cores: ticks as f64 / CLOCK_TICKS_PER_S as f64 / elapsed_s.max(f64::EPSILON),
        generator_cpus,
        split,
    })
}

/// One leg's load: its row's shape on the node at `port`, its connections
/// placed over the cells as the run's arguments say. Pure, so the placement
/// each leg asks for is tested without a node.
fn leg_spec(options: &Options, load: &LoadArms, row: usize, port: u16) -> LoadSpec {
    let shape = &ROWS[row];
    LoadSpec {
        port,
        conns: shape.connections,
        pipeline: shape.pipeline,
        duration: options.window(shape),
        warmup: options.warmup,
        cell_split: Some(load.split),
        ..LoadSpec::default()
    }
}

/// Every key the rows' mix reads, `SET` once before the leg's warm-up.
fn fill(port: u16) -> Result<(), String> {
    let keys = LoadSpec::default().keys;
    let spec = LoadSpec {
        port,
        conns: FILL_CONNECTIONS,
        pipeline: FILL_PIPELINE,
        fill: Some(keys),
        duration: FILL_BOUND,
        ..LoadSpec::default()
    };
    let report = run_checked(&spec).map_err(|why| format!("the fill: {why}"))?;
    if report.ops < keys {
        return Err(format!(
            "the fill wrote {} of {keys} keys within {} s",
            report.ops,
            FILL_BOUND.as_secs()
        ));
    }
    Ok(())
}

fn leg_line(leg: &Leg) -> String {
    format!(
        "{}: {:.0} replies/s ({} replies, {} nil), generator {:.2} of {} CPUs, split {}",
        leg.at.name(),
        leg.replies_per_s,
        leg.replies,
        leg.nil_replies,
        leg.generator_cores,
        leg.generator_cpus,
        split_line(&leg.split)
    )
}

/// This process's `utime + stime`, in clock ticks: the generator's side.
fn generator_cpu_ticks() -> Result<u64, String> {
    read_proc(std::process::id(), None)
        .map(|sample| sample.cpu_ticks())
        .map_err(|e| format!("the generator's /proc/self/stat: {e}"))
}

// ---- The judgement ----------------------------------------------------------

/// One arm's legs on one row.
#[derive(Clone, Copy, Debug, PartialEq)]
struct ArmSummary {
    legs: usize,
    median: f64,
    spread_percent: f64,
}

/// One row's three arms and its two readings.
#[derive(Clone, Copy, Debug, PartialEq)]
struct RowSummary {
    row: usize,
    arms: [ArmSummary; 3],
}

impl RowSummary {
    fn arm(&self, arm: Arm) -> ArmSummary {
        self.arms[arm.index()]
    }

    /// The candidate's median over the base's, signed, in percent.
    fn reading_percent(&self, comparison: Comparison) -> f64 {
        let base = self.arm(Arm::Base).median;
        (self.arm(comparison.candidate()).median - base) * 100.0 / base
    }

    /// The least difference that counts: beyond both compared arms'
    /// spreads and the resolution.
    fn threshold_percent(&self, comparison: Comparison) -> f64 {
        RESOLUTION_PERCENT
            .max(self.arm(Arm::Base).spread_percent)
            .max(self.arm(comparison.candidate()).spread_percent)
    }

    fn regressed(&self, comparison: Comparison) -> bool {
        -self.reading_percent(comparison) > self.threshold_percent(comparison)
    }

    fn line(&self) -> String {
        let arms: Vec<String> = ARMS
            .iter()
            .map(|&arm| {
                let side = self.arm(arm);
                format!(
                    "{} {:.0} replies/s (spread {:.2} %, {} legs)",
                    arm.name(),
                    side.median,
                    side.spread_percent,
                    side.legs
                )
            })
            .collect();
        let readings: Vec<String> = COMPARISONS
            .iter()
            .map(|&comparison| {
                format!(
                    "{} {:+.2} % (threshold {:.2} %)",
                    comparison.name(),
                    self.reading_percent(comparison),
                    self.threshold_percent(comparison)
                )
            })
            .collect();
        format!("row {}: {}: {}", ROWS[self.row].name, arms.join(", "), readings.join(", "))
    }
}

/// Each row with legs on every arm.
fn summarize(legs: &[Leg]) -> Vec<RowSummary> {
    (0..ROWS.len())
        .filter_map(|row| {
            let arms = [
                arm_summary(legs, row, Arm::Base)?,
                arm_summary(legs, row, Arm::Fixture)?,
                arm_summary(legs, row, Arm::Plain)?,
            ];
            Some(RowSummary { row, arms })
        })
        .collect()
}

fn arm_summary(legs: &[Leg], row: usize, arm: Arm) -> Option<ArmSummary> {
    let mut rates: Vec<f64> = legs
        .iter()
        .filter(|leg| leg.at.row == row && leg.at.arm == arm)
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

/// The verdict on the legs, in the order: the splits, the generator, the
/// count floor, the spreads, the readings. A row missing an arm is no
/// reading.
fn judge(legs: &[Leg], summaries: &[RowSummary]) -> Outcome {
    if summaries.len() != ROWS.len() {
        return Outcome::NoVerdict("a row has no leg on one of its arms".into());
    }
    if let Some(void) = legs.iter().find_map(split_void) {
        return void;
    }
    if let Some(leg) =
        legs.iter().find(|leg| leg.generator_share_percent() > GENERATOR_CPU_BAR_PERCENT)
    {
        return Outcome::Void(format!(
            "{}: the generator used {:.2} of its {} CPUs ({:.0} %), over the {:.0} % bar: not \
             server capacity",
            leg.at.name(),
            leg.generator_cores,
            leg.generator_cpus,
            leg.generator_share_percent(),
            GENERATOR_CPU_BAR_PERCENT
        ));
    }
    if let Some(leg) = legs.iter().find(|leg| leg.replies < COUNT_FLOOR_REPLIES) {
        return Outcome::Void(format!(
            "{}: {} replies, under the count floor of {COUNT_FLOOR_REPLIES} (one reply would \
             be over the {RESOLUTION_PERCENT} % resolution)",
            leg.at.name(),
            leg.replies
        ));
    }
    if let Some(void) = summaries.iter().find_map(spread_void) {
        return void;
    }
    Outcome::Read(COMPARISONS.iter().map(|&comparison| reading(summaries, comparison)).collect())
}

/// A leg's split against its row: the cells hold the row's connections, and
/// each cell its share of them. A leg that ran fewer or more connections ran
/// another load than its row's, however evenly the cells hold them.
fn split_void(leg: &Leg) -> Option<Outcome> {
    let (held, asked) = (leg.split.conns(), ROWS[leg.at.row].connections);
    let why = if held == asked {
        let uneven = leg.split.uneven()?;
        format!(
            "its connections split {} over the cells, {uneven}: the placement, not the build, \
             decides a leg whose commands cross cells",
            leg.split
        )
    } else {
        format!(
            "its cells hold {held} connections ({}), its row asks {asked}: the leg ran another \
             load than its row's",
            leg.split
        )
    };
    Some(Outcome::Void(format!("{}: {why}", leg.at.name())))
}

fn spread_void(summary: &RowSummary) -> Option<Outcome> {
    let (arm, spread) = ARMS
        .iter()
        .map(|&arm| (arm, summary.arm(arm).spread_percent))
        .find(|(_, spread)| *spread > SPREAD_BUDGET_PERCENT)?;
    Some(Outcome::Void(format!(
        "row {}: the {} arm's A/A spread {spread:.2} % is over the {SPREAD_BUDGET_PERCENT:.0} % \
         budget: the instrument is the finding",
        ROWS[summary.row].name,
        arm.name()
    )))
}

/// One comparison's line: every row's reading against its threshold.
fn reading(summaries: &[RowSummary], comparison: Comparison) -> Reading {
    let candidate = comparison.candidate();
    let rows: Vec<String> = summaries
        .iter()
        .map(|summary| {
            let (reading, threshold) =
                (summary.reading_percent(comparison), summary.threshold_percent(comparison));
            let judged = if summary.regressed(comparison) {
                format!(
                    "a regression beyond {threshold:.2} % (spreads BASE {:.2} %, {} {:.2} %; \
                     resolution {RESOLUTION_PERCENT} %)",
                    summary.arm(Arm::Base).spread_percent,
                    candidate.name(),
                    summary.arm(candidate).spread_percent
                )
            } else {
                format!("no regression beyond {threshold:.2} %")
            };
            let faster = if reading > threshold { ", faster: a finding to explain" } else { "" };
            format!("{} {reading:+.2} %, {judged}{faster}", ROWS[summary.row].name)
        })
        .collect();
    Reading {
        regressed: summaries.iter().any(|summary| summary.regressed(comparison)),
        why: format!("{}: {}", comparison.heading(), rows.join("; ")),
    }
}

#[cfg(test)]
#[path = "forkcost_tests.rs"]
mod forkcost_tests;
