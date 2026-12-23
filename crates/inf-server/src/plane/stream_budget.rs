//! A connection's stream budget (ADR-0249 D5): the entries its streams stand in,
//! each with its receiver.
//!
//! The entries are the connection's own state, made with its task and freed
//! with it, so FABRIC-IN reaches one by the connection's key and its index
//! alone and copies a chunk out of a frame it cannot keep. A remote op whose
//! reply is no fixed shape takes an entry before its send and hands it to its
//! pair's charge; its first outcome gives it back or opens it. A receiver
//! holds one chunk at the most: it is reserved to [`REPLY_CHUNK_BYTES_MAX`]
//! as its stream opens, so only a stream pays it and no chunk's arrival
//! allocates, and it is freed when its entry returns. One step is out a
//! stream: a Next or a Cancel is staged only when the last step's result was
//! read.

use core::num::NonZeroU32;

use inf_fabric::limits::REPLY_CHUNK_BYTES_MAX;
use inf_fabric::{ReleaseCause, StreamAction, StreamId, StreamResult};
use inf_foundation::CellId;

/// A connection's N entries (ADR-0249 D5, D8), boxed so a connection slot
/// pays a pointer, the list of its free ones and the count of the others.
#[derive(Debug)]
pub(super) struct StreamBudget {
    entries: Box<[Entry]>,
    /// The entry returned last, each free one naming the one before it, so a
    /// pipeline of one stream at a time stays on one entry.
    free: Option<EntryIndex>,
    out: u16,
    /// The entry the connection's next turn is searched from, so a stream
    /// that steps often keeps no other from its step.
    next: u16,
}

/// An entry: its state and its receiver.
#[derive(Debug)]
struct Entry {
    state: EntryState,
    receiver: Vec<u8>,
}

/// An entry's place in its connection's budget, as its steps' routes keep it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct EntryIndex(NonZeroU32);

impl EntryIndex {
    fn of(at: usize) -> Option<EntryIndex> {
        NonZeroU32::new(u32::try_from(at + 1).ok()?).map(EntryIndex)
    }

    fn at(self) -> usize {
        self.0.get() as usize - 1
    }

    #[cfg(test)]
    pub(super) fn for_test(at: u32) -> EntryIndex {
        EntryIndex(NonZeroU32::MIN.saturating_add(at))
    }
}

/// The entry's states, the consumer's table (ADR-0249 D4, D5).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum EntryState {
    /// No op holds the entry.
    Free {
        next: Option<EntryIndex>,
    },
    /// A remote op took it before its send; its first outcome is awaited.
    Reserved,
    Open(OpenStream),
}

/// A stream at its consumer, from its `StreamReady` to its terminal custody.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct OpenStream {
    stream: StreamId,
    /// The step out, or the next one's.
    sequence: u64,
    producer: CellId,
    phase: Phase,
    course: Course,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Phase {
    /// No step out: a step is owed, a Next or a Cancel by the stream's
    /// course.
    Idle,
    /// A step is out; its result must name the stream and its sequence.
    Pulling,
    /// The step's result was read: a chunk's bytes are in the receiver, or
    /// the producer ended the stream.
    Landed(Landed),
    /// A chunk's bytes were copied into `out`: the receiver is the stream's
    /// again once they left it for a send buffer (ADR-0249 D8), which the
    /// connection's link reads.
    Sending,
}

/// What a stream's next step asks for. A slot that cannot send owes each of
/// its streams a Cancel whatever its course.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Course {
    Serve,
    /// Its page broke after it opened: the stream is cancelled unread.
    #[cfg(feature = "query")]
    Cancel,
    /// Its receiver's memory was refused: cancelled, and read as a stream a
    /// cap ended (ADR-0249 D4).
    Refused,
    /// Its op's waiter was dropped: no pump relays it, and FABRIC-IN gives
    /// its entry back (ADR-0249 D5).
    Orphan,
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

/// Where an open stream stands, for the pump that relays it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Stands {
    /// A step is owed: its peer's cursor stages it.
    Owed,
    /// Its step is out.
    Out,
    Landed(Landed),
    /// Its last chunk's bytes are in `out`.
    Sending,
}

/// An entry taken for one op: built only by [`StreamBudget::take`], neither
/// `Clone` nor `Copy`, and spent by [`StreamBudget::open`] or
/// [`StreamBudget::give_back`], so an op sent with none cannot open one and
/// none goes back twice.
#[derive(Debug, PartialEq, Eq)]
pub(super) struct EntryTaken {
    index: EntryIndex,
}

