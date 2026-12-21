//! A stream at its consumer (ADR-0229 D4, D5): the connection's one stream
//! entry with its receiver, and a pump's place on its peer's step list.
//!
//! The entry is the connection's own state, made with its task and freed
//! with it, so FABRIC-IN reaches it by the connection's key alone and copies
//! a chunk out of a frame it cannot keep. One entry a connection: a remote op
//! takes it before its send, and while it is out the pump dispatches nothing
//! more. The receiver holds one chunk at the most: the pump reserves it to
//! [`REPLY_CHUNK_BYTES_MAX`] before it stages sequence 0, so only a stream
//! pays it and no chunk's arrival allocates, and frees it when the entry
//! returns. One step is outstanding a stream: a Next or a Cancel is staged
//! only when the last step's result was read.
//!
//! A step waits for a route slot toward its peer on [`StepWait`], a place
//! in the peer's step list: a pump stages fresh only behind no waiter and
//! with a free slot beyond the grants given, and a read result grants the
//! list's head, so no slot idles beside a waiter. The wait departs from
//! ADR-0229 D3's fair cursor (no waiter per wake) until that cursor
//! replaces it.

use inf_fabric::limits::REPLY_CHUNK_BYTES_MAX;
use inf_fabric::{ReleaseCause, StreamAction, StreamId, StreamResult};
use inf_runtime::park;
use inf_wire::{Domain, Refusal};

use super::dispatch::{Settled, render_outcome};

use super::credit::{Routed, StepTurn};
use super::*;

/// A connection's streams: one entry, boxed so a connection slot pays a
/// pointer and a live connection the entry (ADR-0229 D5).
#[derive(Debug)]
pub(super) struct ConsumerStreams {
    entry: Box<ConsumerEntry>,
}

/// The entry: its state and its receiver.
#[derive(Debug)]
struct ConsumerEntry {
    state: EntryState,
    /// One chunk at the most (ADR-0229 D8): reserved before sequence 0,
    /// freed when the entry returns.
    receiver: Vec<u8>,
}

/// The entry's states, the root's consumer table at one entry.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum EntryState {
    /// No op holds the entry.
    Free,
    /// A remote op took it before its send; its first outcome is awaited.
    Reserved,
    /// A stream with no step out; its next step carries `sequence`.
    Idle { stream: StreamId, sequence: u64 },
    /// A step is out; its result must name `stream` and `sequence`.
    Pulling { stream: StreamId, sequence: u64 },
    /// The step's result was read: a chunk's bytes are in the receiver, or
    /// the producer ended the stream.
    Landed { stream: StreamId, sequence: u64, result: Landed },
    /// A chunk's bytes were copied into `out`: the receiver stays the
    /// stream's until those bytes left `out` for a send buffer (ADR-0229
    /// D8), which the connection's link reads.
    Sending { stream: StreamId, sequence: u64 },
}

/// A step's result as the entry keeps it: a chunk's bytes are in the
/// receiver.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Landed {
    Chunk { last: bool },
    Cancelled,
    Stale,
    Released(ReleaseCause),
}

/// The entry, taken: built only by [`ConsumerStreams::take`], neither
/// `Clone` nor `Copy`, and given back by [`ConsumerStreams::give_back`], so
/// a send that takes no entry cannot open a stream.
#[derive(Debug)]
pub(super) struct EntryTaken {
    _sealed: (),
}

impl ConsumerStreams {
    /// The entry Free, its receiver unallocated: made with the connection.
    pub(super) fn new() -> ConsumerStreams {
        let entry = ConsumerEntry { state: EntryState::Free, receiver: Vec::new() };
        ConsumerStreams { entry: Box::new(entry) }
    }

    /// Takes the entry for one remote op, before its send; `None` while it
    /// is out, so the pump dispatches nothing more.
    pub(super) fn take(&mut self) -> Option<EntryTaken> {
        if self.entry.state != EntryState::Free {
            return None;
        }
        self.entry.state = EntryState::Reserved;
        Some(EntryTaken { _sealed: () })
    }

    /// Whether the entry is out: the pump's dispatch window reads it.
    pub(super) fn out(&self) -> bool {
        self.entry.state != EntryState::Free
    }

