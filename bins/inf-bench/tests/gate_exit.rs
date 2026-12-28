#![allow(
    clippy::disallowed_methods,
    reason = "test-only: filesystem fixtures outside cell code (ADR-0144 D5)"
)]
//! Exercise CLI verdicts with short workloads and synthetic server fixtures.
#![cfg(unix)]

#[path = "../../infinityd/tests/support/hang.rs"]
mod hang;

use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::process::{Command, Output};

// Each test runs the gate CLI against fixture servers it loads with many
// connections over timed windows: two at once would share the CPUs and slow
// each other's windows. The lock keeps the tests apart where they are threads
// of this process (`cargo test`); under nextest each is a process of its own,
// and the group of one thread does.
// nextest-group: gate-exit
#[allow(clippy::disallowed_types, reason = "serialize high-connection CLI fixtures in this test")]
static SERIAL: std::sync::Mutex<()> = std::sync::Mutex::new(());

#[test]
fn every_gate_flow_refuses_errors_before_consuming_a_measurement() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    for (milestone, refusal) in [("m0", "ERR"), ("m1", "OOM"), ("m2", "BUSY")] {
        let fixture = Fixture::new(&format!("refusal-{milestone}"), "external:unmeasured", true);
        let mut command = fixture.command_for(milestone, "0", "1");
        command.arg("--skip-fill").env("INF_GATE_TEST_REFUSAL", refusal);
        if milestone == "m2" {
            command.arg("--only-always").arg("--data-root").arg(&fixture.0);
        }
        let output = command.output().unwrap();
        assert_eq!(output.status.code(), Some(1), "{output:?}");
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(stderr.contains("error replies under load"), "{output:?}");
        assert!(stderr.contains(&format!("-{refusal} fixture refused")), "{output:?}");
        assert!(!String::from_utf8_lossy(&output.stdout).contains("generator saturation:"));
    }
}

#[test]
fn zero_replicates_refuse_before_running_any_milestone() {
    for milestone in ["m0", "m1", "m2", "m4", "m4.5"] {
        let output = Command::new(env!("CARGO_BIN_EXE_inf-bench"))
            .args(["gate-run", milestone, "--replicates", "0"])
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(1));
        assert!(String::from_utf8_lossy(&output.stderr).contains("--replicates must be >= 1"));
    }
}

struct Fixture(PathBuf);

