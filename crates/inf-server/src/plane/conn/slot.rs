//! A connection slot's state machine (ADR-0123 A2, ADR-0196 and its amendments): the states, the
//! one match that decides a delivery at one of them, and the cell that holds the state, which moves
//! by [`Conn::step`] alone. A slot stops counting as a receiver in one step, its fall, and the
//! names that fall in a turn are bounded: past [`CLOSE_NAMES_TURN`] the slot owes its fall
//! ([`Owed`]) and MAINTAIN's lap makes it ([`Falls`]).

use super::*;
use crate::limits::CLOSE_NAMES_TURN;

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
/// A1.2, ADR-0248 D4).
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
    /// [`ClosedBy`], so a run-out moves none. Private to this file: [`Slot::delivery`] is what a
    /// delivery asks.
    fn delivery(&self, own: bool) -> Delivery {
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

/// Whether a slot owes its fall, the step that ends its count as a receiver (ADR-0196 A2). The word
/// stands beside the state: a field of the two states an owed slot passes would be carried by each
/// closure given to [`Conn::step`], and one could drop it. [`Slot::is_legal`] holds the pairs.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Owed {
    No,
    /// The slot counts on, whatever its state, and is written nothing.
    Yes,
    /// The same, and its descriptor's `Close`, which goes out after the fall: a client that read
    /// its connection's end is counted nowhere.
    YesClose(RawFd),
}