    /// The op's first outcome is a stream: the entry stays, and its
    /// receiver is reserved to one chunk before sequence 0 is staged. An
    /// allocation refused here is the process's, as `out`'s growth is.
    pub(super) fn open(&mut self, taken: &EntryTaken, stream: StreamId) {
        let _ = taken;
        debug_assert_eq!(self.entry.state, EntryState::Reserved, "a stream opens a reserved entry");
        debug_assert!(self.entry.receiver.is_empty(), "a free entry's receiver holds nothing");
        // The plant: a Next staged before its receiver's reservation, the
        // receiver grown by the first chunk's arrival.
        if !cfg!(inf_canary_reply_next_before_reservation) {
            self.entry.receiver.reserve_exact(REPLY_CHUNK_BYTES_MAX);
        }
        self.entry.state = EntryState::Idle { stream, sequence: 0 };
    }

    /// The step the pump stages next: its stream and sequence, the entry
    /// then Pulling. `None` with no stream open or a step out.
    pub(super) fn pull(&mut self) -> Option<(StreamId, u64)> {
        let EntryState::Idle { stream, sequence } = self.entry.state else {
            return None;
        };
        self.entry.state = EntryState::Pulling { stream, sequence };
        Some((stream, sequence))
    }

    /// FABRIC-IN's delivery of a routed result: the entry's own test, the
    /// result's stream and sequence against the step it has out. A chunk is
    /// copied into the receiver, which was reserved, so nothing allocates.
    /// False, and nothing moves, for a result of no step out: a duplicate,
    /// a stray, or a result whose connection's entry was given back.
    pub(super) fn deliver(
        &mut self,
        stream: StreamId,
        sequence: u64,
        result: StreamResult<'_>,
    ) -> bool {
        let EntryState::Pulling { stream: out, sequence: at } = self.entry.state else {
            return false;
        };
        if out != stream || at != sequence {
            return false;
        }
        let landed = match result {
            StreamResult::Chunk(chunk) => {
                let bytes = chunk.bytes();
                // The plant: the header went at the open, so the first
                // chunk's own is skipped.
                #[cfg(inf_canary_reply_early_bulk_header)]
                let bytes = if sequence == 0 {
                    let header = bytes.windows(2).position(|pair| pair == b"\r\n");
                    &bytes[header.map_or(0, |at| at + 2)..]
                } else {
                    bytes
                };
                let receiver = &mut self.entry.receiver;
                debug_assert!(receiver.is_empty(), "a step is staged only with the receiver free");
                debug_assert!(
                    receiver.capacity() >= bytes.len(),
                    "the receiver holds a chunk without growing",
                );
                receiver.extend_from_slice(bytes);
                Landed::Chunk { last: chunk.last() }
            }
            StreamResult::Cancelled => Landed::Cancelled,
            StreamResult::Stale => Landed::Stale,
            StreamResult::Released(cause) => Landed::Released(cause),
        };
        self.entry.state = EntryState::Landed { stream, sequence, result: landed };
        true
    }

    /// The landed result, if one is: the pump's poll after its wake.
    pub(super) fn landed(&self) -> Option<Landed> {
        match self.entry.state {
            EntryState::Landed { result, .. } => Some(result),
            EntryState::Free
            | EntryState::Reserved
            | EntryState::Idle { .. }
            | EntryState::Pulling { .. }
            | EntryState::Sending { .. } => None,
        }
    }

    /// A nonterminal chunk's bytes were copied into `out`, and the next step
    /// waits until they left it: the receiver keeps its buffer where the
    /// connection's account still charges it (`stays`), and frees it where
    /// the charge moved with the bytes (ADR-0229 D8).
    pub(super) fn copied(&mut self, stays: bool) {
        let EntryState::Landed { stream, sequence, result: Landed::Chunk { last: false } } =
            self.entry.state
        else {
            debug_assert!(false, "only a nonterminal chunk waits for its bytes to leave");
            return;
        };
        self.entry.receiver.clear();
        if !stays {
            self.entry.receiver = Vec::new();
        }
        self.entry.state = EntryState::Sending { stream, sequence };
    }

