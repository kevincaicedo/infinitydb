use super::*;
use crate::gates::Reader;
use std::sync::atomic::{AtomicU64, Ordering};

#[test]
fn required_generator_disposition_cannot_be_omitted() {
    let mut measurements = Measurements::owing(crate::gates::Reader::ALL);
    measurements.set("probe:value", 0.5);
    for milestone in ["m0", "m1", "m2"] {
        let (result, body) = report_for(milestone, &[gate("any", false)], &measurements, true);
        assert!(result.unwrap_err().contains("generator saturation"));
        assert!(body.contains("UNMEASURED"));
        assert!(!body.contains("status: COMPLETE"));
    }
}

fn gate(tier: &str, informational: bool) -> gates::Gate {
    gates::Gate {
        reader: Reader::M4,
        id: "probe".into(),
        name: "probe".into(),
        source: "probe:value".into(),
        threshold: 1.0,
        comparator: "<=".into(),
        unit: "x".into(),
        tier: tier.into(),
        informational,
    }
}

fn report(
    gates: &[gates::Gate],
    m: &Measurements,
    reference: bool,
) -> (Result<(), String>, String) {
    // These tests isolate gate thresholds; M0/M1/M2 probe validity has its own fixtures.
    report_for("m4", gates, m, reference)
}

fn report_for(
    milestone: &str,
    gates: &[gates::Gate],
    m: &Measurements,
    reference: bool,
) -> (Result<(), String>, String) {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let root = std::env::temp_dir().join(format!(
        "inf-bench-verdict-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    let result = finish(
        milestone,
        gates,
        m,
        &EnvFacts::quiet(),
        &RunNodes::for_test(reference),
        root.to_str().unwrap(),
        "test",
    );
    let dir = std::fs::read_dir(&root).unwrap().next().unwrap().unwrap().path();
    let body = std::fs::read_to_string(dir.join("report.md")).unwrap();
    std::fs::remove_dir_all(root).unwrap();
    (result, body)
}

#[test]
fn every_missing_stop_lists_its_identity_and_source_in_the_report() {
    let mut gates = vec![gate("any", false), gate("linux-reference-box", false)];
    gates[1].id = "reference".into();
    gates[1].source = "external:absent".into();
    for reference in [false, true] {
        let (result, body) =
            report(&gates, &Measurements::owing(crate::gates::Reader::ALL), reference);
        let error = result.unwrap_err();
        for expected in ["probe (probe:value)", "reference (external:absent)"] {
            assert!(error.contains(expected), "{error}");
            assert!(body.contains(expected), "{body}");
        }
        assert!(body.contains("INCOMPLETE / FAILED — NOT citation-grade"));
        assert!(!body.contains("status: COMPLETE"));
    }
}

#[test]
fn nan_and_infinite_measurements_cannot_satisfy_stop_gates() {
    for value in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
        let mut m = Measurements::owing(crate::gates::Reader::ALL);
        m.set("probe:value", value);
        let (result, body) = report(&[gate("any", false)], &m, true);
        assert!(result.unwrap_err().contains("unmeasured STOP"));
        assert!(body.contains("UNMEASURED STOP"));
    }
}

#[test]
fn measured_thresholds_keep_their_tier_and_informational_rules() {
    for reference in [false, true] {
        for (tier, informational) in [("any", false), ("linux-reference-box", false), ("any", true)]
        {
            for value in [0.5, 2.0] {
                let mut m = Measurements::owing(crate::gates::Reader::ALL);
                m.set("probe:value", value);
                let (result, _) = report(&[gate(tier, informational)], &m, reference);
                let fails = value > 1.0 && !informational && (tier == "any" || reference);
                assert_eq!(result.is_err(), fails, "{tier} {informational} {value} {reference}");
            }
        }
    }
}

#[test]
fn missing_informational_measurement_does_not_fail_a_complete_run() {
    let (result, body) =
        report(&[gate("any", true)], &Measurements::owing(crate::gates::Reader::ALL), true);
    result.unwrap();
    assert!(body.contains("UNMEASURED (informational)"));
    assert!(body.contains("status: COMPLETE"));
    assert!(body.contains("1 that bind nothing are not"), "the status hides no row: {body}");
}

#[test]
fn operational_failure_is_fatal_even_when_every_gate_passes() {
    for reference in [false, true] {
        let mut m = Measurements::owing(crate::gates::Reader::ALL);
        m.set("probe:value", 0.5);
        m.fail("Dragonfly comparator startup failed: absent");
        m.fail("Redis RSS startup failed: permission denied");
        let (result, body) = report(&[gate("any", false)], &m, reference);
        let error = result.unwrap_err();
        for reason in &m.failures {
            assert!(error.contains(reason));
            assert!(body.contains(reason));
        }
        assert!(body.contains("NOT citation-grade"));
    }
}

