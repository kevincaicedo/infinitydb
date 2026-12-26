//! Connection state: the slab keyed `{slot:24, gen:32}` (the completion-
//! token model, so a stale completion never touches a reused slot), the
//! deferred-command carrier a pump owns, and the accept-refusal shapes.

use inf_wire::Refusal;

use crate::pubsub::Admitted;

use super::*;

mod account;
mod column;
mod lap;
mod output;
mod queue;
mod reader;
mod slot;

use super::stream_budget::{EntryTaken, OpenEntry, Owes, StallMs};
pub use account::{ConnReplies, ReplyBuffers};
pub(super) use account::{ConnReplyBytes, OpenNext, ReplySink, RunReplies, ask_room};
#[cfg(inf_canary_flushing_takes_delivery)]
use column::charge_message;
pub use column::{Charged, HeldPushes, LegReceivers, RepliesHeld, ReplyGrant, Spent};
pub(super) use column::{Hold, ReplyRun, Wants, confirm_window};
pub(super) use queue::{ConnQueue, HeldCmd, Queued, Taken};
pub(super) use reader::{Reader, Received, ResumeAt, ResumeFeed, ResumeSpend, StashRefusal};
pub(super) use slot::{ClosedBy, ConnSlot, Delivery, Falls, Lapped, PeerStream, SlotMut, StepAt};
use slot::{Slot, end_reader};

/// Owned fabric outcome (decoded outcomes borrow ring slots; gate values
/// must own their bytes). A leg's reply is an [`OwnedReply`], its outcome
/// read from the wire's variant at the one decode (ADR-0190 D3).
#[derive(PartialEq, Eq, Debug)]
pub enum OwnedOutcome {
    Ok,
    Reply(OwnedReply),
    Int(i64),
    Nil,
    Bool(bool),
    Err(ErrCode),
    /// The owner's reply is a stream it holds (ADR-0229 D4), open at its
    /// connection's entry, with its frame's measured bytes. Only an op sent
    /// with an entry has one: any other waiter answers the fabric refusal.
    Stream {
        entry: super::stream_budget::OpenEntry,
        length: u64,
    },
}

// ---- deferred commands --------------------------------------------------------

/// One deferred command, flattened into a single allocation:
/// `[argc:u32][end_0:u32 … end_{argc-1}:u32][arg bytes …]` with absolute end
/// offsets. Replaces `Vec<Vec<u8>>` — 1+argc allocations per deferred
/// command was a top origin-side cost in the M0-R1 cross-cell profile.
pub(super) struct OwnedCmd {
    buf: Vec<u8>,
}

impl OwnedCmd {
    /// Flatten `argv` into `buf` (recycled through `Shared::cmd_pool` —
    /// M2.5 Phase H: `from_argv` was one malloc/free per deferred command,
    /// and on the natural-routing leg every remote command defers).
    pub(super) fn from_argv_into(argv: &ArgvRef<'_>, mut buf: Vec<u8>) -> OwnedCmd {
        let argc = argv.len();
        let head = 4 + 4 * argc;
        let total = head + (0..argc).map(|i| argv.arg(i).len()).sum::<usize>();
        buf.clear();
        buf.reserve(total);
        buf.extend_from_slice(&u32::try_from(argc).expect("argc fits u32").to_le_bytes());
        let mut end = head;
        for i in 0..argc {
            end += argv.arg(i).len();
            buf.extend_from_slice(&u32::try_from(end).expect("cmd fits u32").to_le_bytes());
        }
        for i in 0..argc {
            buf.extend_from_slice(argv.arg(i));
        }
        OwnedCmd { buf }
    }

    /// A flat command over `buf`, which holds one block `stage_argv_block`
    /// wrote at offset 0 (the same layout): one flat copy behind one
    /// pointer, as a parked fabric entry holds its request (ADR-0177 D6).
    pub(super) fn from_staged(buf: Vec<u8>) -> OwnedCmd {
        OwnedCmd { buf }
    }

    /// The flat copy's length in bytes, its header included: what it holds,
    /// not its buffer's capacity.
    pub(super) fn len_bytes(&self) -> u64 {
        self.buf.len() as u64
    }

    pub(super) fn argc(&self) -> usize {
        u32::from_le_bytes(self.buf[..4].try_into().expect("header")) as usize
    }

    fn end(&self, i: usize) -> usize {
        let at = 4 + 4 * i;
        u32::from_le_bytes(self.buf[at..at + 4].try_into().expect("ends table")) as usize
    }

    pub(super) fn arg(&self, i: usize) -> &[u8] {
        let start = if i == 0 { 4 + 4 * self.argc() } else { self.end(i - 1) };
        &self.buf[start..self.end(i)]
    }

    /// Borrowed views over the flat buffer (`extract_keys`/`ApplyArgs`/
    /// observer want `&[&[u8]]`). Heap fallback for wide commands — the
    /// dispatch hot path uses the [`ARGV_INLINE`] stack array instead.
    pub(super) fn slices(&self) -> Vec<&[u8]> {
        (0..self.argc()).map(|i| self.arg(i)).collect()
    }

    pub(super) fn mem(&self) -> usize {
        self.buf.capacity()
    }

    /// Surrender the flat buffer for recycling (`Shared::recycle_cmd_buf`).
    pub(super) fn into_buf(self) -> Vec<u8> {
        self.buf
    }
}

// ---- connection entry --------------------------------------------------------

/// What a connection's head waits for: its oldest dispatched command not
/// fully emitted, else its next queued one (ADR-0229 D10). `timeout` reads it
/// in [`Conn::idleness`]. The pump writes `None` and `Destination` as it
/// sleeps on them, and the take that wakes it writes `Server`, so a running
/// pump and each of its other waits read `Server` with no write of their own.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) enum HeadWait {
    /// Nothing: the pump read the queue empty with nothing pending and
    /// parked. Whoever queues a command for it, or moves its slot, wakes it
    /// by id.
    None,
    /// The server: the pump runs and owns the connection's execution order,
    /// or waits on anything but its client.
    Server,
    /// The client's read: every byte in the head's way is in `out`.
    /// RESPOND's take wakes the pump once enough of them left, or `Closed`'s.
    Destination(Awaits),
}

/// What a head at the client's read waits to see leave `out`.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) enum Awaits {
    /// The head stream's copied chunk, whole: its next step waits for it.
    Chunk,
    /// Room in the connection's reply account for a held command's receivers
    /// (ADR-0229 D8).
    Room(Wants),
}

/// A connection's slab entry: its context, its queue and its pump, which
/// every occupied state holds, and its state (ADR-0123 A2, ADR-0196 A1).
pub(super) struct Conn {
    pub(super) cx: ConnCx,
    /// The commands PARSE deferred, and the replies it wrote while the pump
    /// owed earlier ones, which the pump dequeues in pipeline order in
    /// every occupied state: a close runs them to the end.
    pub(super) queue: ConnQueue,
    /// The connection's pump (ADR-0177 D2), made at its admission; it
    /// lives until the connection's slot retires.
    pub(super) pump: TaskId,
    /// What the connection's head waits for, which `timeout` judges by.
    /// Private to this file, so the plane cannot write a wait of the
    /// server's as the client's: its writers are [`Conn::park_idle`],
    /// [`Conn::stream_sent`], [`Conn::hold`] and [`Conn::take_pump`].
    head: HeadWait,
    /// Remote-publish sequence (ADR-0101 D1): a subscribed connection's
    /// forwarded `PUBLISH` carries `(key, seq)` so the owner's fan leg
    /// back to this cell can pair the publisher's own frames with its
    /// own reply. Never advances for unsubscribed publishers.
    pub(super) publish_seq: u64,
    /// The connection's stream entries and their receivers (ADR-0249 D5),
    /// made with its task and freed with it: FABRIC-IN reaches one by key
    /// and index, and the slot retires with every one free.
    pub(super) streams: StreamBudget,
    /// Private to this file: it moves by [`Conn::step`] alone, whose fall no
    /// caller can drop.
    slot: Slot,
    /// Canary: a closing slot's descriptor copy, which RESPOND sends to.
    #[cfg(inf_canary_closing_slot_sends)]
    pub(super) closing_fd: Option<RawFd>,
    /// Canary: the mark as a side flag beside a live parser.
    #[cfg(inf_canary_mark_applied_late)]
    pub(super) late_mark: bool,
    /// Canary: the 1→0 deltas captured at `Closed`, before the drain.
    #[cfg(inf_canary_registry_dropped_at_closed)]
    pub(super) closed_notes: Option<SubNotes>,
    /// Canary: the connection's owners were dropped after its first reply
    /// left, its socket left open.
    #[cfg(inf_canary_conn_owner_lost)]
    pub(super) owner_lost: bool,
}

// ---- connection slab ---------------------------------------------------------

impl ConnKey {
    /// The key as one word — the publisher tag the fabric echoes
    /// (ADR-0101 D1). Meaningful on the issuing cell only.
    pub(super) fn packed(self) -> u64 {
        (u64::from(self.slot) << 32) | u64::from(self.generation)
    }

    pub(super) fn unpack(word: u64) -> ConnKey {
        ConnKey { slot: (word >> 32) as u32, generation: word as u32 }
    }
}

/// What a slot that can still send holds: the descriptor, the staged
/// replies and the inputs of the output cap and of `timeout`.
pub(super) struct Link {
    pub(super) fd: RawFd,
    /// The connection's reply account: the bytes staged for RESPOND and all
    /// they are charged with. Private to this file, so the writers are
    /// [`Conn::emit`], [`Conn::confirm`], [`Conn::push`], the stream's
    /// copies, the sink [`Conn::parse_target`] lends PARSE, and a test's
    /// [`Link::test_reply`] (ADR-0248 D1, ADR-0229 D8).
    replies: ConnReplyBytes,
    /// The send in flight, as when it was offered: one at the most, since two
    /// outstanding sends on one socket have no kernel ordering guarantee.
    /// Written only by [`Link::send_issued`] and [`Link::send_completed`],
    /// which store `timeout`'s clock with it.
    send_offered: Option<StallMs>,
    /// Injected-clock ms since the staged output first exceeded the pub/sub
    /// soft cap (M1-S11); 0 = under the soft limit.
    pub(super) cob_soft_since_ms: u64,
    /// The output-cap kill was already requested (idempotent counter guard).
    pub(super) cob_kill_sent: bool,
    /// `timeout`'s clock (ADR-0193 D2), injected-clock ms of the last
    /// interaction: the admission, each received buffer PARSE takes, each
    /// send issued and each send completed. One store per buffer and per
    /// send, never per command; [`Link::new`] seeds it at admission and
    /// [`Link::touch`] is its one writer after admission.
    pub(super) last_active_ms: u64,
    /// Canary: the pushes held behind the replies the pump owes.
    #[cfg(inf_canary_push_hold_behind_pending)]
    held_push: Vec<HeldPushes>,
    /// The plant's copy of the buffer its last send took, which a
    /// cancellation frees while that send is in flight.
    #[cfg(inf_canary_reply_send_freed_on_cancel)]
    pub(super) planted_send: Option<BufferId>,
}