/// An entry whose stream is open: the relay's hold, spent by
/// [`StreamBudget::close`] at the stream's terminal custody.
#[derive(Debug, PartialEq, Eq)]
pub struct OpenEntry {
    index: EntryIndex,
}

impl OpenEntry {
    pub(super) fn index(&self) -> EntryIndex {
        self.index
    }
}

/// The producer an entry now owes a step to, if it owes one: every function
/// that may leave a step owed says so, and its caller tells the peer's cursor,
/// the one thing that stages it (ADR-0249 D3).
#[must_use = "a step no cursor was told of is never staged"]
#[derive(Debug, PartialEq, Eq)]
pub(super) struct Owes(Option<CellId>);

impl Owes {
    pub(super) fn producer(&self) -> Option<CellId> {
        self.0
    }

    #[cfg(test)]
    pub(super) fn for_test(producer: CellId) -> Owes {
        Owes(Some(producer))
    }
}

/// A step an entry owes, chosen as it is staged.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct OwedStep {
    pub(super) stream: StreamId,
    pub(super) sequence: u64,
    pub(super) action: StreamAction,
}

impl StreamBudget {
    /// `entries` of them, Free, no receiver allocated: made with the
    /// connection, [`crate::limits::conn_streams`] of them.
    pub(super) fn new(entries: u32) -> StreamBudget {
        let count = entries as usize;
        let free = |at: usize| EntryState::Free { next: EntryIndex::of(at + 1) };
        let mut made: Box<[Entry]> =
            (0..count).map(|at| Entry { state: free(at), receiver: Vec::new() }).collect();
        if let Some(last) = made.last_mut() {
            last.state = EntryState::Free { next: None };
        }
        let first = if count > 0 { EntryIndex::of(0) } else { None };
        StreamBudget { entries: made, free: first, out: 0, next: 0 }
    }

    /// Takes an entry for one remote op, before its send; `None` with every
    /// one out, where the pump dispatches nothing more.
    pub(super) fn take(&mut self) -> Option<EntryTaken> {
        let index = self.free?;
        let entry = &mut self.entries[index.at()];
        let EntryState::Free { next } = entry.state else {
            debug_assert!(false, "the free list names free entries");
            return None;
        };
        entry.state = EntryState::Reserved;
        self.free = next;
        self.out += 1;
        Some(EntryTaken { index })
    }

    /// Entries out: reserved for an op, or open.
    pub(super) fn out(&self) -> u32 {
        u32::from(self.out)
    }

    /// Whether no entry is free.
    #[inline]
    pub(super) fn is_full(&self) -> bool {
        self.free.is_none()
    }

    /// The op's first outcome is a stream `producer` holds: its entry is
    /// Idle, owing the stream's first step, and its receiver is reserved
    /// where the slot `sends`.
    pub(super) fn open(
        &mut self,
        taken: EntryTaken,
        stream: StreamId,
        producer: CellId,
        sends: bool,
    ) -> (OpenEntry, Owes) {
        let entry = &mut self.entries[taken.index.at()];
        debug_assert_eq!(entry.state, EntryState::Reserved, "a stream opens a reserved entry");
        debug_assert!(entry.receiver.is_empty(), "a free entry's receiver holds nothing");
        // The plant: a Next staged before its receiver's reservation, the
        // receiver grown by the first chunk's arrival.
        let reserved = !sends
            || cfg!(inf_canary_reply_next_before_reservation)
            || reserve_receiver(&mut entry.receiver);
        let course = if reserved { Course::Serve } else { Course::Refused };
        let open = OpenStream { stream, sequence: 0, producer, phase: Phase::Idle, course };
        entry.state = EntryState::Open(open);
        (OpenEntry { index: taken.index }, Owes(Some(producer)))
    }

    /// An op that left no stream gives its entry back: a send that did not
    /// leave, or a first outcome that is a whole reply.
    pub(super) fn give_back(&mut self, taken: EntryTaken) {
        let state = self.entries[taken.index.at()].state;
        debug_assert_eq!(state, EntryState::Reserved, "an op gives back what it took");
        self.free_entry(taken.index);
    }

    /// The stream's terminal custody (ADR-0249 D5): its last chunk was
    /// consumed, or `Cancelled`, `Stale` or `Released` read.
    pub(super) fn close(&mut self, entry: OpenEntry) {
        debug_assert!(
            self.at(entry.index).is_some_and(|open| !matches!(open.phase, Phase::Pulling)),
            "an entry with a step out returns only at its result",
        );
        self.free_entry(entry.index);
    }

