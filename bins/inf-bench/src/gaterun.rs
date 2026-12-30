//! `inf-bench gate-run m0` (M0-S18/S19): one command produces the whole M0
//! evidence package — env-check refusal, server orchestration, interleaved
//! A/B replicates, windowed tripwire scrapes, memory attribution, and the
//! per-gate PASS/FAIL report against `docs/milestones/m0-gates.toml`.
//!
//! Tier honesty (L10): gates marked `tier = "linux-reference-box"` get a
//! verdict prefix `DEV-TIER` unless `--reference-box` asserts the run is on
//! the reference box — measured numbers are always reported, but only
//! reference-box runs can bind the milestone verdict.

use std::collections::BTreeMap;
use std::marker::PhantomData;
use std::net::TcpStream;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use crate::cli::Flags;
use crate::contention::{self, MeasuredNode, PIN_STRIDE};
use crate::envcheck;
use crate::gates::{self, Reader};
use crate::load::{LoadSpec, render, run_checked as run_load};
use crate::node::{NodeFile, RunNodes};
use crate::resp::{connect, parse_info, request};

pub(crate) mod loop_scrape;
pub(crate) mod proc;
pub(crate) mod saturation;
pub(crate) mod serving;

pub(crate) use proc::{CLOCK_TICKS_PER_S, PeakRssSampler, ProcReadError, ProcSample, read_proc};

/// A server the harness runs, killed and reaped on drop. Its command is
/// [`ServerCommand`]'s, so the kernel kills it when the thread that spawned it
/// ends, unwound or not; not `Send`, so no guard leaves that thread.
pub(crate) struct ServerGuard {
    child: Child,
    pub port: u16,
    thread: PhantomData<*const ()>,
}

/// The one command that starts a server a [`ServerGuard`] holds (ADR-0240 D4).
///
/// On Linux it runs `setpriv --pdeathsig KILL -- <bin>`, which execs the
/// server in its own pid: a harness killed outright runs no drop, and the
/// signal ends its server. A harness that dies before `setpriv` reaches its
/// `prctl` sends none: under a millisecond after the spawn returns on a quiet
/// box, longer on a busy one. macOS has no parent-death signal: there the
/// server runs as named, and a harness killed outright leaves it running.
struct ServerCommand {
    command: Command,
    bin: String,
}

impl ServerCommand {
    /// Refuses, naming it, a `setpriv` that is missing or knows no
    /// `--pdeathsig`: no server starts without the signal.
    fn new(bin: &str) -> Result<ServerCommand, String> {
        let bin = bin.to_owned();
        if !cfg!(target_os = "linux") {
            return Ok(ServerCommand { command: Command::new(&bin), bin });
        }
        const SETPRIV: [&str; 3] = ["--pdeathsig", "KILL", "--"];
        let probe = Command::new("setpriv").args(SETPRIV).arg("true").output();
        let probed = probe.map_err(|e| format!("setpriv (util-linux) ends a server: {e}"))?;
        if !probed.status.success() {
            let said = String::from_utf8_lossy(&probed.stderr).trim().to_owned();
            return Err(format!("setpriv (util-linux) refuses --pdeathsig KILL: {said}"));
        }
        let mut command = Command::new("setpriv");
        command.args(SETPRIV).arg(&bin);
        Ok(ServerCommand { command, bin })
    }

    fn args(&mut self, args: &[&str]) -> &mut ServerCommand {
        self.command.args(args);
        self
    }

    fn stdout(&mut self, stdout: Stdio) -> &mut ServerCommand {
        self.command.stdout(stdout);
        self
    }

    fn stderr(&mut self, stderr: Stdio) -> &mut ServerCommand {
        self.command.stderr(stderr);
        self
    }

    /// Starts the server, which will serve on `port`.
    fn spawn(&mut self, port: u16) -> Result<ServerGuard, String> {
        let child = self.command.spawn().map_err(|e| format!("spawn {}: {e}", self.bin))?;
        Ok(ServerGuard { child, port, thread: PhantomData })
    }
}

impl ServerGuard {
    /// Non-blocking liveness probe: `Some(status)` once the server process
    /// has exited. A fail-stopped infinityd (M2.5-S01: `cell N failed: …`)
    /// can die *after* its reuseport listener accepted the readiness
    /// probe — callers polling for ready must distinguish that corpse from
    /// a stall instead of burning their timeout on it.
    pub(crate) fn try_exited(&mut self) -> Option<std::process::ExitStatus> {
        self.child.try_wait().ok().flatten()
    }
}

impl Drop for ServerGuard {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl ServerGuard {
    /// Server pid for out-of-band samplers (M2-S12 RSS tracking).
    pub(crate) fn pid(&self) -> u32 {
        self.child.id()
    }

    /// One `/proc` read of the server. The guard holds the child unreaped
    /// until it drops, so its pid cannot name another process: a server
    /// that exited reads `ProcReadError::Exited`, never a zero.
    pub(crate) fn proc_sample(&self) -> Result<ProcSample, ProcReadError> {
        read_proc(self.child.id(), None)
    }

    /// `SIGTERM`, then exit 0 within `deadline`: the stop drained and
    /// wrote its stop checkpoint (ADR-0124 D2/D3), so the data directory is
    /// warm. Any other end is a [`StopError`], and the guard's drop kills
    /// and reaps the child. `deadline` is [`GRACEFUL_STOP_DEADLINE_S`]
    /// outside tests.
    pub(crate) fn stop_graceful(mut self, deadline: Duration) -> Result<CleanStop, StopError> {
        let pid = self.child.id().to_string();
        let signal = Command::new("kill")
            .args(["-TERM", &pid])
            .status()
            .map_err(|e| StopError::Signal(format!("kill -TERM {pid}: {e}")))?;
        if !signal.success() {
            return Err(StopError::Signal(format!("kill -TERM {pid}: {signal}")));
        }
        let give_up = Instant::now() + deadline;
        loop {
            match self.child.try_wait() {
                Ok(Some(status)) if status.success() => return Ok(CleanStop(())),
                Ok(Some(status)) => return Err(StopError::Exit(status)),
                Ok(None) => {}
                Err(e) => return Err(StopError::Signal(format!("wait {pid}: {e}"))),
            }
            if Instant::now() >= give_up {
                return Err(StopError::Deadline(deadline));
            }
            std::thread::sleep(Duration::from_millis(GRACEFUL_STOP_POLL_MS));
        }
    }
}

/// The longest wait for a graceful stop, in seconds: infinityd's
/// `--shutdown-timeout-ms` default (10 s of drain) plus 5 s for the stop
/// checkpoint and the exit. Crossing: `StopError::Deadline`; the guard's
/// drop kills the child and the caller discards the directory.
pub(crate) const GRACEFUL_STOP_DEADLINE_S: u64 = 15;

/// The poll period while waiting for the stopped child. Fixed.
const GRACEFUL_STOP_POLL_MS: u64 = 10;

/// Proof that a server exited 0 after `SIGTERM`. Only
/// [`ServerGuard::stop_graceful`] builds it.
#[derive(Debug)]
pub(crate) struct CleanStop(());

/// Why a graceful stop did not end in exit 0.
#[derive(Debug)]
pub(crate) enum StopError {
    /// The signal could not be sent, or the child could not be waited.
    Signal(String),
    /// The server exited, but not 0 (a drain timeout exits 1).
    Exit(std::process::ExitStatus),
    /// The server outlived the stop deadline.
    Deadline(Duration),
}

impl std::fmt::Display for StopError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            StopError::Signal(why) => write!(f, "stop signal failed: {why}"),
            StopError::Exit(status) => write!(f, "stopped with {status}, not exit 0"),
            StopError::Deadline(deadline) => {
                write!(f, "still running {} ms after SIGTERM", deadline.as_millis())
            }
        }
    }
}

fn free_port() -> u16 {
    std::net::TcpListener::bind("127.0.0.1:0")
        .expect("probe bind")
        .local_addr()
        .expect("addr")
        .port()
}

/// How long a started server may take to listen: a hang bound, past a boot
/// that probes its device (ADR-0091 D1: about 10 s on the reference device,
/// bounded by `--probe-seconds` × nine rows) and past one behind a disk that
/// another run holds. A server that exits is seen at its exit, not here.
const READY_WITHIN: Duration = Duration::from_secs(180);

/// The poll period of that wait: a slow boot keeps the core a spin would take.
const READY_POLL: Duration = Duration::from_millis(1);

/// Polls the child beside its port: a server that exits (a binary that is not
/// there, an `infinityd` that fail-stops at boot, M2.5-S01) is named in
/// milliseconds, not at the end of the bound as one that "never came up".
fn wait_ready(guard: &mut ServerGuard, started: Instant) -> Result<(), String> {
    let port = guard.port;
    loop {
        if TcpStream::connect(("127.0.0.1", port)).is_ok() {
            return Ok(());
        }
        if let Some(status) = guard.child.try_wait().map_err(|e| e.to_string())? {
            return Err(format!("server on {port} exited before ready ({status})"));
        }
        if started.elapsed() >= READY_WITHIN {
            return Err(format!("server on {port} never came up"));
        }
        std::thread::sleep(READY_POLL);
    }
}

