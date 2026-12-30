//! The judge of a FLUSH → FUA transition boot (ADR-0086 D4 as amended).
//!
//! Each cell's log end, read off the disk's image before the boot, says what
//! that boot owes: a packed tail that ends off the 4 KiB alignment is reopened
//! packed, and one that ends on it is not, for the next aligned frame follows
//! it without a gap. The node's own counter is judged against the image, a cell
//! at a time, so one cell's answer covers no other's.

use inf_log::FRAME_ALIGN;

/// Whether a packed log that ends at `end` leaves a gap before the next aligned
/// frame.
pub(super) fn ends_unaligned(end: u32) -> bool {
    !end.is_multiple_of(FRAME_ALIGN)
}

/// What is wrong with the packed tails the boot `reopened`, a cell at a time,
/// given where each cell's log `ends`. A boot that owed no cell a packed tail
/// crossed the transition on no packed data.
pub(super) fn tail_faults(ends: &[u32], reopened: &[u64]) -> Vec<String> {
    assert_eq!(ends.len(), reopened.len(), "one end and one count a cell");
    let mut faults = Vec::new();
    for (cell, (&end, &got)) in ends.iter().zip(reopened).enumerate() {
        let owed = u64::from(ends_unaligned(end));
        if got != owed {
            faults.push(format!(
                "TRANSITION-TAIL: cell {cell}'s packed log ends at {end}, which owes {owed} \
                 packed reopens, and the boot did {got}"
            ));
        }
    }
    if !ends.iter().copied().any(ends_unaligned) {
        faults
            .push(format!("TRANSITION ARM VACUOUS: every cell's packed log ends aligned {ends:?}"));
    }
    faults
}

#[cfg(test)]
mod tests {
    use super::super::{DurableScenario, Prelude, run_durable_scenario};
    use super::tail_faults;

    /// Both halves of the rule are judged, and each cell by its own end.
    #[test]
    fn a_cells_end_says_what_its_boot_reopens() {
        assert_eq!(tail_faults(&[5524, 4096], &[1, 0]), Vec::<String>::new());
        for (ends, reopened, cell) in [
            ([5524, 4096], [0, 0], "cell 0's packed log ends at 5524"),
            ([5524, 4096], [1, 1], "cell 1's packed log ends at 4096"),
            // A sum over the cells reads this as one of one.
            ([5524, 4096], [0, 1], "cell 0's packed log ends at 5524"),
        ] {
            let faults = tail_faults(&ends, &reopened);
            assert!(faults[0].contains(cell), "{ends:?} {reopened:?}: {faults:?}");
        }
        assert!(tail_faults(&[4096, 8192], &[0, 0])[0].contains("ARM VACUOUS"));
    }

    /// A cell whose packed log ends on the alignment loses no acknowledged
    /// write over the transition and the main life's cut.
    #[test]
    fn a_packed_log_that_ends_aligned_keeps_every_acked_write() {
        for seed in [0xA9F1_0520, 0xA9F1_0524, 0xA9F1_069C, 0xA9F1_06A0] {
            let mut scenario = DurableScenario::m2_mode_transition(seed);
            let prelude = scenario.prelude.expect("the transition has a prelude");
            scenario.prelude = Some(Prelude { aligned_cell: Some(1), ..prelude });
            let report = run_durable_scenario(&scenario);
            assert!(report.ok(), "seed {seed:#x}: {:?}", report.violations);
            assert_eq!(report.packed_ends_aligned, 1, "VACUOUS seed {seed:#x}: cell 1's end");
            assert!(report.required_ops > 0, "VACUOUS seed {seed:#x}: no write was owed");
        }
    }
}
