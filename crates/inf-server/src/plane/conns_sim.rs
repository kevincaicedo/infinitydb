//! What the simulator reads of a cell's connections between two iterations:
//! their reply accounts and streams (ADR-0249 D5, D8), and the delivery lists
//! beside them (ADR-0248 D1, D4). Tooling, never the data plane.

use crate::pubsub::Side;

use super::conn::ConnReplies;
use super::{PlaneObserver, SegmentFs, ServerPlane};

impl<O: PlaneObserver + 'static, F: SegmentFs + Clone + 'static> ServerPlane<O, F> {
    /// Names this cell holds reserved for a subscription not yet confirmed
    /// (ADR-0248 D1): between two of its iterations, one whose delta a peer
    /// has not acknowledged. The simulator's engagement counter reads it.
    pub fn pubsub_reserved_names_for_sim(&self) -> usize {
        self.shared.pubsub.borrow().reserved_names()
    }

    /// How far this cell's delivery lists stand from its connections
    /// (ADR-0248 D4), read whole between two iterations: the lists whose
    /// number is not their uncounted members', each connection's names out of
    /// their list or reserved set, and the connections' members their
    /// contexts do not name. A member whose connection is gone counts as
    /// none: an uncounted member of its list, no connection's. 0 always.
    pub fn pubsub_receiver_drift_for_sim(&self) -> usize {
        let mut conns = self.shared.conns.borrow_mut();
        let registry = self.shared.pubsub.borrow();
        let counted = |key| conns.get_mut(key).is_some_and(|conn| conn.side() == Side::Counted);
        let mut drift = registry.drifted_lists(counted);
        let (mut received, mut reserved) = (0usize, 0usize);
        conns.for_each_keyed_mut(|key, conn| {
            let (drifted, confirmed, reserving) = conn.drifted_names(key, &registry);
            drift += drifted;
            received += confirmed;
            reserved += reserving;
        });
        let (listed, held) = registry.members(|key| conns.get_mut(key).is_some());
        drift + listed.abs_diff(received) + held.abs_diff(reserved)
    }

    /// The most bytes one connection of this cell holds in its output's
    /// blocks, its waiting frames and its streams' receivers, replies and
    /// messages, walked over the buffers between two iterations (ADR-0249
    /// D8). The replies in a pump's window are its future's own and are not
    /// walked.
    pub fn conn_reply_bytes_for_sim(&self) -> u64 {
        let mut most = 0;
        self.shared.conns.borrow_mut().for_each_mut(|conn| {
            let receivers = conn.streams.receivers_capacity();
            let Some(link) = conn.link_mut() else { return };
            let held = link.replies().buffers();
            let blocks = held.blocks.iter().map(|(_, capacity)| capacity).sum::<usize>();
            let waiting: usize = held.waiting.iter().map(|(_, capacity)| capacity).sum();
            most = most.max((blocks + waiting + receivers) as u64);
        });
        most
    }

    /// Each connection's reply account between two iterations, `read` lent
    /// its buffers beside what it says they hold (ADR-0249 D8): the simulator
    /// compares the two, connection by connection.
    pub fn conn_replies_for_sim(&self, mut read: impl FnMut(&ConnReplies<'_>)) {
        self.shared.conns.borrow_mut().for_each_mut(|conn| {
            let receivers = conn.streams.receivers_capacity();
            let entries_full = conn.streams.is_full();
            let held_for_room = conn.held_for_room();
            let Some(link) = conn.link_mut() else { return };
            let account = link.replies();
            read(&ConnReplies {
                fd: link.fd,
                buffers: account.buffers(),
                receivers,
                promised: account.promised(),
                columns: account.columns(),
                unsent: link.out_len(),
                held_for_room,
                entries_full,
            });
        });
    }

    /// The stream entries out over this cell's connections, read from the
    /// budgets themselves (ADR-0229 D5): the simulator holds the producers'
    /// slots in use to their sum.
    pub fn conn_streams_for_sim(&self) -> u64 {
        let mut out = 0;
        let conns = &self.shared.conns;
        conns.borrow_mut().for_each_mut(|conn| out += u64::from(conn.streams.out()));
        out
    }

    /// Every connection admitted from now on has `entries` stream entries:
    /// the budget at more than the shipped one.
    #[cfg(any(test, feature = "test-support"))]
    pub fn set_conn_streams_for_sim(&self, entries: u32) {
        self.shared.conn_streams.set(entries);
    }

    /// `channel`'s delivery list between two iterations: its members, and how
    /// many of them no `PUBLISH` counts. The simulator's engagement counters
    /// read it.
    pub fn pubsub_list_for_sim(&self, channel: &[u8]) -> (usize, u32) {
        self.shared.pubsub.borrow().list(channel)
    }
}
