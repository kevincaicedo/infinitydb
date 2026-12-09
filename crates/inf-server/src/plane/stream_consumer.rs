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

#[allow(dead_code, reason = "the consumer pump of REPLY-BYTES S0's thread is its caller")]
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
        self.entry.receiver.reserve_exact(REPLY_CHUNK_BYTES_MAX);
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

    /// A step that did not stage: the entry is Idle again.
    pub(super) fn unpull(&mut self) {
        if let EntryState::Pulling { stream, sequence } = self.entry.state {
            self.entry.state = EntryState::Idle { stream, sequence };
        }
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
                let receiver = &mut self.entry.receiver;
                debug_assert!(receiver.is_empty(), "a step is staged only with the receiver free");
                debug_assert!(
                    receiver.capacity() >= chunk.bytes().len(),
                    "the receiver holds a chunk without growing",
                );
                receiver.extend_from_slice(chunk.bytes());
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
            | EntryState::Pulling { .. } => None,
        }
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
        let next = sequence.checked_add(1).expect("a stream's sequences end past u64");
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

    /// The bytes the connection pays for its streams, counted in its state:
    /// the entry's box and its receiver's capacity.
    pub(super) fn bytes(&self) -> usize {
        size_of::<ConsumerEntry>() + self.entry.receiver.capacity()
    }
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
    /// Room for one pass's frames, before the cell serves.
    pub(super) fn with_capacity(frames: usize) -> StreamWakes {
        StreamWakes { pumps: Vec::with_capacity(frames), grants: Vec::with_capacity(frames) }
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
        | Op::StreamStep { .. }) => Some(other),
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

/// What a connection's close owes its open stream: a Cancel from every open
/// state (ADR-0229 D5, *Disconnect*), staged when no step is out. A Pulling
/// entry keeps its route until its result is read, then owes the Cancel.
#[allow(dead_code, reason = "the consumer pump of REPLY-BYTES S0's thread is its caller")]
pub(super) fn close_action(landed: Option<Landed>) -> CloseOwes {
    match landed {
        // The stream ended at the producer: nothing is owed.
        Some(
            Landed::Chunk { last: true } | Landed::Cancelled | Landed::Stale | Landed::Released(_),
        ) => CloseOwes::Nothing,
        // A Full entry's chunk is dropped; then the Cancel.
        Some(Landed::Chunk { last: false }) | None => CloseOwes::Cancel,
    }
}

/// [`close_action`]'s answer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum CloseOwes {
    Nothing,
    Cancel,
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

/// Stages a stream's Next or Cancel toward its producer `to` for the
/// connection `conn`: fresh when no pump waits and a slot beyond the grants
/// is free, else from the step list's place once a result grants it. The
/// one staging path of a pump, so no step passes a waiter (I26).
#[allow(dead_code, reason = "the consumer pump of REPLY-BYTES S0's thread is its caller")]
pub(super) async fn stage_step<O: PlaneObserver + 'static, F: SegmentFs + Clone + 'static>(
    shared: &Rc<Shared<O, F>>,
    to: CellId,
    conn: ConnKey,
    stream: StreamId,
    sequence: u64,
    action: StreamAction,
) {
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
    let granted = shared.fabric.borrow_mut().stream_step(turn, conn, stream, sequence, action);
    debug_assert!(granted.is_ok(), "a grant never refuses");
}

#[cfg(test)]
#[path = "stream_consumer_tests.rs"]
mod stream_consumer_tests;
