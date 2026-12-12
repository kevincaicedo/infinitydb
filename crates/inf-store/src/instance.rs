//! Instance stamps (ADR-0213): what tells an ordered tree or a record table
//! from the one that stood in its place. A count of events inside one object
//! (a tree's mutations, a table's rebuilds) starts again in the next, so a
//! position that outlives its object carries the object's stamp beside it.

use core::num::NonZeroU64;

/// One instance of an ordered tree or of a record table: no two instances of
/// a cell share one, so a position is honoured only under the stamp it was
/// issued with. Boot-scoped, like every position: never persisted.
///
/// Minting makes it and what builds or empties the instance takes it, so a
/// second instance of one stamp does not compile (neither `Clone` nor `Copy`):
///
/// ```compile_fail,E0382
/// let stamp = inf_store::InstanceIssuer::new().mint();
/// let two_instances = [stamp, stamp];
/// ```
///
/// ```compile_fail,E0599
/// let stamp = inf_store::InstanceIssuer::new().mint();
/// let two_instances = [stamp.clone(), stamp];
/// ```
#[derive(Debug)]
pub struct InstanceStamp(NonZeroU64);

impl InstanceStamp {
    /// What the instance and its positions keep and compare. No stamp comes
    /// back from one.
    pub(crate) fn into_id(self) -> InstanceId {
        InstanceId(self.0)
    }
}

/// Which instance a position is of. Zero is none, so an `Option` of one costs
/// nothing.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct InstanceId(NonZeroU64);

impl InstanceId {
    /// The stamp's value, below `INSTANCE_STAMPS_MAX`.
    pub(crate) fn get(self) -> u64 {
        self.0.get()
    }

    /// The stamp as a `.SCAN` position carries it (ADR-0141 A1.1).
    #[cfg(feature = "doc")]
    pub(crate) fn nonzero(self) -> NonZeroU64 {
        self.0
    }
}

/// The bound every stamp of a cell stays below: under 2^63, so a stamp
/// shifted by one bit is exact (the hold table keys a version by its
/// instance beside its arena's bit). Owner: the cell's issuer. Crossing:
/// `mint` stops the cell after 2^63 − 2 stamps, centuries at a stamp a
/// nanosecond.
const INSTANCE_STAMPS_MAX: u64 = (1 << 63) - 1;

/// Mints a cell's stamps. The cell's `Keyspace` owns the one issuer and lends
/// it to whatever builds or empties an instance; nothing resets it (a test or
/// a bench with no keyspace owns its own).
#[derive(Debug)]
pub struct InstanceIssuer {
    next: NonZeroU64,
}

impl InstanceIssuer {
    // No `Default` and no `Clone`: a second issuer mints the first's stamps
    // again.
    #[allow(clippy::new_without_default, reason = "an issuer is made once, where it is owned")]
    #[must_use]
    pub const fn new() -> InstanceIssuer {
        InstanceIssuer { next: NonZeroU64::MIN }
    }

    /// A stamp no other instance of this cell has or will have.
    ///
    /// # Panics
    /// Once 2^63 − 2 stamps are out, the next reaching
    /// `INSTANCE_STAMPS_MAX`: a wrapped stamp would honour a stale position.
    #[must_use]
    pub fn mint(&mut self) -> InstanceStamp {
        let stamp = InstanceStamp(self.next);
        self.next = self
            .next
            .checked_add(1)
            .filter(|next| next.get() <= INSTANCE_STAMPS_MAX)
            .expect("the instance stamps are exhausted");
        stamp
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// A stamp for a test's one instance.
    pub(crate) fn stamp() -> InstanceStamp {
        InstanceIssuer::new().mint()
    }

    #[test]
    fn every_stamp_is_new() {
        let mut issuer = InstanceIssuer::new();
        let stamps: Vec<u64> = (0..100).map(|_| issuer.mint().0.get()).collect();
        assert_eq!(stamps, (1..=100).collect::<Vec<u64>>());
        assert_eq!(size_of::<Option<InstanceId>>(), 8, "no instance is free to name");
    }

    /// The last stamp but one is minted; the mint past it fails, and fails
    /// again: no stamp comes back.
    #[test]
    fn a_spent_issuer_fails_stop() {
        let last = INSTANCE_STAMPS_MAX - 1;
        let mut issuer = InstanceIssuer { next: NonZeroU64::new(last).expect("not zero") };
        assert_eq!(issuer.mint().0.get(), last);
        for _ in 0..2 {
            let minted = std::panic::catch_unwind(core::panic::AssertUnwindSafe(|| issuer.mint()));
            assert!(minted.is_err(), "a spent issuer minted {minted:?}");
        }
    }
}