    /// The copied chunk's bytes left `out`, or the slot stopped sending:
    /// the receiver is free, and the next step carries the next sequence.
    pub(super) fn sent(&mut self) {
        let EntryState::Sending { stream, sequence } = self.entry.state else {
            debug_assert!(false, "only a sending entry's bytes leave `out`");
            return;
        };
        let next = next_sequence(sequence);
        // Charged again as the bytes left: a receiver freed meanwhile is
        // allocated before the next step is staged, as at the open.
        self.entry.receiver.reserve_exact(REPLY_CHUNK_BYTES_MAX);
        self.entry.state = EntryState::Idle { stream, sequence: next };
    }

    /// The chunk in the receiver.
    pub(super) fn receiver(&self) -> &[u8] {
        &self.entry.receiver
    }

    /// The landed chunk's bytes left the receiver (copied into `out`, or
    /// dropped at a close): the receiver is free, and the next step carries
    /// the next sequence. A last chunk leaves no stream open.
    pub(super) fn consume(&mut self) {
        let EntryState::Landed { stream, sequence, result: Landed::Chunk { last: false } } =
            self.entry.state
        else {
            debug_assert!(false, "only a nonterminal chunk is consumed into the next step");
            return;
        };
        self.entry.receiver.clear();
        let next = next_sequence(sequence);
        self.entry.state = EntryState::Idle { stream, sequence: next };
    }

    /// The entry returns, its receiver freed: at a first outcome that is no
    /// stream, or at the stream's terminal custody, its last chunk consumed
    /// or `Cancelled`, `Stale` or `Released` read (ADR-0229 D5).
    pub(super) fn give_back(&mut self, taken: EntryTaken) {
        let _ = taken;
        debug_assert!(
            !matches!(self.entry.state, EntryState::Pulling { .. }),
            "an entry with a step out returns only at its result",
        );
        self.entry.state = EntryState::Free;
        self.entry.receiver = Vec::new();
    }

    /// The receiver's allocation, the simulator's walk.
    pub(super) fn receiver_capacity(&self) -> usize {
        self.entry.receiver.capacity()
    }

    /// The bytes the connection pays for its streams, counted in its state:
    /// the entry's box and its receiver's capacity.
    pub(super) fn bytes(&self) -> usize {
        size_of::<ConsumerEntry>() + self.entry.receiver.capacity()
    }
}

/// The sequence after `sequence`, one a consumed chunk from 0: sequences
/// are unreachable at `u64` (ADR-0229 D4, sequences never wrap).
fn next_sequence(sequence: u64) -> u64 {
    sequence.checked_add(1).expect("a stream's sequences end past u64")
}

/// The wakes FABRIC-IN's step results owe, made after the drain: each
/// pump whose entry a result landed at, and each peer whose freed route
/// slot was granted to its step list's head. At most one of each a drained
/// frame.
#[derive(Debug, Default)]
pub(super) struct StreamWakes {
    pumps: Vec<TaskId>,
    grants: Vec<CellId>,
}

impl StreamWakes {
    /// Room for one pass's frames, before the cell serves: the drain's
    /// frame bound, never its budget.
    pub(super) fn for_drain() -> StreamWakes {
        let frames = super::FABRIC_DRAIN_FRAMES_MAX;
        StreamWakes { pumps: Vec::with_capacity(frames), grants: Vec::with_capacity(frames) }
    }

    /// The pumps' and the grants' rooms, as reserved.
    #[cfg(test)]
    pub(super) fn room(&self) -> (usize, usize) {
        (self.pumps.capacity(), self.grants.capacity())
    }

    /// Wakes each pump by id and each granted peer's list head, in the
    /// order the results were read; both lists left empty.
    pub(super) fn wake(&mut self, executor: &mut CellExecutor, waiters: &WaitList<CellId>) {
        for peer in self.grants.drain(..) {
            let _ = waiters.wake_one(peer);
        }
        for pump in self.pumps.drain(..) {
            let _ = executor.wake(pump);
        }
    }
}

/// FABRIC-IN's split of a drained op: a `StreamResult` goes to its arm,
/// and every other op is handed back to be handled.
pub(super) fn route_stream_result<
    'o,
    O: PlaneObserver + 'static,
    F: SegmentFs + Clone + 'static,