/// Spawns infinityd and waits for its port to accept (the orchestration
/// readiness most rows use; the empty-node rows time the first `+PONG`
/// instead, through [`launch_infinityd`] and [`serving::wait_pong`]). An
/// accept is not serving: a row whose first command writes starts through
/// [`spawn_serving`], or its first command rides each `-LOADING` it meets,
/// or it waits for `loading:0`; a review rule until a lint holds it.
pub(crate) fn spawn_infinityd(
    bin: &NodeFile,
    cells: u16,
    extra: &[&str],
) -> Result<ServerGuard, String> {
    let (mut guard, started) = launch_infinityd(bin, cells, extra)?;
    wait_ready(&mut guard, started)
        .map_err(|why| format!("{why} (stderr: infinityd-{}.stderr)", guard.port))?;
    Ok(guard)
}

/// Spawns infinityd on a fresh data directory and waits until it serves
/// ([`serve`]): the start of a row whose first command writes. An accept
/// proves nothing: the listener binds before recovery, and until every cell
/// serves each command without the loading flag answers `-LOADING`.
pub(crate) fn spawn_serving(
    bin: &NodeFile,
    cells: u16,
    extra: &[&str],
) -> Result<ServerGuard, String> {
    let (mut guard, spawned_at) = launch_infinityd(bin, cells, extra)?;
    serve(&mut guard, spawned_at)?;
    Ok(guard)
}

/// Waits from `spawned_at` until `guard`'s node serves: its first `+PONG`,
/// each `-LOADING` before it ridden out, then `DBSIZE` `:0`, within
/// [`serving::EMPTY_BOOT_DEADLINE_S`]; the node's exit ends the wait.
pub(crate) fn serve(
    guard: &mut ServerGuard,
    spawned_at: Instant,
) -> Result<serving::Serving, String> {
    let port = guard.port;
    let deadline = Duration::from_secs(serving::EMPTY_BOOT_DEADLINE_S);
    serving::wait_pong(port, spawned_at, deadline, || guard.try_exited())
        .map_err(|e| format!("boot on port {port}: {e}"))
}

/// A node's whole command line: a campaign's own arguments, `extra`, after
/// what the harness says where they do not.
fn node_args(port: u16, cells: u16, extra: &[&str]) -> Vec<String> {
    let mut args = vec!["--port".into(), port.to_string(), "--cells".into(), cells.to_string()];
    // M4.5-S42 (ADR-0091 D4): a harness spawn never probes silently — arms
    // are explicit (`copy_probe_file`, `--barrier-class`, `--model-absent`);
    // a campaign measuring the shipped first boot forwards `--device-probe
    // auto` itself.
    if !extra.contains(&"--device-probe") {
        args.extend(["--device-probe".to_owned(), "off".to_owned()]);
    }
    if extra.contains(&"--pin-start") && !extra.contains(&"--pin-stride") {
        args.extend(["--pin-stride".to_owned(), PIN_STRIDE.to_string()]);
    }
    args.extend(extra.iter().map(|&arg| arg.to_owned()));
    args
}

/// Spawns infinityd without waiting for it: the guard and the spawn
/// instant, from which a caller times its own readiness.
pub(crate) fn launch_infinityd(
    bin: &NodeFile,
    cells: u16,
    extra: &[&str],
) -> Result<(ServerGuard, Instant), String> {
    let path = bin.to_start()?;
    let port = free_port();
    let mut cmd = ServerCommand::new(path)?;
    let args = node_args(port, cells, extra);
    cmd.args(&args.iter().map(String::as_str).collect::<Vec<_>>()).stdout(Stdio::null());
    // S22 watch item ("server closed connection under load", stderr was
    // nulled in every sighting): INF_GATERUN_STDERR_DIR=<dir> captures
    // each spawned server's stderr as <dir>/infinityd-<port>.stderr.
    match std::env::var("INF_GATERUN_STDERR_DIR") {
        Ok(dir) => {
            let path = format!("{dir}/infinityd-{port}.stderr");
            let file = std::fs::File::create(&path).map_err(|e| format!("{path}: {e}"))?;
            cmd.stderr(Stdio::from(file));
        }
        Err(_) => {
            cmd.stderr(Stdio::null());
        }
    }
    let started = Instant::now();
    Ok((cmd.spawn(port)?, started))
}

/// Comparator spawn (ADR-0006 shape): thread count matched to our cell
/// count, persistence off, version recorded by the caller.
pub(crate) fn spawn_dragonfly(bin: &str, cells: u16) -> Result<ServerGuard, String> {
    let port = free_port();
    let mut guard = ServerCommand::new(bin)?
        .args(&[
            &format!("--port={port}"),
            &format!("--proactor_threads={cells}"),
            "--dbfilename=",
            "--logtostderr",
        ])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn(port)?;
    wait_ready(&mut guard, Instant::now())?;
    Ok(guard)
}

pub(crate) fn dragonfly_version(bin: &str) -> String {
    std::process::Command::new(bin)
        .arg("--version")
        .output()
        .ok()
        .and_then(|out| String::from_utf8(out.stdout).ok())
        .map_or_else(
            || format!("{bin} (version unknown)"),
            |v| v.lines().next().unwrap_or("").to_string(),
        )
}

pub(crate) fn spawn_redis(bin: &str) -> Result<ServerGuard, String> {
    let port = free_port();
    let mut guard = ServerCommand::new(bin)?
        .args(&["--port", &port.to_string(), "--save", "", "--appendonly", "no"])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn(port)?;
    wait_ready(&mut guard, Instant::now())?;
    Ok(guard)
}

/// Scrape every cell's INFO (REUSEPORT spreads connections; retry until all
/// distinct cells answered or attempts run out).
pub(crate) fn scrape_cells(port: u16, cells: u16) -> Result<Vec<BTreeMap<String, String>>, String> {
    let mut seen: BTreeMap<u16, BTreeMap<String, String>> = BTreeMap::new();
    for _ in 0..512 {
        let mut stream = connect("127.0.0.1", port)?;
        let info = parse_info(&request(&mut stream, &[b"INFO"])?);
        let cell: u16 = info.get("cell").and_then(|v| v.parse().ok()).unwrap_or(0);
        seen.insert(cell, info);
        if seen.len() == usize::from(cells) {
            break;
        }
    }
    if seen.len() != usize::from(cells) {
        return Err(format!("scraped {}/{} cells (REUSEPORT spread)", seen.len(), cells));
    }
    Ok(seen.into_values().collect())
}

pub(crate) fn sum_field(infos: &[BTreeMap<String, String>], field: &str) -> u64 {
    infos.iter().filter_map(|i| i.get(field)).filter_map(|v| v.parse::<u64>().ok()).sum()
}

/// `sum(domains)` of the cells' INFO: each row of
/// [`ATTRIBUTION_DOMAINS`](inf_foundation::tripwire::ATTRIBUTION_DOMAINS)
/// once, a cell's summed over the cells and the node's read once.
pub(crate) fn attributed_bytes(infos: &[BTreeMap<String, String>]) -> u64 {
    use inf_foundation::tripwire::{ATTRIBUTION_DOMAINS, Population};
    ATTRIBUTION_DOMAINS
        .iter()
        .map(|&(field, population)| match population {
            Population::CellSum => sum_field(infos, field),
            Population::NodeOnce => max_field(infos, field),
        })
        .sum()
}

pub fn max_field(infos: &[BTreeMap<String, String>], field: &str) -> u64 {
    infos
        .iter()
        .filter_map(|i| i.get(field))
        .filter_map(|v| v.parse::<u64>().ok())
        .max()
        .unwrap_or(0)
}

/// The filesystem type a path resolves to, from `/proc/self/mounts`
/// (longest mount-point prefix of the canonicalized path). `None` off
/// Linux or when the table cannot be read — callers treat unknown as
/// "not a memory filesystem" and say so.
///
/// The reason this is a table lookup and not a `/tmp` prefix test: the
/// S35 reference-box arms (2026-08-21) wrote every FUA frame to tmpfs
/// because the `m2` flow read only `--pressure-data-root` (default =
/// the system temp dir) and the prefix heuristic was a *note*, not a
/// refusal — three "binding" reports at 1.7 M ops/s with 113 µs
/// "barriers" (tmpfs swallows `O_DIRECT` and `RWF_DSYNC`; the arm
/// measured a memcpy).
pub(crate) fn fs_type_of(path: &std::path::Path) -> Option<String> {
    let probe = {
        // The directory may not exist yet (rows create it); walk up to
        // the nearest existing ancestor before canonicalizing.
        let mut p = path.to_path_buf();
        while !p.exists() {
            p = p.parent()?.to_path_buf();
        }
        std::fs::canonicalize(p).ok()?
    };
    let table = std::fs::read_to_string("/proc/self/mounts").ok()?;
    let mut best: Option<(usize, String)> = None;
    for line in table.lines() {
        let mut cols = line.split_whitespace();
        let (Some(_src), Some(target), Some(fstype)) = (cols.next(), cols.next(), cols.next())
        else {
            continue;
        };
        // /proc/self/mounts escapes spaces as `\040`; mount points with
        // spaces are not a shape this harness runs on, so unescape the
        // common case only.
        let target = target.replace("\\040", " ");
        let target_path = std::path::Path::new(&target);
        if probe.starts_with(target_path)
            && best.as_ref().is_none_or(|(len, _)| target.len() > *len)
        {
            best = Some((target.len(), fstype.to_string()));
        }
    }
    best.map(|(_, t)| t)
}