impl Fixture {
    fn new(name: &str, source: &str, informational: bool) -> Self {
        let (threshold, comparator) =
            if source == "tripwire:loop_iter_p999_us" { (500, "<") } else { (1, "<=") };
        // The one row of a run is its own: `m0`'s, or the always row's that reads its spawns.
        let reader = match source {
            "tripwire:spawn_retries" => "gate-run m2 --only-always",
            _ => "gate-run m0",
        };
        let root =
            std::env::temp_dir().join(format!("inf-bench-gate-{}-{name}", std::process::id()));
        std::fs::create_dir(&root).unwrap();
        for name in ["server", "redis", "dragonfly"] {
            let path = root.join(name);
            std::fs::write(&path, include_str!("fixtures/gate_server.py")).unwrap();
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700)).unwrap();
        }
        std::fs::write(
            root.join("gates.toml"),
            format!(
                "[[gate]]\nid = \"probe\"\nname = \"probe\"\nthreshold = {threshold}\n\
             comparator = \"{comparator}\"\n\
             tier = \"linux-reference-box\"\nsource = \"{source}\"\n\
             reader = \"{reader}\"\ninformational = {informational}\n"
            ),
        )
        .unwrap();
        Self(root)
    }

    fn command(&self) -> Command {
        self.command_for("m0", "0", "1")
    }

    fn command_for(&self, milestone: &str, duration: &str, cells: &str) -> Command {
        self.command_with_replicates(milestone, duration, cells, "1")
    }

    fn command_with_replicates(
        &self,
        milestone: &str,
        duration: &str,
        cells: &str,
        replicates: &str,
    ) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_inf-bench"));
        command.args([
            "gate-run",
            milestone,
            "--unsafe-env",
            "--allow-dirty",
            "--cells",
            cells,
            "--duration",
            duration,
            "--replicates",
            replicates,
            "--fill-keys",
            "0",
        ]);
        for (flag, path) in [
            ("--gates", "gates.toml"),
            ("--infinityd-bin", "server"),
            ("--dragonfly-bin", "dragonfly"),
            ("--redis-bin", "redis"),
            ("--artifacts-root", "out"),
        ] {
            command.arg(flag).arg(self.0.join(path));
        }
        command
    }

    fn report(&self) -> String {
        let dir = std::fs::read_dir(self.0.join("out")).unwrap().next().unwrap().unwrap();
        std::fs::read_to_string(dir.path().join("report.md")).unwrap()
    }

    /// The report `output` wrote. `gate-run` makes `out` as it writes the report, so a run that
    /// ends ahead of it has its reason on stderr alone.
    fn report_of(&self, output: &Output) -> String {
        assert!(self.0.join("out").is_dir(), "gate-run ended ahead of its report: {output:?}");
        self.report()
    }

    fn assert_failed(&self, output: &Output, reason: &str) {
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert_eq!(output.status.code(), Some(1), "{stderr}");
        assert!(stderr.contains(reason), "{stderr}");
        let report = self.report();
        assert!(report.contains("NOT citation-grade"), "{report}");
        assert!(report.contains(reason), "{report}");
        assert!(!report.contains("status: COMPLETE"), "{report}");
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        std::fs::remove_dir_all(&self.0).unwrap();
    }
}

#[test]
fn unmeasured_stop_exits_one_with_an_incomplete_report() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let fixture = Fixture::new("missing", "external:unmeasured", false);
    let output = fixture.command().arg("--skip-fill").output().unwrap();
    fixture.assert_failed(&output, "unmeasured STOP gate(s): probe (external:unmeasured)");
}

#[test]
fn loop_gate_uses_loaded_buckets_instead_of_the_cheap_lifetime_percentile() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let fixture = Fixture::new("loop-dilution", "tripwire:loop_iter_p999_us", false);
    let output = fixture
        .command_for("m0", "0", "2")
        .arg("--skip-fill")
        .env("INF_GATE_TEST_LOOP", "diluted")
        .output()
        .unwrap();
    let report = fixture.report();
    assert!(report.contains("| 1007.00 | FAIL"), "{report}\n{output:?}");
    assert!(report.contains("loop window rep 0 cell 1"), "{report}");
}

#[test]
fn loop_gate_refuses_a_counter_rollback_in_the_release_binary() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let fixture = Fixture::new("loop-rollback", "tripwire:loop_iter_p999_us", false);
    let output = fixture
        .command()
        .arg("--skip-fill")
        .env("INF_GATE_TEST_LOOP", "rollback")
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(1));
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("non-monotone raw_submits"),
        "{output:?}"
    );
}

#[test]
fn loop_gate_keeps_the_worst_replicate_and_excludes_inter_replicate_history() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let fixture = Fixture::new("loop-replicates", "tripwire:loop_iter_p999_us", false);
    let output = fixture
        .command_with_replicates("m0", "0", "2", "2")
        .arg("--skip-fill")
        .env("INF_GATE_TEST_LOOP", "early-slow")
        .output()
        .unwrap();
    let report = fixture.report();
    assert!(report.contains("| 1007.00 | FAIL"), "{report}\n{output:?}");
    assert!(report.contains("loop window rep 1 cell 1: 2000000 samples, p999 0 us"), "{report}");
}

