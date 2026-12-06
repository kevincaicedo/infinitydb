//! What a record's death costs (ADR-0223 D15, A1 rule 1): the charges its
//! hook spent and the entries it offered its trees, and the one budget a run
//! of deaths spends, a command's at the OOM gate and a MAINTAIN tick's.

use crate::limits::{WALK_ENTRY_CHARGES, WALK_KEY_BYTES_PER_CHARGE};

/// The units entries weigh (ADR-0223 A1 rule 1): every entry offered to a
/// tree, by a walk's insert or a reap's removal, there already or not, found
/// or not, equal to the one before it or not, and every record a walk reaps.
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct EntryCharges(u64);

impl EntryCharges {
    /// One entry of `key_bytes` encoded bytes offered to a tree: the weight's
    /// one function.
    pub(crate) fn offer(&mut self, key_bytes: usize) {
        // The plant: an entry weighs nothing, so a tick spends on charges alone.
        if cfg!(inf_canary_walk_entry_unweighed) {
            return;
        }
        // Widening: an encoded key is at most `ORDERED_KEY_MAX` bytes.
        self.0 += WALK_ENTRY_CHARGES + (key_bytes as u64).div_ceil(WALK_KEY_BYTES_PER_CHARGE);
    }

    /// One record reaped.
    pub(crate) fn reap(&mut self) {
        self.0 += WALK_ENTRY_CHARGES;
    }

    /// The units, all told.
    pub(crate) fn units(self) -> u64 {
        self.0
    }
}

/// What one death's hook spent (ADR-0223 D15): the charges of the dying
/// document's meter and of its alias members' meters, and the entries it
/// offered its trees for removal. A death under no index is 0 of both. A run
/// of deaths reads the charges alone; a walk's reap weighs both.
#[must_use]
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct DeathCharges {
    pub(crate) charges: u64,
    pub(crate) entries: EntryCharges,
}

impl DeathCharges {
    /// A walk's reap of the record (ADR-0223 A1 rule 1): its 20 units, the
    /// hook's charges and the entries it offered.
    pub(crate) fn reap_units(self) -> u64 {
        let mut record = self.entries;
        record.reap();
        self.charges + record.units()
    }
}