/// A memory-backed filesystem: a durable row on it measures the page
/// cache (fsync ~77 µs) and a FUA-class row measures a memcpy.
pub(crate) fn is_memory_fs(fstype: &str) -> bool {
    matches!(fstype, "tmpfs" | "ramfs" | "devtmpfs" | "hugetlbfs")
}

/// The device-row admission rule, checked **before any row runs** (the
/// M2-S24 lesson: a carrier validated after the rows is a report that
/// cannot be un-written). Returns the fstype for the report header.
///
/// - binding (`--reference-box`) ⇒ refuse on a memory filesystem: a
///   binding durable row must hit the device or it binds nothing;
/// - `--barrier-class fua` ⇒ refuse on a memory filesystem in any tier:
///   tmpfs accepts `O_DIRECT|RWF_DSYNC` and does nothing with them, so
///   the arm's "barrier" is a memcpy and the A/B compares two memcpys;
/// - otherwise a memory filesystem is disclosed as a note by the caller.
pub(crate) fn admit_device_root(
    flags: &Flags,
    root: &std::path::Path,
    reference_box: bool,
) -> Result<String, String> {
    let fstype = fs_type_of(root).unwrap_or_else(|| "unknown".to_string());
    if is_memory_fs(&fstype) {
        if reference_box {
            return Err(format!(
                "data root {} is {fstype}: a binding (--reference-box) durable row on a memory \
                 filesystem measures the page cache, not the device — point --data-root at \
                 the filesystem under test",
                root.display()
            ));
        }
        if flags.get("barrier-class").is_some_and(|c| c.eq_ignore_ascii_case("fua")) {
            return Err(format!(
                "data root {} is {fstype}: --barrier-class fua on a memory filesystem is a \
                 memcpy (O_DIRECT|RWF_DSYNC are accepted and ignored) — the arm would measure \
                 nothing; point --data-root at the filesystem under test",
                root.display()
            ));
        }
    }
    Ok(fstype)
}

/// The middle of an odd count, the mean of the two middles of an even one: a
/// row whose replicates ran once more holds an even count, and its upper
/// middle alone would lift every reading. A value that is no number makes the
/// median none: a gate read against it fails, and the run goes on to say so.
pub(crate) fn median(values: &mut [f64]) -> f64 {
    if values.iter().any(|value| value.is_nan()) {
        return f64::NAN;
    }
    values.sort_by(f64::total_cmp);
    let upper = values.len() / 2;
    if values.len() % 2 == 1 { values[upper] } else { (values[upper - 1] + values[upper]) / 2.0 }
}

/// Where a gate source's value lives.
#[derive(Debug, PartialEq)]
pub(crate) enum SourceValue {
    /// A proof table owns the source: its published value, or unset.
    Proven(Option<f64>),
    /// No table owns it: [`Measurements::set`] holds it.
    Plain,
}

/// One workload row's write-amplification obligation (M4-S16). Opened by
/// the row, filled after it; a row that reaches
/// [`finish_report`] unfilled is an invalid row and fails the run.
struct RowWriteAmp {
    name: String,
    disposition: Option<String>,
}

pub(crate) struct Measurements {
    /// The commands this run covers: it owes their rows of the gates file and no
    /// other's (ADR-0132 A1). Named when the run begins, so a leg that is lost
    /// takes no row off the list.
    readers: Vec<Reader>,
    pub(crate) values: BTreeMap<String, f64>,
    /// The empty-node rows' values. Its one writer consumes a row's proof,
    /// and [`measured`](Self::measured) reads those rows' sources only
    /// from here.
    pub(crate) empty_node: crate::m1rows::EmptyNodeValues,
    pub(crate) notes: Vec<String>,
    pub(crate) raw: String,
    rows: Vec<RowWriteAmp>,
    sidecars: Vec<(String, String)>,
    failures: Vec<String>,
    generator_probes: Vec<saturation::GeneratorProbe>,
    /// Asked before each durable node of the drive's rows boots; a run that
    /// has such rows names it.
    pub(crate) drive: Option<crate::drive::Drive>,
}

impl Measurements {
    pub(crate) fn owing(readers: &[Reader]) -> Measurements {
        Measurements {
            readers: readers.to_vec(),
            values: BTreeMap::new(),
            empty_node: crate::m1rows::EmptyNodeValues::default(),
            notes: Vec::new(),
            raw: String::new(),
            rows: Vec::new(),
            sidecars: Vec::new(),
            failures: Vec::new(),
            generator_probes: Vec::new(),
            drive: None,
        }
    }

    /// Registers a machine-readable file to write beside `report.md` in
    /// this run's artifact directory. Campaign legs that must be compared
    /// across processes (the ADR-0071 D3 hot-set reference carrier) hand
    /// their numbers forward this way rather than through a human parsing
    /// a report table back into a flag.
    pub(crate) fn sidecar(&mut self, name: &str, body: String) {
        self.sidecars.push((name.to_string(), body));
    }

    /// Declares a workload row. From M4-S16 on, every declared row owes a
    /// write-amplification disposition ([`row_write_amp`](Self::row_write_amp))
    /// — declaring is what makes the debt visible, so a row added later
    /// cannot quietly ship without the number.
    pub(crate) fn row_open(&mut self, name: &str) {
        self.rows.push(RowWriteAmp { name: name.to_string(), disposition: None });
    }

    /// Records the open row's write-amplification disposition.
    ///
    /// # Panics
    /// Panics when no row is open: the call order is the caller's own
    /// program text, so getting it wrong is a programmer error, not an
    /// operating condition.
    pub(crate) fn row_write_amp(&mut self, disposition: &str) {
        let row = self.rows.last_mut().expect("row_write_amp without an open row");
        row.disposition = Some(disposition.to_string());
    }

    pub(crate) fn set(&mut self, key: impl Into<String>, value: f64) {
        self.values.insert(key.into(), value);
    }

    /// A gate source's measured value. A source a proof table owns reads
    /// only from that table, so a plain [`set`](Self::set) of its key, from
    /// any module, is never a measurement.
    pub(crate) fn measured(&self, source: &str) -> Option<f64> {
        match self.empty_node.lookup(source) {
            SourceValue::Proven(value) => value,
            SourceValue::Plain => self.values.get(source).copied(),
        }
    }

    /// Whether this run is the one that reads `gate`.
    pub(crate) fn owes(&self, gate: &gates::Gate) -> bool {
        self.readers.contains(&gate.reader)
    }

    pub(crate) fn note(&mut self, text: impl Into<String>) {
        self.notes.push(text.into());
    }

    /// [`Drive::awake`](crate::drive::Drive::awake) under a node's own data
    /// directory `dir`, each try in the terminal's log and in the report.
    pub(crate) fn await_drive(&mut self, dir: &str, node: &str) -> Result<(), String> {
        let dir = std::path::Path::new(dir);
        let drive = self.drive.as_mut().ok_or("this run named no drive to ask")?;
        for line in drive.awake(dir.parent().unwrap_or(dir), node)? {
            println!("  {line}");
            self.notes.push(line);
        }
        Ok(())
    }

    /// [`Drive::give_model`](crate::drive::Drive::give_model), into a node's
    /// own data directory.
    pub(crate) fn give_model(&self, dir: &str) -> Result<bool, String> {
        let drive = self.drive.as_ref().ok_or("this run named no drive to ask")?;
        drive.give_model(std::path::Path::new(dir))
    }

    /// [`node_line`](crate::drive::node_line), in both places as well.
    pub(crate) fn tell_node(&mut self, node: &str, fill: bool, infos: &[BTreeMap<String, String>]) {
        let line = crate::drive::node_line(node, fill, infos);
        println!("  {line}");
        self.notes.push(line);
    }

    pub(crate) fn fail(&mut self, reason: impl Into<String>) {
        self.failures.push(reason.into());
    }

    #[cfg(test)]
    pub(crate) fn failures(&self) -> &[String] {
        &self.failures
    }

    pub(crate) fn raw_section(&mut self, title: &str, body: &str) {
        self.raw.push_str(&format!("\n## {title}\n\n```\n{body}```\n"));
    }
}

/// Loads a milestone gates file via the usual relative-path candidates.
///
/// `docs/milestones/` is the single authority for gate values, and its path
/// from the workspace root is tried first; from a crate/bin subdirectory the
/// `../` and `../../` forms reach it. A file that is there and does not parse
/// stops the run: another copy is never read in its place. `--gates` names the
/// one file to read.
pub(crate) fn load_gates(flags: &Flags, milestone: &str) -> Result<Vec<gates::Gate>, String> {
    if let Some(named) = flags.get("gates") {
        return gates::load(named);
    }
    let own = format!("docs/milestones/{milestone}-gates.toml");
    let found = ["", "../", "../../"]
        .map(|up| format!("{up}{own}"))
        .into_iter()
        .find(|path| std::path::Path::new(path).exists());
    gates::load(&found.unwrap_or(own))
}