impl Link {
    /// `receivers` is the account's bound, the cell's
    /// [`crate::limits::reply_receivers`].
    pub(super) fn new(fd: RawFd, now_ms: u64, receivers: u32) -> Link {
        Link {
            fd,
            replies: ConnReplyBytes::new(receivers),
            send_offered: None,
            cob_soft_since_ms: 0,
            cob_kill_sent: false,
            last_active_ms: now_ms,
            #[cfg(inf_canary_push_hold_behind_pending)]
            held_push: Vec::new(),
            #[cfg(inf_canary_reply_send_freed_on_cancel)]
            planted_send: None,
        }
    }

    fn bytes(&self) -> usize {
        self.replies.state_bytes()
    }

    /// The staged bytes RESPOND offers next, the front block's.
    pub(super) fn unsent(&self) -> &[u8] {
        self.replies.unsent()
    }

    /// The first `n` of [`Link::unsent`] were copied to a send buffer.
    /// Whether a stream's copied chunk left `out` whole with them: its
    /// pump is owed a wake.
    pub(super) fn sent(&mut self, n: usize) -> bool {
        self.replies.sent(n)
    }

    /// The unsent bytes the output limit judges: `out`'s, and every message's
    /// that waits.
    pub(super) fn out_len(&self) -> usize {
        self.replies.unsent_bytes()
    }

    /// Whether nothing is staged.
    pub(super) fn out_is_empty(&self) -> bool {
        self.replies.out_is_empty()
    }

    /// The replies' column raises the cell's gauge of the most one
    /// connection was charged for its replies.
    pub(super) fn note_charge(&self, node: &NodeInfo) {
        let charged = self.replies.charged() as u64;
        node.conn_reply_bytes_max.set(node.conn_reply_bytes_max.get().max(charged));
    }

    /// The reply account, for a test and the simulator's walk.
    pub(super) fn replies(&self) -> &ConnReplyBytes {
        &self.replies
    }

    /// One staged reply, written outside the pump's order.
    #[cfg(any(test, inf_canary_closing_slot_sends))]
    pub(super) fn test_reply(&mut self, proto: Protocol) -> RespWriter<'_> {
        RespWriter::new(self.replies.open_for_plant(), proto)
    }

    /// Whether a send of this slot's bytes is in flight.
    pub(super) fn send_inflight(&self) -> bool {
        self.send_offered.is_some()
    }

    /// Whether the client takes what it is offered (ADR-0249 D9, *The
    /// Keep*): no send is in flight, or the one that is was offered under
    /// three periods ago. The socket is asked, never the pump's head.
    pub(super) fn client_takes(&self, now: StallMs) -> bool {
        // Canary: a client that takes nothing reads as one that does.
        cfg!(inf_canary_reply_keep_silent)
            || self.send_offered.is_none_or(|offered| offered.is_live(now))
    }

    /// A send built from `out` went out: the server's write attempt is an
    /// interaction, so the transport has a whole `timeout` from the offer
    /// (ADR-0193 D2). `stall` is the same instant on the cell's stall
    /// clock, which the Keep reads the send's age by.
    pub(super) fn send_issued(&mut self, now: Nanos, stall: StallMs) {
        self.send_offered = Some(stall);
        // Canary: the offer is no activity.
        if !cfg!(inf_canary_timeout_send_not_activity) {
            self.touch(now);
        }
    }

    /// The send in flight completed: bytes moved, Redis's write that sent
    /// bytes, so the clock restarts (ADR-0193 D2).
    pub(super) fn send_completed(&mut self, now: Nanos) {
        self.send_offered = None;
        // Canary: a completed send is no activity.
        if !cfg!(inf_canary_timeout_send_not_activity) {
            self.touch(now);
        }
    }

    /// Stores `timeout`'s clock: an interaction at `now`.
    pub(super) fn touch(&mut self, now: Nanos) {
        let now_ms = now.as_millis();
        debug_assert!(now_ms >= self.last_active_ms, "the injected clock ran backwards");
        self.last_active_ms = now_ms;
    }
}

// ---- `timeout`'s answer (ADR-0193) ----------------------------------------------

/// The instant one MAINTAIN sweep judges at and the cell's two facts
/// `timeout` reads beside it, built once a sweep by its one constructor from
/// the plane's own state, so no caller judges a slot with a stall it did not
/// read (ADR-0193 D2). Named for the instant; the inbox take count rides
/// with it because the sweep reads both once, at that instant, and it is no
/// clock.
pub(super) struct SweepClock {
    now: Nanos,
    /// The end of the cell's last stall (`DEBUG SLEEP`), in the past once it
    /// ended. Before it PARSE and RESPOND pause, so the server owes every
    /// client of the cell.
    stall_end: Nanos,
    /// PARSE's completed takes of the inbox: a `Peer` slot stamped at this
    /// count may still have an entry waiting unparsed.
    inbox_takes: u64,
}

impl SweepClock {
    pub(super) fn new<O: PlaneObserver + 'static, F: SegmentFs + Clone + 'static>(
        now: Nanos,
        shared: &Shared<O, F>,
    ) -> SweepClock {
        // Canary: the sweep reads no stall, so it judges a stalled cell.
        let stall_end = if cfg!(inf_canary_timeout_judges_stalled_cell) {
            Nanos(0)
        } else {
            shared.stall_until.get()
        };
        SweepClock { now, stall_end, inbox_takes: shared.inbox_takes.get() }
    }

    /// Whether `timeout_ms` has passed since `since_ms`, in whole
    /// milliseconds of the injected clock (ADR-0193 D3): the deferral
    /// count's compare and [`IdleSince::expired`]'s.
    pub(super) fn past(&self, since_ms: u64, timeout_ms: u64) -> bool {
        self.now.as_millis().saturating_sub(since_ms) >= timeout_ms
    }
}

/// `timeout`'s one answer for a slot (ADR-0193 D1, D3): the MAINTAIN sweep
/// reads it and nothing else of the connection, beside the knob.
pub(super) enum Idleness {
    /// Closing or Draining: its close is in flight or done, so it is not
    /// judged.
    Closing,
    /// Subscribed to a channel or a pattern: never closed by `timeout`, as
    /// in Redis.
    Subscribed,
    /// The server owes the connection work, so it is not judged. `since_ms`
    /// is its clock, read only to count a deferral.
    Serving { since_ms: u64 },
    /// The server owes it nothing: closed once idle for `timeout`.
    Idle(IdleSince),
}

/// When an idle slot became idle: the later of its clock and the end of its
/// cell's last stall (ADR-0193 D2). Its field is this file's, so only
/// [`Conn::idleness`] makes one.
pub(super) struct IdleSince {
    since_ms: u64,
}

impl IdleSince {
    /// `timeout`'s one compare for a close: idle for at least `timeout_ms`.
    pub(super) fn expired(&self, clock: &SweepClock, timeout_ms: u64) -> bool {
        clock.past(self.since_ms, timeout_ms)
    }
}

/// What a writer into `out` did with its bytes: a slot that can send takes
/// them, a closing or draining slot drops them, and a vacant slot or
/// another generation has no connection.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) enum Emitted {
    Written,
    Dropped,
    Vacant,
}

/// Where a landed chunk's bytes went.
pub(super) enum Copied {
    Out,
    /// To no client, with the step their stream then owes.
    Dropped(Owes),
}

/// What a parsing slot's replies are written into.
pub(super) enum Sink<'a> {
    /// An open slot's account, its pump owing the connection nothing, or a
    /// closing or draining parser's recycled buffer.
    Out(ReplySink<'a>),
    /// An open slot's pump owes the connection a reply, so PARSE is lent no
    /// output: what it would write queues behind that reply.
    Owed,
}

/// One feed's target: the slot's reader and context, the queue PARSE defers
/// to, the sink, and what PARSE asks of the slot beside them.
pub(super) struct ParseTarget<'a> {
    pub(super) reader: &'a mut Reader,
    pub(super) cx: &'a mut ConnCx,
    pub(super) queue: &'a mut ConnQueue,
    pub(super) sink: Sink<'a>,
    /// The pump owes the connection a reply, or holds a command of it.
    pub(super) pump_busy: bool,
    /// The slot is draining: its entry is counted.
    pub(super) draining: bool,
}

/// The confirm step's permit: [`ConnSlab::confirm`] alone makes one, from the
/// barrier's receipt, so a registration enters the delivery lists only in the
/// step that writes its confirmation (ADR-0248 D1).
pub(crate) struct Confirming<'w> {
    _drained: DrainedWindow<'w>,
    /// The connection's, read from its slot in this step.
    side: Side,
}

impl Confirming<'_> {
    /// Whether a `PUBLISH` counts the connection its step is for.
    pub(crate) fn side(&self) -> Side {
        self.side
    }

    /// A permit for a registry with no connection above it, or for a canary
    /// that moves a subscription outside the confirm step.
    #[cfg(any(test, inf_canary_push_effective_at_dispatch, inf_canary_push_unsub_at_dispatch))]
    pub(crate) fn over_no_window(side: Side) -> Confirming<'static> {
        Confirming { _drained: DrainedWindow::over_no_window(), side }
    }
}