/// An empty-node row's value reaches the report only through its proof
/// (both control sets, the control within budget, the row's plant red): a
/// plain `set` of its key, from any module, is never a measurement.
#[test]
fn a_plain_set_of_a_proven_source_is_never_a_measurement() {
    let mut proven = gate("linux-reference-box", true);
    proven.source = "loadgen:empty_data_dir_kib".into();
    let mut m = Measurements::owing(crate::gates::Reader::ALL);
    m.set("loadgen:empty_data_dir_kib", 0.0);
    let (result, body) = report(&[proven], &m, false);
    result.unwrap();
    assert!(body.contains("| — | UNMEASURED (informational) |"), "{body}");
}

/// A load that began under the rows fails their run, whose figures are
/// written; a run with `--unsafe-env` says it, and its exit reads no box.
#[test]
fn others_beside_the_node_after_the_rows_fail_a_strict_run() {
    let gates = [gate("any", false)];
    let mut m = Measurements::owing(crate::gates::Reader::ALL);
    m.set("probe:value", 0.5);
    let root = std::env::temp_dir().join(format!("inf-report-after-{}", std::process::id()));
    let report_of = |env: &EnvFacts, at: &str| {
        let root = root.join(at);
        let result = finish(
            "m9",
            &gates,
            &m,
            env,
            &RunNodes::for_test(false),
            root.to_str().unwrap(),
            "test",
        );
        let dir = std::fs::read_dir(&root).unwrap().next().unwrap().unwrap().path();
        (result, std::fs::read_to_string(dir.join("report.md")).unwrap())
    };
    let shared = |strict| EnvFacts::read(strict, ProbeResult::Fail("rustc 0.90".into()));
    let (result, body) = report_of(&shared(true), "shared");
    let why = result.expect_err("the box was shared");
    assert!(why.contains("the box was shared as the rows ended: rustc 0.90"), "{why}");
    assert!(body.contains("INCOMPLETE / FAILED") && body.contains("| 0.50 |"), "{body}");
    let (result, body) = report_of(&shared(false), "overridden");
    assert_eq!(result, Ok(()));
    assert!(body.contains("foreign load after the rows: rustc 0.90"), "{body}");
    let (result, body) = report_of(&EnvFacts::quiet(), "quiet");
    assert_eq!(result, Ok(()));
    assert!(body.contains("foreign load after the rows: others took 0.21 of 24 CPUs"), "{body}");
    std::fs::remove_dir_all(root).unwrap();
}

/// Under the tier, the head says what the numbers were read on (ADR-0254 D5).
#[test]
fn the_head_names_the_node() {
    let (_, body) = report_for("m9", &[], &Measurements::owing(crate::gates::Reader::ALL), false);
    let head = "tier: dev (non-binding)\nnode: native build, not the release's (a test)\n\n";
    assert!(body.contains(head), "{body}");
}

/// What a run owes is what it covers. The same missing value ends one run and moves another by
/// nothing; a figure that a carrier flag brought is judged wherever it is written.
#[test]
fn a_run_answers_for_its_own_rows_and_no_others() {
    let mut rows = vec![gate("any", false), gate("any", false)];
    rows[1].id = "endurance".into();
    rows[1].source = "endurance:slope".into();
    rows[1].reader = Reader::SoakUnified;

    let mut own = Measurements::owing(&[Reader::M4]);
    own.set("probe:value", 1.0);
    let (result, body) = report(&rows, &own, true);
    assert!(result.is_ok(), "{result:?}");
    assert!(body.contains("| — | not this verb's (soak-unified.sh) |"), "{body}");
    assert!(body.contains("1 of the file's 2 rows are other commands'"), "{body}");

    let (result, body) = report(&rows, &Measurements::owing(&[Reader::M4]), false);
    assert_eq!(result.unwrap_err(), "unmeasured STOP gate(s): probe (probe:value)");
    assert!(body.contains("UNMEASURED STOP"), "a row it covers and lost: {body}");

    own.set("endurance:slope", 2.0);
    let (result, _) = report(&rows, &own, true);
    assert_eq!(result.unwrap_err(), "binding gate(s) FAILED: endurance", "carried, and red");

    let (result, body) = report(&rows, &Measurements::owing(&[]), true);
    assert!(result.is_ok() && body.contains("2 of the file's 2 rows"), "a fill owes none: {body}");
}
