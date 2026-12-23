//! The reply streams' reads and faults for the DST and the wire tests
//! (ADR-0229 D2, D4, D9): counters read between iterations, and the test
//! build's peer fault. Tooling, never the data plane.

use super::*;

impl<O: PlaneObserver + 'static, F: SegmentFs + Clone + 'static> ServerPlane<O, F> {
    /// `reply_eager_over_chunk`: replies over one chunk this cell, an owner,
    /// answered whole to a remote origin (ADR-0229 D2).
    pub fn reply_eager_over_chunk(&self) -> u64 {
        self.shared.fabric.borrow().eager_over_chunk()
    }

    /// `reply_stray_results`: results this cell, a consumer, read whose key
    /// named no route (ADR-0229 D4).
    pub fn reply_stray_results(&self) -> u64 {
        self.shared.fabric.borrow().stray_results()
    }

    /// This cell's producer streams, as an owner (ADR-0229 D4, D9): slots
    /// in use, opens that took a slot, and Nexts diagnosed. The DST's and
    /// the wire tests' read between iterations (tooling, never the data
    /// plane).
    #[cfg(all(feature = "doc", any(test, feature = "test-support")))]
    pub fn reply_streams_for_sim(&self) -> (u32, u64, u64) {
        let producer = self.shared.producer.streams();
        (producer.in_use().0, producer.opened(), producer.diagnosed())
    }

    /// The test build's `reply_step_twice`: this cell, a consumer, stages
    /// its last step a second time under a token and route of its own, a
    /// peer's fault no shipped build makes (ADR-0229 D4). False, and
    /// nothing staged, with no step staged, its duplicate staged already,
    /// or no route slot free.
    #[cfg(feature = "test-support")]
    pub fn reply_step_twice_for_sim(&mut self) -> bool {
        self.shared.fabric.borrow_mut().step_twice_for_sim()
    }

    /// The test build's `stray_result_for_sim`: this cell, an owner, sends
    /// the next chunk it answers first under the last token it answered
    /// toward that consumer, with the step's stream and sequence and other
    /// bytes, a peer's fault no shipped build makes (ADR-0229 D4). Its key
    /// names no route at the consumer: one stray, beside the step's route.
    #[cfg(feature = "test-support")]
    pub fn reply_stray_result_for_sim(&mut self) {
        self.shared.fabric.borrow_mut().stray_result_for_sim();
    }
}