>(
    shared: &Shared<O, F>,
    from: CellId,
    op: Op<'o>,
    routed: Option<Routed>,
    wakes: &mut StreamWakes,
) -> Option<Op<'o>> {
    match op {
        Op::StreamResult { stream, sequence, result, .. } => {
            stream_result_arm(shared, from, routed, stream, sequence, result, wakes);
            None
        }
        other @ (Op::Read { .. }
        | Op::Write { .. }
        | Op::Apply { .. }
        | Op::ApplyNs { .. }
        | Op::Batch { .. }
        | Op::Reply { .. }
        | Op::AdoptConn { .. }
        | Op::StreamStep { .. }
        | Op::IdxLeg { .. }
        | Op::QueryOp { .. }) => Some(other),
    }
}

/// FABRIC-IN's arm for a `StreamResult` from `from`, its route taken in the
/// drain step that returned its credit (ADR-0229 D4): a stray moves nothing
/// more (it was counted); a routed result reaches its connection's entry,
/// whose own test reads its stream and sequence, and its pump is woken by
/// id. A granted slot wakes its peer's list head.
fn stream_result_arm<O: PlaneObserver + 'static, F: SegmentFs + Clone + 'static>(
    shared: &Shared<O, F>,
    from: CellId,
    routed: Option<Routed>,
    stream: StreamId,
    sequence: u64,
    result: StreamResult<'_>,
    wakes: &mut StreamWakes,
) {
    let Some(Routed { conn, grant }) = routed else { return };
    if grant {
        wakes.grants.push(from);
    }
    // A draining slot stays occupied until its stream is terminal, so a
    // route's connection is present; in release a vacant one drops the
    // result as a stray.
    let landed =
        shared.with_conn(conn, |c| c.streams.deliver(stream, sequence, result).then_some(c.pump));
    debug_assert!(landed.is_some(), "a route's connection stays until its result");
    if let Some(Some(pump)) = landed {
        wakes.pumps.push(pump);
    }
}

/// A pump's place on its peer's step list, from its first paced stage to
/// its claim or its drop (ADR-0229 D3 until the fair cursor). Its drop
/// leaves the list, and an offer no waiter is left to claim returns its
/// slot. A claimed grant is staged in the claim's step, with no await
/// between, so no grant outlives its place.
pub(super) struct StepWait<'u, O: PlaneObserver + 'static, F: SegmentFs + Clone + 'static> {
    shared: &'u Rc<Shared<O, F>>,
    to: CellId,
    behind: bool,
}

impl<'u, O: PlaneObserver + 'static, F: SegmentFs + Clone + 'static> StepWait<'u, O, F> {
    /// Joins `to`'s step list at its tail.
    fn join(shared: &'u Rc<Shared<O, F>>, to: CellId) -> StepWait<'u, O, F> {
        shared.fabric.borrow_mut().join_step(to);
        StepWait { shared, to, behind: true }
    }

    /// Claims the grant a result offered the list, the turn to stage with;
    /// `None` for a wake with none, which waits again.
    fn claim(&mut self) -> Option<StepTurn> {
        debug_assert!(self.behind, "a place behind claims once");
        let grant = self.shared.fabric.borrow_mut().claim_step(self.to)?;
        self.behind = false;
        Some(StepTurn::Granted(grant))
    }
}

impl<O: PlaneObserver + 'static, F: SegmentFs + Clone + 'static> Drop for StepWait<'_, O, F> {
    fn drop(&mut self) {
        if self.behind {
            self.shared.fabric.borrow_mut().leave_step_wait(self.to);
        }
    }
}

/// Stages a stream's next step toward its producer `to` for the connection
/// `conn`: fresh when no pump waits and a slot beyond the grants is free,
/// else from the step list's place once a result grants it. The one staging
/// path of a pump, so no step passes a waiter (I26). The step is chosen as
/// it stages, after the claim: a Next while the connection can send, else
/// the Cancel its close owes (ADR-0229 D5), so a close while the pump waits
/// stages the Cancel in its place.
pub(super) async fn stage_step<O: PlaneObserver + 'static, F: SegmentFs + Clone + 'static>(
    shared: &Rc<Shared<O, F>>,
    to: CellId,
    (conn, want): (ConnKey, StreamAction),
    stream: StreamId,
    sequence: u64,
) {
    let action = step_action(shared, conn, want);
    let fresh =
        shared.fabric.borrow_mut().stream_step(StepTurn::Fresh(to), conn, stream, sequence, action);
    if fresh.is_ok() {
        return;
    }
    let mut place = StepWait::join(shared, to);
    let turn = loop {
        shared.step_waiters.wait(to).await;
        if let Some(turn) = place.claim() {
            break turn;
        }
    };
    let action = step_action(shared, conn, want);
    let granted = shared.fabric.borrow_mut().stream_step(turn, conn, stream, sequence, action);
    debug_assert!(granted.is_ok(), "a grant never refuses");
}

