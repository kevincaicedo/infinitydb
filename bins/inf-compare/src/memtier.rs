//! Drive `memtier_benchmark` and parse its `--json-out-file` output.
//!
//! Run-level numbers come from `ALL STATS / Totals` (always present, even for a
//! pure 1:0 or 0:1 ratio). Percentiles come from the `Percentile Latencies`
//! aggregate, never a per-second `Time-Serie` bucket. Latencies are
//! milliseconds, as memtier reports them.

use std::path::Path;
use std::process::Stdio;

use crate::affinity::{self, CpuRange};
use crate::json::Json;
use crate::workload::{Kind, Workload};

/// One memtier invocation's measured result.
#[derive(Clone, Copy, Debug)]
pub struct Metrics {
    pub ops_per_sec: f64,
    pub avg_ms: f64,
    pub p50_ms: f64,
    pub p99_ms: f64,
    pub p999_ms: f64,
    /// Worst request latency memtier reported (`Max Latency`), when the
    /// build exposes it — the S27 D5 figure an offered-rate row is
    /// measured by (M4.5-S40); `None` on builds without it.
    pub max_ms: Option<f64>,
    /// The offered rate this row was paced at (total ops/s, all
    /// connections), `None` for a closed-loop row. Latency under a
    /// pacer is measured by memtier from the intended send instant of
    /// each request only insofar as its pacer sleeps between requests —
    /// the achieved/offered ratio beside it is the saturation check.
    pub offered_ops_per_sec: Option<u64>,
}

/// Parameters shared by every memtier run in a campaign.
#[derive(Clone, Copy, Debug)]
pub struct Plan<'a> {
    pub host: &'a str,
    pub cpus: Option<CpuRange>,
    pub port: u16,
    pub threads: u16,
    pub clients: usize,
    pub duration: u64,
    pub data_size: usize,
    pub keyspace: u64,
    /// Offered rate in total ops/s across every connection (M4.5-S40):
    /// memtier's `--rate-limiting` is *per connection*, so the row
    /// divides by `threads × clients` (rounded up — the achieved figure
    /// is disclosed, never assumed). `None` = closed loop.
    pub rate: Option<u64>,
}

impl Plan<'_> {
    /// memtier's per-connection rate for the plan's offered rate.
    pub fn per_conn_rate(&self) -> Option<u64> {
        let conns = u64::from(self.threads) * self.clients as u64;
        self.rate.map(|rate| rate.div_ceil(conns.max(1)))
    }
}

/// Run one timed workload at `pipeline` depth; parse `json_path`.
pub fn run(plan: &Plan, wl: &Workload, pipeline: u32, json_path: &Path) -> Result<Metrics, String> {
    invoke(&run_args(plan, wl.kind, pipeline, json_path)?, plan.cpus)?;

    let file = std::fs::File::open(json_path)
        .map_err(|e| format!("read memtier json {}: {e}", json_path.display()))?;
    let json = Json::read(file).map_err(|error| error.to_string())?;
    metrics_of(&json, plan.rate)
}

/// The arguments of one timed run of a lane.
fn run_args(
    plan: &Plan,
    kind: Kind,
    pipeline: u32,
    json_path: &Path,
) -> Result<Vec<String>, String> {
    let mut args = base_args(plan);
    match kind {
        Kind::Ratio { ratio, expiry } => {
            args.extend(["--ratio".into(), ratio.into(), "--key-pattern".into(), "R:R".into()]);
            if let Some(range) = expiry {
                args.extend(["--expiry-range".into(), range.into()]);
            }
        }
        Kind::Command { command } => {
            args.extend([
                "--command".into(),
                command.into(),
                // The lane's text is its whole key: memtier's own prefix,
                // `memtier-` unless told, would stand between it and the
                // number, and name no key the preload wrote.
                "--key-prefix".into(),
                String::new(),
                "--command-key-pattern".into(),
                "R".into(),
            ]);
        }
        Kind::Memory => return Err("memory workload is measured via fill(), not run()".into()),
    }
    if pipeline > 1 {
        args.extend(["--pipeline".into(), pipeline.to_string()]);
    }
    args.extend([
        "--print-percentiles".into(),
        "50,99,99.9".into(),
        "--json-out-file".into(),
        json_path.display().to_string(),
    ]);
    Ok(args)
}