/// The cell of a connection's state. The state is private to this file and lent shared
/// ([`read`](Self::read)) or by its parts ([`parts`](Self::parts)), never `&mut`, so its one mover
/// is [`Conn::step`].
pub(super) struct Slot {
    state: ConnSlot,
    owed: Owed,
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
        Slot { state: ConnSlot::Active { link, reader: Reader::new(parser) }, owed: Owed::No }
    }

    /// What a delivery does at the slot: its state's answer, but a slot that owes its fall counts
    /// on, written nothing. A state that counts answers alone: a message delivered reads no word.
    pub(super) fn delivery(&self, own: bool) -> Delivery {
        match self.state.delivery(own) {
            counts @ (Delivery::Push | Delivery::HoldOwn | Delivery::CountedUnwritten) => counts,
            ended @ (Delivery::UncountedUnwritten | Delivery::Gone) => self.ended_delivery(ended),
        }
    }

    /// The answer at a slot whose state counts no more, out of line: inlined, every delivery loads
    /// the word.
    #[cold]
    fn ended_delivery(&self, answer: Delivery) -> Delivery {
        if self.owed == Owed::No { answer } else { Delivery::CountedUnwritten }
    }

    /// Whether the word stands with a state it may: a slot owes its fall from the end of its
    /// stream, or its close, on, and one whose descriptor closed has fallen.
    fn is_legal(&self) -> bool {
        match self.owed {
            Owed::No => true,
            Owed::Yes => matches!(
                self.state,
                ConnSlot::Flushing { stream: PeerStream::Ended { .. }, .. }
                    | ConnSlot::Closing { .. }
            ),
            Owed::YesClose(_) => matches!(self.state, ConnSlot::Closing { .. }),
        }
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

/// The falls of a cell's slots, paced (ADR-0196 A2): the names that stop counting in a turn are at
/// most [`CLOSE_NAMES_TURN`], or one connection's. The one answer to whether a fall may be made,
/// for every step that ends a count and for MAINTAIN's lap alike.
pub(in crate::plane) struct Falls {
    /// The names that fell and that no turn has paid for. A debt, not a turn's count: a fall of
    /// five budgets holds the next one back five turns.
    level: Cell<usize>,
    /// The slots that owe their fall.
    owed: Cell<usize>,
    /// The falls that ever waited.
    deferred: Cell<u64>,
    /// The slab index the next lap begins at: a scan position, not an identity.
    cursor: Cell<usize>,
}

impl Falls {
    pub(in crate::plane) fn new() -> Falls {
        Falls {
            level: Cell::new(0),
            owed: Cell::new(0),
            deferred: Cell::new(0),
            cursor: Cell::new(0),
        }
    }

    /// Whether a fall of `names` may be made now. One of no name always may; a level of 0 admits
    /// any, so a connection of more names than the budget falls too.
    pub(in crate::plane) fn admits(&self, names: usize) -> bool {
        let level = self.level.get();
        names == 0
            || level == 0
            || level + names <= CLOSE_NAMES_TURN
            // Canary: every fall is made in the turn that asks it.
            || cfg!(inf_canary_close_names_unbounded)
    }

    /// A turn's budget paid. Whether there was a debt: with none no fall is owed, since only a
    /// debt refuses one.
    pub(in crate::plane) fn pay(&self) -> bool {
        let level = self.level.get();
        if level == 0 {
            debug_assert_eq!(self.owed.get(), 0, "a fall waits for a debt alone");
            return false;
        }
        // Canary: each turn forgets the debt, so a fall past the budget is not paid for.
        let paid = if cfg!(inf_canary_close_debt_dropped) { level } else { CLOSE_NAMES_TURN };
        self.level.set(level.saturating_sub(paid));
        true
    }

    pub(in crate::plane) fn owed(&self) -> usize {
        self.owed.get()
    }

    /// A debug build walks the slots at each sweep: the count is theirs.
    pub(in crate::plane) fn judge_owed(&self, conns: &mut ConnSlab) {
        if cfg!(debug_assertions) {
            let mut owing = 0;
            conns.for_each_mut(|conn| owing += usize::from(conn.owes_fall()));
            debug_assert_eq!(
                owing,
                self.owed.get(),
                "close-falls-drift: the count of owed falls is not the walk's"
            );
        }
    }

    pub(in crate::plane) fn deferred(&self) -> u64 {
        self.deferred.get()
    }

    /// The debt of `names` that fell, for a test whose subject is what waits behind it.
    #[cfg(test)]
    pub(in crate::plane) fn charge_for_test(&self, names: usize) {
        self.level.set(self.level.get() + names);
    }

    /// Where a lap of `indices` slots begins.
    pub(in crate::plane) fn lap_begin(&self, indices: usize) -> usize {
        // Canary: each lap begins at slot 0, so a high slot waits for every lower one.
        if cfg!(inf_canary_close_cursor_restarts) { 0 } else { self.cursor.get() % indices.max(1) }
    }

    /// The next lap begins at `index`.
    pub(in crate::plane) fn begin_at(&self, index: usize) {
        self.cursor.set(index);
    }
}

/// What MAINTAIN's lap did at a slot.
pub(in crate::plane) enum Lapped {
    /// It owes no fall.
    Passed,
    /// Its fall does not fit the turn: the next lap begins with it.
    Held,
    /// It fell. The `Close` it kept goes out now.
    Fell(Option<RawFd>),
}

/// Where a slot's step happens: its connection, the cell's registry, which an ended count is
/// taken from, and the cell's falls, which say when. [`Shared::step_at`] makes one, so no
/// transition is written without them.
#[derive(Clone, Copy)]
pub(in crate::plane) struct StepAt<'s> {
    key: ConnKey,
    registry: &'s RefCell<PubSubCell<ConnKey>>,
    falls: &'s Falls,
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
    pub(super) fn elsewhere(self) -> Self {
        StepAt { registry: Box::leak(Box::new(RefCell::new(PubSubCell::new(1)))), ..self }
    }
}

impl<O: PlaneObserver + 'static, F: SegmentFs + Clone + 'static> Shared<O, F> {
    /// The place of a step of `key`'s slot.
    pub(in crate::plane) fn step_at(&self, key: ConnKey) -> StepAt<'_> {
        StepAt { key, registry: &self.pubsub, falls: &self.falls }
    }
}