/// What one delivery frame is rendered into, opened only for a delivery
/// target: in its connection's output by [`Conn::push`], or among the frames
/// that wait for its own publish's reply by [`Receiver::hold_own`].
pub(crate) struct MessageFrame<'a> {
    out: &'a mut ReplyBuf,
    proto: Protocol,
}

impl<'a> MessageFrame<'a> {
    pub(crate) fn writer(self) -> RespWriter<'a> {
        RespWriter::new(self.out, self.proto)
    }
}

/// A delivery target with its own connection: what a delivery reads, and
/// what it writes into, is that connection's and no other's.
pub(super) struct Receiver<'c, 'w> {
    conn: &'c mut Conn,
    target: PushTarget<'w, ConnKey>,
}

impl<'c> Receiver<'c, '_> {
    /// What a delivery does here, `own` naming the publishing connection.
    pub(super) fn delivery(&self, own: Option<ConnKey>) -> Delivery {
        self.conn.slot.delivery(own == Some(self.target.conn()))
    }

    pub(super) fn client_id(&self) -> u64 {
        self.conn.cx.id
    }

    /// Writes the push, at once: [`Conn::push`].
    #[must_use = "a message charged to its connection is judged"]
    pub(super) fn push(
        self,
        write: impl FnOnce(MessageFrame<'_>),
    ) -> Option<(&'c mut Link, Charged)> {
        self.conn.push(self.target, write)
    }

    /// Holds a frame of the connection's own publish `sequence`, which
    /// follows that publish's reply (ADR-0101 D3).
    #[must_use = "a message charged to its connection is judged"]
    pub(super) fn hold_own(
        self,
        sequence: u64,
        write: impl FnOnce(MessageFrame<'_>),
    ) -> Option<(&'c mut Link, Charged)> {
        let proto = self.conn.cx.proto;
        let link = self.conn.slot.parts().link()?;
        let charged = link.replies.hold_own(sequence, proto, write);
        Some((link, charged))
    }
}

/// What a subscribe-family command's confirm step publishes.
pub(super) enum ConfirmStep<'a> {
    /// A subscription, every delta it sent acknowledged: its reserved names
    /// become delivery targets. Its confirmations were rendered as its
    /// context gained the names.
    Subscribe { reservation: Reservation<ConnKey>, frames: &'a OwnedReply },
    /// A window of an unsubscription, or one slice of a bare form: the context
    /// and the delivery lists drop what it `ends`, before its deltas ship, and
    /// `bytes` is the most its confirmations are.
    Unsubscribe { key: ConnKey, kind: SubKind, ends: Ends<'a>, bytes: usize },
}

impl ConfirmStep<'_> {
    /// The connection whose step this is: its reservation's, or the one that
    /// leaves.
    fn conn(&self) -> ConnKey {
        match self {
            ConfirmStep::Subscribe { reservation, .. } => reservation.conn(),
            ConfirmStep::Unsubscribe { key, .. } => *key,
        }
    }
}

/// What a `Peer` run-out found (ADR-0196 D2, A1.1).
pub(super) enum RunOut {
    /// A take completed since the slot entered its `Peer` state: the
    /// parser ended and the selector is `Plane`.
    Ended,
    /// No take since: the pump waits for PARSE's next.
    Wait,
}

impl Conn {
    /// The one constructor: an admitted connection, its receive armed.
    pub(super) fn admitted(
        pump: TaskId,
        cx: ConnCx,
        queue: ConnQueue,
        link: Link,
        parser: ConnParser,
        streams: StreamBudget,
    ) -> Conn {
        Conn {
            cx,
            queue,
            pump,
            // Its pump has not run: the server owes the connection its
            // first read of the queue.
            head: HeadWait::Server,
            publish_seq: 0,
            streams,
            slot: Slot::admitted(link, parser),
            #[cfg(inf_canary_closing_slot_sends)]
            closing_fd: None,
            #[cfg(inf_canary_mark_applied_late)]
            late_mark: false,
            #[cfg(inf_canary_registry_dropped_at_closed)]
            closed_notes: None,
            #[cfg(inf_canary_conn_owner_lost)]
            owner_lost: false,
        }
    }

    pub(super) fn slot(&self) -> &ConnSlot {
        self.slot.read()
    }

    /// What the slot's state lends to be written in place.
    pub(super) fn slot_parts(&mut self) -> SlotMut<'_> {
        self.slot.parts()
    }

    /// Whether a `PUBLISH` counts the connection at this step.
    pub(super) fn side(&self) -> Side {
        if self.slot.delivery(false).counted() { Side::Counted } else { Side::Uncounted }
    }

    /// Whether the connection's own `PUBLISH` counts it where no other does.
    pub(super) fn counts_itself_only(&self) -> bool {
        self.side() == Side::Uncounted && self.slot.delivery(true).counted()
    }

    /// A subscription's whole command against the connection's bound, before
    /// its first window: refused, it gains no name (ADR-0248 D8).
    pub(super) fn admit_names<'n>(
        &self,
        names: &'n [&'n [u8]],
        kind: SubKind,
        cells: u16,
    ) -> Result<Admitted<'n>, Refusal> {
        pubsub::admit_names(names, kind, HeldOn::Node { cells }, &self.cx)
    }

    /// A subscription's window begins (ADR-0248 D1): the context gains its
    /// names `Reserved`, which the reservation its caller makes holds until
    /// [`Conn::confirm`]. The names new to the connection.
    pub(super) fn subscribe_names(
        &mut self,
        window: Admitted<'_>,
        cells: u16,
        out: &mut ReplyBuf,
    ) -> Vec<Vec<u8>> {
        pubsub::gain_names(window, HeldOn::Node { cells }, &mut self.cx, out)
    }

    /// The names of the connection that stand where its context says none:
    /// the simulator's drift read.
    pub(super) fn drifted_names(
        &self,
        key: ConnKey,
        registry: &PubSubCell<ConnKey>,
    ) -> (usize, usize, usize) {
        let (mut drifted, mut received, mut reserved) = (0, 0, 0);
        for kind in [SubKind::Channel, SubKind::Pattern] {
            let names = self.cx.subscriptions.names(kind);
            for (name, standing) in names.first(names.len()) {
                let stands = match standing {
                    Standing::Confirmed => (true, false),
                    Standing::Reserved => (false, true),
                };
                drifted += usize::from(registry.holds(kind, name, key) != stands);
                received += usize::from(stands.0);
                reserved += usize::from(stands.1);
            }
        }
        (drifted, received, reserved)
    }

    /// The entry's bytes and the heap's it holds, but its queue's reserve
    /// (`conn_queue_reserved_bytes`), whose resident pages it does not count.
    pub(super) fn state_bytes(&self) -> usize {
        let slot = match self.slot() {
            ConnSlot::Active { link, reader } => link.bytes() + reader.state_bytes(),
            ConnSlot::Flushing { link, stream: PeerStream::Ended { by } } => {
                link.bytes() + by.state_bytes()
            }
            ConnSlot::Flushing { link, stream: PeerStream::Open } => link.bytes(),
            ConnSlot::Closing { by } | ConnSlot::Draining { by } => by.state_bytes(),
        };
        size_of::<Conn>()
            + slot
            + self.streams.bytes()
            + self.queue.iter().map(Queued::mem).sum::<usize>()
            + self.cx.subscriptions.own_bytes()
    }

    /// The descriptor and staged output of a slot that can still send.
    pub(super) fn link_mut(&mut self) -> Option<&mut Link> {
        self.slot_parts().link()
    }

    /// The bound of the connection's account; `None` for a slot that cannot
    /// send, which has none.
    pub(super) fn receivers(&mut self) -> Option<u32> {
        self.link_mut().map(|link| link.replies.receivers())
    }

    /// Whether a reply the pump settles now reaches the client: the slot can
    /// send, and no lost stream's frame is open at its output's end.
    pub(super) fn sends(&mut self) -> bool {
        self.link_mut().is_some_and(|link| !link.replies.is_cut())
    }

    /// Whether a stream of the connection waits for its turn at its peer's cursor.
    #[cfg(any(test, inf_canary_reply_pump_parks_at_cursor))]
    pub(super) fn step_waits(&mut self) -> bool {
        let sends = self.sends();
        self.streams.owes_any(sends)
    }

    /// MAINTAIN's look at the connection's waiting streams (ADR-0249 D9): one
    /// compare, and past it a Keep wanted for each one due, while the slot
    /// sends and its client takes; `owed` hears each producer now owed one.
    pub(super) fn want_keeps(&mut self, now: StallMs, owed: impl FnMut(Owes)) {
        // Canary: a stream that waits its turn is never kept.
        if !self.streams.keep_may_be_due(now) || cfg!(inf_canary_reply_keep_unsent) {
            return;
        }
        let link = self.link_mut().filter(|link| !link.replies.is_cut());
        if link.is_some_and(|link| link.client_takes(now)) {
            self.streams.want_keeps(now, owed);
        }
    }

    /// The head's stream was lost with a byte of its reply out: `out` takes
    /// nothing more, and its caller closes the connection (ADR-0249 D4).
    pub(super) fn cut_output(&mut self) {
        if let Some(link) = self.link_mut() {
            link.replies.cut();
        }
    }

    /// The connection's account promises a command its receivers, or gives
    /// its wants back; a slot that cannot send reserves nothing and grants
    /// at once, so its queue runs to its end (ADR-0229 D8, D10). In every
    /// state a command waits while no stream entry is free, whether or not
    /// it would take one: it is not read before its arm.
    #[inline]
    pub(super) fn reserve(&mut self, wants: Wants) -> Result<ReplyGrant, Wants> {
        if self.streams.is_full() {
            return Err(wants);
        }
        let Some(link) = self.slot.parts().link() else {
            // Canary: a closing slot keeps its charges, and its run-out waits on them.
            if cfg!(inf_canary_reply_charge_kept_on_drop) {
                return Err(wants);
            }
            return Ok(ReplyGrant::unlinked(wants));
        };
        let grant = link.replies.reserve(wants)?;
        link.note_charge(&self.cx.node);
        Ok(grant)
    }

    /// [`Conn::reserve`] for the pump, which sleeps on a refusal when its
    /// window is empty, in the same borrow. A subscriber's command waits as
    /// any other's does: for what its replies hold, never for a message.
    #[inline]
    pub(super) fn reserve_or_hold(
        &mut self,
        wants: Wants,
        window_empty: bool,
    ) -> Result<ReplyGrant, Wants> {
        self.reserve(wants).inspect_err(|&wants| {
            // A full budget is freed by results, not by the client's read.
            if self.streams.is_full() {
                return;
            }
            // Canaries: the head reads the client's read while the window
            // owes replies, the pump asleep beside them, or running.
            let planted = cfg!(inf_canary_reply_held_sleeps_in_window)
                || cfg!(inf_canary_reply_held_is_destination);
            if window_empty || planted {
                self.hold(wants);
            }
        })
    }

    /// The receivers of a confirm program's next window, `held` given back
    /// first: what it holds would stand in its own way.
    pub(super) fn reserve_window(
        &mut self,
        held: Option<ReplyGrant>,
        wants: Wants,
    ) -> Result<ReplyGrant, Wants> {
        // Canary: the receiver the command was popped with stays promised.
        if let Some(grant) = held
            && !cfg!(inf_canary_reply_window_keeps_popped)
        {
            self.give_back(grant);
        }
        self.reserve_held(wants, true)
    }

    /// [`Conn::reserve_or_hold`] for what the pump holds, tried again: a grant
    /// makes the head the server's, whatever woke the pump, so `timeout` reads
    /// no wait on the client past it (ADR-0249 D10).
    pub(super) fn reserve_held(
        &mut self,
        wants: Wants,
        window_empty: bool,
    ) -> Result<ReplyGrant, Wants> {
        let grant = self.reserve_or_hold(wants, window_empty)?;
        self.head = HeadWait::Server;
        Ok(grant)
    }

    /// The pump sleeps with a held command and nothing in its window: only
    /// the bytes in `out` are in the way, so the head waits on the client's
    /// read, and RESPOND wakes the pump once `wants` fits.
    fn hold(&mut self, wants: Wants) {
        debug_assert!(
            self.slot.parts().link().is_none_or(|link| !link.out_is_empty())
                || cfg!(inf_canary_reply_held_sleeps_in_window)
                || cfg!(inf_canary_reply_held_is_destination)
                || cfg!(inf_canary_reply_leg_by_measured_length)
                || cfg!(inf_canary_reply_held_keeps_one)
                || cfg!(inf_canary_reply_charge_kept_on_drop),
            "an empty output has room for every command",
        );
        self.head = HeadWait::Destination(Awaits::Room(wants));
    }

    /// A dispatched command's `grant` widened to a receiver for each of its
    /// legs, whole, or its hold with nothing kept of it (ADR-0249 D8). A slot
    /// that cannot send grants at once, as [`Conn::reserve`] does. No entry is
    /// asked for: the command was popped with one free.
    pub(super) fn widen(&mut self, grant: ReplyGrant, wants: Wants) -> Result<ReplyGrant, Hold> {
        let Some(link) = self.slot.parts().link() else { return Ok(ReplyGrant::unlinked(wants)) };
        let widened = link.replies.widen(grant, wants)?;
        link.note_charge(&self.cx.node);
        Ok(widened)
    }

    /// A dispatched command's `grant` widened toward `most` by what fits in
    /// this step.
    pub(super) fn widen_to_fit(&mut self, grant: ReplyGrant, most: Wants) -> ReplyGrant {
        let Some(link) = self.slot.parts().link() else { return ReplyGrant::unlinked(most) };
        let widened = link.replies.widen_to_fit(grant, most);
        link.note_charge(&self.cx.node);
        widened
    }

    /// A dispatched command's `grant` keeps `wants` of its receivers.
    #[cfg(feature = "query")]
    pub(super) fn narrow(&mut self, grant: &mut ReplyGrant, wants: Wants) {
        if let Some(link) = self.slot.parts().link() {
            link.replies.narrow(grant, wants);
        }
    }

    /// Whether the pump sleeps with a command that waits for room, for the
    /// simulator.
    pub(super) fn held_for_room(&self) -> bool {
        matches!(self.head, HeadWait::Destination(Awaits::Room(_)))
    }

    /// Whether RESPOND's send made the room the sleeping pump waits for.
    pub(super) fn made_room(&mut self) -> bool {
        let HeadWait::Destination(Awaits::Room(wants)) = self.head else { return false };
        self.link_mut().is_some_and(|link| link.replies.made_room(wants))
    }

    /// A stream entry for one remote op (ADR-0229 D5), before its send;
    /// `None` with every one out.
    pub(super) fn take_entry(&mut self) -> Option<EntryTaken> {
        let taken = self.streams.take()?;
        let most = &self.cx.node.conn_streams_max;
        most.set(most.get().max(u64::from(self.streams.out())));
        Some(taken)
    }

    /// A grant with no reply to settle.
    pub(super) fn give_back(&mut self, grant: ReplyGrant) {
        if let Some(link) = self.link_mut() {
            link.replies.give_back(grant);
        }
    }

    /// The landed chunk, out of the stream's receiver (ADR-0229 D8): copied
    /// into `out` where `out` lives, after `head`, the bytes its reply
    /// writes before the stream's frame, which enter `out` with the first
    /// chunk alone. The last chunk spends the stream's `grant`; a
    /// nonterminal one's receiver waits for those bytes to leave `out`, its
    /// buffer freed meanwhile when the account has no room for both.
    /// Dropped at a slot that cannot send, its receiver free at once.
    pub(super) fn copy_chunk(
        &mut self,
        entry: &OpenEntry,
        grant: &mut Option<ReplyGrant>,
        head: Option<&[u8]>,
        last: bool,
    ) -> Copied {
        let link = self.slot.parts().link().filter(|link| !link.replies.is_cut());
        let Some(link) = link else {
            return Copied::Dropped(self.streams.dropped(entry, last));
        };
        let (proto, chunk) = (self.cx.proto, self.streams.receiver(entry));
        if last {
            let Some(grant) = grant.take() else {
                debug_assert!(false, "a stream's grant is spent by its last chunk");
                return Copied::Dropped(self.streams.dropped(entry, last));
            };
            link.replies.copy_last_chunk(grant, proto, head, chunk);
        } else {
            let stays = grant
                .as_mut()
                .is_none_or(|grant| link.replies.copy_chunk(grant, proto, head, chunk));
            self.streams.copied(entry, stays);
        }
        link.note_charge(&self.cx.node);
        Copied::Out
    }

    /// The plant `reply_early_bulk_header`: a streamed frame's bulk header
    /// `$<text>\r\n` written into `out` at the open, its text's length
    /// read back from the frame's `length`: header, text and trailer.
    #[cfg(inf_canary_reply_early_bulk_header)]
    pub(super) fn early_bulk_header_for_plant(&mut self, length: u64) {
        let text = (1..=20u64)
            .filter_map(|digits| length.checked_sub(digits + 5))
            .find(|text| text.to_string().len() as u64 + 5 + text == length);
        let (Some(text), Some(link)) = (text, self.slot.parts().link()) else { return };
        let header = format!("${text}\r\n");
        RespWriter::new(link.replies.open_for_plant(), self.cx.proto).encoded(header.as_bytes());
    }

    /// The step the stream owes once the copied chunk's bytes left `out`, or
    /// the slot stopped sending: its receiver is then free. `None` while they
    /// have not, and the head waits on the client's read.
    pub(super) fn stream_sent(&mut self, entry: &OpenEntry) -> Option<Owes> {
        let link = self.slot.parts().link();
        let sends = link.is_some();
        if link.is_some_and(|link| link.replies.chunk_waits()) {
            self.head = HeadWait::Destination(Awaits::Chunk);
            return None;
        }
        // A step's answer wakes the pump by id, so one that lands before a
        // close completes finds the wait on the client's read still written.
        let taken = self.head == HeadWait::Server;
        debug_assert!(taken || !sends, "the take that woke the pump wrote it");
        Some(self.streams.sent(entry, sends))
    }

    /// The pump's emit, which spends the reply's grant: `Written` where
    /// `out` lives, else `Dropped`.
    pub(super) fn emit(&mut self, grant: ReplyGrant, reply: &OwnedReply) -> Emitted {
        match self.slot.parts().link() {
            Some(link) => {
                let raised = link.replies.settle(grant, reply);
                #[cfg(inf_canary_push_hold_behind_pending)]
                for held in core::mem::take(&mut link.held_push) {
                    link.replies.push_held(held);
                }
                if raised {
                    link.note_charge(&self.cx.node);
                }
                Emitted::Written
            }
            None => Emitted::Dropped,
        }
    }

    /// [`Conn::emit`] of publish `sequence`'s count, then the connection's
    /// own frames of it, so no other write comes between (ADR-0101 D4).
    pub(super) fn emit_published(
        &mut self,
        grant: ReplyGrant,
        count: &OwnedReply,
        sequence: u64,
    ) -> Emitted {
        let emitted = self.emit(grant, count);
        if let Some(link) = self.link_mut() {
            link.replies.push_own(sequence);
        }
        emitted
    }

    /// A subscribe-family command's confirm step (ADR-0248 D1): its
    /// registrations change and its confirmations enter `out`, with no
    /// suspension between them. So no push of a subscription precedes its
    /// confirmation, and a publish that missed an ended one is ordered after
    /// its `unsubscribe`. A slot that cannot send drops the confirmations and
    /// gives their receivers back.
    /// Returns the names that went 1→0 on the cell.
    fn confirm(
        &mut self,
        permit: &Confirming<'_>,
        grant: ReplyGrant,
        registry: &mut PubSubCell<ConnKey>,
        step: ConfirmStep<'_>,
    ) -> (Emitted, SubNotes) {
        match step {
            ConfirmStep::Subscribe { reservation, frames } => {
                // Canary's: its names were confirmed at their dispatch.
                if !cfg!(inf_canary_push_confirm_queued) {
                    let kind = reservation.kind();
                    for name in reservation.names() {
                        self.cx.subscriptions.confirm(kind, name);
                    }
                }
                registry.commit(reservation, permit);
                // Canary: the confirmations are written as messages are.
                #[cfg(inf_canary_reply_confirm_is_push)]
                if let Some(link) = self.slot.confirm_link() {
                    let write = |out: &mut ReplyBuf| {
                        RespWriter::new(out, self.cx.proto).encoded(frames.bytes());
                    };
                    link.replies.write_as_push_for_plant(grant, write);
                    return (Emitted::Written, SubNotes::new());
                }
                match self.slot.confirm_link() {
                    Some(_) => (self.emit(grant, frames), SubNotes::new()),
                    None => {
                        self.give_back(grant);
                        (Emitted::Dropped, SubNotes::new())
                    }
                }
            }
            ConfirmStep::Unsubscribe { key, kind, ends, bytes } => {
                let mut notes = SubNotes::new();
                let cx = &mut self.cx;
                let mut leave = |out: &mut ReplyBuf| {
                    for name in pubsub::apply_unsubscribe(ends, kind, cx, out) {
                        if registry.leave(kind, &name, key, permit) {
                            notes.push((kind, name, -1));
                        }
                    }
                };
                let emitted = match self.slot.confirm_link() {
                    Some(link) => {
                        // Canary: the confirmations are written as messages are.
                        #[cfg(inf_canary_reply_confirm_is_push)]
                        link.replies.write_as_push_for_plant(grant, leave);
                        #[cfg(not(inf_canary_reply_confirm_is_push))]
                        link.replies.write_window(grant, bytes, leave);
                        link.note_charge(&self.cx.node);
                        Emitted::Written
                    }
                    None => {
                        leave(OpenReply::new(Vec::new()).reply());
                        self.give_back(grant);
                        Emitted::Dropped
                    }
                };
                (emitted, notes)
            }
        }
    }

    /// PARSE's one match on an entry's slot (ADR-0196 D1, D2, A1.1): the
    /// reader and the sink of a slot that holds one, `None` for a slot that
    /// releases the entry. An active or half-closed slot lends its `out`
    /// only while its pump is parked, owing nothing. A closing or draining
    /// reader renders into a recycled sink, made by `make_sink`.
    pub(super) fn parse_target<'a>(
        &'a mut self,
        dropped_out: &'a mut Option<OpenReply>,
        make_sink: impl FnOnce() -> OpenReply,
    ) -> Option<ParseTarget<'a>> {
        // Canary: PARSE releases a `Peer` entry unparsed, flushing or closing.
        #[cfg(inf_canary_closing_inbox_released)]
        if let ConnSlot::Flushing { .. } | ConnSlot::Closing { .. } = self.slot() {
            return None;
        }
        // Canary: PARSE releases a draining `Peer` entry unparsed.
        #[cfg(inf_canary_draining_releases_held_entry)]
        if let ConnSlot::Draining { .. } = self.slot() {
            return None;
        }
        // A pump that is not parked idle owns the connection's order: every
        // command defers behind what it holds.
        let pump_busy = self.head != HeadWait::None;
        let (reader, sink, draining) = match self.slot.parts() {
            SlotMut::Active { link, reader }
            | SlotMut::Ended { link, by: ClosedBy::Peer { reader, taken_at: _ } } => {
                // Canary: the output is lent whatever the pump owes.
                let lent = !pump_busy || cfg!(inf_canary_parse_reply_around_queue);
                let account = ReplySink::Account(&mut link.replies);
                (reader, if lent { Sink::Out(account) } else { Sink::Owed }, false)
            }
            SlotMut::Closing { by: ClosedBy::Peer { reader, .. } } => {
                (reader, Sink::Out(ReplySink::Dropped(dropped_out.insert(make_sink()))), false)
            }
            SlotMut::Draining { by: ClosedBy::Peer { reader, .. } } => {
                (reader, Sink::Out(ReplySink::Dropped(dropped_out.insert(make_sink()))), true)
            }
            SlotMut::Open { .. }
            | SlotMut::Ended { by: ClosedBy::Plane, .. }
            | SlotMut::Closing { by: ClosedBy::Plane }
            | SlotMut::Draining { by: ClosedBy::Plane } => return None,
        };
        let Conn { cx, queue, .. } = self;
        Some(ParseTarget { reader, cx, queue, sink, pump_busy, draining })
    }

    /// A received buffer stores `timeout`'s clock at an active or
    /// half-closed slot (ADR-0193 D2), parsed or kept.
    pub(super) fn touch_link(&mut self, now: Nanos) {
        match self.slot.parts() {
            SlotMut::Active { link, .. } | SlotMut::Ended { link, by: ClosedBy::Peer { .. } } => {
                link.touch(now)
            }
            SlotMut::Open { .. }
            | SlotMut::Ended { by: ClosedBy::Plane, .. }
            | SlotMut::Closing { .. }
            | SlotMut::Draining { .. } => {}
        }
    }

    /// The one push writer (ADR-0248 D1): one frame into an active slot's
    /// output, at once, whatever reply a later command is owed. Called for a
    /// [`Receiver`], so `self` is its target's connection. Returns the link
    /// written and the message's receipt, for the judge of its output limit;
    /// a push is written into no other state (ADR-0196 D4).
    #[must_use = "a message charged to its connection is judged"]
    fn push(
        &mut self,
        _: PushTarget<'_, ConnKey>,
        write: impl FnOnce(MessageFrame<'_>),
    ) -> Option<(&mut Link, Charged)> {
        let proto = self.cx.proto;
        match self.slot.parts() {
            SlotMut::Active { link, .. } => {
                // Canary: the push waits behind the replies the pump owes.
                #[cfg(inf_canary_push_hold_behind_pending)]
                if self.head != HeadWait::None {
                    let mut held = HeldPushes::new();
                    let charged = held.push(proto, write);
                    link.held_push.push(held);
                    return Some((link, charged));
                }
                let charged = link.replies.push(proto, write)?;
                Some((link, charged))
            }
            // Canary: the delivery is written into a flushing slot.
            #[cfg(inf_canary_flushing_takes_delivery)]
            SlotMut::Open { link } | SlotMut::Ended { link, .. } => {
                let charged = charge_message(link.replies.open_for_plant(), proto, write);
                Some((link, charged))
            }
            #[cfg(not(inf_canary_flushing_takes_delivery))]
            SlotMut::Open { .. } | SlotMut::Ended { .. } => None,
            SlotMut::Closing { .. } | SlotMut::Draining { .. } => None,
        }
    }

    /// The queue admits no frame: the reader stops where it is (ADR-0229
    /// D7). Returns the descriptor whose `RecvDisarm` goes out, once a stop
    /// of an active slot's open reader: a resuming one's receive is
    /// disarmed, and no other state holds a receive.
    pub(super) fn stop_reader(&mut self) -> Option<RawFd> {
        match self.slot.parts() {
            SlotMut::Active { link, reader } => reader.stop().then_some(link.fd),
            other @ (SlotMut::Open { .. }
            | SlotMut::Ended { .. }
            | SlotMut::Closing { .. }
            | SlotMut::Draining { .. }) => {
                let _ = other.reader().map(Reader::stop);
                None
            }
        }
    }

    /// The pass fed every byte the reader held: it is open. Returns the
    /// descriptor whose `RecvArm` goes out, an active slot's: the one place
    /// a stopped connection's receive is armed again.
    pub(super) fn open_reader(&mut self) -> Option<RawFd> {
        match self.slot.parts() {
            SlotMut::Active { link, reader } => {
                debug_assert!(
                    !self.queue.at_high_water(),
                    "a receive armed with its queue at a high water"
                );
                reader.ran_out();
                Some(link.fd)
            }
            // Canary: a half-closed slot's reader that ran out arms its receive.
            #[cfg(inf_canary_resume_rearms_after_eof)]
            SlotMut::Ended { link, by: ClosedBy::Peer { reader, .. } } => {
                reader.ran_out();
                Some(link.fd)
            }
            other @ (SlotMut::Open { .. }
            | SlotMut::Ended { .. }
            | SlotMut::Closing { .. }
            | SlotMut::Draining { .. }) => {
                let _ = other.reader().map(Reader::ran_out);
                None
            }
        }
    }

    /// Whether the cell's resume pass has this connection's reader to parse.
    pub(super) fn is_resuming(&mut self) -> bool {
        self.slot.parts().reader().is_some_and(|reader| reader.is_resuming())
    }

    /// A held command's bytes leave the queue's account (ADR-0229 D7), which
    /// may resume its reader. The command returns for recycling.
    pub(super) fn release_held(
        &mut self,
        held: HeldCmd,
        resume_owed: &Cell<bool>,
        node: &NodeInfo,
    ) -> OwnedCmd {
        let cmd = self.queue.release(held);
        self.resume_if_low(resume_owed, node);
        cmd
    }

    /// The pump's pop or release that leaves the queue at both low waters
    /// resumes a stopped reader and owes the cell a resume pass: the one
    /// place either happens.
    pub(super) fn resume_if_low(&mut self, resume_owed: &Cell<bool>, node: &NodeInfo) {
        // Canary: a stopped reader is never made Resuming.
        if self.queue.at_low_water()
            && !cfg!(inf_canary_reader_never_resumes)
            && let Some(reader) = self.slot.parts().reader()
            && reader.resume()
        {
            // Canary: the reader resumes and no pass is owed.
            resume_owed.set(!cfg!(inf_canary_resume_pass_unowed));
            // A reader outside an active slot is one whose stream ended.
            let ended = u64::from(!matches!(self.slot(), ConnSlot::Active { .. }));
            node.closed_reader_resumes.set(node.closed_reader_resumes.get() + ended);
        }
    }

    /// The idle-parked pump to wake, its head the server's from this step.
    /// `None` for a pump that runs or waits on anything else: what it waits
    /// on wakes it, and it reads its queue then.
    pub(super) fn take_parked_pump(&mut self) -> Option<TaskId> {
        match self.head {
            HeadWait::None => Some(self.take_pump()),
            HeadWait::Server | HeadWait::Destination(_) => None,
        }
    }

    /// The pump `Closed` wakes: a parked one, one whose head waits on a
    /// client that is gone, which dispatches what it holds with its reply
    /// dropped, or one whose stream entry is out, which waits on its stream
    /// and owes its Cancel (ADR-0229 D5).
    pub(super) fn take_close_wake(&mut self) -> Option<TaskId> {
        let wakes = match self.head {
            HeadWait::None | HeadWait::Destination(Awaits::Chunk) => true,
            // Canary: a close wakes no pump that holds a command.
            HeadWait::Destination(Awaits::Room(_)) => !cfg!(inf_canary_reply_close_leaves_held),
            HeadWait::Server => self.streams.out() > 0,
        };
        wakes.then(|| self.take_pump())
    }

    /// The pump's idle park, after an empty read of its queue with nothing
    /// pending: the head waits for nothing until a take.
    pub(super) fn park_idle(&mut self) {
        debug_assert!(
            self.owes_nothing(),
            "reply-charge-kept: a pump that owes nothing left a charge in its connection's account",
        );
        self.head = HeadWait::None;
    }

    /// Whether the account of a slot that can send holds no charge but its
    /// output's.
    pub(super) fn owes_nothing(&self) -> bool {
        match self.slot() {
            ConnSlot::Active { link, .. } | ConnSlot::Flushing { link, .. } => {
                link.replies.owes_nothing()
            }
            ConnSlot::Closing { .. } | ConnSlot::Draining { .. } => true,
        }
    }

    #[cfg(test)]
    pub(super) fn head(&self) -> HeadWait {
        self.head
    }

    #[cfg(test)]
    pub(super) fn set_head_for_test(&mut self, head: HeadWait) {
        self.head = head;
    }

    /// The pump, taken to be woken in this step: its head is the server's
    /// until it sleeps again.
    pub(super) fn take_pump(&mut self) -> TaskId {
        self.head = HeadWait::Server;
        self.pump
    }

    /// The peer's end of stream (ADR-0196 A1.1): an active slot becomes
    /// `Flushing` `Peer`, its reader moved whole for the bytes it holds and
    /// the entries reaped before it, its `out` for their replies; nothing is
    /// pushed, and the receive has ended. A marked slot's
    /// stream ends (`Open` → `Ended`, no longer a receiver). Returns the
    /// pump to wake, so its empty read runs the run-out.
    pub(super) fn end_of_stream(&mut self, at: StepAt<'_>, inbox_takes: u64) -> Option<TaskId> {
        // Canary: the end of stream leaves the lists' numbers as they were.
        #[cfg(inf_canary_numsub_close_stays_counted)]
        let at = at.elsewhere();
        let reader_kept = self.step(at, |slot| match slot {
            ConnSlot::Active { link, reader } => {
                let by = ClosedBy::Peer { reader, taken_at: inbox_takes };
                (ConnSlot::Flushing { link, stream: PeerStream::Ended { by } }, true)
            }
            ConnSlot::Flushing { link, stream: PeerStream::Open } => {
                let stream = PeerStream::Ended { by: ClosedBy::Plane };
                (ConnSlot::Flushing { link, stream }, false)
            }
            // A second zero-length receive (the receive has ended) or a
            // closing slot's: nothing changes.
            other @ (ConnSlot::Flushing { stream: PeerStream::Ended { .. }, .. }
            | ConnSlot::Closing { .. }
            | ConnSlot::Draining { .. }) => (other, false),
        });
        if reader_kept { self.take_parked_pump() } else { None }
    }

    /// The peer is gone (a receive or send error): an active or flushing
    /// slot becomes `Closing`, its unsent bytes dropped, a `Peer` reader
    /// moving with its take count stamped. Returns the descriptor whose
    /// one `Close` goes out; a closing or draining slot returns none.
    pub(super) fn peer_gone(&mut self, at: StepAt<'_>, inbox_takes: u64) -> Option<RawFd> {
        self.step(at, |slot| match slot {
            ConnSlot::Active { link, reader } => {
                let by = ClosedBy::Peer { reader, taken_at: inbox_takes };
                (ConnSlot::Closing { by }, Some(link.fd))
            }
            ConnSlot::Flushing { link, stream: PeerStream::Open } => {
                (ConnSlot::Closing { by: ClosedBy::Plane }, Some(link.fd))
            }
            ConnSlot::Flushing { link, stream: PeerStream::Ended { by } } => {
                (ConnSlot::Closing { by: by.stamped(inbox_takes) }, Some(link.fd))
            }
            other @ (ConnSlot::Closing { .. } | ConnSlot::Draining { .. }) => (other, None),
        })
    }

    /// The plane's immediate close (`timeout`, the `CLIENT KILL` sweep,
    /// which the output cap feeds): an active or flushing slot becomes
    /// `Closing` `Plane`, its parser and unsent bytes dropped. Returns the
    /// descriptor whose one `Close` goes out.
    pub(super) fn close_at_once(&mut self, at: StepAt<'_>) -> Option<RawFd> {
        // Canary: the immediate close of a flushing slot drops its queue.
        #[cfg(inf_canary_flushing_kill_drops_queue)]
        if let ConnSlot::Flushing { .. } = self.slot() {
            self.queue.drain().for_each(drop);
        }
        // Canary: a kill's close leaves the lists' numbers as they were.
        #[cfg(inf_canary_numsub_kill_stays_counted)]
        let at = at.elsewhere();
        self.step(at, |slot| match slot {
            ConnSlot::Active { link, .. } | ConnSlot::Flushing { link, .. } => {
                (ConnSlot::Closing { by: ClosedBy::Plane }, Some(link.fd))
            }
            other @ (ConnSlot::Closing { .. } | ConnSlot::Draining { .. }) => (other, None),
        })
    }

    /// RESPOND's flush end: a flushing slot whose stream holds no parser,
    /// with `out` sent, no send in flight and its pump parked after reading
    /// its queue empty, becomes `Closing` `Plane`. Returns the descriptor
    /// whose one `Close` goes out. RESPOND asks it of every connection, so
    /// the answer of one with no flush at its end is the caller's own.
    #[inline]
    pub(super) fn flush_end(&mut self, at: StepAt<'_>) -> Option<RawFd> {
        let fd = self.flush_due()?;
        self.end_flush(at, fd)
    }

    /// The step of [`flush_end`](Self::flush_end), `fd` the slot's descriptor.
    #[cold]
    fn end_flush(&mut self, at: StepAt<'_>, fd: RawFd) -> Option<RawFd> {
        // Canary: the flush's end leaves the lists' numbers as they were.
        #[cfg(inf_canary_numsub_flush_end_stays_counted)]
        let at = at.elsewhere();
        self.step(at, |_| (ConnSlot::Closing { by: ClosedBy::Plane }, Some(fd)))
    }

    /// The descriptor of a slot whose flush has ended.
    #[inline]
    fn flush_due(&self) -> Option<RawFd> {
        let (link, no_parser) = match self.slot() {
            // Canary: the side-flag mark's flush end, on an active slot.
            #[cfg(inf_canary_mark_applied_late)]
            ConnSlot::Active { link, .. } => (link, self.late_mark),
            #[cfg(not(inf_canary_mark_applied_late))]
            ConnSlot::Active { .. } => return None,
            ConnSlot::Flushing { link, stream } => match stream {
                PeerStream::Open | PeerStream::Ended { by: ClosedBy::Plane } => (link, true),
                PeerStream::Ended { by: ClosedBy::Peer { .. } } => (link, false),
            },
            ConnSlot::Closing { .. } | ConnSlot::Draining { .. } => return None,
        };
        let idle = self.head == HeadWait::None;
        let due = no_parser && link.out_is_empty() && !link.send_inflight() && idle;
        due.then_some(link.fd)
    }

    /// `Closed`, the `Close` op's terminal completion: `Closing` becomes
    /// `Draining`, a `Peer` parser moving with its take count stamped (an
    /// entry of the connection may wait in the inbox). Returns whether the
    /// slot moved. Private to this file: [`ConnSlab::closed`] is its one
    /// caller, which counts the move.
    fn closed(&mut self, at: StepAt<'_>, inbox_takes: u64) -> bool {
        self.step(at, |slot| match slot {
            // Canary: `Closed` drops the reader with the bytes it holds.
            #[cfg(inf_canary_reader_dropped_at_closed)]
            ConnSlot::Closing { .. } => (ConnSlot::Draining { by: ClosedBy::Plane }, true),
            #[cfg(not(inf_canary_reader_dropped_at_closed))]
            ConnSlot::Closing { by } => (ConnSlot::Draining { by: by.stamped(inbox_takes) }, true),
            other @ (ConnSlot::Active { .. }
            | ConnSlot::Flushing { .. }
            | ConnSlot::Draining { .. }) => (other, false),
        })
    }

    /// The plane's mark of the flush shape (`QUIT`, a protocol error, the
    /// stop's mark): an active slot becomes `Flushing` `Open`, its parser
    /// dropped with its partial frame; a `Peer` parser of any other state
    /// ends. Returns whether the receive is owed one `RecvArm` (ADR-0196
    /// A1.3: an active slot whose reader was not open), so the marked
    /// slot reaps and releases what follows and reads its end of stream.
    pub(super) fn mark(&mut self, at: StepAt<'_>) -> bool {
        // Canary: the mark is a side flag and the slot stays active, so its
        // parser reads what follows the mark.
        #[cfg(inf_canary_mark_applied_late)]
        if let ConnSlot::Active { .. } = self.slot() {
            self.late_mark = true;
            return false;
        }
        let owed = self.step(at, |slot| match slot {
            ConnSlot::Active { link, reader } => {
                let open = ConnSlot::Flushing { link, stream: PeerStream::Open };
                (open, !reader.is_open())
            }
            ConnSlot::Flushing { link, stream: PeerStream::Ended { mut by } } => {
                end_reader(&mut by);
                (ConnSlot::Flushing { link, stream: PeerStream::Ended { by } }, false)
            }
            open @ ConnSlot::Flushing { stream: PeerStream::Open, .. } => (open, false),
            ConnSlot::Closing { mut by } => {
                end_reader(&mut by);
                (ConnSlot::Closing { by }, false)
            }
            // Canary: a draining slot's `QUIT` keeps the reader and its bytes.
            #[cfg(inf_canary_draining_reader_kept_at_quit)]
            draining @ ConnSlot::Draining { .. } => (draining, false),
            #[cfg(not(inf_canary_draining_reader_kept_at_quit))]
            ConnSlot::Draining { mut by } => {
                end_reader(&mut by);
                (ConnSlot::Draining { by }, false)
            }
        });
        // Canary: the mark moves a disarmed receive out of `Active` with no
        // `RecvArm`.
        owed && !cfg!(inf_canary_mark_keeps_disarmed)
    }

    /// A `Peer` run-out at the pump's empty read, `Flushing` or `Draining`
    /// (ADR-0196 D2, A1.1): once a take of the inbox has completed since
    /// `taken_at` and the reader is open, every byte reaped before the slot
    /// entered its `Peer` state has been parsed, so the reader ends. `None`
    /// for a slot that holds no `Peer` reader.
    pub(super) fn run_out(&mut self, inbox_takes: u64) -> Option<RunOut> {
        let by = match self.slot.parts() {
            SlotMut::Ended { by, .. } | SlotMut::Draining { by } => by,
            SlotMut::Active { .. } | SlotMut::Open { .. } | SlotMut::Closing { .. } => return None,
        };
        let ClosedBy::Peer { taken_at, reader } = by else { return None };
        // Canary: the run-out's test reads false, so the reader never ends.
        if inbox_takes == *taken_at
            || !reader.is_open()
            || cfg!(inf_canary_draining_reader_never_ends)
        {
            return Some(RunOut::Wait);
        }
        end_reader(by);
        Some(RunOut::Ended)
    }

    /// Whether the server owes this connection anything: `timeout`'s one
    /// answer (ADR-0193 D1, ADR-0229 D10). It destructures the entry, its
    /// context, both states it judges and their link whole, and names every
    /// [`HeadWait`], so a field that can hold work, or a wait of the head,
    /// does not compile without its term here. Bytes behind a send in flight
    /// are no term: they wait on the client's read, and a client that does
    /// not read its reply is closed, as Redis closes it.
    pub(super) fn idleness(&self, clock: &SweepClock) -> Idleness {
        let Conn {
            cx,
            queue,
            pump: _,
            head,
            publish_seq: _,
            // Out only while its pump runs the stream, which `head` reads.
            streams: _,
            slot,
            #[cfg(inf_canary_closing_slot_sends)]
                closing_fd: _,
            #[cfg(inf_canary_mark_applied_late)]
                late_mark: _,
            #[cfg(inf_canary_registry_dropped_at_closed)]
                closed_notes: _,
            #[cfg(inf_canary_conn_owner_lost)]
                owner_lost: _,
        } = self;
        // A partial frame in an open reader waits on the client's bytes; a
        // reader that is not open holds bytes the server owes a parse. Those
        // of an active slot wait behind its head as its queue does; a
        // flushing one is judged only once it holds none.
        let (link, unparsed, flushing) = match slot.read() {
            ConnSlot::Active { link, reader } => (link, !reader.is_open(), false),
            ConnSlot::Flushing { link, stream } => (link, stream_unparsed(stream, clock), true),
            ConnSlot::Closing { by: _ } | ConnSlot::Draining { by: _ } => {
                return Idleness::Closing;
            }
        };
        if subscribed(cx) {
            return Idleness::Subscribed;
        }
        // The account's two terms: its unsent bytes, read here, and its
        // promised receivers and waiting frames, whose commands the pump
        // holds and `head` reads (ADR-0229 D10).
        let Link {
            fd: _,
            replies,
            send_offered,
            cob_soft_since_ms: _,
            cob_kill_sent: _,
            last_active_ms,
            #[cfg(inf_canary_push_hold_behind_pending)]
                held_push: _,
            #[cfg(inf_canary_reply_send_freed_on_cancel)]
                planted_send: _,
        } = link;
        let stalled = clock.now < clock.stall_end;
        // What the server owes, by what the head waits for (ADR-0229 D10).
        let owed = match head {
            HeadWait::None => {
                let unoffered = !replies.out_is_empty() && send_offered.is_none();
                !queue.is_empty() || unoffered || unparsed
            }
            HeadWait::Server => true,
            // The offer is owed while no send is in flight; with one, the
            // bytes wait on the client's read, and so does whatever is queued
            // behind them.
            HeadWait::Destination(_) => {
                send_offered.is_none()
                    || (flushing && unparsed)
                    // Canary: a wait on the client's read is the server's.
                    || cfg!(inf_canary_reply_destination_exempt)
                    // Canary: a command queued behind the head exempts it.
                    || (cfg!(inf_canary_reply_queue_exempts) && !queue.is_empty())
            }
        };
        if stalled || owed {
            return Idleness::Serving { since_ms: *last_active_ms };
        }
        // Canary: idle since the clock alone, the stall's end ignored.
        let since_ms = if cfg!(inf_canary_timeout_since_ignores_stall) {
            *last_active_ms
        } else {
            (*last_active_ms).max(clock.stall_end.as_millis())
        };
        Idleness::Idle(IdleSince { since_ms })
    }
}

