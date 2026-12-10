//! The retained account's harness reads and setters (REPLY-BYTES-oracle
//! §1.1, §1.6): the effect log armed, the account read between
//! iterations, the test's cap and turn, a key's death hash. Under
//! `test-support` alone; tooling, never the data plane.

use inf_store::RetainedRead;

use super::{PlaneObserver, SegmentFs, ServerPlane};

impl<O: PlaneObserver + 'static, F: SegmentFs + Clone + 'static> ServerPlane<O, F> {
    /// Arms this cell's effect log at `bound` effects a step, at the
    /// node's build, in the scenario that reads it (OQ-5).
    pub fn arm_retained_for_sim(&self, bound: usize) {
        self.shared.store.borrow_mut().arm_retained(bound);
    }

    /// The cell's retained account read between iterations, beside
    /// `pair_bytes_for_sim`: the run's drained check and K39's high water.
    pub fn reply_retained_for_sim(&self) -> RetainedRead {
        let now_ms = self.shared.now.get().0 / 1_000_000;
        self.shared.store.borrow_mut().retained_read(now_ms)
    }

    /// The test's retained cap, before the first command (I40).
    pub fn set_reply_retained_cap_for_sim(&self, bytes: u64) {
        self.shared.store.borrow_mut().set_retained_cap_for_sim(bytes);
    }

    /// The test's MAINTAIN turn count, before the first command (OQ-4).
    pub fn set_reply_turn_for_sim(&self, versions: u64) {
        self.shared.store.borrow_mut().set_reply_turn_for_sim(versions);
    }

    /// The keyed hash a `Retired` carries for `key` of database `db`.
    pub fn key_hash_for_sim(&self, db: usize, key: &[u8]) -> Option<u64> {
        self.shared.store.borrow().key_hash_for_sim(db, key)
    }
}
