//! `m2-everysec-slow-disk` in `cargo test` (ADR-0263 D1): one row whose
//! segments fill slowly and one whose rotations stand behind another, each
//! green, engaged and the same when it runs again. The fleet runs the rest.

use inf_sim::{EverysecSlowDiskScenario, run_everysec_slow_disk_scenario};

fn green_and_the_same(seed: u64) {
    let scenario = EverysecSlowDiskScenario::m2_everysec_slow_disk(seed);
    let a = run_everysec_slow_disk_scenario(&scenario);
    let b = run_everysec_slow_disk_scenario(&scenario);
    assert!(a.ok(), "seed {seed:#x}: {:?}", a.violations);
    assert!(a.age_ns_max > 0 && a.age_ns_max <= a.allowance_ns, "seed {seed:#x}");
    let end = |run: &inf_sim::EverysecSlowDiskReport| {
        (run.trace_hash, run.state_hash, run.scheduler_steps, run.age_ns_max)
    };
    assert_eq!(end(&a), end(&b), "seed {seed:#x} runs differ");
}

#[test]
fn a_slow_row_is_green_engaged_and_the_same_again() {
    green_and_the_same(2);
}

#[test]
fn a_fast_row_is_green_engaged_and_the_same_again() {
    green_and_the_same(1);
}
