//! A connection slot's state machine (ADR-0123 A2, ADR-0196 and its A1): the states, the one
//! match that decides a delivery at one of them, and the cell that holds the state, which moves by
//! [`Conn::step`] alone.

use super::*;

/// A connection slot's state. `out` and the descriptor live only in
/// `Active` and `Flushing`, so a `Closing` or `Draining` slot has nothing
/// to send; a reader lives only in `Active` and in a [`ClosedBy::Peer`], so
/// a state that must not parse has nothing to feed. The queue, the context
/// and the pump are the slab entry's ([`Conn`]): every occupied state runs
/// the queue to its end.
pub(in crate::plane) enum ConnSlot {
    /// Serving: received bytes parse, replies are sent.
    Active { link: Link, reader: Reader },
    /// A close of the flush shape: still sending what the commands read
    /// before the plane's mark or the peer's end of stream owe.
    Flushing { link: Link, stream: PeerStream },
    /// The descriptor's `Close` is in flight: queued commands run, every
    /// reply is dropped.
    Closing { by: ClosedBy },
    /// The descriptor is closed: the queue runs to its end, then the local
    /// registries drop the connection and its pump ships the deltas.
    Draining { by: ClosedBy },
}

/// A flushing slot's stream: `Open` while the peer may still send (the
/// plane marked the slot), `Ended` once its end of stream was read. A
/// reader in `Flushing` implies an ended stream, and the end of stream
/// outlives the reader's end, so a delivery's count reads it.
pub(in crate::plane) enum PeerStream {
    Open,
    Ended { by: ClosedBy },
}

/// Whether a closing slot still holds a reader (ADR-0196 D2, A1.1): `Peer`
/// keeps it, its stash with it, for the bytes read before the end of stream
/// or before `Closed`; `Plane` parses nothing.
pub(in crate::plane) enum ClosedBy {
    /// `taken_at` is the cell's inbox take count when the slot entered its
    /// `Peer` state: once a take has completed since, every entry a receive
    /// returned before then has been parsed. Compared with `!=` only: a
    /// wrap back to it makes one run-out wait one more take.
    Peer {
        reader: Reader,
        taken_at: u64,
    },
    Plane,
}

impl ClosedBy {
    /// The same selector with a `Peer`'s take count stamped anew: every
    /// entry into a `Peer` state stamps it.
    pub(super) fn stamped(self, inbox_takes: u64) -> ClosedBy {
        match self {
            ClosedBy::Peer { reader, taken_at: _ } => {
                ClosedBy::Peer { reader, taken_at: inbox_takes }
            }
            ClosedBy::Plane => ClosedBy::Plane,
        }
    }

    pub(super) fn state_bytes(&self) -> usize {
        match self {
            ClosedBy::Peer { reader, .. } => reader.state_bytes(),
            ClosedBy::Plane => 0,
        }
    }
}

/// The one way a `Peer` reader ends (ADR-0196 D3): its partial frame, its
/// stash and any unparsed bytes are dropped, and the selector parses
/// nothing more.
pub(super) fn end_reader(by: &mut ClosedBy) {
    *by = ClosedBy::Plane;
}

/// What a delivery does at a slot. Each of its variants says whether a `PUBLISH` counts the
/// connection ([`Delivery::counted`]), so a count is a column of the writers' one match (ADR-0196
/// A1.2, ADR-0218 A2).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(in crate::plane) enum Delivery {
    /// The frame is written into the slot's output, at once.
    Push,
    /// The publisher's own frame rides its reply instead, emitted right after the receiver count,
    /// in `Active` and `Flushing` alike (ADR-0101).
    HoldOwn,
    /// A flushing slot whose stream is open: written nothing that arrives after its mark.
    CountedUnwritten,
    /// A flushing slot whose end of stream was read: written nothing, and no receiver.
    UncountedUnwritten,
    /// A closing or draining slot is not a receiver.
    Gone,
}