/// The one mover of a slot and the fall it makes, in this file so that no caller can move the slot
/// and drop the fall (ADR-0248 D4).
impl Conn {
    /// The one way to another state of the slot: the state `next` makes of it, with what `next`
    /// answers. A move that ends the connection's count as a receiver leaves it uncounted in every
    /// list it is in, or owes that fall: once in a slot's life, since no move starts a count.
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
            self.end_count(at);
        }
        debug_assert!(self.slot.is_legal(), "a slot that owes its fall is ended or closing");
        answer
    }

    /// The end of the slot's count: its fall, where the turn has room for its names, else the word
    /// that it is owed.
    fn end_count(&mut self, at: StepAt<'_>) {
        debug_assert!(self.slot.owed == Owed::No, "a count ends once");
        if at.falls.admits(self.cx.subscriptions.len()) {
            self.fall(at);
            return;
        }
        at.falls.deferred.set(at.falls.deferred.get() + 1);
        // Canary: the refused fall leaves no word, so none makes it.
        if cfg!(inf_canary_close_fall_lost) {
            return;
        }
        self.slot.owed = Owed::Yes;
        at.falls.owed.set(at.falls.owed.get() + 1);
    }

    /// MAINTAIN's lap at the slot: an owed fall, made if the turn has room for the names the
    /// connection holds now.
    pub(in crate::plane) fn lap_fall(&mut self, at: StepAt<'_>) -> Lapped {
        let close = match self.slot.owed {
            Owed::No => return Lapped::Passed,
            Owed::Yes => None,
            Owed::YesClose(fd) => Some(fd),
        };
        debug_assert!(
            close.is_some() || !matches!(self.slot.state, ConnSlot::Closing { .. }),
            "a closing slot that owes its fall keeps its `Close`"
        );
        if !at.falls.admits(self.cx.subscriptions.len()) {
            return Lapped::Held;
        }
        self.slot.owed = Owed::No;
        at.falls.owed.set(at.falls.owed.get() - 1);
        self.fall(at);
        Lapped::Fell(close)
    }

    /// Keeps the `Close` of the slot's descriptor `fd` where its fall is owed, for the lap that
    /// makes it to hand out. Whether it did.
    pub(in crate::plane) fn hold_close(&mut self, fd: RawFd) -> bool {
        if self.slot.owed == Owed::No {
            return false;
        }
        debug_assert!(self.slot.owed == Owed::Yes, "a descriptor has one `Close`");
        self.slot.owed = Owed::YesClose(fd);
        debug_assert!(self.slot.is_legal(), "a `Close` is kept by a closing slot");
        // Canary: the `Close` goes out now too, though the fall is owed.
        !cfg!(inf_canary_close_before_fall)
    }

    /// Whether the slot owes its fall.
    pub(in crate::plane) fn owes_fall(&self) -> bool {
        self.slot.owed != Owed::No
    }

    /// The fall: every confirmed subscription uncounted, in one step, since `NUMSUB` and `PUBLISH`
    /// read the one slot, and its names charged to the turns. Conns borrowed, then pubsub.
    fn fall(&self, at: StepAt<'_>) {
        let names = self.cx.subscriptions.len();
        if names == 0 {
            return;
        }
        at.falls.level.set(at.falls.level.get() + names);
        let mut registry = at.registry.borrow_mut();
        for kind in [SubKind::Channel, SubKind::Pattern] {
            let names = self.cx.subscriptions.names(kind);
            let confirmed = names.first(names.len()).filter(|(_, standing)| match standing {
                Standing::Confirmed => true,
                // Canary: the names of an open reservation fall too, in lists that do not hold it.
                Standing::Reserved => cfg!(inf_canary_numsub_uncount_takes_reserved),
            });
            registry.uncount(kind, confirmed.map(|(name, _)| name), at.key);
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
        let link = || Link::new(3, 0, 32);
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
    /// output's block list with its messages' box in it (ADR-0249 D8), its stream budget's list of
    /// free entries and the context's owner mark (ADR-0229 D5), its subscriptions' box, `None`
    /// until it holds a name (ADR-0248 D8), the word of a reader that is open
    /// (ADR-0229 D7), the Keep's two instants: the send's offer and the soonest one due (ADR-0249
    /// D9), and the word of a fall that is owed with the descriptor it keeps, 8 bytes (ADR-0196
    /// A2).
    #[test]
    #[cfg(target_pointer_width = "64")]
    fn a_connection_entry_keeps_its_size() {
        assert_eq!(size_of::<Conn>(), 440);
    }
}
