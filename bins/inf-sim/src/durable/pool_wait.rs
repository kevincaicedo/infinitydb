//! A frame of the ring's most, sealed while the rotor waits for its pool.
//!
//! A rotor that waits for a recycled segment has none to rotate onto until the
//! wait's bound. Row 5 of the geometry keeps a segment at two of the ring's
//! largest frames beside that bound, so a frame that meets the wait still fits
//! the active segment (ADR-0221 D3); beside a ring as large as its segment, a
//! frame over three quarters of one does not, and the rotation makes its own
//! next segment on the append path (ADR-0090 A8).
//!
//! The scenario is `m2-recycle`'s waiting class with `everysec` values up to
//! the ring's largest record. Its oracle is the run's: no rotation found no
//! next segment. The canary build skips the geometry's row and takes the ring
//! `C = S` (`inf_canary_log_geometry_unchecked`), and reads it red.

use super::*;

/// What a value leaves of a ring beside its record's other bytes.
const BESIDE_VALUE: u64 = 4 << 10;
const SEEDS: u64 = 12;

/// `m2-recycle`'s 128 KiB class, its values up to the ring's largest record.
fn waiting(seed: u64) -> DurableScenario {
    let mut scenario = DurableScenario::m2_recycle(seed);
    scenario.segment_bytes = 128 << 10;
    scenario.ckpt_interval_bytes = 64 << 10;
    scenario.ops_per_writer = 120;
    scenario.clean_stop = false;
    scenario.recycle_open_fault = false;
    scenario.prealloc =
        inf_server::PreallocPolicy::WaitForPool { bound: inf_server::PoolWaitBound::Quarter };
    scenario.value_pad_max =
        u64::from(log_geometry(&scenario).staging().capacity_bytes) - BESIDE_VALUE;
    scenario
}

#[test]
fn a_frame_of_the_rings_most_strands_no_rotation() {
    let (mut waits, mut rotations) = (0, 0);
    for seed in (0..SEEDS).map(|n| 3 + 4 * n) {
        let report = run_durable_scenario(&waiting(seed));
        assert!(report.violations.is_empty(), "{:#?}", report.violations);
        waits += report.recycle_waits_started;
        rotations += report.segment_rotations;
    }
    assert!(waits > 0, "VACUOUS pool-wait: no rotor waited over {rotations} rotations");
}