    fn free_entry(&mut self, index: EntryIndex) {
        let entry = &mut self.entries[index.at()];
        entry.state = EntryState::Free { next: self.free };
        entry.receiver = Vec::new();
        self.free = Some(index);
        self.out -= 1;
    }

    fn at(&self, index: EntryIndex) -> Option<&OpenStream> {
        match &self.entries.get(index.at())?.state {
            EntryState::Open(open) => Some(open),
            EntryState::Free { .. } | EntryState::Reserved => None,
        }
    }

    fn at_mut(&mut self, index: EntryIndex) -> Option<(&mut OpenStream, &mut Vec<u8>)> {
        let entry = self.entries.get_mut(index.at())?;
        match &mut entry.state {
            EntryState::Open(open) => Some((open, &mut entry.receiver)),
            EntryState::Free { .. } | EntryState::Reserved => None,
        }
    }

    /// The step the entry owes, a Next while its slot `sends` and its stream
    /// is served, else the Cancel its close, its page, its receiver or its
    /// dropped waiter owes: chosen as it is staged, so a close while a step
    /// waits for its turn stages the Cancel in its place. `None` with a step
    /// out, or with a chunk a slot that sends has yet to send; one that does
    /// not owes the Cancel over it.
    fn owed_step(&self, index: EntryIndex, sends: bool) -> Option<OwedStep> {
        let &OpenStream { stream, sequence, course, phase, .. } = self.at(index)?;
        let sequence = match phase {
            Phase::Idle => sequence,
            Phase::Landed(Landed::Chunk { last: false }) | Phase::Sending if !sends => {
                next_sequence(sequence)
            }
            Phase::Pulling | Phase::Landed(_) | Phase::Sending => return None,
        };
        let serves = sends && course == Course::Serve;
        let action = if serves { StreamAction::Next } else { StreamAction::Cancel };
        Some(OwedStep { stream, sequence, action })
    }

    fn owes(&self, index: EntryIndex, sends: bool) -> Owes {
        let owed = self.owed_step(index, sends).is_some();
        Owes(self.at(index).filter(|_| owed).map(|open| open.producer))
    }

    /// The producers owed a Cancel by a slot that sends no more: each entry
    /// with no step out owes its own, before its reply's turn (ADR-0249 D4).
    pub(super) fn owed_at_close(&self) -> impl Iterator<Item = Owes> {
        let indices = (0..self.entries.len()).filter_map(EntryIndex::of);
        indices.map(|index| self.owes(index, false)).filter(|owes| owes.0.is_some())
    }

    #[cfg(any(test, inf_canary_reply_pump_parks_at_cursor))]
    pub(super) fn owes_any(&self, sends: bool) -> bool {
        let mut indices = (0..self.entries.len()).filter_map(EntryIndex::of);
        indices.any(|index| self.owed_step(index, sends).is_some())
    }

    /// The connection's next step toward `producer`: its next entry's that
    /// owes one there, and the turn after it is searched from the one behind.
    pub(super) fn next_step(
        &mut self,
        producer: CellId,
        sends: bool,
    ) -> Option<(EntryIndex, OwedStep)> {
        let from = usize::from(self.next).min(self.entries.len());
        let (index, step) = (from..self.entries.len())
            .chain(0..from)
            .find_map(|at| self.owed_toward(at, producer, sends))?;
        self.next = u16::try_from(index.at() + 1).unwrap_or(0);
        Some((index, step))
    }

    /// Whether an entry owes a step toward `producer`.
    pub(super) fn wants_step(&self, producer: CellId, sends: bool) -> bool {
        (0..self.entries.len()).any(|at| self.owed_toward(at, producer, sends).is_some())
    }

    fn owed_toward(
        &self,
        at: usize,
        producer: CellId,
        sends: bool,
    ) -> Option<(EntryIndex, OwedStep)> {
        let index = EntryIndex::of(at)?;
        self.at(index).filter(|open| open.producer == producer)?;
        Some((index, self.owed_step(index, sends)?))
    }

    /// The owed `step` was staged. A Cancel over a chunk that is sent to no
    /// client frees its receiver.
    pub(super) fn staged(&mut self, index: EntryIndex, step: OwedStep) {
        let Some((open, receiver)) = self.at_mut(index) else {
            debug_assert!(false, "a step is staged for an open stream");
            return;
        };
        debug_assert_ne!(open.phase, Phase::Pulling, "one step is out a stream");
        if open.phase != Phase::Idle {
            *receiver = Vec::new();
        }
        open.sequence = step.sequence;
        open.phase = Phase::Pulling;
    }