impl Delivery {
    /// Whether a `PUBLISH` counts the connection.
    pub(in crate::plane) fn counted(self) -> bool {
        match self {
            Delivery::Push | Delivery::HoldOwn | Delivery::CountedUnwritten => true,
            Delivery::UncountedUnwritten | Delivery::Gone => false,
        }
    }
}

impl ConnSlot {
    /// The one match on a slot's state that decides a delivery: what a publish writes there, and
    /// whether it counts it. `own` is the publisher's own connection. No answer reads a
    /// [`ClosedBy`], so a run-out moves none.
    pub(in crate::plane) fn delivery(&self, own: bool) -> Delivery {
        match self {
            ConnSlot::Closing { .. } | ConnSlot::Draining { .. } => Delivery::Gone,
            // Canary: a flushing slot's answer before the defer branch,
            // so the publisher's own frames are dropped.
            #[cfg(inf_canary_flushing_drops_own_frame)]
            ConnSlot::Flushing { stream, .. } => match stream {
                PeerStream::Open => Delivery::CountedUnwritten,
                PeerStream::Ended { .. } => Delivery::UncountedUnwritten,
            },
            ConnSlot::Active { .. } | ConnSlot::Flushing { .. } if own => Delivery::HoldOwn,
            ConnSlot::Active { .. } => Delivery::Push,
            // Canary: the delivery is written into a flushing slot.
            #[cfg(inf_canary_flushing_takes_delivery)]
            ConnSlot::Flushing { .. } => Delivery::Push,
            // A subscriber counts until the server reads its end of stream (ADR-0196 D4, A1.2).
            #[cfg(not(inf_canary_flushing_takes_delivery))]
            ConnSlot::Flushing { stream, .. } => match stream {
                // Canary: a marked slot whose stream is open is not counted.
                #[cfg(inf_canary_marked_slot_uncounted)]
                PeerStream::Open => Delivery::UncountedUnwritten,
                #[cfg(not(inf_canary_marked_slot_uncounted))]
                PeerStream::Open => Delivery::CountedUnwritten,
                // Canary: a half-closed slot is counted.
                #[cfg(inf_canary_half_closed_counted)]
                PeerStream::Ended { .. } => Delivery::CountedUnwritten,
                #[cfg(not(inf_canary_half_closed_counted))]
                PeerStream::Ended { .. } => Delivery::UncountedUnwritten,
            },
        }
    }
}

/// The cell of a connection's state. The state is private to this file and lent shared
/// ([`read`](Self::read)) or by its parts ([`parts`](Self::parts)), never `&mut`, so its one mover
/// is [`Conn::step`].
pub(super) struct Slot {
    state: ConnSlot,
}

/// What a slot's state lends to be written in place: none of it is the state.
pub(in crate::plane) enum SlotMut<'a> {
    Active {
        link: &'a mut Link,
        reader: &'a mut Reader,
    },
    /// `Flushing` `Open`.
    Open {
        link: &'a mut Link,
    },
    /// `Flushing` `Ended`.
    Ended {
        link: &'a mut Link,
        by: &'a mut ClosedBy,
    },
    Closing {
        by: &'a mut ClosedBy,
    },
    Draining {
        by: &'a mut ClosedBy,
    },
}

impl<'a> SlotMut<'a> {
    /// The descriptor and staged output of a slot that can still send.
    pub(in crate::plane) fn link(self) -> Option<&'a mut Link> {
        match self {
            SlotMut::Active { link, .. } | SlotMut::Open { link } | SlotMut::Ended { link, .. } => {
                Some(link)
            }
            SlotMut::Closing { .. } | SlotMut::Draining { .. } => None,
        }
    }

    /// The reader of a slot that parses.
    pub(in crate::plane) fn reader(self) -> Option<&'a mut Reader> {
        match self {
            SlotMut::Active { reader, .. }
            | SlotMut::Ended { by: ClosedBy::Peer { reader, .. }, .. }
            | SlotMut::Closing { by: ClosedBy::Peer { reader, .. } }
            | SlotMut::Draining { by: ClosedBy::Peer { reader, .. } } => Some(reader),
            SlotMut::Open { .. }
            | SlotMut::Ended { by: ClosedBy::Plane, .. }
            | SlotMut::Closing { by: ClosedBy::Plane }
            | SlotMut::Draining { by: ClosedBy::Plane } => None,
        }
    }
}