/// Whether the connection holds a channel or a pattern. It destructures the
/// context whole, so a field of it that can hold work does not compile
/// without its term in [`Conn::idleness`].
fn subscribed(cx: &ConnCx) -> bool {
    // `close_requested` is set and read inside one command's execution, so
    // no sweep sees it set; the rest is the connection's context.
    let ConnCx {
        proto: _,
        id: _,
        db: _,
        ns: _,
        subscriptions,
        node: _,
        close_requested: _,
        program: _,
        stream: _,
    } = cx;
    !subscriptions.is_empty()
}

/// Whether a flushing slot's stream may hold bytes reaped before the end of
/// stream that PARSE has not parsed yet: a `Peer` reader stamped at the
/// cell's current take count, or one that is not open (ADR-0196 A1.1).
fn stream_unparsed(stream: &PeerStream, clock: &SweepClock) -> bool {
    match stream {
        PeerStream::Ended { by: ClosedBy::Peer { reader, taken_at } } => {
            *taken_at == clock.inbox_takes || !reader.is_open()
        }
        PeerStream::Ended { by: ClosedBy::Plane } | PeerStream::Open => false,
    }
}

/// The slot every connection key is below: the completion token carries
/// the slot in 24 bits (`inf_runtime::MAX_SLOT`), and the top value is
/// reserved for the accept the slab refused (see `on_completion`'s
/// `Accepted` arm) so its `Close` completion routes to no connection. The
/// boot capacity's ceiling is the same bound (`limits::CONN_TASKS_MAX`).
pub(super) const CONN_SLOT_CAP: u32 = crate::limits::CONN_TASKS_MAX;