/// A run's aggregate, out of memtier's JSON.
fn metrics_of(json: &Json, rate: Option<u64>) -> Result<Metrics, String> {
    let pct = ["ALL STATS", "Totals", "Percentile Latencies"];
    let metrics = Metrics {
        ops_per_sec: json.num_at(&["ALL STATS", "Totals", "Ops/sec"])?,
        avg_ms: json.num_at(&["ALL STATS", "Totals", "Average Latency"])?,
        p50_ms: json.num_at(&[pct[0], pct[1], pct[2], "p50.00"])?,
        p99_ms: json.num_at(&[pct[0], pct[1], pct[2], "p99.00"])?,
        p999_ms: json.num_at(&[pct[0], pct[1], pct[2], "p99.90"])?,
        max_ms: json
            .get(&["ALL STATS", "Totals", "Max Latency"])
            .map(|_| json.num_at(&["ALL STATS", "Totals", "Max Latency"]))
            .transpose()?,
        offered_ops_per_sec: rate,
    };
    for value in [
        metrics.ops_per_sec,
        metrics.avg_ms,
        metrics.p50_ms,
        metrics.p99_ms,
        metrics.p999_ms,
        metrics.max_ms.unwrap_or(0.0),
    ] {
        if !value.is_finite() || value < 0.0 {
            return Err("memtier metrics must be finite and nonnegative".into());
        }
    }
    Ok(metrics)
}

/// Sequential write pass to populate the keyspace (GET fill, memory fill). No
/// JSON parsed — this is setup, not a measured row. Never paced: the
/// fill is setup, the rate belongs to the measured row alone.
pub fn fill(plan: &Plan, secs: u64) -> Result<(), String> {
    let mut args = base_args(&Plan { rate: None, ..*plan });
    if let Some(pos) = args.iter().position(|a| a == "--test-time") {
        args[pos + 1] = secs.to_string();
    }
    args.extend(["--ratio".into(), "1:0".into(), "--key-pattern".into(), "S:S".into()]);
    invoke(&args, plan.cpus)
}

/// Flags every run shares: target, concurrency, time, value size, keyspace.
fn base_args(plan: &Plan) -> Vec<String> {
    let mut args = vec![
        "-s".into(),
        plan.host.to_string(),
        "-p".into(),
        plan.port.to_string(),
        "--protocol".into(),
        "redis".into(),
        "-t".into(),
        plan.threads.to_string(),
        "-c".into(),
        plan.clients.to_string(),
        "--test-time".into(),
        plan.duration.to_string(),
        "--data-size".into(),
        plan.data_size.to_string(),
        "--key-maximum".into(),
        plan.keyspace.to_string(),
        "--random-data".into(),
        "--hide-histogram".into(),
    ];
    if let Some(per_conn) = plan.per_conn_rate() {
        args.extend(["--rate-limiting".into(), per_conn.to_string()]);
    }
    args
}

fn invoke(args: &[String], cpus: Option<CpuRange>) -> Result<(), String> {
    let status = affinity::command("memtier_benchmark", cpus)
        .args(args)
        .stdout(Stdio::null())
        .stderr(Stdio::inherit())
        .status()
        .map_err(|e| format!("run memtier_benchmark: {e} (is it on PATH?)"))?;
    if status.success() { Ok(()) } else { Err(format!("memtier_benchmark exited with {status}")) }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::workload;

    const PLAN: Plan<'_> = Plan {
        host: "127.0.0.1",
        cpus: None,
        port: 7_000,
        threads: 8,
        clients: 8,
        duration: 5,
        data_size: 64,
        keyspace: 1_000,
        rate: None,
    };

    fn argument(args: &[String], flag: &str) -> String {
        let at = args.iter().position(|arg| arg == flag);
        args[at.unwrap_or_else(|| panic!("no {flag} in {args:?}")) + 1].clone()
    }

    fn argv(lane: &Workload, pipeline: u32) -> Vec<String> {
        run_args(&PLAN, lane.kind, pipeline, Path::new("out.json")).expect("a timed lane")
    }

    /// A lane's text names its whole key: memtier's own prefix is off, else
    /// `k:__key__` reads `k:memtier-7`, which no preload wrote.
    #[test]
    fn a_command_lane_sends_no_prefix_of_memtiers() {
        let mut commands = 0;
        for lane in workload::catalog() {
            match lane.kind {
                Kind::Command { .. } => {
                    assert_eq!(argument(&argv(lane, 1), "--key-prefix"), "", "{}", lane.name);
                    commands += 1;
                }
                Kind::Ratio { .. } => {
                    assert!(!argv(lane, 1).iter().any(|arg| arg == "--key-prefix"));
                }
                Kind::Memory => {
                    assert!(run_args(&PLAN, lane.kind, 1, Path::new("out.json")).is_err());
                }
            }
        }
        assert_eq!(commands, 4);
    }
}