/// The env-check refusal shared by every gate campaign (M0-S18 AC):
/// `--unsafe-env` records the violation and continues, explicitly
/// non-citation-grade. `node` is the one whose figures the campaign reads.
pub(crate) fn env_gate(flags: &Flags, node: MeasuredNode) -> Result<EnvGate, String> {
    let env_verdict = envcheck::env_check(flags.bool("allow-dirty"), &node);
    let env_ok = env_verdict.is_ok();
    if let Err(e) = env_verdict {
        if !flags.bool("unsafe-env") {
            return Err(format!(
                "{e}\ngate-run refuses to run (pass --unsafe-env to record a non-citable dev run)"
            ));
        }
        eprintln!("gate-run: CONTINUING WITH FAILED ENV-CHECK — results are not citation-grade");
    }
    Ok(EnvGate::new(flags, env_ok, node))
}

/// A passed or overridden env-check, and the node it was read for:
/// [`finish_report`] reads the box again once the rows ended, for a load
/// that began under them is in their figures.
pub(crate) struct EnvGate {
    ok: bool,
    /// No `--unsafe-env`: a run that asked for it is judged on neither read,
    /// so what the box does cannot turn its exit code.
    strict: bool,
    node: MeasuredNode,
}

impl EnvGate {
    fn new(flags: &Flags, ok: bool, node: MeasuredNode) -> EnvGate {
        EnvGate { ok, strict: !flags.bool("unsafe-env"), node }
    }

    pub(crate) fn ok(&self) -> bool {
        self.ok
    }

    pub(crate) fn node(&self) -> &MeasuredNode {
        &self.node
    }

    /// Whether a row may be cited by the check before it: the reference box,
    /// and nobody overrode a refusal.
    pub(crate) fn citable(&self, reference_box: bool) -> bool {
        reference_box && self.ok
    }

    /// Why the rows just read say nothing, their check green as it was: the
    /// processor throttled under them, or another load runs on their cells.
    pub(crate) fn disturbed(&self) -> Option<String> {
        let readings = envcheck::collect::thermal_throttle_counts();
        let throttle = envcheck::ProbeOutcome::of(&envcheck::ThermalThrottle { readings });
        refusal([throttle, self.after_rows().foreign_load_after])
    }

    /// The box before the rows, and who else runs on it now that they ended.
    fn after_rows(&self) -> EnvFacts {
        let read = || {
            let probe = contention::collect::foreign_load(self.node.clone());
            envcheck::ProbeOutcome::of(&probe)
        };
        let foreign_load_after = lasting(self.reads_after(), read);
        EnvFacts { ok: self.ok, strict: self.strict, foreign_load_after }
    }

    /// One read says what the box was; a refusal needs all of them.
    fn reads_after(&self) -> usize {
        if self.strict { READS_AFTER_ROWS_MAX } else { 1 }
    }
}

/// Why the first probe that refuses does.
fn refusal(outcomes: [envcheck::ProbeOutcome; 2]) -> Option<String> {
    outcomes.into_iter().find_map(|outcome| match outcome.result {
        envcheck::ProbeResult::Fail(why) => Some(why),
        envcheck::ProbeResult::Pass | envcheck::ProbeResult::Skipped(_) => None,
    })
}

/// Reads of the box after the rows before its load is one that stays.
const READS_AFTER_ROWS_MAX: usize = 3;

/// The first of at most `reads` that refuses nothing, or the last: a load that
/// began under the rows and stays is in every read, and a burst after them,
/// which none of the rows met, is not.
fn lasting(
    reads: usize,
    mut read: impl FnMut() -> envcheck::ProbeOutcome,
) -> envcheck::ProbeOutcome {
    let mut outcome = read();
    for _ in 1..reads {
        match outcome.result {
            envcheck::ProbeResult::Pass | envcheck::ProbeResult::Skipped(_) => break,
            envcheck::ProbeResult::Fail(_) => outcome = read(),
        }
    }
    outcome
}

/// What a report says of the box.
struct EnvFacts {
    ok: bool,
    strict: bool,
    foreign_load_after: envcheck::ProbeOutcome,
}

#[cfg(test)]
impl EnvFacts {
    /// An env-check that passed, and a quiet box after the rows.
    fn quiet() -> EnvFacts {
        EnvFacts::read(true, envcheck::ProbeResult::Pass)
    }

    /// What the box read after the rows of a run whose env-check passed.
    fn read(strict: bool, result: envcheck::ProbeResult) -> EnvFacts {
        let figure = Some("others took 0.21 of 24 CPUs".to_owned());
        let foreign_load_after = envcheck::ProbeOutcome { name: "foreign-load", result, figure };
        EnvFacts { ok: true, strict, foreign_load_after }
    }
}

mod report;
pub(crate) use report::finish_report;