    /// FABRIC-IN's delivery of a routed result: the entry's own test, the
    /// result's stream and sequence against the step it has out. A chunk is
    /// copied into the receiver, which was reserved, so nothing allocates;
    /// an orphan's terminal result frees its entry. `None`, and nothing
    /// moves, for a result of no step out: a duplicate or a stray.
    pub(super) fn deliver(
        &mut self,
        index: EntryIndex,
        (stream, sequence): (StreamId, u64),
        result: StreamResult<'_>,
        sends: bool,
    ) -> Option<Owes> {
        let (open, receiver) = self.at_mut(index)?;
        if open.phase != Phase::Pulling || open.stream != stream || open.sequence != sequence {
            return None;
        }
        let landed = land(receiver, sequence, result);
        open.phase = Phase::Landed(landed);
        if open.course == Course::Orphan {
            match landed {
                Landed::Chunk { last: false } => return Some(self.consume_at(index)),
                Landed::Chunk { last: true }
                | Landed::Cancelled
                | Landed::Stale
                | Landed::Released(_) => self.free_entry(index),
            }
        }
        Some(self.owes(index, sends))
    }

    /// Where the entry's stream stands, for its relay.
    pub(super) fn stands(&self, entry: &OpenEntry) -> Option<Stands> {
        let open = self.at(entry.index)?;
        Some(match open.phase {
            Phase::Idle => Stands::Owed,
            Phase::Pulling => Stands::Out,
            // The Cancel that a refused receiver owed is its cap's end.
            Phase::Landed(Landed::Cancelled) if open.course == Course::Refused => {
                Stands::Landed(Landed::Released(ReleaseCause::Capacity))
            }
            Phase::Landed(landed) => Stands::Landed(landed),
            Phase::Sending => Stands::Sending,
        })
    }

    /// The stream's page broke: what of it lands is dropped, and its next
    /// step is its Cancel.
    #[cfg(feature = "query")]
    pub(super) fn cancel(&mut self, entry: &OpenEntry) {
        if let Some((open, _)) = self.at_mut(entry.index) {
            open.course = Course::Cancel;
        }
    }

    /// The stream's op has no waiter left: its Cancel is owed, and its entry
    /// returns at that step's result.
    pub(super) fn orphan(&mut self, index: EntryIndex) {
        let Some((open, _)) = self.at_mut(index) else { return };
        debug_assert_eq!(open.phase, Phase::Idle, "an orphan is known as its stream opens");
        open.course = Course::Orphan;
    }

    /// The chunk in the entry's receiver.
    pub(super) fn receiver(&self, entry: &OpenEntry) -> &[u8] {
        &self.entries[entry.index.at()].receiver
    }

    /// A nonterminal chunk's bytes were copied into `out`, and the next step
    /// waits until they left it: the receiver keeps its buffer where the
    /// connection's account still charges it (`stays`), and frees it where
    /// the charge moved with the bytes (ADR-0249 D8).
    pub(super) fn copied(&mut self, entry: &OpenEntry, stays: bool) {
        let Some((open, receiver)) = self.at_mut(entry.index) else { return };
        debug_assert_eq!(open.phase, Phase::Landed(Landed::Chunk { last: false }), "a chunk");
        receiver.clear();
        if !stays {
            *receiver = Vec::new();
        }
        open.phase = Phase::Sending;
    }

    /// The copied chunk's bytes left `out`, or the slot stopped sending: the
    /// next step carries the next sequence. A receiver freed meanwhile was
    /// charged again as the bytes left, and is allocated here, before that
    /// step; memory refused cancels the stream (ADR-0249 D4).
    pub(super) fn sent(&mut self, entry: &OpenEntry, sends: bool) -> Owes {
        let Some((open, receiver)) = self.at_mut(entry.index) else { return Owes(None) };
        debug_assert_eq!(open.phase, Phase::Sending, "only a sending entry's bytes leave `out`");
        open.sequence = next_sequence(open.sequence);
        open.phase = Phase::Idle;
        if sends && !reserve_receiver(receiver) {
            open.course = Course::Refused;
        }
        Owes(Some(open.producer))
    }

    /// The landed chunk is dropped, at a slot that cannot send or for a page
    /// that broke: with more to come the next step carries the next sequence.
    pub(super) fn dropped(&mut self, entry: &OpenEntry, last: bool) -> Owes {
        if last { Owes(None) } else { self.consume_at(entry.index) }
    }

    fn consume_at(&mut self, index: EntryIndex) -> Owes {
        let Some((open, receiver)) = self.at_mut(index) else { return Owes(None) };
        debug_assert_eq!(open.phase, Phase::Landed(Landed::Chunk { last: false }), "a chunk");
        receiver.clear();
        open.sequence = next_sequence(open.sequence);
        open.phase = Phase::Idle;
        Owes(Some(open.producer))
    }