/// Redis's reply past `maxclients` (networking.c, measured 8.0.5).
// reply-outcome-allow: a connection frame copied to a send buffer, no reply (ADR-0123 D1)
pub(super) const MAXCLIENTS_REFUSAL: &[u8] = b"-ERR max number of clients reached\r\n";

/// Generation-keyed connection slab. Generic over the entry so the
/// admission bound is unit-testable without building a `Conn`. Its fields
/// are this file's: every count moves in its own methods.
pub(super) struct ConnSlab<T = Conn> {
    slots: Vec<Option<T>>,
    gens: Vec<u32>,
    free: Vec<u32>,
    /// Occupied slots, a draining one included.
    live: usize,
    /// Occupied slots whose state is `Draining`, so `draining <= live`
    /// (ADR-0123 A1's third population): up one at the move into `Draining`
    /// ([`ConnSlab::closed`]), down one at the removal of a `Draining`
    /// entry; MAINTAIN's sweep asserts it against its own walk.
    draining: usize,
    /// MAINTAIN's lap of the slots, and the bytes of those it has read
    /// since it last ended.
    lap: lap::Lap,
    lap_state_bytes: usize,
    /// The boot share `C`, the `conn` class's cap: the occupied slots'
    /// bound (ADR-0123 A1).
    boot_share: usize,
    /// Slots this slab may allocate (`CONN_SLOT_CAP` in production; a
    /// small number in the admission test).
    cap: u32,
}

