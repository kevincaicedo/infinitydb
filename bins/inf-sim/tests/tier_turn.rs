#![allow(clippy::disallowed_methods, reason = "test target: runs the simulator binary")]
//! The product's own times that `just check` judges on injected time
//! (ADR-0240 A1), each by its scenario's oracle, three legs of `just
//! sim-smoke`. The tier turn (A1.2): a ready group of one namespace waits at
//! most `n × T_c` behind the others' (`m4-tier-budget`). The stop (A1.5): a
//! quiet drain ends under the shipped `--shutdown-timeout-ms`
//! (`m2-clean-stop`). The wire's tests of both paths read no box clock, so
//! these legs are what a slower turn or drain turns red here.

use std::process::Command;

fn green(scenario: &str, leg: &[&str]) {
    let output = Command::new(env!("CARGO_BIN_EXE_inf-sim"))
        .args(["--scenario", scenario, "--seed", "0xC0FFEE"])
        .args(leg)
        .output()
        .expect("the simulator runs");
    let (said, erred) = (&output.stdout, &output.stderr);
    let text = format!("{}{}", String::from_utf8_lossy(said), String::from_utf8_lossy(erred));
    assert!(output.status.success(), "{scenario} {leg:?}: {}: {text}", output.status);
    assert!(text.contains(scenario), "VACUOUS: {leg:?} named no scenario: {text}");
}

#[test]
fn two_backlogged_namespaces_of_8mb_wait_within_the_turns_bound() {
    green("m4-tier-budget", &["--tier-leg", "two-8mb"]);
}

// nextest-long: 171 s
#[test]
fn a_1mb_namespace_beside_a_thief_waits_within_the_turns_bound() {
    green("m4-tier-budget", &["--tier-leg", "two-1mb-thief"]);
}

#[test]
fn a_quiet_drain_ends_within_the_shipped_stop_deadline() {
    green("m2-clean-stop", &[]);
}
