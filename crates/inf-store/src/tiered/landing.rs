//! What a checkpoint's landing would give a tiered table under disk pressure
//! (ADR-0236 A2.1). A file that compaction emptied leaves the disk at a landing
//! alone, and a write that is refused logs nothing that begins a checkpoint, so
//! the cell asks here whether one would give the table something. Nothing is
//! latched: each answer is of the files as the picker's last pass found them,
//! and a landing ends what that pass said.

use super::TieredTable;

/// What the picker's last pass over the files found of it.
#[derive(Copy, Clone, Debug)]
pub(super) struct Found {
    /// A sealed file of which every byte is dead stands on the disk.
    pub emptied: bool,
    /// The bytes of such files, less those that compaction copied out of them:
    /// what their landing gives back net.
    pub emptied_net: u64,
    /// Pressure left the picker no file to take, and a landing would bring dead
    /// bytes within its reach: those of the open file, where it begins below
    /// `flushed` and so the commit seals it (ADR-0247 D3), or of a file left for
    /// a record whose origins the landing drops.
    pub reach: bool,
}

/// A landing would give a table under disk pressure something. Made by
/// [`TieredTable::landing_owed`] alone, so no checkpoint begins for the disk's
/// pressure on another reading of it.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct LandingOwed {
    refused: bool,
    reach_alone: bool,
}

impl LandingOwed {
    /// Whether a write stands refused beside it.
    #[must_use]
    pub const fn refused(self) -> bool {
        self.refused
    }

    /// Whether the landing brings dead bytes within compaction's reach and gives
    /// back none itself.
    #[must_use]
    pub const fn reach_alone(self) -> bool {
        self.reach_alone
    }

    /// One for a pace's test, which has no table.
    #[cfg(any(test, feature = "test-support"))]
    #[must_use]
    pub const fn for_test(refused: bool, reach_alone: bool) -> LandingOwed {
        LandingOwed { refused, reach_alone }
    }

    /// What one landing gives two tables of a cell.
    #[must_use]
    pub const fn with(self, other: LandingOwed) -> LandingOwed {
        LandingOwed {
            refused: self.refused || other.refused,
            reach_alone: self.reach_alone && other.reach_alone,
        }
    }
}

impl TieredTable {
    /// Whether a checkpoint's landing would give this table something, while it
    /// is under disk pressure: a file, or enough dead bytes for compaction to copy
    /// their file, where a write stands refused and nothing else is left to take. `None` for
    /// a table that is all live, whatever it refuses. O(1).
    #[must_use]
    pub fn landing_owed(&self) -> Option<LandingOwed> {
        let refused = self.disk_admit.refused > 0;
        // The planted canary begins one for the refusal alone, so a table that
        // is all live images its whole cell for as long as writes come.
        if cfg!(inf_canary_refusal_begins) && refused {
            return Some(LandingOwed { refused, reach_alone: true });
        }
        // As of the last refresh, which ran beside the pass.
        let found = self.found.filter(|_| self.pressure_at(self.disk_admit.used))?;
        // The planted canary asks for a file alone: a table whose dead bytes lie
        // in its open file is full for good beside them.
        let unasked = cfg!(inf_canary_open_file_unasked);
        let reach = found.reach && refused && !unasked;
        (found.emptied || reach).then_some(LandingOwed { refused, reach_alone: !found.emptied })
    }

    /// What the landing of this table's emptied files gives back, net of what
    /// compaction copied out of them.
    #[must_use]
    pub fn emptied_net_bytes(&self) -> u64 {
        self.found.map_or(0, |found| found.emptied_net)
    }
}
