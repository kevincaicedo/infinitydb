//! What a record's death costs (ADR-0223 D15, A1 rule 1): the charges its
//! hook spent and the entries it offered its trees, and the one budget a run
//! of deaths spends, a command's at the OOM gate and a MAINTAIN tick's.

use crate::limits::DEATH_RUN_CHARGES_MAX;
#[cfg(feature = "doc")]
use crate::limits::{WALK_ENTRY_CHARGES, WALK_KEY_BYTES_PER_CHARGE};

/// The units entries weigh (ADR-0223 A1 rule 1): every entry offered to a
/// tree, by a walk's insert or a reap's removal, there already or not, found
/// or not, equal to the one before it or not, and every record a walk reaps.
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct EntryCharges(u64);

impl EntryCharges {
    /// One entry of `key_bytes` encoded bytes offered to a tree: the weight's
    /// one function.
    #[cfg(feature = "doc")]
    pub(crate) fn offer(&mut self, key_bytes: usize) {
        // The plant: an entry weighs nothing, so a tick spends on charges alone.
        if cfg!(inf_canary_walk_entry_unweighed) {
            return;
        }
        // Widening: an encoded key is at most `ORDERED_KEY_MAX` bytes.
        self.0 += WALK_ENTRY_CHARGES + (key_bytes as u64).div_ceil(WALK_KEY_BYTES_PER_CHARGE);
    }

    /// One record reaped.
    #[cfg(feature = "doc")]
    pub(crate) fn reap(&mut self) {
        self.0 += WALK_ENTRY_CHARGES;
    }

    /// One ref whose documents the reconciliation asks (ADR-0250 D9).
    #[cfg(feature = "doc")]
    pub(crate) fn ask(&mut self) {
        self.0 += WALK_ENTRY_CHARGES;
    }

    /// The units, all told.
    #[cfg(feature = "doc")]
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
    /// Two deaths together: a fire's members.
    pub(crate) fn plus(self, other: DeathCharges) -> DeathCharges {
        DeathCharges {
            charges: self.charges + other.charges,
            entries: EntryCharges(self.entries.0 + other.entries.0),
        }
    }

    /// A walk's reap of the record (ADR-0223 A1 rule 1): its 20 units, the
    /// hook's charges and the entries it offered.
    #[cfg(feature = "doc")]
    pub(crate) fn reap_units(self) -> u64 {
        let mut record = self.entries;
        record.reap();
        self.charges + record.units()
    }
}

/// One run of deaths' budget (ADR-0223 D15): `DEATH_RUN_CHARGES_MAX` charges
/// of death hooks, one run a command's OOM gate and one a MAINTAIN tick, whose
/// expiry and eviction share it. The guard is read after each death, so the
/// death that reaches the budget is the run's last and a run spends under
/// twice it, an alias group's members apart. Not `Clone`: a second copy would
/// be a second budget.
#[derive(Debug)]
pub struct DeathRun {
    spent: u64,
    limit: u64,
    /// What the run had spent where its current loop began: 0, but under the
    /// plant that gives each loop a budget of its own.
    loop_base: u64,
    /// A loop of the run stopped on its budget with a candidate left
    /// ([`stops`](Self::stops)): the run is counted cut at its end.
    cut: bool,
}

impl DeathRun {
    /// A run at `limit` charges, the shipped `DEATH_RUN_CHARGES_MAX` or a
    /// test's lowered one (`Keyspace::death_run`).
    pub(crate) fn with_limit(limit: u64) -> DeathRun {
        DeathRun { spent: 0, limit: limit.min(DEATH_RUN_CHARGES_MAX), loop_base: 0, cut: false }
    }

    /// A run at the shipped budget.
    #[must_use]
    pub fn new() -> DeathRun {
        DeathRun::with_limit(DEATH_RUN_CHARGES_MAX)
    }

    /// A loop of deaths begins: a store's expiry, an eviction pass. Every
    /// loop of a run shares its one budget.
    pub(crate) fn begin_loop(&mut self) {
        // The plant: each loop starts a budget of its own.
        if cfg!(inf_canary_death_run_a_loop) {
            self.loop_base = self.spent;
        }
    }

    /// One death's charges.
    pub(crate) fn spend(&mut self, death: DeathCharges) {
        self.spent = self.spent.saturating_add(death.charges);
    }

    /// Whether the run has spent its budget: no further death in it.
    #[must_use]
    pub fn is_spent(&self) -> bool {
        // The plant: the budget is never read, so a run's deaths are unbounded.
        self.spent - self.loop_base >= self.limit && !cfg!(inf_canary_death_run_unbounded)
    }

    /// The charges its deaths spent.
    #[must_use]
    pub fn spent(&self) -> u64 {
        self.spent
    }

    /// The one predicate of a run's cut (ADR-0223 D15), asked by each loop of
    /// deaths where the budget may stop it: `true` when the run is spent, and
    /// the run is then cut where `candidate_left` (read only then) holds. A
    /// loop whose run was spent on its last candidate stopped nothing early.
    pub(crate) fn stops(&mut self, candidate_left: impl FnOnce() -> bool) -> bool {
        let spent = self.is_spent();
        if spent && !self.cut {
            self.cut = candidate_left();
        }
        spent
    }

    /// Whether a loop of the run stopped on its budget with a candidate left.
    #[must_use]
    pub(crate) fn is_cut(&self) -> bool {
        self.cut
    }
}

impl Default for DeathRun {
    fn default() -> DeathRun {
        DeathRun::new()
    }
}