/// The step a stream's pump stages now: a Next while its connection can
/// send and the pump wants one, else the Cancel its close or its page owes
/// (ADR-0229 D5).
fn step_action<O: PlaneObserver + 'static, F: SegmentFs + Clone + 'static>(
    shared: &Shared<O, F>,
    conn: ConnKey,
    want: StreamAction,
) -> StreamAction {
    match (want, shared.with_conn(conn, |conn| conn.link_mut().is_some())) {
        (StreamAction::Next, Some(true)) => StreamAction::Next,
        (StreamAction::Next, Some(false) | None) | (StreamAction::Cancel, _) => {
            StreamAction::Cancel
        }
    }
}

/// The entry, taken for a `STREAMED` row's remote send before the send
/// (ADR-0229 D5): `None` for a vacant slot. The dispatch window sends no
/// command while the entry is out, so a send never finds it taken.
pub(super) fn take_entry<O: PlaneObserver + 'static, F: SegmentFs + Clone + 'static>(
    shared: &Shared<O, F>,
    key: ConnKey,
) -> Option<EntryTaken> {
    let taken = shared.with_conn(key, |conn| conn.streams.take());
    debug_assert!(!matches!(taken, Some(None)), "the window sends nothing while the entry is out");
    taken.flatten()
}

/// A send that did not leave gives its entry back.
pub(super) fn give_back_entry<O: PlaneObserver + 'static, F: SegmentFs + Clone + 'static>(
    shared: &Shared<O, F>,
    key: ConnKey,
    entry: Option<EntryTaken>,
) {
    if let Some(entry) = entry {
        let _ = shared.with_conn(key, |conn| conn.streams.give_back(entry));
    }
}

/// How a stream's pulls ended.
enum StreamEnd {
    Delivered,
    Cancelled,
    /// `served`: a byte of the reply ever entered `out`.
    Lost {
        served: bool,
        cause: ReleaseCause,
    },
    Vacant,
}