    /// The receivers' allocations, the simulator's walk.
    pub(super) fn receivers_capacity(&self) -> usize {
        self.entries.iter().map(|entry| entry.receiver.capacity()).sum()
    }

    /// The bytes the connection pays for its streams, counted in its state:
    /// the entries and their receivers. With no entry out no receiver is
    /// allocated, so the sweep reads no entry of an idle connection.
    pub(super) fn bytes(&self) -> usize {
        let receivers = if self.out == 0 { 0 } else { self.receivers_capacity() };
        debug_assert!(self.out > 0 || self.receivers_capacity() == 0, "freed with its entry");
        size_of_val::<[Entry]>(&self.entries) + receivers
    }
}

/// Reserves `receiver` to one chunk; false where the allocator refuses.
fn reserve_receiver(receiver: &mut Vec<u8>) -> bool {
    !inf_foundation::fault::fire(crate::fault::REPLY_RECEIVER_REFUSED)
        && receiver.try_reserve_exact(REPLY_CHUNK_BYTES_MAX).is_ok()
}

/// A step's result as the entry keeps it, a chunk's bytes copied into its
/// receiver.
fn land(receiver: &mut Vec<u8>, sequence: u64, result: StreamResult<'_>) -> Landed {
    let chunk = match result {
        StreamResult::Chunk(chunk) => chunk,
        StreamResult::Cancelled => return Landed::Cancelled,
        StreamResult::Stale => return Landed::Stale,
        StreamResult::Released(cause) => return Landed::Released(cause),
    };
    let bytes = chunk.bytes();
    // The plant: the header went at the open, so the first chunk's own is
    // skipped.
    #[cfg(inf_canary_reply_early_bulk_header)]
    let bytes = if sequence == 0 {
        let header = bytes.windows(2).position(|pair| pair == b"\r\n");
        &bytes[header.map_or(0, |at| at + 2)..]
    } else {
        bytes
    };
    let _ = sequence;
    debug_assert!(receiver.is_empty(), "a step is staged only with the receiver free");
    debug_assert!(receiver.capacity() >= bytes.len(), "the receiver holds a chunk without growing");
    receiver.extend_from_slice(bytes);
    Landed::Chunk { last: chunk.last() }
}

/// The sequence after `sequence`, one a consumed chunk from 0: sequences
/// are unreachable at `u64` (ADR-0249 D4, sequences never wrap).
fn next_sequence(sequence: u64) -> u64 {
    sequence.checked_add(1).expect("a stream's sequences end past u64")
}

#[cfg(test)]
#[path = "stream_entry_tests.rs"]
mod stream_entry_tests;

#[cfg(test)]
mod refused_receiver {
    use core::num::NonZeroU64;

    use inf_fabric::{FabricToken, ReleaseCause, StreamAction, StreamId, StreamResult};
    use inf_foundation::CellId;
    use inf_foundation::fault::{self, FaultSpec};

    use super::{Landed, Stands, StreamBudget};

    /// A receiver whose memory is refused at the open: the stream owes a
    /// Cancel in place of its first chunk, its end is read as a cap's, and
    /// the entry returns with nothing allocated (ADR-0249 D4).
    #[test]
    fn its_stream_is_cancelled_and_reads_as_ended_by_a_cap() {
        let mut streams = StreamBudget::new(2);
        let empty = streams.bytes();
        let stream = StreamId { request_token: FabricToken(7), owner_generation: NonZeroU64::MIN };
        let taken = streams.take().expect("an entry is free");
        fault::arm(crate::fault::REPLY_RECEIVER_REFUSED, FaultSpec::Nth(1));
        let (entry, _) = streams.open(taken, stream, CellId(1), true);
        fault::disarm_all();
        assert_eq!(streams.bytes(), empty, "nothing was reserved");
        let step = streams.owed_step(entry.index(), true).expect("a step is owed");
        assert_eq!((step.sequence, step.action), (0, StreamAction::Cancel));
        streams.staged(entry.index(), step);
        let landed = streams.deliver(entry.index(), (stream, 0), StreamResult::Cancelled, true);
        assert!(landed.is_some());
        let capacity = Landed::Released(ReleaseCause::Capacity);
        assert_eq!(streams.stands(&entry), Some(Stands::Landed(capacity)));
        streams.close(entry);
        assert_eq!((streams.out(), streams.bytes()), (0, empty));
    }
}
