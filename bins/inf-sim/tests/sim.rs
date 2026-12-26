//! M0-S20 ACs + the DST items E3/E5 deferred here.

use inf_fabric::MeshConfig;
use inf_sim::harness::Canary;
use inf_sim::net::Plant;
use inf_sim::{Scenario, run_scenario};

fn small(seed: u64) -> Scenario {
    Scenario {
        cells: 3,
        connections: 8,
        commands: 1_500,
        key_space: 64,
        pipelined_every: 4,
        ..Scenario::m0_smoke(seed)
    }
}

/// AC: same seed ⇒ byte-identical event traces across two runs (the
/// debug-vs-release leg runs via the CLI in CI / the artifact script).
#[test]
fn same_seed_same_trace() {
    let a = run_scenario(&small(0xC0FFEE));
    let b = run_scenario(&small(0xC0FFEE));
    assert!(a.ok(), "violations: {:?}", a.oracle_violations);
    assert_eq!(a.trace, b.trace, "trace must be byte-identical");
    assert_eq!(a.trace_hash, b.trace_hash);
    // And different seeds genuinely differ (the trace isn't degenerate).
    let c = run_scenario(&small(0xBEEF));
    assert_ne!(a.trace_hash, c.trace_hash);
}

/// AC: scenario `m0-smoke` — 3 cells, 100 sim connections, 10⁵ mixed
/// commands incl. cross-cell — oracle green. (The full-size run also
/// executes via the CLI for the artifact; this keeps a CI-sized guard.)
/// F-L19-04: the independent model answered most apply events, and
/// every event outside its vocabulary is a command the mix is known to
/// send that it does not claim (bindings, pub/sub, the surface legs the
/// audit oracle owns) — a mix it silently never checked cannot pass.
fn assert_shadow_covered(report: &inf_sim::SimReport, label: &str) {
    const OUTSIDE: &[&str] =
        &["SELECT", "INF.NS", "PUBLISH", "SUBSCRIBE", "PSUBSCRIBE", "UNSUBSCRIBE", "PUNSUBSCRIBE"];
    assert!(
        report.shadow_checked >= report.commands_done / 2,
        "{label}: the shadow model checked {} of {} commands",
        report.shadow_checked,
        report.commands_done
    );
    let unknown: Vec<&String> =
        report.shadow_unmodeled.keys().filter(|k| !OUTSIDE.contains(&k.as_str())).collect();
    assert!(unknown.is_empty(), "{label}: commands the shadow model does not know: {unknown:?}");
}

#[test]
fn m0_smoke_oracle_green() {
    let mut scenario = Scenario::m0_smoke(0xC0FFEE);
    scenario.commands = if cfg!(debug_assertions) { 20_000 } else { 100_000 };
    let report = run_scenario(&scenario);
    assert!(!report.stalled, "smoke stalled");
    assert!(report.oracle_violations.is_empty(), "{:?}", report.oracle_violations);
    assert_eq!(report.commands_done, scenario.commands);
    assert!(report.events >= scenario.commands, "apply events cover every command");
    assert_shadow_covered(&report, "m0-smoke");
}

/// ADR-0007 A1.1: 600 clients of one cell meet a turn of 512 receives, and
/// the same clients with a hundred commands between them cannot, though 500
/// of them hang up at once: that run says so, and is no pass.
#[test]
fn a_wide_turn_run_is_vacuous_without_a_wide_turn() {
    let run = |commands| run_scenario(&Scenario { commands, ..Scenario::m0_wide_turn(0xC0FFEE) });
    let wide = run(6_000);
    assert!(wide.ok(), "{:?}", wide.oracle_violations);
    let narrow = run(100);
    let said = format!("{:?}", narrow.oracle_violations);
    assert!(!narrow.ok() && said.contains("VACUOUS wide-turn-unengaged"), "{said}");
}

/// F-L19-04 at the length edges: the adversarial mix (254/255/256/300 B
/// keys, values to 64 KiB, over-bound MSET/MSETNX pairs, GETRANGE to
/// i64::MAX, SETRANGE offsets) agrees with the independent model too.
#[test]
fn m0_adversarial_agrees_with_the_independent_model() {
    let mut scenario = Scenario::m0_adversarial(0xBAD5EED);
    scenario.cells = 4;
    scenario.commands = if cfg!(debug_assertions) { 12_000 } else { 60_000 };
    let report = run_scenario(&scenario);
    assert!(!report.stalled, "adversarial stalled");
    assert!(report.oracle_violations.is_empty(), "{:?}", report.oracle_violations);
    assert_eq!(report.commands_done, scenario.commands);
    assert_shadow_covered(&report, "m0-adversarial");
}

/// AC: a planted lost-wakeup bug is caught by a seed within 1000 runs —
/// the harness has teeth. (Stall detection IS the catch: the suppressed
/// readiness edge starves a reply-waiting client forever.)
#[test]
fn planted_lost_wakeup_is_caught_within_1000_seeds() {
    for seed in 0..1_000u64 {
        let scenario = Scenario {
            cells: 2,
            connections: 4,
            commands: 400,
            key_space: 32,
            pipelined_every: 0,
            plant: Plant::LostWakeup,
            ..Scenario::m0_smoke(seed)
        };
        let report = run_scenario(&scenario);
        if report.stalled {
            println!("lost wakeup caught at seed {seed}");
            return;
        }
    }
    panic!("planted lost-wakeup survived 1000 seeds — the harness is blind");
}