impl Slot {
    /// An admitted connection's state: the one constructor.
    pub(super) fn admitted(link: Link, parser: ConnParser) -> Slot {
        Slot { state: ConnSlot::Active { link, reader: Reader::new(parser) } }
    }

    pub(super) fn read(&self) -> &ConnSlot {
        &self.state
    }

    pub(super) fn parts(&mut self) -> SlotMut<'_> {
        match &mut self.state {
            ConnSlot::Active { link, reader } => SlotMut::Active { link, reader },
            ConnSlot::Flushing { link, stream: PeerStream::Open } => SlotMut::Open { link },
            ConnSlot::Flushing { link, stream: PeerStream::Ended { by } } => {
                SlotMut::Ended { link, by }
            }
            ConnSlot::Closing { by } => SlotMut::Closing { by },
            ConnSlot::Draining { by } => SlotMut::Draining { by },
        }
    }

    /// The link a confirmation is written into: a flushing slot sends what
    /// it owes (ADR-0196), a confirmation like any reply.
    pub(super) fn confirm_link(&mut self) -> Option<&mut Link> {
        // Canary: a flushing slot's confirmation is dropped.
        #[cfg(inf_canary_push_flushing_confirm_dropped)]
        if let ConnSlot::Flushing { .. } = self.state {
            return None;
        }
        self.parts().link()
    }
}

/// Where a slot's step happens: its connection, and the cell's registry, which an ended count is
/// taken from. [`Shared::step_at`] makes one, so no transition is written without the registry.
#[derive(Clone, Copy)]
pub(in crate::plane) struct StepAt<'s> {
    key: ConnKey,
    registry: &'s RefCell<PubSubCell<ConnKey>>,
}

impl StepAt<'_> {
    pub(super) fn key(&self) -> ConnKey {
        self.key
    }

    /// Canaries: the step's fall is taken from another registry, so the lists keep it.
    #[cfg(any(
        inf_canary_numsub_close_stays_counted,
        inf_canary_numsub_flush_end_stays_counted,
        inf_canary_numsub_kill_stays_counted
    ))]
    pub(super) fn elsewhere(self) -> StepAt<'static> {
        StepAt { key: self.key, registry: Box::leak(Box::new(RefCell::new(PubSubCell::new(1)))) }
    }
}

impl<O: PlaneObserver + 'static, F: SegmentFs + Clone + 'static> Shared<O, F> {
    /// The place of a step of `key`'s slot.
    pub(in crate::plane) fn step_at(&self, key: ConnKey) -> StepAt<'_> {
        StepAt { key, registry: &self.pubsub }
    }
}

/// The one mover of a slot and the fall it makes, in this file so that no caller can move the slot
/// and drop the fall (ADR-0218 A2).
impl Conn {
    /// The one way to another state of the slot: the state `next` makes of it, with what `next`
    /// answers. A move that ends the connection's count as a receiver leaves it uncounted in every
    /// list it is in: once in a slot's life, since no move starts a count.
    pub(super) fn step<T>(
        &mut self,
        at: StepAt<'_>,
        next: impl FnOnce(ConnSlot) -> (ConnSlot, T),
    ) -> T {
        let before = self.slot.state.delivery(false).counted();
        // A stateless placeholder, overwritten below.
        let held = ConnSlot::Closing { by: ClosedBy::Plane };
        let (state, answer) = next(core::mem::replace(&mut self.slot.state, held));
        self.slot.state = state;
        let after = self.slot.state.delivery(false).counted();
        debug_assert!(before || !after, "no transition makes a slot a receiver again");
        if before && !after {
            self.uncount(at);
        }
        answer
    }