/// The op that took the entry, at its connection's head (ADR-0229 D4, D5,
/// D8): its first outcome awaited; a stream pulled one chunk at a time into
/// `out`, its next step staged only once the last chunk's bytes left `out`
/// for a send buffer. The entry returns at the stream's terminal custody,
/// or at a first outcome that is no stream.
pub(super) async fn stream_front<O: PlaneObserver + 'static, F: SegmentFs + Clone + 'static>(
    shared: &Rc<Shared<O, F>>,
    key: ConnKey,
    (waiter, proto, to, entry): (GateWait<'_, OwnedOutcome>, Protocol, CellId, EntryTaken),
    grant: &mut Option<ReplyGrant>,
) -> Settled {
    let outcome = waiter.await;
    let OwnedOutcome::Stream { stream, length } = outcome else {
        if shared.with_conn(key, |conn| conn.streams.give_back(entry)).is_none() {
            return Settled::Vacant;
        }
        return Settled::Reply(render_outcome(shared, outcome, proto));
    };
    // No byte of the frame enters `out` at the open: its bulk header leads
    // the first chunk, so a stream lost before it answers one whole error
    // (ADR-0229 D4). The plant: the header written here, from the frame's
    // length.
    #[cfg(inf_canary_reply_early_bulk_header)]
    let _ = shared.with_conn(key, |conn| conn.early_bulk_header_for_plant(length));
    #[cfg(not(inf_canary_reply_early_bulk_header))]
    let _ = length;
    let opened = FetchStream::new(stream, to, entry).relay(RelayHead::None, proto);
    relay(shared, key, opened, grant).await
}

/// A stream an op opened, with the entry it took: the op that holds it
/// relays it at its connection's head, so its entry returns at the
/// stream's terminal custody and no opened stream is left unpulled.
#[derive(Debug)]
pub(super) struct FetchStream {
    stream: StreamId,
    to: CellId,
    entry: EntryTaken,
}

impl FetchStream {
    pub(super) fn new(stream: StreamId, to: CellId, entry: EntryTaken) -> FetchStream {
        FetchStream { stream, to, entry }
    }

    /// The stream with what its connection writes around it.
    pub(super) fn relay(self, head: RelayHead, proto: Protocol) -> Opened {
        Opened { stream: self, head, proto }
    }
}

/// What a relayed stream's connection writes with it (ADR-0237 D8.4).
#[derive(Debug)]
pub(super) enum RelayHead {
    /// The stream is the reply whole: a remote `JSON.GET`'s.
    None,
    /// An `INF.QL` page's head, written into `out` with the first chunk,
    /// so a stream lost before its first byte leaves nothing of the page.
    #[cfg(feature = "query")]
    Page(OwnedReply),
    /// A page that broke after its stream opened: the stream is cancelled
    /// unread, then this line answers.
    #[cfg(feature = "query")]
    Cancel(OwnedReply),
}

/// An opened stream on its way to its connection's head.
#[derive(Debug)]
pub(super) struct Opened {
    stream: FetchStream,
    head: RelayHead,
    proto: Protocol,
}

/// Relays an opened stream at its connection's head (ADR-0229 D4, D5,
/// D8): its chunks pulled one at a time into `out`, the head with the
/// first, or a Cancel staged for a page that owes one. Its entry returns
/// at the stream's terminal custody, on every path; its last chunk spends
/// `grant`, which is its caller's to give back otherwise.
pub(super) async fn relay<O: PlaneObserver + 'static, F: SegmentFs + Clone + 'static>(
    shared: &Rc<Shared<O, F>>,
    key: ConnKey,
    opened: Opened,
    grant: &mut Option<ReplyGrant>,
) -> Settled {
    let Opened { stream: FetchStream { stream, to, entry }, head, proto } = opened;
    let (head, want, line) = match head {
        RelayHead::None => (None, StreamAction::Next, None),
        #[cfg(feature = "query")]
        RelayHead::Page(head) => (Some(head), StreamAction::Next, None),
        #[cfg(feature = "query")]
        RelayHead::Cancel(line) => (None, StreamAction::Cancel, Some(line)),
    };
    if shared.with_conn(key, |conn| conn.streams.open(&entry, stream)).is_none() {
        return Settled::Vacant;
    }
    let end = pull_stream(shared, key, (to, want), head, grant).await;
    let Some(sends) = shared.with_conn(key, |conn| {
        conn.streams.give_back(entry);
        conn.link_mut().is_some()
    }) else {
        return Settled::Vacant;
    };
    if let Some(line) = line {
        return match end {
            StreamEnd::Vacant => Settled::Vacant,
            StreamEnd::Delivered | StreamEnd::Cancelled | StreamEnd::Lost { served: false, .. } => {
                Settled::Reply(line)
            }
            StreamEnd::Lost { served: true, .. } => Settled::Close,
        };
    }
    match end {
        StreamEnd::Vacant => Settled::Vacant,
        StreamEnd::Delivered | StreamEnd::Cancelled => Settled::Done,
        StreamEnd::Lost { .. } if !sends => Settled::Done,
        StreamEnd::Lost { served: true, .. } => Settled::Close,
        StreamEnd::Lost { served: false, cause } => {
            Settled::Reply(error_reply(shared, proto, lost_line(cause)))
        }
    }
}

/// The line a stream lost before its first byte answers (ADR-0229 D4,
/// D11): a cap or a flush took its source back, or its set kept changing.
fn lost_line(cause: ReleaseCause) -> &'static str {
    match cause {
        ReleaseCause::Capacity => Refusal::CapacityBusy(Domain::Reply).render(),
        ReleaseCause::Changed => Refusal::LimitReached(Domain::Reply).render(),
    }
}

/// The stream's steps, one out at a time (I12), each chosen as it stages
/// ([`stage_step`]); a chunk is copied into `out`, or dropped at a closed connection, and the
/// next step waits for its bytes to leave `out`.
async fn pull_stream<O: PlaneObserver + 'static, F: SegmentFs + Clone + 'static>(
    shared: &Rc<Shared<O, F>>,
    key: ConnKey,
    (to, want): (CellId, StreamAction),
    mut head: Option<OwnedReply>,
    grant: &mut Option<ReplyGrant>,
) -> StreamEnd {
    let end = pull_steps(shared, key, (to, want), &mut head, grant).await;
    // A head no chunk carried is never written: nothing of its page left.
    if let Some(head) = head {
        shared.recycle_reply_buf(head.into_bytes());
    }
    end
}