/// An accept's answer from the slab's two compares (ADR-0123 A1), named
/// apart from the client and task admissions.
#[must_use = "a refused accept is answered with the `maxclients` frame"]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum ConnAdmission {
    Admitted,
    /// The active clients are at the cell's share of the hot `maxclients`.
    ActiveShare,
    /// The occupied slots, a draining one included, are at the boot share.
    Occupied,
}

/// What the slab reads of an entry it removes: whether its slot is
/// `Draining`, so the draining count leaves with it.
pub(super) trait DrainingEntry {
    fn draining(&self) -> bool;

    /// Whether the entry still counts as a receiver past its end (ADR-0196
    /// A2): none does once its descriptor closed, so none is removed so.
    fn owes_fall(&self) -> bool {
        false
    }
}

impl DrainingEntry for Conn {
    fn draining(&self) -> bool {
        matches!(self.slot(), ConnSlot::Draining { .. })
    }

    fn owes_fall(&self) -> bool {
        Conn::owes_fall(self)
    }
}

impl<T> ConnSlab<T> {
    /// An empty slab of a cell whose boot share is `boot_share`.
    pub(super) fn new(boot_share: usize) -> ConnSlab<T> {
        ConnSlab {
            slots: Vec::new(),
            gens: Vec::new(),
            free: Vec::new(),
            live: 0,
            draining: 0,
            lap: lap::Lap::default(),
            lap_state_bytes: 0,
            boot_share,
            cap: CONN_SLOT_CAP,
        }
    }

