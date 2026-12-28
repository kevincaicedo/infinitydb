//! `m2-everysec-slow-disk` in `cargo test` (ADR-0263 D1): one row whose
//! segments fill slowly and one whose rotations stand behind another, each
//! green, engaged and the same when it runs again. The fleet runs the rest.

use inf_sim::{EverysecSlowDiskReport, EverysecSlowDiskScenario, run_everysec_slow_disk_scenario};

/// Runs the seed twice and answers what the run reached, by its report.
fn green_and_the_same(seed: u64) -> EverysecSlowDiskReport {
    let scenario = EverysecSlowDiskScenario::m2_everysec_slow_disk(seed);
    let a = run_everysec_slow_disk_scenario(&scenario);
    let b = run_everysec_slow_disk_scenario(&scenario);
    assert!(a.ok(), "seed {seed:#x}: {:?}", a.violations);
    assert!(a.age_ns_max > 0 && a.age_ns_max <= a.allowance_ns, "seed {seed:#x}");
    let end = |run: &EverysecSlowDiskReport| {
        (run.trace_hash, run.state_hash, run.scheduler_steps, run.age_ns_max)
    };
    assert_eq!(end(&a), end(&b), "seed {seed:#x} runs differ");
    // A next segment has its directory's flush, its zeros' and no other: a
    // count past them is of flushes that were not ahead of a due.
    assert!(a.engaged.next_flushes_ahead <= 2 * (a.rotations + 1), "{:?}", a.engaged);
    a
}

#[test]
fn a_slow_row_is_green_engaged_and_the_same_again() {
    let run = green_and_the_same(2);
    assert!(!run.row.fast);
    assert_eq!(run.engaged.frame_waits, 0, "no frame of a slow row waits to rotate");
}

#[test]
fn a_fast_row_is_green_engaged_and_the_same_again() {
    let run = green_and_the_same(1);
    assert!(run.row.fast);
    assert!(run.engaged.frame_waits <= 4 * run.rotations, "{:?}", run.engaged);
}
