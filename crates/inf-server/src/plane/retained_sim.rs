//! The harness reads and setters: the bytes stopped readers keep and
//! the resume pass a cell owes (ADR-0229 D7), and the retained account's (ADR-0229 A2), the
//! effect log armed, the account read between
//! iterations, the test's cap and turn, a key's death hash. Under
//! `test-support` alone; tooling, never the data plane.

use inf_store::RetainedRead;

use super::{PlaneObserver, SegmentFs, ServerPlane};

impl<O: PlaneObserver + 'static, F: SegmentFs + Clone + 'static> ServerPlane<O, F> {
    /// Arms this cell's effect log at `bound` effects a step, at the
    /// node's build, in the scenario that reads it.
    pub fn arm_retained_for_sim(&self, bound: usize) {
        self.shared.store.borrow_mut().arm_retained(bound);
    }

    /// The cell's retained account read between iterations, beside
    /// `pair_bytes_for_sim`: the run's drained check and K39's high water.
    pub fn reply_retained_for_sim(&self) -> RetainedRead {
        let now_ms = self.shared.now.get().0 / 1_000_000;
        self.shared.store.borrow_mut().retained_read(now_ms)
    }

    /// The test's retained cap, before the first command.
    pub fn set_reply_retained_cap_for_sim(&self, bytes: u64) {
        self.shared.store.borrow_mut().set_retained_cap_for_sim(bytes);
    }

    /// The test's MAINTAIN turn count, before the first command.
    pub fn set_reply_turn_for_sim(&self, versions: u64) {
        self.shared.store.borrow_mut().set_reply_turn_for_sim(versions);
    }

    /// The keyed hash a `Retired` carries for `key` of database `db`.
    pub fn key_hash_for_sim(&self, db: usize, key: &[u8]) -> Option<u64> {
        self.shared.store.borrow().key_hash_for_sim(db, key)
    }

    /// The bytes this cell's stopped and resuming readers hold unparsed (ADR-0229
    /// D7): a DST schedule that acts once every frame is parsed waits for zero
    /// (tooling, never the data plane).
    pub fn kept_bytes_for_sim(&self) -> usize {
        let mut kept = 0;
        self.shared.conns.borrow_mut().for_each_mut(|conn| {
            let reader = conn.slot_parts().reader().filter(|reader| !reader.is_open());
            kept += reader.map_or(0, |reader| reader.buffered());
        });
        kept
    }

    /// Whether this cell owes a resume pass (ADR-0229 D7): a DST schedule that
    /// holds PARSE while one is owed proves it (tooling, never the data plane).
    pub fn resume_owed_for_sim(&self) -> bool {
        self.shared.resume_owed.get()
    }
}
