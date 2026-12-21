#![allow(clippy::disallowed_methods, reason = "test target: runs the simulator binary")]
//! The tier turn's bound inside `just check` (ADR-0240 A1.2): a ready group
//! of one namespace waits at most `n × T_c` behind the others', judged by
//! `m4-tier-budget`'s own oracle on injected time. The wire's test of the
//! same path judges replies and never the box's clock, so these two legs of
//! `just sim-smoke`'s row are what a change to the turn turns red here.

use std::process::Command;

fn green(leg: &str) {
    let output = Command::new(env!("CARGO_BIN_EXE_inf-sim"))
        .args(["--scenario", "m4-tier-budget", "--seed", "0xC0FFEE", "--tier-leg", leg])
        .output()
        .expect("the simulator runs");
    let (said, erred) = (&output.stdout, &output.stderr);
    let text = format!("{}{}", String::from_utf8_lossy(said), String::from_utf8_lossy(erred));
    assert!(output.status.success(), "{leg}: {}: {text}", output.status);
    assert!(text.contains("m4-tier-budget"), "VACUOUS: {leg} named no scenario: {text}");
}

#[test]
fn two_backlogged_namespaces_of_8mb_wait_within_the_turns_bound() {
    green("two-8mb");
}

// nextest-long: 171 s
#[test]
fn a_1mb_namespace_beside_a_thief_waits_within_the_turns_bound() {
    green("two-1mb-thief");
}