/// Deferred from M0-S09: deadlock battery — all-to-all saturation under
/// tiny credit budgets, 10⁷ ops equivalent, no progress stall. Heavy:
/// release-tier run for the artifact (`cargo test -p inf-sim --release
/// -- --ignored`).
#[test]
#[ignore = "artifact run: release tier, ~10^7 ops"]
fn deadlock_battery_all_to_all_saturation() {
    let scenario = Scenario {
        cells: 4,
        connections: 64,
        commands: 10_000_000,
        key_space: 512,     // hot keyspace ⇒ heavy cross-cell traffic
        pipelined_every: 1, // every client pipelined ⇒ sustained pressure
        ..Scenario::m0_smoke(0xD00D)
    };
    let report = run_scenario(&scenario);
    assert!(!report.stalled, "deadlock battery stalled");
    assert!(report.oracle_violations.is_empty(), "{:?}", report.oracle_violations);
    assert_eq!(report.commands_done, scenario.commands);
}

/// Deferred from M0-S10/S16: 10⁶ ops under randomized key placement vs the
/// single-store oracle.
#[test]
#[ignore = "artifact run: release tier, 10^6 ops"]
fn cross_cell_million_op_oracle() {
    let scenario = Scenario {
        cells: 4,
        connections: 100,
        commands: 1_000_000,
        key_space: 10_000,
        pipelined_every: 3,
        ..Scenario::m0_smoke(0x5EED)
    };
    let report = run_scenario(&scenario);
    assert!(report.ok(), "violations: {:?}", report.oracle_violations);
    assert_eq!(report.commands_done, scenario.commands);
}

/// M1-S15 AC seed: the m1-cache scenario runs the pub/sub delivery oracle
/// (confirmed ⇒ reachable; per-publisher FIFO; exact final ledger), the TTL
/// slice (PEXPIRE in the mix under the apply oracle), and the quiescence
/// accounting reconciliation — all green, deterministically.
#[test]
fn m1_cache_oracle_green() {
    let mut scenario = Scenario::m1_cache(0xCAFE);
    scenario.commands = if cfg!(debug_assertions) { 12_000 } else { 60_000 };
    let report = run_scenario(&scenario);
    assert!(!report.stalled, "m1-cache stalled (delivery loss parks phase C)");
    assert!(report.oracle_violations.is_empty(), "{:?}", report.oracle_violations);
    assert_eq!(report.commands_done, scenario.commands);
    assert!(report.published > 0, "mix produced no PUBLISH traffic");
    // Every channel has ≥ 2 watchers (subscription plan), so deliveries
    // strictly exceed publishes when anything was published.
    assert!(report.delivered > report.published, "fan-out did not fan");
    assert_shadow_covered(&report, "m1-cache");
}

/// M1-S15: determinism holds with the pub/sub plane + subscribers active.
#[test]
fn m1_cache_same_seed_same_trace() {
    let mut scenario = Scenario::m1_cache(0xC0FFEE);
    scenario.commands = 6_000;
    let a = run_scenario(&scenario);
    let b = run_scenario(&scenario);
    assert!(a.ok(), "violations: {:?}", a.oracle_violations);
    assert_eq!(a.trace, b.trace, "trace must be byte-identical");
    assert_eq!((a.published, a.delivered), (b.published, b.delivered));
}

/// Review of 2026-08-30 (F-L19-05 surface half, F-L19-06 value half): the
/// surface scenario at four cells — `SELECT`ed and namespace-bound clients
/// replaying against the model's matching stores, concurrent `SCAN` walks
/// under the weak oracle, quiescent audits comparing served surface and
/// stored content (values, deadlines) — is oracle green, and its coverage
/// counters prove the audits and walks actually ran.
#[test]
fn m0_surface_oracle_green() {
    let mut scenario = Scenario::m0_surface(0xC0FFEE);
    scenario.cells = 4;
    scenario.commands = if cfg!(debug_assertions) { 12_000 } else { 40_000 };
    scenario.audit_every = 2_000;
    let report = run_scenario(&scenario);
    assert!(!report.stalled, "surface scenario stalled");
    assert!(report.oracle_violations.is_empty(), "{:?}", report.oracle_violations);
    assert_eq!(report.commands_done, scenario.commands);
    assert!(report.audits >= 3, "audits ran: {}", report.audits);
    assert!(report.scan_walks >= 1, "a concurrent SCAN walk completed");
    assert!(report.replays_skipped >= 1, "scatter legs reached the seam");
    assert_shadow_covered(&report, "m0-surface");
}

