#![allow(
    clippy::disallowed_methods,
    reason = "test-only: filesystem fixtures outside cell code (ADR-0144 D5)"
)]
//! L20-21: reference admission requires the authoritative checker.
#![cfg(unix)]
use std::os::unix::fs::PermissionsExt;
use std::process::Command;

/// A script that this process may run at once. Its bytes are written by `cp`,
/// never by this process: a child that the other test forks holds, until
/// its own exec, each file that is open for writing here, and Linux refuses to
/// run a program that is open for writing.
fn script(path: &std::path::Path, text: &str) {
    let source = path.with_extension("text");
    std::fs::write(&source, text).unwrap();
    let copied = std::process::Command::new("cp").arg(&source).arg(path).status().unwrap();
    assert!(copied.success(), "copy {}", source.display());
}

#[test]
fn missing_unexecutable_and_failed_checkers_refuse_before_launch_or_artifacts() {
    let root = std::env::temp_dir().join(format!("inf-compare-reference-{}", std::process::id()));
    // The comparator reads its checker from the target root that built it, the
    // siblings of its own directory, so a copy of it in a fixture root reads
    // the fixture's checker, never a real one.
    let bin = root.join("target/release/inf-compare");
    let checker = root.join("target/release/inf-bench");
    std::fs::create_dir_all(checker.parent().unwrap()).unwrap();
    let copied = Command::new("cp").arg(env!("CARGO_BIN_EXE_inf-compare")).arg(&bin).status();
    assert!(copied.unwrap().success(), "copy the comparator into {}", root.display());
    for (mode, reason) in
        [(None, "unavailable"), (Some(0o600), "unavailable"), (Some(0o700), "failed")]
    {
        if let Some(mode) = mode {
            script(&checker, "#!/bin/sh\nexit 7\n");
            std::fs::set_permissions(&checker, std::fs::Permissions::from_mode(mode)).unwrap();
        }
        let output = Command::new(&bin)
            .current_dir(&root)
            .args(["run", "--reference-box", "--engines", "redis", "--workload", "set", "--out"])
            .arg(root.join("out"))
            .output()
            .unwrap();
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert_eq!(output.status.code(), Some(1), "{stderr}");
        assert!(stderr.contains(&format!("`inf-bench env-check` {reason}")), "{stderr}");
        assert!(stderr.contains("refusing a binding run"), "{stderr}");
        assert!(!root.join("out").exists());
    }
    std::fs::remove_dir_all(root).unwrap();
}

/// The box is clean by a stand-in checker, so the one refusal left is the
/// node's (ADR-0254 D5), in the judge's own words; and it launches its engines
/// itself.
#[cfg(target_os = "linux")]
#[test]
fn a_binding_run_starts_the_releases_node_alone() {
    let root = std::env::temp_dir().join(format!("inf-compare-node-{}", std::process::id()));
    let release = root.join("target/release");
    std::fs::create_dir_all(&release).unwrap();
    let bin = release.join("inf-compare");
    let copied = Command::new("cp").arg(env!("CARGO_BIN_EXE_inf-compare")).arg(&bin).status();
    assert!(copied.unwrap().success(), "copy the comparator into {}", root.display());
    let judge = release.join("inf-bench");
    let row = "echo \"  release-node         FAIL  $3 is another build\"";
    script(&judge, &format!("#!/bin/sh\n[ \"$2\" = --node ] && {row}\nexit 0\n"));
    std::fs::set_permissions(&judge, std::fs::Permissions::from_mode(0o700)).unwrap();
    let run = |extra: &[&str]| {
        let output = Command::new(&bin)
            .current_dir(&root)
            .args(["run", "--reference-box", "--unsafe-env", "--engines", "infinitydb"])
            .args(["--workload", "set", "--out", "out"])
            .args(extra)
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(1), "{output:?}");
        String::from_utf8_lossy(&output.stderr).into_owned()
    };
    let pins = ["--threads", "1", "--pin-start", "0", "--load-pin-start", "1"];
    let named = run(&[&["--infinityd-bin", "/x/native"], &pins[..]].concat());
    assert!(named.contains("/x/native is another build"), "{named}");
    assert!(named.contains("the release's infinityd alone"), "{named}");
    for elsewhere in [&["--attach", "infinitydb=127.0.0.1:1"][..], &["--docker"]] {
        let said = run(&[elsewhere, &pins[..]].concat());
        assert!(said.contains("requires Linux host launches"), "{said}");
    }
    assert!(!root.join("out").exists());
    std::fs::remove_dir_all(root).unwrap();
}