    /// The fall of every confirmed subscription, conns borrowed, then pubsub.
    fn uncount(&self, at: StepAt<'_>) {
        if self.cx.sub_channels.is_empty() && self.cx.sub_patterns.is_empty() {
            return;
        }
        let mut registry = at.registry.borrow_mut();
        for kind in [SubKind::Channel, SubKind::Pattern] {
            let (confirmed, reserved) = self.split_reserved(kind);
            registry.uncount(kind, confirmed, at.key);
            // Canary: the names of an open reservation fall too, in lists that do not hold it.
            if cfg!(inf_canary_numsub_uncount_takes_reserved) {
                registry.uncount(kind, reserved, at.key);
            }
        }
    }

    /// The connection's names of `kind`: those confirmed, then those its open reservation holds.
    pub(super) fn split_reserved(&self, kind: SubKind) -> (&[Vec<u8>], &[Vec<u8>]) {
        let names = match kind {
            SubKind::Channel => &self.cx.sub_channels,
            SubKind::Pattern => &self.cx.sub_patterns,
        };
        let reserved = match self.reserving {
            Some((reserving, count)) if reserving == kind => count as usize,
            Some(_) | None => 0,
        };
        let confirmed = names.len().checked_sub(reserved);
        debug_assert!(confirmed.is_some(), "a reservation's names are the context's last");
        match confirmed {
            Some(confirmed) => names.split_at(confirmed),
            None => (&[], names),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every state a slot has, what a delivery does there, and what the publisher's own does: both
    /// `Ended` forms, with a reader and without one, answer alike, so a run-out moves no count.
    #[test]
    fn every_state_has_its_delivery() {
        let link = || Link::new(3, 0, crate::limits::conn_reply_receivers(1));
        let peer = || {
            let reader = Reader::new(ConnParser::new(ParserLimits::default()));
            ClosedBy::Peer { reader, taken_at: 0 }
        };
        let ended = |by| ConnSlot::Flushing { link: link(), stream: PeerStream::Ended { by } };
        let active = Slot::admitted(link(), ConnParser::new(ParserLimits::default())).state;
        let open = ConnSlot::Flushing { link: link(), stream: PeerStream::Open };
        use Delivery::{CountedUnwritten, Gone, HoldOwn, Push, UncountedUnwritten};
        for (state, slot, other, own) in [
            ("active", active, Push, HoldOwn),
            ("flushing open", open, CountedUnwritten, HoldOwn),
            ("flushing ended, a reader", ended(peer()), UncountedUnwritten, HoldOwn),
            ("flushing ended, none", ended(ClosedBy::Plane), UncountedUnwritten, HoldOwn),
            ("closing, a reader", ConnSlot::Closing { by: peer() }, Gone, Gone),
            ("closing, none", ConnSlot::Closing { by: ClosedBy::Plane }, Gone, Gone),
            ("draining, a reader", ConnSlot::Draining { by: peer() }, Gone, Gone),
            ("draining, none", ConnSlot::Draining { by: ClosedBy::Plane }, Gone, Gone),
        ] {
            assert_eq!(slot.delivery(false), other, "{state}");
            assert_eq!(slot.delivery(true), own, "{state}: the publisher's own");
        }
        for (delivery, counted) in [
            (Push, true),
            (HoldOwn, true),
            (CountedUnwritten, true),
            (UncountedUnwritten, false),
            (Gone, false),
        ] {
            assert_eq!(delivery.counted(), counted, "{delivery:?}");
        }
    }

    /// A slab entry's bytes: what every admitted connection costs its cell (L5),
    /// its queue, capped, with its byte account among them (ADR-0229 D7), its reply account, the
    /// output's block list in it (ADR-0229 D8), its stream budget's list of free entries and the
    /// context's owner mark (ADR-0229 D5), and the word of a reader that is open (ADR-0229 D7).
    #[test]
    #[cfg(target_pointer_width = "64")]
    fn a_connection_entry_keeps_its_size() {
        assert_eq!(size_of::<Conn>(), 456);
    }
}
