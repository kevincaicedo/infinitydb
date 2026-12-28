//! What a start holds open at once, counted from what opens it: the node says
//! it before a cell runs, and refuses where the process may not hold as many.

use inf_foundation::CellCount;
use inf_log::fs::StdSegmentFs;
use inf_log::limits::{BOOT_DIRS_MAX, LEDGER_BOOT_RUN_ENTRIES, ROTOR_FILES};

use crate::tier_cell::NsDirs;

/// The process's own: its standard streams, the data directory and its `LOCK`,
/// the port's probe, and the catalog's directory with the file read or written
/// in it.
const NODE: u64 = 3 + 2 + 1 + 2;

/// A cell's: its ring, its listener, its two handles on its wakeup, the
/// rotor's segments, the boot barriers' directories and segments, and the one
/// image or segment its recovery reads, with the read-ahead's own handle.
const CELL: u64 =
    1 + 1 + 2 + (ROTOR_FILES + BOOT_DIRS_MAX + LEDGER_BOOT_RUN_ENTRIES) as u64 + 1 + 1;

/// A tiered namespace's on one cell: the directories its attach syncs, all of
/// them open until the attach's syncs end, and the tier file it appends to. A
/// start attaches every namespace in one step.
const TIERED: u64 = NsDirs::<StdSegmentFs>::HANDLES as u64 + 1;

/// Descriptors that a start of `cells` cells over `tiered` tiered namespaces
/// holds at once, at most, where no table has a sealed file. Each sealed tier
/// file keeps its handle for its life (ADR-0054) and each client its socket:
/// one more each, and no catalog counts a table's files before its cell reads
/// them.
#[must_use]
pub fn boot_descriptors(cells: CellCount, tiered: usize) -> u64 {
    NODE + u64::from(cells.get()) * (CELL + tiered as u64 * TIERED)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The figures an operator reads on the configuration page.
    #[test]
    fn a_start_needs_what_its_cells_and_namespaces_open() {
        let cells = |cells| CellCount::new(cells).expect("a legal count");
        assert_eq!(NsDirs::<StdSegmentFs>::HANDLES, 3);
        assert_eq!(boot_descriptors(cells(1), 0), 8 + 14);
        assert_eq!(boot_descriptors(cells(8), 0), 8 + 8 * 14);
        assert_eq!(boot_descriptors(cells(8), 64), 8 + 8 * (14 + 64 * 4));
    }
}