    /// Occupied slots, a draining one included.
    pub(super) fn live(&self) -> usize {
        self.live
    }

    /// Occupied slots whose state is `Draining`.
    pub(super) fn draining(&self) -> usize {
        self.draining
    }

    /// The accept's two compares (ADR-0123 A1): the active clients, the
    /// occupied slots less the draining ones, under `share`, the cell's
    /// share of the hot `maxclients`; then the occupied slots, a draining
    /// one included, under the boot share. A draining count past the
    /// occupied one (`draining <= live` fails) refuses as `Occupied`: never
    /// an over-admit, and MAINTAIN's sweep reads it.
    pub(super) fn admits(&self, share: usize) -> ConnAdmission {
        let Some(active) = self.live.checked_sub(self.draining) else {
            return ConnAdmission::Occupied;
        };
        if active >= share {
            ConnAdmission::ActiveShare
        } else if self.live >= self.boot_share {
            ConnAdmission::Occupied
        } else {
            ConnAdmission::Admitted
        }
    }

    /// Admits the connection `make` builds from its own key, so whatever serves the key (its
    /// pump) is made in the step that installs it; `None` when every slot
    /// below the cap is live — the admission bound, so no client can drive a cell to the
    /// slab's 2^24-th slot, a release assert and so a client-driven node kill. Then `make`
    /// is not called.
    pub(super) fn insert_with(&mut self, make: impl FnOnce(ConnKey) -> T) -> Option<ConnKey> {
        let key = match self.free.last() {
            Some(&slot) => ConnKey { slot, generation: self.gens[slot as usize] },
            None => {
                let slot = u32::try_from(self.slots.len()).ok().filter(|&slot| slot < self.cap)?;
                ConnKey { slot, generation: 0 }
            }
        };
        let conn = make(key);
        if self.free.pop().is_some() {
            self.slots[key.slot as usize] = Some(conn);
        } else {
            self.slots.push(Some(conn));
            self.gens.push(0);
        }
        self.live += 1;
        Some(key)
    }