pub(crate) const GATE_RUN_FLAGS: (&[&str], &[&str]) = (
    &[
        "allow-dirty",
        "unsafe-env",
        "reference-box",
        "skip-fill",
        "with-zipfian",
        "skip-pressure",
        "grouping-canary",
        "early-fabric-flush",
        "remote-first-execute",
        "fabric-apply-prefetch",
        "no-fabric-apply-prefetch",
        "parse-batch-prefetch",
        "no-parse-batch-prefetch",
        "deasync-dispatch",
        "no-deasync-dispatch",
        "skip-comparator",
        "only-always",
        // M4.5 S27 row (the A/B arms skip the S29 legs).
        "only-s27",
        // M4.5 S31 A/B (the mirror: the S29 row without the S27 legs).
        "only-s29",
        // M4.5 S35 frame-pipeline arms (the row alone, one report per arm).
        "only-s35",
        // M4.5 S36 device-budget row (the row alone, one report per arm),
        // and its unbudgeted baseline arm (no probe file copied in).
        "only-s36",
        "only-s39b",
        "only-s39d",
        // M4.5-S34 (2026-08-27): the S39d row's cold boot — every file of
        // the crashed image evicted from the page cache (`inf cache-evict`)
        // before the one recovery boot, both arms.
        "s39d-cold-boot",
        "only-s40",
        "only-s37",
        // M4.5-S37 step 2 (ADR-0093 D9): the shadow-slot arm — the
        // shipping binary, `tiered-shadow-overwrite yes` on arm B.
        "s37-shadow",
        // M4.5-S37 (ADR-0093 A13, batch 30): the ticketed-DEL RSS/tail row.
        "s37-ticketed-del",
        "s37-dbsize",
        "s37-controls",
        // M4.5-S42 (ADR-0091 D6): the stock first-boot row.
        "only-s42",
        "only-s14",
        // The indexed corpus's rows, and their every leg small, unjudged.
        "only-s17",
        "smoke",
        // M4.5-S34 (2026-08-25): the m2 everysec penalty row alone (the
        // barrier-class A/B leg).
        "only-everysec",
        // M4.5-S34 (2026-08-26): the S35 read leg on a filled, quiesced
        // namespace (both arms read the same keys, no misses).
        "read-leg-fill",
        "model-absent",
        // The empty-node rows alone, and the subscribed commands' (gate-run m1).
        "only-empty-node",
        "only-subscribed-commands",
    ],
    &[
        "allow-dirty",
        "unsafe-env",
        "reference-box",
        "skip-fill",
        "skip-pressure",
        "grouping-canary",
        "gates",
        "artifacts-root",
        "replicates",
        "duration",
        "cells",
        "infinityd-bin",
        "redis-bin",
        "dragonfly-bin",
        "early-fabric-flush",
        "remote-first-execute",
        "fabric-apply-prefetch",
        "no-fabric-apply-prefetch",
        "parse-batch-prefetch",
        "no-parse-batch-prefetch",
        "deasync-dispatch",
        "no-deasync-dispatch",
        "skip-comparator",
        "fill-keys",
        // M1 rows (ignored by the m0 flow):
        "storm-keys",
        "flushall-keys",
        "maxmemory-mb",
        "subs",
        "sub-channels",
        // M1 hit-rate-parity row (--with-zipfian; see zipfian.rs):
        "with-zipfian",
        "zipfian-keyspace",
        "zipfian-ops",
        "zipfian-maxmemory-mb",
        // M2 zero-cost A/B (ignored by the m0/m1 flows): the pre-M2
        // infinityd build the ab:* rows compare against, and optional cell
        // pinning (both legs share the set — they never run concurrently).
        "baseline-bin",
        "pin-start",
        // M2-S12 pressure row (checkpoint under full durable load).
        "pressure-replicates",
        // Data-dir root for the pressure legs. Default = the system temp
        // dir, which is often tmpfs — point it at a real filesystem for
        // rows that must exercise the device (disclosed in the report).
        "pressure-data-root",
        // M4.5 S29 row: server data-dir root. Must not be tmpfs — the
        // row's fsyncs must hit a real device (same rule as above).
        "data-root",
        // M2-S22 campaign: durable attribution fill size, external gate
        // artifacts (values measured by campaign tooling; provenance is
        // mandatory via --campaign-note), and the provenance note itself.
        "attribution-keys",
        // Retired by ADR-0087 D5 (accepted for one campaign, logged as a
        // no-op, never forwarded — the S27 recipe must not break mid-run).
        "sync-pipeline",
        // M4.5-S35 (ADR-0087 D5/D8) A/B arms, forwarded to every durable
        // spawn and disclosed in the report notes: the frame pipeline
        // depth, the barrier class, and the per-buffer staging size the
        // L5-neutral pairing needs (`--frames-in-flight 3
        // --log-staging-mib 2`).
        "frames-in-flight",
        // M4.5-S39b (ADR-0090 D6): the recycling row's knobs — segment
        // size, the checkpoint floor that follows it, the pool bound,
        // and the block device whose sectors-written the row samples.
        "segment-bytes",
        "ckpt-interval-bytes",
        "segment-recycle-slots",
        // ADR-0090 D9 (A9): the arm's pool wait (`off|quarter|eighth`,
        // forwarded to the arm spawn only) and the row's baseline
        // (`recycle-off` = D6's `--no-segment-recycle`, `wait-off` = the
        // same pool bound with the wait off — the causal D9 A/B).
        "recycle-wait",
        "s39b-baseline",
        "device-stat",
        "barrier-class",
        "staging-mib",
        "only-always",
        "only-s27",
        "only-s29",
        "only-s35",
        "only-s36",
        "only-s39b",
        // M4.5-S39d (ADR-0090 A10): the fixed-work recovery row and its
        // two record counts (warm = before the boundary checkpoint,
        // tail = after it).
        "only-s39d",
        "s39d-warm-records",
        "s39d-tail-records",
        // M4.5-S34 (2026-08-27): the `inf` binary the cold-boot step
        // spawns (default: `inf` beside `--infinityd-bin`), and the step.
        "inf-bin",
        "s39d-cold-boot",
        // M4.5-S40: the stall-attribution row's key space (the memtier
        // shape's `--keyspace`).
        "only-s40",
        "s40-keys",
        // M4.5-S37 step 1: the ceiling row's key space (beyond-RAM by
        // construction against the row's 128 MB budget).
        "only-s37",
        "s37-keys",
        // M4.5-S37 step 2 discriminator: `COLD-READ-QD` arms, baseline first.
        "s37-cold-read-qd",
        "s37-shadow",
        "s37-ticketed-del",
        "s37-del-keys",
        "s37-del-cycles",
        "s37-dbsize",
        "s37-controls",
        // The index memory rows (ADR-0214): the bench's log, and the base's.
        "index-memory",
        "index-memory-base",
        // M4.5-S42 / M4.5-S34.
        "only-s42",
        "only-s14",
        "only-s17",
        "smoke",
        "parts",
        "price-log",
        "only-everysec",
        // M4.5-S39d baseline: `recycling-off` (ADR-0090 A10) or
        // `flush-class` (the S34 C38b replay clause).
        "s39d-baseline",
        "read-leg-fill",
        "model-absent",
        "only-empty-node",
        "only-subscribed-commands",
        // M4.5-S35 row: seconds idled before every durable leg (the S34
        // drive-state rule; default 40, 0 for harness smoke).
        "leg-idle-s",
        // How often the drive's rows may rest it once more before a node
        // boots, all nodes of the run together (default 5).
        "drive-rests",
        // M4.5-S36 row (ADR-0088 D7): the offered rate of the S27 D5
        // `max` leg (comparator-matched, disclosed), the tmpfs control
        // root (the 0.85× denominator — the one memory-fs root the
        // admission rule exempts, labelled as a control), and the
        // server's device-model override forwarded to every spawn.
        "offered-ops",
        "tmpfs-control-root",
        "device-write-mbps",
        "seal-pace",
        // M4.5-S39a: the frame-fill arms, forwarded to every durable spawn
        // through `pipeline_args` (window in µs — 0 = the baseline arm —
        // and target in KiB).
        "fill-window-us",
        "fill-target-kib",
        // M4.5-S43 (ADR-0092 D4): the FLUSH-class group-hold arm (window
        // in µs — 0 = the baseline arm), forwarded through `pipeline_args`.
        "flush-group-window-us",
        // M4.5-S42 (ADR-0091 D4): every spawn names its tier — `off`
        // unless a campaign measures the shipped first boot (`auto`).
        "device-probe",
        "recovery-gbps-per-cell",
        "recovery-boot-s",
        // ADR-0070 D7 (2026-08-16): Phase::Start overhead, split out of the
        // replay row after F33 showed the two were being conflated.
        "recovery-setup-s",
        "dst-violations",
        "crash-failures",
        "m0m1-pct",
        "campaign-note",
        // M4-S16: an externally measured write-amplification figure in
        // milli-units (the store-side harness measures it; this flag binds
        // the gate row and demands --campaign-note for provenance).
        "write-amp-milli",
        // M4-S24 campaign carriers for §7 rows measured by external
        // tooling (mixed-audit, soak-m4 verdict, M3 gate set, storm
        // artifacts; --campaign-note mandatory for every one).
        "mixed-attribution-pct",
        "cache-isolation-pct",
        "m3-regression-pct",
        "foreground-p999-ms",
        "endurance-rss-slope-pct",
        "endurance-crashes",
        "hot-set-p50-pct",
        "hot-set-p99-pct",
        "hot-set-p999-pct",
        "cold-read-p99-ms",
    ],
);

#[allow(clippy::too_many_lines, reason = "shape: orchestration script: linear, not branchy")]
pub fn cmd_gate_run(args: &[String]) -> Result<(), String> {
    let Some((milestone, rest)) = args.split_first() else {
        return Err("usage: gate-run m0|m1 [flags]".into());
    };
    let flags = Flags::parse(rest, GATE_RUN_FLAGS.0, GATE_RUN_FLAGS.1)?;
    if flags.usize_or("replicates", 3)? == 0 {
        return Err("--replicates must be >= 1".into());
    }
    match milestone.as_str() {
        "m0" => cmd_gate_run_m0(&flags),
        "m1" => crate::m1rows::cmd_gate_run_m1(&flags),
        "m2" => crate::m2rows::cmd_gate_run_m2(&flags),
        "m4" => crate::m4rows::cmd_gate_run_m4(&flags),
        "m4.5" => crate::m45rows::cmd_gate_run_m45(&flags),
        other => Err(format!("unknown milestone {other} (have: m0, m1, m2, m4, m4.5)")),
    }
}

