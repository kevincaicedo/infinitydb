//! Drive `memtier_benchmark` and parse its `--json-out-file` output.
//!
//! Run-level numbers come from `ALL STATS / Totals` (always present, even for a
//! pure 1:0 or 0:1 ratio). Percentiles come from the `Percentile Latencies`
//! aggregate, never a per-second `Time-Serie` bucket. Latencies are
//! milliseconds, as memtier reports them.

use std::io::{BufRead, BufReader, Write, stderr};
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
    /// Mean bytes of a reply; `None` on builds that do not split received
    /// bytes from sent ones.
    pub reply_bytes: Option<f64>,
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
    let metrics = metrics_of(&json, plan.rate)?;
    full_replies(&metrics, wl)?;
    Ok(metrics)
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
        Kind::Command { command, reply_bytes_min: _ } => {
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
    let ops_per_sec = json.num_at(&["ALL STATS", "Totals", "Ops/sec"])?;
    let pct = ["ALL STATS", "Totals", "Percentile Latencies"];
    let metrics = Metrics {
        ops_per_sec,
        avg_ms: json.num_at(&["ALL STATS", "Totals", "Average Latency"])?,
        p50_ms: json.num_at(&[pct[0], pct[1], pct[2], "p50.00"])?,
        p99_ms: json.num_at(&[pct[0], pct[1], pct[2], "p99.00"])?,
        p999_ms: json.num_at(&[pct[0], pct[1], pct[2], "p99.90"])?,
        max_ms: json
            .get(&["ALL STATS", "Totals", "Max Latency"])
            .map(|_| json.num_at(&["ALL STATS", "Totals", "Max Latency"]))
            .transpose()?,
        offered_ops_per_sec: rate,
        reply_bytes: received_kib(json).map(|kib| kib * 1_024.0 / ops_per_sec),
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

/// KiB received a second, over the run's commands. Never from `Totals`, whose
/// figure for an arbitrary command holds the bytes sent too: there a lane of
/// nulls reads as long as its requests.
fn received_kib(json: &Json) -> Option<f64> {
    let Json::Obj(sections) = json.get(&["ALL STATS"])? else { return None };
    let commands = sections.iter().filter(|(name, _)| name != "Totals");
    let received = commands.filter_map(|(_, of)| of.get(&["KB/sec RX"]).and_then(Json::as_f64));
    received.reduce(|sum, kib| sum + kib)
}

/// What memtier's two printed decimals can take off its KiB a second.
const PRINTED_KIB: f64 = 0.01;

/// Refuses a run whose mean reply is short of what its lane's holds: a point
/// that found nothing and a page cut short are answered faster than the ones
/// the lane is for.
fn full_replies(metrics: &Metrics, wl: &Workload) -> Result<(), String> {
    let Kind::Command { command: _, reply_bytes_min: least } = wl.kind else {
        return Ok(());
    };
    let read = metrics.reply_bytes.unwrap_or(0.0);
    let rounding = PRINTED_KIB * 1_024.0 / metrics.ops_per_sec;
    // Written so that no reading at all, a NaN, is refused too.
    if read + rounding >= least as f64 {
        return Ok(());
    }
    Err(format!("{}: a mean reply of {read:.0} bytes, its lane's holds {least} or more", wl.name))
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
    let mut child = affinity::command("memtier_benchmark", cpus)
        .args(args)
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("run memtier_benchmark: {e} (is it on PATH?)"))?;
    let refused = child.stderr.take().map(|said| relay(BufReader::new(said), &mut stderr()));
    let status = child.wait().map_err(|e| format!("wait for memtier_benchmark: {e}"))?;
    if !status.success() {
        return Err(format!("memtier_benchmark exited with {status}"));
    }
    match refused.unwrap_or_default() {
        Refused { count: 0, .. } => Ok(()),
        Refused { count, first } => {
            Err(format!("{count} error replies counted as operations, the first: {first}"))
        }
    }
}

/// The error replies a run read, which memtier counts as operations and names
/// on its stderr alone, a line each.
#[derive(Debug, Default, PartialEq, Eq)]
struct Refused {
    count: u64,
    first: String,
}

/// Passes `from` on to `to`, a line or a progress mark (a carriage return) at
/// a time, and keeps the error replies back but for the first.
fn relay(mut from: impl BufRead, to: &mut impl Write) -> Refused {
    let mut refused = Refused::default();
    let mut line = Vec::new();
    loop {
        // A read that fails ends the relay as an end of file does: how the
        // run went is its exit status.
        let chunk = from.fill_buf().unwrap_or_default();
        let end = chunk.iter().position(|byte| matches!(byte, b'\n' | b'\r'));
        let used = end.map_or(chunk.len(), |at| at + 1);
        line.extend_from_slice(&chunk[..used]);
        from.consume(used);
        if end.is_none() && used > 0 {
            continue;
        }
        if line.windows(ERROR_REPLY.len()).any(|at| at == ERROR_REPLY) {
            refused.count += 1;
            if refused.count == 1 {
                refused.first = String::from_utf8_lossy(&line).trim().to_string();
            }
        } else {
            let _ = to.write_all(&line);
        }
        line.clear();
        if used == 0 {
            return refused;
        }
    }
}

/// What memtier's stderr says of a reply that is an error.
const ERROR_REPLY: &[u8] = b"handle error response";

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

    fn lane(name: &str) -> Workload {
        workload::select(name).expect("a lane")[0]
    }

    fn argument(args: &[String], flag: &str) -> String {
        let at = args.iter().position(|arg| arg == flag);
        args[at.unwrap_or_else(|| panic!("no {flag} in {args:?}")) + 1].clone()
    }

    fn argv(lane: &Workload, pipeline: u32) -> Vec<String> {
        run_args(&PLAN, lane.kind, pipeline, Path::new("out.json")).expect("a timed lane")
    }

    /// What memtier is given, whole: it writes the drawn number over
    /// `__key__` and nothing else of the statement moves.
    #[test]
    fn the_query_lanes_statements_byte_for_byte() {
        for (name, statement) in [
            ("ql-point", "INF.QL \"SELECT * FROM docs WHERE $key = 'd:__key__'\""),
            ("ql-range", "INF.QL \"SELECT * FROM docs WHERE n >= __key__\""),
        ] {
            let args = argv(&lane(name), 16);
            assert_eq!(argument(&args, "--command"), statement);
            assert_eq!(argument(&args, "--command-key-pattern"), "R");
            assert_eq!(argument(&args, "--key-maximum"), "1000");
            assert_eq!(argument(&args, "--pipeline"), "16");
        }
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
        assert_eq!(commands, 6);
    }

    /// memtier counts an error reply as an operation: the relay counts them,
    /// keeps the first, and lets every other line and progress mark through.
    #[test]
    fn error_replies_are_counted_and_the_rest_passes() {
        let said = b"[RUN #1 10%]\r[RUN #1 20%]\rserver a:1 handle error response: -ERR one\n\
            server a:1 handle error response: -ERR two\nno newline at the end";
        let mut passed = Vec::new();
        // Two bytes a read: a line and its mark straddle the reads.
        let refused = relay(BufReader::with_capacity(2, &said[..]), &mut passed);
        let first = "server a:1 handle error response: -ERR one".to_string();
        assert_eq!(refused, Refused { count: 2, first });
        assert_eq!(passed, b"[RUN #1 10%]\r[RUN #1 20%]\rno newline at the end");
        assert_eq!(relay(&b"all well\n"[..], &mut Vec::new()), Refused::default());
    }

    /// memtier's file of a run of an arbitrary command: the command's own
    /// section holds the bytes received (`kib`), and the totals hold the
    /// request's among them, 60 B of each here.
    fn metrics(ops: f64, kib: Option<f64>) -> Metrics {
        let received = kib.map_or(String::new(), |kib| format!(r#""KB/sec RX":{kib:.2},"#));
        let whole = kib.unwrap_or(0.0) + ops * 60.0 / 1_024.0;
        let text = format!(
            r#"{{"ALL STATS":{{"Runtime":{{"Total duration":1}},
            "Inf.qls":{{{received}"Ops/sec":{ops:.2}}},
            "Totals":{{"KB/sec RX":{whole:.2},"Ops/sec":{ops:.2},"Average Latency":1,
            "Percentile Latencies":{{"p50.00":1,"p99.00":2,"p99.90":3}}}}}}}}"#
        );
        metrics_of(&Json::parse(&text).expect("json"), None).expect("metrics")
    }

    /// A lane's reply has a least size: points that found nothing and pages
    /// cut short are refused, and so is a build that prints no bytes.
    #[test]
    fn a_mean_reply_under_the_lanes_least_is_no_reading() {
        // A mean reply of `bytes`, at a rate memtier's two decimals hold it.
        let read = |bytes: f64| metrics(1_024.0, Some(bytes));
        let refused = |bytes, name| full_replies(&read(bytes), &lane(name)).unwrap_err();
        for (name, least) in [("ql-point", 1_055.0), ("ql-range", 104_200.0), ("json-get", 9.0)] {
            assert_eq!(read(least).reply_bytes, Some(least));
            assert_eq!(full_replies(&read(least), &lane(name)), Ok(()), "{name}");
            let short = refused(least - 0.02, name);
            assert!(short.starts_with(&format!("{name}: a mean reply of ")), "{short}");
        }
        assert!(refused(5.0, "json-get").contains("a mean reply of 5 bytes"), "nulls");
        assert!(full_replies(&metrics(100.0, None), &lane("ql-point")).is_err(), "no bytes read");
        assert_eq!(full_replies(&metrics(100.0, None), &lane("set")), Ok(()));
    }

    /// A run of two commands has a section of each, and its mean is over both.
    #[test]
    fn a_mean_reply_is_over_every_command_of_the_run() {
        let text = r#"{"ALL STATS":{"Runtime":{"Total duration":1},
            "Sets":{"KB/sec RX":1.0},"Gets":{"KB/sec RX":3.0},"Totals":{"KB/sec RX":90.0}}}"#;
        assert_eq!(received_kib(&Json::parse(text).expect("json")), Some(4.0));
    }

    /// memtier prints two decimals: full replies whose mean it rounded down
    /// are a reading, and the allowance is under one null in a thousand.
    #[test]
    fn the_printed_rounding_refuses_no_full_reply() {
        let of = |ops, kib| full_replies(&metrics(ops, Some(kib)), &lane("json-get"));
        // Nine bytes of each of 113,000 replies are 993.1640625 KiB.
        assert_eq!(of(113_000.0, 993.16), Ok(()), "nine bytes a reply, read 8.99996");
        assert!(of(113_000.0, 992.72).is_err(), "a null in a thousand");
    }
}