    /// The slab's indices, occupied or not: the bound of a walk over them.
    pub(super) fn indices(&self) -> usize {
        self.slots.len()
    }

    /// The occupant of `index` now, its key read afresh.
    pub(super) fn key_at(&self, index: usize) -> Option<ConnKey> {
        let slot = u32::try_from(index).ok()?;
        self.slots.get(index)?.as_ref()?;
        Some(ConnKey { slot, generation: self.gens[index] })
    }

    pub(super) fn get_mut(&mut self, key: ConnKey) -> Option<&mut T> {
        if self.gens.get(key.slot as usize) != Some(&key.generation) {
            return None;
        }
        self.slots.get_mut(key.slot as usize).and_then(Option::as_mut)
    }

    /// Every live connection, in slot order (the config sweep).
    pub(super) fn for_each_mut(&mut self, mut f: impl FnMut(&mut T)) {
        for conn in self.slots.iter_mut().flatten() {
            f(conn);
        }
    }

    /// Every live connection with its key, in slot order (MAINTAIN's sweep,
    /// the stop's mark).
    pub(super) fn for_each_keyed_mut(&mut self, mut f: impl FnMut(ConnKey, &mut T)) {
        for (slot, entry) in self.slots.iter_mut().enumerate() {
            if let Some(conn) = entry.as_mut() {
                f(ConnKey { slot: slot as u32, generation: self.gens[slot] }, conn);
            }
        }
    }
}

impl<T: DrainingEntry> ConnSlab<T> {
    /// Vacates `key`'s slot: the occupied count down one, and the draining
    /// count with it when the entry is `Draining`. A stale or vacant key
    /// removes nothing.
    pub(super) fn remove(&mut self, key: ConnKey) -> Option<T> {
        if self.gens.get(key.slot as usize) != Some(&key.generation) {
            return None;
        }
        let conn = self.slots.get_mut(key.slot as usize).and_then(Option::take);
        if let Some(entry) = &conn {
            debug_assert!(!entry.owes_fall(), "a slot is vacated after its fall");
            self.gens[key.slot as usize] = self.gens[key.slot as usize].wrapping_add(1);
            self.free.push(key.slot);
            self.live -= 1;
            // Canary: the removal leaves the draining count unmoved.
            if entry.draining() && !cfg!(inf_canary_draining_count_kept) {
                // Wraps only where `draining <= live` already failed:
                // `admits` then refuses and MAINTAIN's sweep reads the drift.
                self.draining = self.draining.wrapping_sub(1);
            }
        }
        conn
    }
}

impl ConnSlab<Conn> {
    /// The turn's slice of the lap at `now`: the connections' state bytes,
    /// each read at its visit, once the lap ends in this turn. It lends each
    /// connection to read alone.
    pub(super) fn lap(&mut self, now: Nanos) -> Option<usize> {
        let ConnSlab { slots, lap, lap_state_bytes, .. } = self;
        let mut ended = None;
        lap.turn(now, slots.len(), |visit| {
            *lap_state_bytes += slots[visit.index].as_ref().map_or(0, Conn::state_bytes);
            if visit.last {
                ended = Some(core::mem::take(lap_state_bytes));
            }
        });
        ended
    }

    /// The delivery target's own connection, `None` where its slot is vacant
    /// or another generation's.
    pub(super) fn receiver<'c, 'w>(
        &'c mut self,
        target: PushTarget<'w, ConnKey>,
    ) -> Option<Receiver<'c, 'w>> {
        let conn = self.get_mut(target.conn())?;
        Some(Receiver { conn, target })
    }

    /// A subscribe-family command's confirm step, on the connection it names,
    /// with the receivers its confirmations were promised: [`Conn::confirm`].
    /// A vacant slot's reservation ends here, so none
    /// stands for a connection that left ahead of its step: its 1→0 deltas
    /// are the caller's to ship.
    pub(super) fn confirm(
        &mut self,
        (drained, grant): (DrainedWindow<'_>, ReplyGrant),
        registry: &mut PubSubCell<ConnKey>,
        step: ConfirmStep<'_>,
    ) -> (Emitted, SubNotes) {
        if let Some(conn) = self.get_mut(step.conn()) {
            let permit = Confirming { _drained: drained, side: conn.side() };
            return conn.confirm(&permit, grant, registry, step);
        }
        let notes = match step {
            ConfirmStep::Subscribe { reservation, .. } => {
                let kind = reservation.kind();
                let names = registry.abandon(reservation).into_iter();
                names.map(|name| (kind, name, -1)).collect()
            }
            ConfirmStep::Unsubscribe { .. } => SubNotes::new(),
        };
        (Emitted::Vacant, notes)
    }

    /// `Closed` on `at`'s key: the slot's move from `Closing` into `Draining`,
    /// counted here, its one way in. Returns whether the slot moved; a
    /// stale or vacant key moves nothing.
    pub(super) fn closed(&mut self, at: StepAt<'_>, inbox_takes: u64) -> bool {
        let Some(conn) = self.get_mut(at.key()) else { return false };
        let moved = conn.closed(at, inbox_takes);
        if moved {
            self.draining += 1;
        }
        moved
    }
}

#[cfg(test)]
mod conn_slab_tests {
    use super::{CONN_SLOT_CAP, ConnAdmission, ConnKey, ConnSlab, DrainingEntry};

    impl DrainingEntry for u32 {
        fn draining(&self) -> bool {
            false
        }
    }

    impl DrainingEntry for u8 {
        fn draining(&self) -> bool {
            false
        }
    }

    /// The slab refuses the accept past its cap instead of asserting, and `make` runs only
    /// for a slot it grants, with that slot's key. A tiny cap stands in for `CONN_SLOT_CAP`;
    /// the arithmetic is the same.
    #[test]
    fn slab_refuses_past_the_cap_and_readmits_on_release() {
        let mut slab: ConnSlab<u32> = ConnSlab { cap: 3, ..ConnSlab::new(3) };
        let keyed = |slab: &mut ConnSlab<u32>, value: u32| {
            slab.insert_with(|key| {
                assert_eq!(key.generation, if value == 5 { 1 } else { 0 }, "make sees its key");
                value
            })
        };
        let a = keyed(&mut slab, 1).expect("slot 0");
        let b = keyed(&mut slab, 2).expect("slot 1");
        let c = keyed(&mut slab, 3).expect("slot 2");
        assert_eq!((a.slot, b.slot, c.slot), (0, 1, 2));
        assert_eq!(slab.live, 3);
        let refused = slab.insert_with(|_| panic!("a refused accept builds nothing"));
        assert!(refused.is_none(), "the cap refuses, never panics");
        assert_eq!(slab.live, 3, "a refused accept is not live");
        assert_eq!(slab.remove(b), Some(2));
        let reused = keyed(&mut slab, 5).expect("released slot readmits");
        assert_eq!(reused.slot, 1);
        assert_eq!(reused.generation, 1, "the generation moved so the old key is dead");
        assert!(slab.get_mut(b).is_none());
        assert_eq!(slab.get_mut(reused).copied(), Some(5));
        assert!(keyed(&mut slab, 6).is_none());
    }

    /// The accept's three answers on small counts (ADR-0123 A1), then a draining count past
    /// the occupied one, which the slab's writers never leave (`draining <= live`): refused as
    /// `Occupied`, where an unchecked subtraction would read no active client and admit.
    #[test]
    fn admits_answers_each_compare_and_refuses_a_draining_count_past_live() {
        let mut slab: ConnSlab<u32> = ConnSlab::new(4);
        for value in 0..2 {
            slab.insert_with(|_| value).expect("a slot under the cap");
        }
        assert_eq!(slab.admits(3), ConnAdmission::Admitted, "active 2 under 3, occupied 2 under 4");
        assert_eq!(slab.admits(2), ConnAdmission::ActiveShare, "active 2 at the share of 2");
        for value in 2..4 {
            slab.insert_with(|_| value).expect("a slot under the cap");
        }
        slab.draining = 3;
        assert_eq!(slab.admits(2), ConnAdmission::Occupied, "active 1 under 2, occupied 4 at 4");
        let mut past: ConnSlab<u32> = ConnSlab::new(4);
        past.insert_with(|_| 0).expect("a slot under the cap");
        past.draining = 2;
        assert_eq!(past.admits(2), ConnAdmission::Occupied, "2 draining of 1 occupied refuses");
    }

    #[test]
    fn production_cap_is_below_the_token_slot_width() {
        assert_eq!(CONN_SLOT_CAP, inf_runtime::MAX_SLOT);
        let refused = ConnKey { slot: CONN_SLOT_CAP, generation: 0 };
        // The reserved slot round-trips through a token (the Close op the
        // refusal issues) and never names a slab entry.
        let token = super::ServerPlane::<super::NoopObserver>::token(
            inf_runtime::TokenClass::Close,
            refused,
        );
        assert_eq!(token.slot(), CONN_SLOT_CAP);
        let slab: ConnSlab<u8> = ConnSlab::new(1);
        assert_eq!(slab.cap, CONN_SLOT_CAP);
    }
}