#[allow(clippy::too_many_lines, reason = "shape: orchestration script: linear, not branchy")]
fn cmd_gate_run_m0(flags: &Flags) -> Result<(), String> {
    let gates_list = load_gates(flags, "m0")?;
    let artifacts_root = flags.str_or("artifacts-root", ".artifacts/m0");
    let replicates: usize = flags
        .get("replicates")
        .map_or(Ok(3), str::parse)
        .map_err(|e| format!("--replicates: {e}"))?;
    let duration: u64 =
        flags.get("duration").map_or(Ok(10), str::parse).map_err(|e| format!("--duration: {e}"))?;
    let cells: u16 =
        flags.get("cells").map_or(Ok(4), str::parse).map_err(|e| format!("--cells: {e}"))?;
    let fill_keys: u64 = flags
        .get("fill-keys")
        .map_or(Ok(10_000_000), str::parse)
        .map_err(|e| format!("--fill-keys: {e}"))?;
    let nodes = RunNodes::of(flags)?;
    let infinityd = &nodes.candidate;
    let redis_bin = flags.str_or("redis-bin", "redis-server");
    let reference_box = nodes.reference_box;

    // 1. env-check refusal (M0-S18 AC).
    // Its nodes run where the scheduler puts them.
    let env = env_gate(flags, MeasuredNode::Floating)?;

    let mut m = Measurements::owing(&[Reader::M0]);
    if !env.ok() {
        m.note("env-check FAILED and was overridden (--unsafe-env): not citation-grade");
    }
    if !reference_box {
        m.note("dev-tier run: reference-box gates report measured values, non-binding verdicts");
    }

    // 2. Pipelined replicates on infinityd (natural routing) + windowed
    //    tripwires from raw counter deltas.
    println!("\n== pipelined replicates (conns=64 P=16, {duration}s x {replicates}) ==");
    // M2.5-S21 lever passthrough: the A/B legs of the penalty campaign
    // spawn every infinityd with the lever flag when requested.
    let mut server_extra: Vec<&str> = Vec::new();
    if flags.bool("early-fabric-flush") {
        server_extra.push("--early-fabric-flush");
    }
    if flags.bool("remote-first-execute") {
        server_extra.push("--remote-first-execute");
    }
    if flags.bool("fabric-apply-prefetch") {
        server_extra.push("--fabric-apply-prefetch");
    }
    if flags.bool("parse-batch-prefetch") {
        server_extra.push("--parse-batch-prefetch");
    }
    if flags.bool("no-parse-batch-prefetch") {
        server_extra.push("--no-parse-batch-prefetch");
    }
    if flags.bool("no-fabric-apply-prefetch") {
        server_extra.push("--no-fabric-apply-prefetch");
    }
    if flags.bool("deasync-dispatch") {
        server_extra.push("--deasync-dispatch");
    }
    if flags.bool("no-deasync-dispatch") {
        server_extra.push("--no-deasync-dispatch");
    }
    let natural = spawn_infinityd(infinityd, cells, &server_extra)?;
    let mut loop_scraper = loop_scrape::LoopScraper::connect(natural.port, cells)?;
    let mut pipelined_ops: Vec<f64> = Vec::new();
    let mut pipelined_p999: Vec<f64> = Vec::new();
    let mut windowed_sqes_per_submit: Vec<f64> = Vec::new();
    let mut loop_p999_us = 0;
    let mut generator_baseline = None;
    for rep in 0..replicates {
        let before = loop_scraper.fresh()?;
        let spec = LoadSpec {
            port: natural.port,
            duration: Duration::from_secs(duration),
            ..Default::default()
        };
        let report = run_load(&spec)?;
        let after = loop_scraper.fresh()?;
        let window = crate::loop_histogram::LoadWindow::between(&before, &after)?;
        let sqes = window.sqes_per_submit;
        loop_p999_us = loop_p999_us.max(window.p999_us);
        for (label, snapshots) in [("before", &before), ("after", &after)] {
            for snapshot in snapshots {
                m.raw_section(
                    &format!("loop histogram rep {rep} cell {} {label}", snapshot.cell),
                    &snapshot.render(),
                );
            }
        }
        for cell in &window.cells {
            m.note(format!(
                "loop window rep {rep} cell {}: {} samples, p999 {} us (bucket upper bound)",
                cell.cell, cell.samples, cell.p999_us
            ));
        }
        println!(
            "  rep {rep}: {:.0} ops/s, p999 {} us, windowed sqes/submit {sqes:.1}",
            report.ops_per_sec, report.p999_us
        );
        m.raw_section(&format!("pipelined rep {rep}"), &render(&report));
        pipelined_ops.push(report.ops_per_sec);
        pipelined_p999.push(report.p999_us as f64);
        windowed_sqes_per_submit.push(sqes);
        generator_baseline = Some((spec, report));
    }
    m.set("loadgen:ops_per_sec", median(&mut pipelined_ops));
    m.set("loadgen:p999_us", median(&mut pipelined_p999));
    m.set("tripwire:sqes_per_submit", median(&mut windowed_sqes_per_submit));
    m.set("tripwire:loop_iter_p999_us", loop_p999_us as f64);
    m.note(
        "loop histogram windows bracket pipelined load including warmup/drain and scrape RTTs; \
            worst cell/window across replicates, lifetime history and generator probes excluded",
    );
    let infos = scrape_cells(natural.port, cells)?;
    m.set(
        "external:fabric_token_histogram",
        max_field(&infos, "fabric_rtt_p50_ns") as f64 / 1000.0,
    );
    m.note("fabric RTT measured at loop granularity (shared.now updates once per step)");
    if let Some((spec, report)) = generator_baseline {
        m.probe_generator("m0 pipelined", &spec, &report);
    }

    // 3. Cross-cell penalty: same workload, --route-local-only A/B.
    println!("\n== cross-cell penalty (natural vs --route-local-only) ==");
    let mut local_extra = server_extra.clone();
    local_extra.push("--route-local-only");
    let local_only = spawn_infinityd(infinityd, cells, &local_extra)?;
    let mut natural_ops: Vec<f64> = Vec::new();
    let mut local_ops: Vec<f64> = Vec::new();
    for rep in 0..replicates {
        for (target, bucket) in [(&natural, &mut natural_ops), (&local_only, &mut local_ops)] {
            let spec = LoadSpec {
                port: target.port,
                duration: Duration::from_secs(duration.min(5)),
                ..Default::default()
            };
            let report = run_load(&spec)?;
            bucket.push(report.ops_per_sec);
            if rep + 1 == replicates {
                let label = if target.port == natural.port { "natural" } else { "all-local" };
                m.probe_generator(&format!("m0 routing {label}"), &spec, &report);
            }
        }
    }
    let nat = median(&mut natural_ops);
    let loc = median(&mut local_ops);
    let penalty = ((loc - nat) / loc * 100.0).max(0.0);
    println!("  natural {nat:.0} ops/s vs all-local {loc:.0} ops/s => penalty {penalty:.1}%");
    m.set("external:slotmap_ab", penalty);
    drop(local_only);

    // 3b. Comparator anchor (ADR-0006, in-run per §19: a cross-cell claim
    // without Dragonfly in the same run does not exist). Interleaved ABBA
    // against `dragonfly --proactor_threads=<cells>`, same workload.
    if flags.bool("skip-comparator") {
        m.note("comparator leg skipped (--skip-comparator): comparator_ab UNMEASURED");
    } else {
        println!("\n== comparator anchor (dragonfly --proactor_threads={cells}) ==");
        let dragonfly_bin = flags.str_or("dragonfly-bin", "dragonfly");
        match spawn_dragonfly(&dragonfly_bin, cells) {
            Err(e) => m.fail(format!("Dragonfly comparator startup failed: {e}")),
            Ok(dragonfly) => {
                let mut ours: Vec<f64> = Vec::new();
                let mut theirs: Vec<f64> = Vec::new();
                for rep in 0..replicates {
                    let ours_first = rep % 2 == 0;
                    for leg in 0..2 {
                        let (port, bucket) = if (leg == 0) == ours_first {
                            (natural.port, &mut ours)
                        } else {
                            (dragonfly.port, &mut theirs)
                        };
                        let spec = LoadSpec {
                            port,
                            duration: Duration::from_secs(duration.min(5)),
                            ..Default::default()
                        };
                        let report = run_load(&spec)?;
                        bucket.push(report.ops_per_sec);
                        if rep + 1 == replicates {
                            let label =
                                if port == natural.port { "infinityd" } else { "Dragonfly" };
                            m.probe_generator(&format!("m0 comparator {label}"), &spec, &report);
                        }
                    }
                }
                let a = median(&mut ours);
                let b = median(&mut theirs);
                let ratio = if b > 0.0 { a / b } else { 0.0 };
                println!(
                    "  infinityd natural {a:.0} ops/s vs dragonfly {b:.0} ops/s => {ratio:.2}x"
                );
                m.set("external:comparator_ab", ratio);
                m.note(format!(
                    "comparator: {} · interleaved ABBA x {replicates} · persistence off both \
                     (ADR-0006 shape)",
                    dragonfly_version(&dragonfly_bin)
                ));
            }
        }
    }

    // 4. Unpipelined 512-conn A/B vs Redis (interleaved replicates).
    println!("\n== unpipelined 512-conn A/B vs redis ==");
    match spawn_redis(&redis_bin) {
        Err(e) => m.fail(format!("Redis A/B startup failed: {e}")),
        Ok(redis) => {
            let mut ours: Vec<f64> = Vec::new();
            let mut theirs: Vec<f64> = Vec::new();
            for rep in 0..replicates {
                for (port, bucket) in [(natural.port, &mut ours), (redis.port, &mut theirs)] {
                    let spec = LoadSpec {
                        port,
                        conns: 512,
                        pipeline: 1,
                        duration: Duration::from_secs(duration.min(5)),
                        ..Default::default()
                    };
                    let report = run_load(&spec)?;
                    bucket.push(report.ops_per_sec);
                    if rep + 1 == replicates {
                        let label = if port == natural.port { "infinityd" } else { "Redis" };
                        m.probe_generator(&format!("m0 unpipelined {label}"), &spec, &report);
                    }
                }
            }
            let a = median(&mut ours);
            let b = median(&mut theirs);
            println!("  infinityd {a:.0} ops/s vs redis {b:.0} ops/s => {:.2}x", a / b);
            m.set("ab:ops_per_sec_ratio", a / b);
        }
    }
    drop(natural);

    // 5. RSS @ fill_keys x (16 B, 64 B) vs Redis + attribution divergence.
    if flags.bool("skip-fill") {
        m.note("fill/RSS phase skipped (--skip-fill)");
    } else {
        println!("\n== RSS fill: {fill_keys} keys x (16 B, 64 B), both engines ==");
        let ours = spawn_infinityd(infinityd, cells, &[])?;
        let fill = LoadSpec {
            port: ours.port,
            conns: 32,
            pipeline: 64,
            fill: Some(fill_keys),
            duration: Duration::from_secs(3600),
            ..Default::default()
        };
        let fill_report = run_load(&fill)?;
        println!("  infinityd fill: {:.0} sets/s", fill_report.ops_per_sec);
        let our_rss = ours
            .proc_sample()
            .map_err(|e| format!("infinityd RSS after the fill: {e}"))?
            .rss_bytes();
        let infos = scrape_cells(ours.port, cells)?;
        let domains = attributed_bytes(&infos);
        let doc_domains = sum_field(&infos, "doc_resident_bytes")
            + sum_field(&infos, "doc_scratch_bytes")
            + sum_field(&infos, "doc_path_cache_bytes");
        let divergence = ((our_rss as f64 - domains as f64) / our_rss as f64 * 100.0).abs();
        m.set("attribution_divergence_pct", divergence);
        m.note(format!(
            "attribution: domains {domains} B (document {doc_domains} B) vs VmRSS {our_rss} B \
             ({divergence:.1}% divergence)"
        ));
        drop(ours);

        match spawn_redis(&redis_bin) {
            Err(e) => m.fail(format!("Redis RSS startup failed: {e}")),
            Ok(redis) => {
                let fill = LoadSpec { port: redis.port, ..fill.clone() };
                let report = run_load(&fill)?;
                println!("  redis fill: {:.0} sets/s", report.ops_per_sec);
                match redis.proc_sample() {
                    Err(e) => m.fail(format!("Redis RSS after the fill: {e}")),
                    Ok(sample) => {
                        let redis_rss = sample.rss_bytes();
                        let ratio = our_rss as f64 / redis_rss as f64;
                        println!(
                            "  RSS: infinityd {our_rss} B vs redis {redis_rss} B => {ratio:.3}x"
                        );
                        m.set("external:rss_attribution", ratio);
                    }
                }
            }
        }
    }

    // 6. Per-gate verdicts + report.
    m.note("generator scope: RSS fills measure memory; fill speed is not capacity evidence");
    finish_report(
        "m0",
        &gates_list,
        &m,
        &env,
        &nodes,
        &artifacts_root,
        &format!("cells: {cells} · replicates: {replicates} · duration: {duration}s"),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_even_count_reads_the_mean_of_its_middles() {
        assert_eq!(median(&mut [3.0]), 3.0);
        assert_eq!(median(&mut [4.0, 1.0]), 2.5);
        assert_eq!(median(&mut [9.0, 1.0, 5.0]), 5.0);
        assert_eq!(median(&mut [9.0, 1.0, 5.0, 2.0]), 3.5);
        assert!(median(&mut [9.0, f64::NAN, 5.0]).is_nan(), "a missing sample is no low one");
    }

    /// A node is told the distance the probe read its CPUs at, and never a
    /// second one.
    #[test]
    fn a_pinned_node_is_told_its_stride() {
        let node = |extra: &[&str]| {
            let args = node_args(7000, 2, extra);
            let args: Vec<&str> = args.iter().map(String::as_str).collect();
            let strides = args.iter().filter(|arg| **arg == "--pin-stride").count();
            (MeasuredNode::of_args(&args, 2).expect("a node"), strides)
        };
        assert_eq!(node(&["--pin-start", "4"]), (MeasuredNode::Pinned(vec![4, 6]), 1));
        let apart = ["--pin-start", "4", "--pin-stride", "4"];
        assert_eq!(node(&apart), (MeasuredNode::Pinned(vec![4, 8]), 1));
        assert_eq!(node(&["--data-dir", "/d"]), (MeasuredNode::Floating, 0));
        let line = |extra: &[&str]| node_args(7000, 2, extra).join(" ");
        assert_eq!(line(&["--fast"]), "--port 7000 --cells 2 --device-probe off --fast");
        let probed = ["--device-probe", "auto"];
        assert_eq!(line(&probed), "--port 7000 --cells 2 --device-probe auto");
    }

    /// A load that stays fails the run; one read without it clears the box.
    #[test]
    fn a_burst_after_the_rows_is_no_lasting_load() {
        use envcheck::ProbeResult::{Fail, Pass, Skipped};
        let reads = |results: &[envcheck::ProbeResult]| {
            let mut left = results.iter().cloned();
            let read = || EnvFacts::read(true, left.next().expect("a read")).foreign_load_after;
            let result = lasting(3, read).result;
            (result, left.count())
        };
        let busy = |cpus: &str| Fail(format!("others took {cpus}"));
        assert_eq!(reads(&[Pass, busy("1")]), (Pass, 1));
        assert_eq!(reads(&[busy("1"), busy("2"), Pass, Pass]), (Pass, 1));
        assert_eq!(reads(&[busy("1"), busy("2"), busy("3"), Pass]), (busy("3"), 1));
        let unread = Skipped("linux-only".into());
        assert_eq!(reads(&[unread.clone(), Pass]), (unread, 1));
    }

    #[test]
    fn a_row_is_cited_on_a_reference_box_that_stayed_as_it_was_checked() {
        let flags = Flags::parse(&[], &[], &[]).expect("no flag");
        let gate = |ok| EnvGate::new(&flags, ok, MeasuredNode::Floating);
        assert!(gate(true).citable(true));
        assert!(!gate(true).citable(false));
        assert!(!gate(false).citable(true), "a refusal overridden");
        let outcome = |result| envcheck::ProbeOutcome { name: "a probe", result, figure: None };
        let pass = || outcome(envcheck::ProbeResult::Pass);
        let failed = || outcome(envcheck::ProbeResult::Fail("throttled".into()));
        let skipped = || outcome(envcheck::ProbeResult::Skipped("no counter".into()));
        assert_eq!(refusal([pass(), skipped()]), None);
        for hot in [[failed(), pass()], [pass(), failed()]] {
            assert_eq!(refusal(hot).as_deref(), Some("throttled"));
        }
    }

    #[test]
    fn a_run_that_asked_for_unsafe_env_is_not_strict() {
        let gate = |args: &[String]| {
            let flags = Flags::parse(args, &["unsafe-env"], &["unsafe-env"]).expect("flags");
            let gate = EnvGate::new(&flags, true, MeasuredNode::Floating);
            (gate.strict, gate.reads_after())
        };
        assert_eq!(gate(&[]), (true, READS_AFTER_ROWS_MAX));
        assert_eq!(gate(&["--unsafe-env".to_owned()]), (false, 1));
    }

    /// The fold counts a cell's domain once a cell and the node's once,
    /// and reads a field a leg does not render as 0.
    #[test]
    fn attribution_counts_each_population_once() {
        let cell = |resident: &str| -> BTreeMap<String, String> {
            [("records_resident_bytes", resident), ("used_memory_catalog_ns_retained", "1000")]
                .into_iter()
                .map(|(name, value)| (name.to_owned(), value.to_owned()))
                .collect()
        };
        let infos = [cell("10"), cell("20"), cell("30")];
        assert_eq!(attributed_bytes(&infos), 10 + 20 + 30 + 1000);
        assert_eq!(attributed_bytes(&[]), 0);
    }

    #[test]
    fn unmeasured_stop_gates_refuse_in_both_tiers() {
        let dir = std::env::temp_dir().join(format!("inf-bench-missing-{}", std::process::id()));
        let root = dir.to_str().unwrap();
        let mut gates = one_gate();
        gates[0].tier = "linux-reference-box".into();
        for reference_box in [false, true] {
            let result = report::finish(
                "m0",
                &gates,
                &Measurements::owing(Reader::ALL),
                &EnvFacts::quiet(),
                &RunNodes::for_test(reference_box),
                root,
                "test",
            );
            let _ = std::fs::remove_dir_all(&dir);
            let error = result.expect_err("missing STOP gate must fail");
            assert!(error.contains("probe"), "{error}");
        }
    }

    /// Polls `/proc/<pid>/stat` field 3 until the unreaped child is a
    /// zombie (at most 5 s, every 1 ms).
    #[cfg(target_os = "linux")]
    fn wait_zombie(pid: u32) {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).expect("child stat");
            let state = stat.rsplit_once(')').and_then(|(_, rest)| rest.split_whitespace().next());
            if state == Some("Z") {
                return;
            }
            assert!(Instant::now() < deadline, "child {pid} never became a zombie");
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    /// A server that exited and was not reaped is a zombie: its `status`
    /// has no `VmRSS` line. A reader that folds that into 0 passes every
    /// `<=` row (the `memory_1x` false green), so the read must fail.
    #[test]
    #[cfg(target_os = "linux")]
    fn a_zombie_is_not_a_measurement() {
        let mut child = Command::new("true").spawn().expect("spawn true");
        let pid = child.id();
        wait_zombie(pid);
        assert_eq!(read_proc(pid, None), Err(ProcReadError::Exited));
        assert_eq!(proc::read_io_bytes(pid, None), Err(ProcReadError::Exited));
        child.wait().expect("reap");
    }

    /// Spawns `sh -c <script>` under a guard and returns once it has printed
    /// its first line. Each script prints `ready` after its `trap`, so the
    /// signal the test sends next finds the trap installed, however slowly
    /// the shell was scheduled: an ordering read, not a settle time. The
    /// guard exists from the spawn, so a failed read kills and reaps the
    /// shell instead of leaving it holding the test's output.
    #[cfg(target_os = "linux")]
    fn spawn_ready(script: &str) -> ServerGuard {
        use std::io::Read as _;
        let mut command = ServerCommand::new("sh").expect("setpriv");
        let mut guard =
            command.args(&["-c", script]).stdout(Stdio::piped()).spawn(0).expect("spawn sh");
        let mut line = [0u8; 6];
        let stdout = guard.child.stdout.as_mut().expect("piped");
        stdout.read_exact(&mut line).expect("sh's ready line");
        assert_eq!(&line, b"ready\n", "the script prints `ready` first");
        guard
    }

    /// A server ends with its harness: a child process of this test's binary
    /// guards a server, a 600 s `sleep`, and is killed outright, so no drop
    /// of it runs; the kernel ends the server (P4 of ADR-0240). Without the
    /// parent-death signal the server is still there at the hang bound.
    #[test]
    #[cfg(target_os = "linux")]
    fn a_server_ends_with_a_harness_killed_outright() {
        use std::io::BufRead as _;
        const HARNESS: &str = "INF_BENCH_KILLED_HARNESS";
        const HANG_S: u64 = 300;
        if std::env::var_os(HARNESS).is_some() {
            let mut command = ServerCommand::new("sleep").expect("setpriv");
            let guard = command.args(&["600"]).stdout(Stdio::null()).spawn(0).expect("a server");
            println!("\nserver {}", guard.pid());
            std::thread::sleep(Duration::from_secs(2 * HANG_S));
            return;
        }
        let name = "gaterun::tests::a_server_ends_with_a_harness_killed_outright";
        let mut harness = Command::new(std::env::current_exe().expect("this binary"))
            .args(["--exact", name, "--nocapture"])
            .env(HARNESS, "1")
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .expect("the harness");
        let said = std::io::BufReader::new(harness.stdout.take().expect("piped"));
        let pid = said
            .lines()
            .map_while(Result::ok)
            .find_map(|line| line.strip_prefix("server ")?.parse::<u32>().ok());
        let stat =
            pid.map(|pid| format!("/proc/{pid}/stat")).expect("the harness names its server");
        // The kernel names an ended process's state until its new parent reaps it.
        let ended = || match std::fs::read_to_string(&stat) {
            Err(_) => true,
            Ok(text) => text.rsplit_once(')').is_some_and(|(_, rest)| rest.trim().starts_with('Z')),
        };
        // The signal is armed once `setpriv` has become the server, an order the
        // plant waits for: a harness killed before it orphans the server still.
        let comm = stat.replace("/stat", "/comm");
        let spawned = Instant::now();
        while std::fs::read_to_string(&comm).is_ok_and(|name| name.trim() != "sleep") {
            assert!(
                spawned.elapsed() < Duration::from_secs(HANG_S),
                "setpriv never ran it: {comm}"
            );
            std::thread::sleep(Duration::from_millis(1));
        }
        assert!(!ended(), "VACUOUS: the server ended before its harness");
        harness.kill().expect("kill the harness");
        let killed = Instant::now();
        harness.wait().expect("reap the harness");
        while !ended() {
            assert!(killed.elapsed() < Duration::from_secs(HANG_S), "SERVER_ORPHANED: {stat}");
            std::thread::sleep(Duration::from_millis(1));
        }
        println!("the server ended {:?} after its harness's kill", killed.elapsed());
    }

    /// A warm directory needs exit 0 after `SIGTERM`: a process the signal
    /// kills, or one that exits 1 (a drain timeout), is a `StopError`.
    #[test]
    #[cfg(target_os = "linux")]
    fn a_graceful_stop_needs_exit_zero() {
        // `sh` runs a trap only once its foreground `sleep` returns, so the
        // loop sleeps briefly and the trap lands within one pass.
        let traps =
            |code: u8| format!("trap 'exit {code}' TERM; echo ready; while :; do sleep 0.01; done");
        let deadline = Duration::from_secs(GRACEFUL_STOP_DEADLINE_S);
        let clean = spawn_ready(&traps(0));
        assert!(clean.stop_graceful(deadline).is_ok(), "exit 0 after SIGTERM");
        let failing = spawn_ready(&traps(1));
        let result = failing.stop_graceful(deadline);
        assert!(matches!(result, Err(StopError::Exit(s)) if s.code() == Some(1)), "{result:?}");
        let killed = spawn_ready("echo ready; while :; do sleep 0.01; done");
        let result = killed.stop_graceful(deadline);
        assert!(matches!(result, Err(StopError::Exit(s)) if s.code().is_none()), "{result:?}");
    }

    /// A server still running at the stop deadline is a `StopError`, never
    /// a clean stop, and the guard's drop kills and reaps it: the caller
    /// discards its directory and no warm boot reuses it.
    #[test]
    #[cfg(target_os = "linux")]
    fn a_stop_past_its_deadline_is_refused_and_the_child_reaped() {
        let deaf = spawn_ready("trap '' TERM; echo ready; while :; do sleep 0.01; done");
        let pid = deaf.pid();
        let deadline = Duration::from_millis(100);
        let asked = Instant::now();
        let result = deaf.stop_graceful(deadline);
        assert!(matches!(result, Err(StopError::Deadline(d)) if d == deadline), "{result:?}");
        assert!(asked.elapsed() >= deadline, "gave up before the deadline");
        assert_eq!(read_proc(pid, None), Err(ProcReadError::Missing), "killed and reaped");
    }

    /// A pid that names no process is not a measurement of zero.
    #[test]
    #[cfg(target_os = "linux")]
    fn a_gone_pid_is_not_a_measurement() {
        assert_eq!(read_proc(u32::MAX, None), Err(ProcReadError::Missing));
        assert_eq!(proc::read_io_bytes(u32::MAX, None), Err(ProcReadError::Missing));
    }

    fn one_gate() -> Vec<gates::Gate> {
        vec![gates::Gate {
            reader: crate::gates::Reader::M4,
            id: "probe".into(),
            name: "probe".into(),
            threshold: 1.0,
            comparator: "<=".into(),
            unit: "x".into(),
            tier: "any".into(),
            source: "probe:value".into(),
            informational: false,
        }]
    }

    /// M4-S16: a declared row that never reported its write amplification
    /// makes the whole report invalid — and the refusal happens *before*
    /// any file is written, so no unreported report can be cited later.
    #[test]
    fn a_row_without_write_amplification_refuses_the_report() {
        let dir = std::env::temp_dir().join(format!("inf-bench-wa-{}", std::process::id()));
        let root = dir.to_str().expect("utf-8 temp path");
        let mut m = Measurements::owing(Reader::ALL);
        m.set("probe:value", 0.5);
        m.row_open("silent row");
        let err = report::finish(
            "m4",
            &one_gate(),
            &m,
            &EnvFacts::quiet(),
            &RunNodes::for_test(false),
            root,
            "unit test",
        )
        .expect_err("an unreported row is refused");
        assert!(err.contains("silent row"), "{err}");
        assert!(err.contains("invalid row"), "{err}");
        assert!(!dir.exists(), "the refusal must not leave a report directory behind");

        // The same run with the disposition filled writes its report.
        m.row_write_amp("n/a (no tiered namespace)");
        report::finish(
            "m4",
            &one_gate(),
            &m,
            &EnvFacts::quiet(),
            &RunNodes::for_test(false),
            root,
            "unit test",
        )
        .expect("reported");
        assert!(dir.exists(), "the reported run wrote its artifact");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// M4.5-S35 (2026-08-21): a binding run or a FUA arm on a memory
    /// filesystem refuses before any row runs; a non-memory root admits.
    /// (Linux-only facts: `/proc/self/mounts` and the fstype of `/`.)
    #[test]
    #[cfg(target_os = "linux")]
    fn device_root_admission_refuses_memory_filesystems_for_binding_and_fua_runs() {
        let root_fs = fs_type_of(std::path::Path::new("/")).expect("the root mount is listed");
        assert!(!root_fs.is_empty());
        // A path that does not exist yet resolves through its ancestors.
        assert_eq!(fs_type_of(std::path::Path::new("/definitely/not/here")), Some(root_fs));
        assert!(is_memory_fs("tmpfs") && is_memory_fs("ramfs") && !is_memory_fs("ext4"));

        let (bools, values) = GATE_RUN_FLAGS;
        let fua =
            Flags::parse(&["--barrier-class".into(), "fua".into()], bools, values).expect("flags");
        let plain = Flags::parse(&[], bools, values).expect("flags");
        let Some(tmpfs) = ["/dev/shm", "/run", "/tmp"]
            .into_iter()
            .map(std::path::Path::new)
            .find(|p| fs_type_of(p).is_some_and(|t| is_memory_fs(&t)))
        else {
            eprintln!("no memory filesystem mounted — refusal legs skipped");
            return;
        };
        let err = admit_device_root(&plain, tmpfs, true).expect_err("binding on tmpfs refuses");
        assert!(err.contains("binding"), "{err}");
        let err = admit_device_root(&fua, tmpfs, false).expect_err("fua on tmpfs refuses");
        assert!(err.contains("memcpy"), "{err}");
        // Dev-tier non-FUA on tmpfs admits (disclosed by the caller).
        assert!(is_memory_fs(&admit_device_root(&plain, tmpfs, false).expect("admitted")));
        // A non-memory root admits in every mode.
        let home = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
        if !fs_type_of(home).is_some_and(|t| is_memory_fs(&t)) {
            admit_device_root(&fua, home, true).expect("device root admits a binding fua run");
        }
    }
}
