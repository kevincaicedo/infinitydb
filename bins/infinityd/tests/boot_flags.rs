#![allow(
    clippy::disallowed_methods,
    reason = "test-only: filesystem fixtures outside cell code (ADR-0144 D5)"
)]
//! Boot-flag gauntlet at the binary level (ADR-0107 D2, Theme 4 of the
//! full-codebase review of 2026-08-30): an operator value that reaches a
//! cell-crate constructor is validated where it can be — the flag parser —
//! and answers a usage error (exit 2, the flag named). Before this test
//! `--buffers 0` and `--buf-size 0` booted into a release `assert!` inside
//! `inf-alloc` and died with a panic backtrace (exit 101), and `--cells`
//! above `SLOT_COUNT` never reached `inf-store`'s router assert at all: the
//! fabric mesh (cells² rings × 4096 slots) is built first, and the
//! red-first run of this test at `--cells 20000` drove `infinityd` to
//! ~30 GB of resident memory before the kernel OOM-killed it (2026-09-02,
//! twice). The inventory's `buffer_pool.rs` and `router.rs` C rows cite
//! `parse_args` as the enforcing check; this is the test that makes the
//! citation true.
//!
//! Harness rule (memory discipline): every child runs under a 4 GiB
//! address-space cap (`ulimit -v`), so a boot that allocates before it
//! validates dies typed (SIGABRT on allocation failure) instead of taking
//! the box down. The cases must exit at the parser, before any cell or
//! mesh allocation, so the cap is invisible to a correct binary.
#![cfg(target_os = "linux")]
#[path = "support/hang.rs"]
mod hang;
#[path = "support/node.rs"]
mod node;

use node::{NodeBinary, Ulimit};
use std::path::{Path, PathBuf};

/// 4 GiB in KiB — `ulimit -v` units.
const CHILD_AS_CAP_KIB: u64 = 4 * 1024 * 1024;

fn scratch(tag: &str) -> PathBuf {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../target/e2e-boot-flags")
        .join(format!("{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).expect("scratch dir");
    root
}

/// Runs `infinityd` with `flags` under the address-space cap and returns
/// (exit code, stderr). A signal death reports `None`.
fn boot(tag: &str, flags: &[&str]) -> (Option<i32>, String) {
    let dir = scratch(tag);
    let out = NodeBinary::built()
        .command()
        .ulimit(Ulimit::AddressSpaceKib(CHILD_AS_CAP_KIB))
        .args(["--port", "0", "--device-probe", "off", "--data-dir"])
        .arg(&dir)
        .args(flags)
        .output()
        .expect("spawn infinityd");
    let _ = std::fs::remove_dir_all(&dir);
    (out.status.code(), String::from_utf8_lossy(&out.stderr).into_owned())
}

#[test]
fn out_of_range_boot_flags_are_usage_errors_not_panics() {
    let cases: &[(&str, &[&str], &str)] = &[
        ("buffers-zero", &["--buffers", "0"], "--buffers must be >= 1"),
        // Batch 12 of the review: before the bound moved to the parser,
        // `--buffers 65536` booted, printed "listening", and the cell
        // thread died on the driver's `provided bids are u16` assert at
        // the first recv arm (kernel ≥ 6.0, multishot recv) — proven at
        // the binary on 2026-09-02, as was `--buf-size 2147483648`
        // (`buffer size fits i32`). Both are usage errors now.
        ("buffers-over", &["--buffers", "65536"], "--buffers must be <= 65535"),
        ("buffers-far-over", &["--buffers", "4294967296"], "--buffers must be <= 65535"),
        ("buf-size-zero", &["--buf-size", "0"], "--buf-size must be >= 1"),
        (
            "buf-size-over-i32",
            &["--buffers", "1", "--buf-size", "2147483648"],
            "--buf-size must be <= 2147483647",
        ),
        ("cells-over", &["--cells", "16385"], "--cells must be <= 16384"),
        // ADR-0123 A1: the boot capacity is 1..=u32::MAX connections, and a
        // cell's share at most the 2^24 − 1 slots its connection token
        // addresses: refused before any cell is built.
        ("maxclients-zero", &["--maxclients", "0"], "--maxclients is 1..=4294967295, got 0"),
        ("maxclients-over-u32", &["--maxclients", "4294967296"], "--maxclients: "),
        (
            "maxclients-share-over",
            &["--cells", "1", "--maxclients", "16777216"],
            "each cell 16777216 connection slots, past the ceiling of 16777215",
        ),
        // The longest park a cell loop takes, 100 ms: one microsecond more is refused.
        ("park-over", &["--park-us", "100001"], "--park-us must be <= 100000"),
        // The staging buffer's domain: one MiB up to the frame decoder
        // bound, read from its constant (64 MiB).
        ("staging-zero", &["--log-staging-mib", "0"], "--log-staging-mib is 1..=64"),
        ("staging-over", &["--log-staging-mib", "65"], "--log-staging-mib is 1..=64"),
        ("cache-over", &["--doc-path-cache-size", "4097"], "path cache capacity 4097 exceeds 4096"),
        (
            "cache-u32-max",
            &["--doc-path-cache-size", "4294967295"],
            "path cache capacity 4294967295 exceeds 4096",
        ),
        (
            "cache-usize-max",
            &["--doc-path-cache-size", "18446744073709551615"],
            "path cache capacity 18446744073709551615 exceeds 4096",
        ),
    ];
    let mut failures = Vec::new();
    for (tag, flags, expect) in cases {
        let (code, stderr) = boot(tag, flags);
        let ok = code == Some(2) && stderr.contains(expect) && !stderr.contains("panicked");
        if !ok {
            failures.push(format!(
                "{tag}: {flags:?} → exit {code:?}, expected exit 2 naming {expect:?}; stderr:\n{}",
                stderr.lines().take(6).collect::<Vec<_>>().join("\n")
            ));
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n---\n"));
}

/// The longest park a cell loop takes, 100 ms, passes the flag's check: the parser reads it
/// and `--version`, after it, exits 0.
#[test]
fn the_longest_park_passes_the_flag() {
    let (code, stderr) = boot("park-max", &["--park-us", "100000", "--version"]);
    assert_eq!(code, Some(0), "--park-us 100000 is refused: {stderr}");
}