/// [`pull_stream`]'s steps; `head` is taken by the first chunk copied.
async fn pull_steps<O: PlaneObserver + 'static, F: SegmentFs + Clone + 'static>(
    shared: &Rc<Shared<O, F>>,
    key: ConnKey,
    (to, want): (CellId, StreamAction),
    head: &mut Option<OwnedReply>,
    grant: &mut Option<ReplyGrant>,
) -> StreamEnd {
    let mut served = false;
    loop {
        // The plant: a close owes no Cancel, so the producer's slot stays
        // in use after the close drains.
        #[cfg(inf_canary_reply_route_close_drops_cancel)]
        if shared.with_conn(key, |conn| conn.link_mut().is_none()) != Some(false) {
            return StreamEnd::Cancelled;
        }
        let Some(step) = shared.with_conn(key, |conn| conn.streams.pull()) else {
            return StreamEnd::Vacant;
        };
        let Some((stream, sequence)) = step else {
            debug_assert!(false, "a stream between its steps is Idle");
            return StreamEnd::Vacant;
        };
        stage_step(shared, to, (key, want), stream, sequence).await;
        let Some(landed) = landed(shared, key).await else { return StreamEnd::Vacant };
        let cause = match landed {
            Landed::Chunk { last } => {
                let lead = head.take();
                let copied = shared.with_conn(key, |conn| {
                    conn.copy_chunk(grant, lead.as_ref().map(OwnedReply::bytes), last)
                });
                if let Some(lead) = lead {
                    shared.recycle_reply_buf(lead.into_bytes());
                }
                let Some(copied) = copied else { return StreamEnd::Vacant };
                served |= copied;
                if last {
                    return StreamEnd::Delivered;
                }
                // A chunk dropped at a slot that cannot send left its entry
                // Idle at once: no bytes of it wait in `out`.
                if copied && !sent(shared, key).await {
                    return StreamEnd::Vacant;
                }
                continue;
            }
            Landed::Cancelled => return StreamEnd::Cancelled,
            // A cap ended the stream at its producer: read as `Released`,
            // cause Capacity (ADR-0229 D4).
            Landed::Stale => ReleaseCause::Capacity,
            Landed::Released(cause) => cause,
        };
        return StreamEnd::Lost { served, cause };
    }
}

/// Waits for the step's result: FABRIC-IN wakes the pump by id when it
/// lands. `None` for a vacant slot.
async fn landed<O: PlaneObserver + 'static, F: SegmentFs + Clone + 'static>(
    shared: &Rc<Shared<O, F>>,
    key: ConnKey,
) -> Option<Landed> {
    loop {
        match shared.with_conn(key, |conn| conn.streams.landed())? {
            Some(landed) => return Some(landed),
            None => {
                // The plant: a close frees its connection's route with the
                // step still out, so the step's result is a stray.
                #[cfg(inf_canary_reply_route_close_frees)]
                if shared.with_conn(key, |conn| conn.link_mut().is_none()) == Some(true) {
                    shared.fabric.borrow_mut().close_frees_for_plant(key);
                }
                park().await;
            }
        }
    }
}

/// Waits for the copied chunk's bytes to leave `out`, or for the slot to
/// stop sending: RESPOND wakes the pump by id when they left, and `Closed`
/// wakes a pump whose entry is out. The head is at `Destination` meanwhile
/// ([`Conn::stream_sent`]). False for a vacant slot.
async fn sent<O: PlaneObserver + 'static, F: SegmentFs + Clone + 'static>(
    shared: &Rc<Shared<O, F>>,
    key: ConnKey,
) -> bool {
    loop {
        match shared.with_conn(key, Conn::stream_sent) {
            None => return false,
            Some(true) => return true,
            Some(false) => park().await,
        }
    }
}

#[cfg(test)]
#[path = "stream_consumer_tests.rs"]
mod stream_consumer_tests;
