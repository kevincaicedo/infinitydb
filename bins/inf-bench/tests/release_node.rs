//! Every verb that can bind refuses a node that is not the release's, before it
//! starts one or writes a report (ADR-0254 D5).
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

#[test]
fn every_verb_that_binds_refuses_a_native_build() {
    let root = std::env::temp_dir().join(format!("inf-release-node-{}", std::process::id()));
    std::fs::create_dir_all(&root).expect("a directory");
    let node = root.join("infinityd");
    std::fs::write(&node, "#!/bin/sh\ntouch \"$0.started\"\n").expect("a file");
    let data = root.to_str().expect("UTF-8");
    let verbs: [&[&str]; 9] = [
        &["gate-run", "m0"],
        &["gate-run", "m1"],
        &["gate-run", "m2", "--data-root", data],
        &["gate-run", "m4"],
        &["gate-run", "m4.5", "--data-root", data],
        &["ycsb"],
        &["zipfian"],
        &["mixed-audit"],
        &["blob-set", "--data-root", data],
    ];
    let node = node.to_str().expect("UTF-8");
    for verb in verbs {
        let unsafe_env: &[&str] = if verb[0] == "zipfian" { &[] } else { &["--unsafe-env"] };
        let args = [verb, unsafe_env, &["--reference-box", "--infinityd-bin", node]].concat();
        let said = refusal(&harness(&args));
        assert!(said.contains("starts the release's infinityd alone"), "{verb:?}: {said}");
        assert!(said.contains("MANIFEST: No such file"), "{verb:?}: {said}");
    }
    assert!(!root.join("infinityd.started").exists(), "a refused file was started");
    std::fs::remove_dir_all(&root).expect("removed");
}

#[test]
fn a_binding_run_attaches_to_no_node_and_takes_no_library_path() {
    let attached = harness(&["ycsb", "--reference-box", "--unsafe-env", "--attach-port", "1"]);
    let said = refusal(&attached);
    assert!(said.contains("--attach-port 1 with --reference-box"), "{said}");
    let mut command = Command::new(env!("CARGO_BIN_EXE_inf-bench"));
    command
        .current_dir(env!("CARGO_MANIFEST_DIR"))
        .args(["zipfian", "--reference-box"])
        .env("LD_LIBRARY_PATH", "/nonexistent");
    let said = refusal(&command.output().expect("the harness runs"));
    assert!(said.contains("LD_LIBRARY_PATH set"), "{said}");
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
