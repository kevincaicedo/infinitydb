//! `m2-slow-barrier`: `m2-durable`'s lives on a device whose log barrier
//! outlasts a turn, as a drive's flush does.
//!
//! The reference device answers a barrier within the turn that sent it, but
//! for its tail and its episodes, so few lives have frames land while one is
//! out, and the hold (ADR-0277), which merges the frames nothing waits for,
//! leaves fewer still. Here each barrier has them: a sync credited with what
//! landed after it was sent (ADR-0253 D1) and a MANIFEST that names an image
//! before the log covers it (ADR-0221 D1) are red on a fair share of seeds.
//! Only the seed's own class is slow. The swap's barriers are of the FLUSH
//! class on either layout, so on aligned segments they end before the
//! footer's write-through does.

use super::{DurableScenario, m2_stall_config};
use inf_log::SegmentIoMode;

/// Above every turn of the shape, whose steps are 2 ms at most.
const BARRIER_NS: u64 = 3_000_000;

impl DurableScenario {
    /// [`Self::m2_durable`] over the slow barrier: one device time differs,
    /// and no draw of the shipped lives moves.
    #[must_use]
    pub fn m2_slow_barrier(seed: u64) -> DurableScenario {
        let mut scenario = DurableScenario::m2_durable(seed);
        let mut stall = m2_stall_config();
        match scenario.io_mode {
            SegmentIoMode::Buffered => stall.base_ns = BARRIER_NS,
            SegmentIoMode::Direct => stall.through_base_ns = BARRIER_NS,
        }
        scenario.stall = Some(stall);
        scenario
    }
}

#[cfg(test)]
mod tests {
    use super::{BARRIER_NS, DurableScenario, SegmentIoMode};

    /// The arm is the shipped shape but for the one time of its class.
    #[test]
    fn the_arm_moves_one_device_time_alone() {
        for seed in 0..8 {
            let (own, mut arm) =
                (DurableScenario::m2_durable(seed), DurableScenario::m2_slow_barrier(seed));
            let slow = arm.stall.as_mut().expect("a stall device");
            assert!(BARRIER_NS > own.step_ns_max, "a barrier outlasts the turn that sent it");
            let (time, was) = match own.io_mode {
                SegmentIoMode::Buffered => (&mut slow.base_ns, 120_000),
                SegmentIoMode::Direct => (&mut slow.through_base_ns, 40_000),
            };
            assert_eq!(std::mem::replace(time, was), BARRIER_NS, "seed {seed}");
            assert_eq!(format!("{arm:?}"), format!("{own:?}"), "seed {seed}");
        }
    }
}