#[test]
fn loop_gate_refuses_invalid_and_oversized_snapshots() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    for (mode, reason) in [
        ("missing", "missing loop_histogram_schema"),
        ("malformed", "unsupported loop histogram schema"),
        ("duplicate", "duplicate loop histogram field"),
        ("stale", "stale loop histogram snapshot"),
        ("oversized", "reply exceeds byte budget"),
    ] {
        let fixture = Fixture::new(&format!("loop-{mode}"), "tripwire:loop_iter_p999_us", false);
        let output =
            fixture.command().arg("--skip-fill").env("INF_GATE_TEST_LOOP", mode).output().unwrap();
        assert_eq!(output.status.code(), Some(1), "{output:?}");
        assert!(String::from_utf8_lossy(&output.stderr).contains(reason), "{output:?}");
    }
}

#[test]
fn missing_dragonfly_exits_one_even_without_a_comparator_gate() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let fixture = Fixture::new("dragonfly", "tripwire:loop_iter_p999_us", false);
    std::fs::remove_file(fixture.0.join("dragonfly")).unwrap();
    let output = fixture.command().arg("--skip-fill").output().unwrap();
    fixture.assert_failed(&output, "Dragonfly comparator startup failed");
}

#[test]
fn missing_redis_exits_one_even_without_a_redis_gate() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let fixture = Fixture::new("redis", "tripwire:loop_iter_p999_us", false);
    std::fs::remove_file(fixture.0.join("redis")).unwrap();
    let output = fixture.command().arg("--skip-fill").output().unwrap();
    fixture.assert_failed(&output, "Redis A/B startup failed");
}

/// The reason lies past infinityd's VmRSS read, which needs `/proc`: off
/// Linux that read refuses first (the test below).
#[cfg(target_os = "linux")]
#[test]
fn redis_rss_startup_failure_is_fatal_after_successful_ab_startup() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let fixture = Fixture::new("redis-rss", "tripwire:loop_iter_p999_us", false);
    let output = fixture.command().env("INF_GATE_TEST_DISABLE_REDIS", "1").output().unwrap();
    fixture.assert_failed(&output, "Redis RSS startup failed");
    assert!(!fixture.report().contains("Redis A/B startup failed"));
}

/// Off Linux there is no `/proc` to read VmRSS from: the fill's read
/// refuses the run, never an RSS a `<=` gate could pass. The refusal ends
/// the run before its report, so nothing is left to cite.
#[cfg(not(target_os = "linux"))]
#[test]
fn off_linux_the_fill_rss_read_refuses_the_run() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let fixture = Fixture::new("rss-off-linux", "tripwire:loop_iter_p999_us", false);
    let output = fixture.command().output().unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(1), "{stderr}");
    assert!(stderr.contains("infinityd RSS after the fill:"), "{stderr}");
    assert!(!fixture.0.join("out").exists(), "an aborted run wrote a report: {stderr}");
}

#[test]
fn zero_duration_cannot_certify_a_generator_even_when_numeric_gates_pass() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    for (name, source, informational) in [
        ("complete", "tripwire:loop_iter_p999_us", false),
        ("informational", "external:unmeasured", true),
    ] {
        let fixture = Fixture::new(name, source, informational);
        let output = fixture.command().arg("--skip-fill").output().unwrap();
        fixture.assert_failed(&output, "generator saturation:");
        assert!(fixture.report().contains("UNMEASURED"));
        for row in [
            "m0 pipelined",
            "m0 routing natural",
            "m0 routing all-local",
            "m0 comparator infinityd",
            "m0 comparator Dragonfly",
            "m0 unpipelined infinityd",
            "m0 unpipelined Redis",
        ] {
            assert!(fixture.report().contains(&format!("| {row} | UNMEASURED |")));
        }
    }
}

/// The row whose dispositions the m2 test reads.
const ALWAYS_ROW: &str = "| m2 always grouped writes | ";