/// The content oracle has teeth for every damage class it claims to see
/// (F-L19-06's "planted-bug canary"): a key dropped from the model, a value
/// corrupted with the key set intact, a deadline dropped with key and value
/// intact — each caught at quiescence, naming the entry.
#[test]
fn content_oracle_catches_each_planted_canary() {
    for canary in [Canary::DropKey, Canary::CorruptValue, Canary::DropDeadline] {
        let scenario = Scenario {
            cells: 2,
            connections: 6,
            commands: 600,
            key_space: 48,
            pipelined_every: 3,
            canary,
            ..Scenario::m0_smoke(0x5EED)
        };
        let report = run_scenario(&scenario);
        assert!(!report.stalled, "{canary:?}: stalled");
        let hit = report
            .oracle_violations
            .iter()
            .any(|v| v.starts_with("content reconciliation failed (quiescence)"));
        assert!(hit, "{canary:?} went unnoticed: {:?}", report.oracle_violations);
        let class = match canary {
            Canary::None => unreachable!(),
            Canary::DropKey => "node-only: [Db(0):",
            Canary::CorruptValue => "value mismatches: [Db(0):",
            Canary::DropDeadline => "deadline mismatches: [Db(0):",
        };
        assert!(
            report.oracle_violations.iter().any(|v| v.contains(class)),
            "{canary:?} was reported in the wrong class: {:?}",
            report.oracle_violations
        );
    }
}

/// In an audited scenario the canary is planted before the final audit, so
/// the served-surface comparators (`DBSIZE`, the `SCAN` walk) must see a
/// dropped key over the wire too — not only the content fold.
#[test]
fn audit_oracle_catches_a_planted_canary_on_the_served_surface() {
    let scenario = Scenario {
        cells: 3,
        connections: 8,
        commands: 1_200,
        key_space: 40,
        audit_every: 400,
        canary: Canary::DropKey,
        ..Scenario::m0_surface(0xA0D17)
    };
    let report = run_scenario(&scenario);
    assert!(!report.stalled, "stalled");
    assert!(report.audits >= 2, "audits ran: {}", report.audits);
    let dbsize =
        report.oracle_violations.iter().any(|v| v.contains("final audit") && v.contains("DBSIZE"));
    let scan = report
        .oracle_violations
        .iter()
        .any(|v| v.contains("final audit") && v.contains("SCAN COUNT"));
    let content = report
        .oracle_violations
        .iter()
        .any(|v| v.starts_with("content reconciliation failed (final audit)"));
    assert!(
        dbsize && scan && content,
        "served-surface audit missed the dropped key (dbsize {dbsize}, scan {scan}, content \
             {content}): {:?}",
        report.oracle_violations
    );
}

/// The mesh flags refused at the flag: exit 2, the refusal named, nothing
/// run. `--fabric-credits` goes through the plane's mesh check against the
/// scenario's ring. The case past the reply headroom reads its premise from
/// the fabric's relation, and its line is matched whole: it names the
/// relation and prints no bound, since a bound printed beside the relation
/// would be a second statement of it. `--cells` is narrowed without
/// wrapping, so 65,537 is refused rather than read as 1.
#[test]
fn mesh_flags_are_refused_at_the_flag() {
    let ring = Scenario::m0_smoke(0).fabric;
    // 512 on the 1,024 ring passed before the progress term; 513 never did.
    let headroom = [512u32, 513].map(|credits| {
        let past = MeshConfig { data_credits: credits, ..ring };
        assert!(!past.has_reply_headroom(), "{credits} credits fit the scenario's ring: {ring:?}");
        format!(
            "inf-sim: --fabric-credits {credits}: ring_capacity {} has no reply headroom for \
             data_credits {credits} and progress_credits {}: the fabric's ring relation \
             (MeshConfig::has_reply_headroom) refuses the triple",
            ring.ring_capacity, ring.progress_credits
        )
    });
    // (flag, value, the refusal's text, whether that text is its whole line)
    let cases: [(&str, &str, &str, bool); 7] = [
        ("--fabric-credits", "0", "leaves no general window", false),
        ("--fabric-credits", "1", "leaves no general window", false),
        ("--fabric-credits", "512", &headroom[0], true),
        ("--fabric-credits", "513", &headroom[1], true),
        ("--fabric-credits", "4294967296", "is past 4294967295", false),
        ("--cells", "0", "must be >= 1", false),
        ("--cells", "65537", "must be <= 65535", false),
    ];
    for (flag, value, bound, whole_line) in cases {
        let output = std::process::Command::new(env!("CARGO_BIN_EXE_inf-sim"))
            .args(["--scenario", "m0-smoke", "--commands", "100", flag, value])
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert_eq!(output.status.code(), Some(2), "{flag} {value}: {stdout} {stderr}");
        assert!(stderr.contains(&format!("{flag} {value}")), "{flag} {value}: {stderr}");
        assert!(stderr.contains(bound), "{flag} {value}: {stderr}");
        let matched_whole = stderr.lines().any(|line| line == bound);
        assert!(!whole_line || matched_whole, "{flag} {value}: {stderr}");
        assert!(!stdout.contains("inf-sim: scenario"), "{flag} {value} ran: {stdout}");
    }
}
