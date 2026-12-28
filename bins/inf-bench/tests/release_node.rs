//! A script that starts its node itself has the harness judge its file, and a
//! file that is not the release's is a red (ADR-0254 D5).
#![allow(clippy::disallowed_methods, reason = "test target: runs the built harness")]

use std::process::{Command, Output};

/// The harness as a script starts it: `cargo test` sets a library path of its
/// own, which is a refusal of its own.
fn harness(args: &[&str]) -> Output {
    let mut command = Command::new(env!("CARGO_BIN_EXE_inf-bench"));
    command.env_remove("LD_LIBRARY_PATH").current_dir(env!("CARGO_MANIFEST_DIR"));
    command.args(args).output().expect("the harness runs")
}

fn refusal(output: &Output) -> String {
    let said = String::from_utf8_lossy(&output.stderr).into_owned();
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    said
}

/// A script's own node: the row is there with its refusal, and the check ends
/// red whatever the box reads.
#[test]
fn a_scripts_check_refuses_a_native_build() {
    let output =
        harness(&["env-check", "--allow-dirty", "--node", env!("CARGO_BIN_EXE_inf-bench")]);
    let said = refusal(&output);
    assert!(said.contains("release-node"), "{said}");
    let table = String::from_utf8_lossy(&output.stdout);
    let row = table.lines().find(|line| line.trim().starts_with("release-node ")).expect("a row");
    assert!(
        row.contains("FAIL") && row.contains("scripts/release-build.sh <out> writes one"),
        "{row}"
    );
}