/// Judges one run's disposition by what its own report says, so no rate of
/// the box is in the verdict (ADR-0240 A1): the label is the one the printed
/// change calls for at 5 %, and the exit is 0 for `PLATEAU` alone. Answers
/// the label, or what contradicts.
fn disposition(report: &str, succeeded: bool) -> Result<&str, String> {
    let row = report.lines().find_map(|line| line.strip_prefix(ALWAYS_ROW)).ok_or("NO_ROW")?;
    let (label, detail) = row.split_once(" | ").ok_or("NO_LABEL")?;
    let change = detail
        .strip_prefix("throughput change ")
        .and_then(|rest| rest.split_once('%'))
        .and_then(|(change, _)| change.parse::<f64>().ok());
    // A change prints to 3 decimals: one that prints as the bound may be of either side.
    let fits = match (label, change) {
        ("PLATEAU", Some(change)) => change.abs() <= 5.0,
        ("GENERATOR-LIMITED", Some(change)) => change >= 5.0,
        ("INCONCLUSIVE", Some(change)) => change <= -5.0,
        ("UNMEASURED", change) => change.is_none(),
        _ => false,
    };
    if !fits {
        return Err(format!("WRONG_LABEL: {label} for {detail}"));
    }
    if succeeded != (label == "PLATEAU") {
        return Err(format!("WRONG_EXIT: success {succeeded} for {label}"));
    }
    Ok(label)
}

#[test]
fn a_disposition_that_contradicts_its_report_is_refused() {
    let report = |label: &str, detail: &str| format!("x\n{ALWAYS_ROW}{label} | {detail} |\ny");
    for (label, detail, succeeded) in [
        ("PLATEAU", "throughput change -4.999%; c", true),
        ("PLATEAU", "throughput change +5.000%; c", true),
        ("GENERATOR-LIMITED", "throughput change +5.000%; c", false),
        ("INCONCLUSIVE", "throughput change -31.250%; c", false),
        ("UNMEASURED", "probe: no finite positive throughput sample; c", false),
    ] {
        assert_eq!(disposition(&report(label, detail), succeeded), Ok(label));
    }
    for (label, detail, succeeded, red) in [
        ("PLATEAU", "throughput change +5.001%; c", true, "WRONG_LABEL"),
        ("PLATEAU", "throughput change -50.000%; c", true, "WRONG_LABEL"),
        ("GENERATOR-LIMITED", "throughput change +0.100%; c", false, "WRONG_LABEL"),
        ("INCONCLUSIVE", "throughput change +9.000%; c", false, "WRONG_LABEL"),
        ("UNMEASURED", "throughput change +0.100%; c", false, "WRONG_LABEL"),
        ("PLATEAU", "no change printed; c", true, "WRONG_LABEL"),
        ("PLATEAU", "throughput change +0.100%; c", false, "WRONG_EXIT"),
        ("GENERATOR-LIMITED", "throughput change +50.000%; c", true, "WRONG_EXIT"),
    ] {
        let report = report(label, detail);
        let read = disposition(&report, succeeded);
        assert!(read.as_ref().is_err_and(|err| err.starts_with(red)), "{label} {detail}: {read:?}");
    }
    assert_eq!(disposition("no row", true), Err("NO_ROW".to_owned()));
}

// nextest-alone: about 34 s. A live rate decides how many runs its first two
// modes take, so the CPU that sibling test processes take would cost it runs
// of 8 s each, never its verdict (ADR-0200 D7, ADR-0240 A1).
#[test]
fn m2_only_always_probes_and_enforces_measured_dispositions() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    for (mode, expected) in [
        ("plateau", "PLATEAU"),
        ("limited", "GENERATOR-LIMITED"),
        ("error", "UNMEASURED"),
        ("disconnect", "UNMEASURED"),
    ] {
        let deadline = hang::Deadline::hang("a run that reads its mode's disposition");
        for tries in 1.. {
            let fixture = Fixture::new(&format!("{mode}-{tries}"), "tripwire:spawn_retries", false);
            let output = fixture
                .command_for("m2", "3", "1")
                .arg("--only-always")
                .arg("--data-root")
                .arg(&fixture.0)
                .env("INF_GATE_TEST_PROBE", mode)
                .output()
                .unwrap();
            let report = fixture.report_of(&output);
            let valid = output.status.success();
            let read = disposition(&report, valid)
                .unwrap_or_else(|err| panic!("{mode}: {err}\n{report}\n{output:?}"));
            assert!(report.contains("64 -> 96"));
            assert!(report.contains("generator m2 always grouped writes baseline"));
            assert!(report.contains("always row: 100 gated acks / 10 fsyncs"), "{report}");
            assert_eq!(report.contains("status: COMPLETE"), valid);
            if !valid {
                fixture.assert_failed(&output, "generator saturation:");
            }
            if read == expected {
                break;
            }
            deadline.check(|| format!("{mode}: none of {tries} runs read {expected}: {report}"));
        }
    }
}

#[test]
fn m1_binary_counts_a_four_cell_node_total_once() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let fixture = Fixture::new("m1-memory", "external:unmeasured", true);
    let output = fixture
        .command_for("m1", "0", "4")
        .args([
            "--storm-keys",
            "1",
            "--flushall-keys",
            "1",
            "--maxmemory-mb",
            "16",
            "--subs",
            "1",
            "--sub-channels",
            "1",
            "--skip-fill",
        ])
        .output()
        .unwrap();
    fixture.assert_failed(&output, "generator saturation:");
    let report = fixture.report();
    assert!(report.contains("logical 508 B vs limit 16777216 B"), "{report}");
    assert!(report.contains("resident incl. slack/buffers: 4096 B"), "{report}");
    for row in ["m1 baseline", "m1 TTL-heavy", "m1 eviction pressure", "m1 KV under pubsub"] {
        assert!(report.contains(&format!("| {row} |")), "{report}");
    }
}

#[test]
fn m2_only_everysec_requires_both_namespace_probes() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let fixture = Fixture::new("m2-everysec", "external:unmeasured", true);
    let output = fixture
        .command_for("m2", "0", "1")
        .arg("--only-everysec")
        .arg("--data-root")
        .arg(&fixture.0)
        .output()
        .unwrap();
    fixture.assert_failed(&output, "generator saturation:");
    let report = fixture.report();
    for name in ["m2 everysec memory arm", "m2 everysec durable arm"] {
        assert!(report.contains(&format!("| {name} | UNMEASURED |")), "{report}");
    }
}

/// The attribution row reads VmRSS through `/proc`, so off Linux the run
/// refuses there, before the checkpoint-pressure rows.
#[cfg(target_os = "linux")]
#[test]
fn m2_full_flow_disposes_memory_durable_and_checkpoint_arms() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let fixture = Fixture::new("m2-full", "external:unmeasured", true);
    let output = fixture
        .command_for("m2", "0", "1")
        .args(["--pressure-replicates", "1", "--attribution-keys", "1"])
        .arg("--baseline-bin")
        .arg(fixture.0.join("server"))
        .arg("--data-root")
        .arg(&fixture.0)
        .output()
        .unwrap();
    fixture.assert_failed(&output, "generator saturation:");
    let report = fixture.report();
    for row in [
        "pipelined 1:10 (M0 gate mix)",
        "unpipelined 512-conn (M0 gate mix)",
        "ttl-heavy 1:1 writes (M1 gate mix)",
    ] {
        for arm in ["m2", "m1-baseline"] {
            assert!(report.contains(&format!("| m2 {row} {arm} | UNMEASURED |")), "{report}");
        }
    }
    for row in [
        "m2 always grouped writes",
        "m2 everysec memory arm",
        "m2 everysec durable arm",
        "m2 ckpt-pressure baseline rep 0",
        "m2 ckpt-pressure pressure rep 0",
    ] {
        assert!(report.contains(&format!("| {row} | UNMEASURED |")), "{report}");
    }
}
