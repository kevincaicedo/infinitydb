//! A connection's reply account (ADR-0249 D8): what its replies hold is what
//! it charges. A command is promised a receiver of one chunk before its first
//! effect, a reply moves that charge into the output's blocks, and RESPOND
//! gives a block back with its last byte. No other function reaches a block,
//! a receiver's count or a frame that waits, so nothing is written uncharged.

use core::num::NonZeroU64;

use inf_fabric::limits::REPLY_CHUNK_BYTES_MAX;
use inf_wire::{
    OpenReply, OwnedReply, Protocol, REPLY_BLOCK_BYTES, ReplyBlocks, ReplyBuf, ReplyStream,
    RespWriter,
};

use super::output::Output;
use crate::limits::CONN_OUT_KEEP_BYTES;

const _: () = assert!(
    REPLY_BLOCK_BYTES == REPLY_CHUNK_BYTES_MAX,
    "an output block closes at the chunk the account counts receivers in"
);

/// What a command reserves of its connection before its first effect: the
/// receivers of the whole command, one chunk each (ADR-0249 D8).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(in crate::plane) struct Wants {
    receivers: u32,
}

impl Wants {
    /// One receiver, whatever the reply's length turns out to be.
    pub(in crate::plane) const ONE: Wants = Wants { receivers: 1 };

    /// No receiver.
    pub(in crate::plane) const NONE: Wants = Wants { receivers: 0 };
}

/// A command's promised receivers, or a publisher's own frames, until its
/// reply is settled: neither `Clone` nor `Copy`, and spent by value, so its
/// charge leaves the account once.
#[must_use = "a grant's charge returns to its connection's account"]
#[derive(Debug)]
pub(in crate::plane) struct ReplyGrant {
    charge: Charge,
}

#[derive(Debug)]
enum Charge {
    Receivers(u32),
    /// The publisher's own frames, which wait for their publish's reply:
    /// charged by their buffer's capacity, as a push is.
    Frames,
}

impl ReplyGrant {
    /// The grant of a slot that cannot send: it reserves nothing, so its
    /// queue's run-out never waits on an account, and its reply is dropped
    /// (ADR-0249 D10).
    pub(in crate::plane) fn unlinked(wants: Wants) -> ReplyGrant {
        ReplyGrant { charge: Charge::Receivers(wants.receivers) }
    }
}

/// The receivers PARSE's stage holds for the commands of one connection it
/// stages, promised together: a command takes its own before it is staged, so
/// each is promised before its command's effect (ADR-0249 D8), and the test of
/// the account runs once a run. Spent by value, as a [`ReplyGrant`] is, what
/// no command took with the rest; empty with nothing staged.
#[must_use = "a run's charge returns to its connection's account"]
#[derive(Debug, Default)]
pub(in crate::plane) struct ReplyRun {
    receivers: u32,
    left: u32,
}

impl ReplyRun {
    pub(in crate::plane) fn is_empty(&self) -> bool {
        self.receivers == 0
    }

    /// One command's receiver. Whether the run had one.
    #[inline]
    pub(in crate::plane) fn take(&mut self) -> bool {
        if self.left == 0 {
            return false;
        }
        self.left -= 1;
        // Canary: the receiver is a buffer, allocated and freed a command.
        #[cfg(inf_canary_reply_reserve_allocates)]
        drop(core::hint::black_box(vec![0u8; REPLY_CHUNK_BYTES_MAX]));
        true
    }
}

/// Where a run's replies go, decided once for the run.
pub(in crate::plane) enum RunReplies<'a> {
    Out(&'a mut ReplyBlocks),
    /// A closing or draining slot's, or a cut output's.
    Dropped(DroppedReplies),
}

/// Replies opened one behind another, in the order their commands were
/// staged.
pub(in crate::plane) trait OpenNext {
    fn open_next(&mut self) -> &mut ReplyBuf;
}

impl OpenNext for ReplyBlocks {
    #[inline]
    fn open_next(&mut self) -> &mut ReplyBuf {
        self.open()
    }
}

/// Replies no send takes, each over the one before.
pub(in crate::plane) struct DroppedReplies(OpenReply);

impl DroppedReplies {
    fn new() -> DroppedReplies {
        DroppedReplies(OpenReply::new(Vec::new()))
    }
}

impl OpenNext for DroppedReplies {
    fn open_next(&mut self) -> &mut ReplyBuf {
        self.0.clear();
        self.0.reply()
    }
}

/// A connection's reply account and all it charges. `reserved` chunks, the
/// blocks' capacities and the waiting frames' are at most `receivers` chunks,
/// but for a push, which is never refused, and a reply over a chunk rendered
/// whole, past which nothing more is reserved until the account is back
/// under its bound.
pub(in crate::plane) struct ConnReplyBytes {
    /// The account's bound, in receivers.
    receivers: u32,
    /// Receivers promised to commands, their replies not yet in `out`.
    reserved: u32,
    /// The replies' bytes until RESPOND copied them into a send buffer.
    out: Output,
    /// The frames that wait; `None` until the connection's first, so one
    /// that never has any pays a word.
    waiting: Option<Box<WaitingFrames>>,
}

/// A connection's frames that wait behind other bytes of its output.
#[derive(Default)]
struct WaitingFrames {
    /// A streamed reply's bulk frame is open in `out`, from its first
    /// chunk's copy to its last: the pushes written meanwhile, which follow
    /// the frame, so a push never lands inside it.
    behind_frame: Option<ReplyStream>,
    /// The publisher's own frames a tagged fan leg delivered, keyed by
    /// sequence, until that publish's reply (ADR-0101 D3, D4).
    self_push: Vec<(u64, Vec<u8>)>,
    /// The capacities of the frames that wait: behind an open frame, in
    /// `self_push`, or in the pump's window under a [`Charge::Frames`].
    bytes: usize,
}

impl ConnReplyBytes {
    pub(in crate::plane) fn new(receivers: u32) -> ConnReplyBytes {
        ConnReplyBytes { receivers, reserved: 0, out: Output::new(), waiting: None }
    }

    /// The account's charge in bytes, which the connection gauge reads.
    #[inline]
    pub(in crate::plane) fn charged(&self) -> usize {
        self.reserved as usize * REPLY_CHUNK_BYTES_MAX + self.held(self.out.capacity())
    }

    /// The charge beside the promised receivers, `out` read as `out_bytes`.
    #[inline]
    fn held(&self, out_bytes: usize) -> usize {
        // Canary: a frame that waits is held uncharged.
        let frames = if cfg!(inf_canary_reply_push_uncharged) { 0 } else { self.frames_bytes() };
        out_bytes + frames
    }

    /// The capacities of the frames that wait.
    #[inline]
    fn frames_bytes(&self) -> usize {
        self.waiting.as_ref().map_or(0, |waiting| waiting.bytes)
    }

    fn waiting(&mut self) -> &mut WaitingFrames {
        self.waiting.get_or_insert_default()
    }

    /// Whether `wants` fits: every receiver of the whole command, an empty
    /// block counted as room, since [`ConnReplyBytes::reserve`] frees it.
    /// The one test of a reservation and of the wake it waits for.
    #[inline]
    pub(in crate::plane) fn fits(&self, wants: Wants) -> bool {
        let out = if self.out.is_empty() { 0 } else { self.out.capacity() };
        // Canary: the test reads the unsent bytes, not the blocks that hold them.
        let out = if cfg!(inf_canary_reply_prefix_uncharged) { self.out.len() } else { out };
        self.fits_beside(wants, out)
    }

    #[inline]
    fn fits_beside(&self, wants: Wants, out_bytes: usize) -> bool {
        let promised = (self.reserved + wants.receivers) as usize * REPLY_CHUNK_BYTES_MAX;
        promised + self.held(out_bytes) <= self.receivers as usize * REPLY_CHUNK_BYTES_MAX
    }

    /// Whether RESPOND's send made the room a held command waits for.
    pub(in crate::plane) fn made_room(&self, wants: Wants) -> bool {
        // Canary: the test counts the empty block a reservation would free.
        if cfg!(inf_canary_reply_wake_counts_kept) {
            return self.fits_beside(wants, self.out.capacity().max(CONN_OUT_KEEP_BYTES));
        }
        // Canary: the room is made and no held pump is woken.
        self.fits(wants) && !cfg!(inf_canary_reply_room_wake_dropped)
    }

    /// Promises the whole command its receivers before its first effect, or
    /// gives its wants back with nothing taken. Synchronous, so a dispatch
    /// never waits on its own connection's account (ADR-0249 D8).
    #[inline]
    pub(in crate::plane) fn reserve(&mut self, wants: Wants) -> Result<ReplyGrant, Wants> {
        // Canary: an op leaves with no receiver reserved.
        if cfg!(inf_canary_reply_receiver_unreserved) {
            return Ok(ReplyGrant { charge: Charge::Receivers(0) });
        }
        // An empty block is freed only where it is in the way.
        if !self.fits_beside(wants, self.out.capacity()) {
            if !self.fits(wants) {
                return Err(wants);
            }
            self.out.free_empty();
        }
        // Canary: the promise is a buffer, allocated and freed a command.
        #[cfg(inf_canary_reply_reserve_allocates)]
        drop(core::hint::black_box(vec![0u8; REPLY_CHUNK_BYTES_MAX]));
        Ok(self.promise(wants))
    }

    /// Promises a run every receiver that fits, or `None` with nothing taken
    /// where none does.
    pub(in crate::plane) fn reserve_run(&mut self) -> Option<ReplyRun> {
        // Canary: the run's commands leave with no receiver reserved.
        if cfg!(inf_canary_reply_receiver_unreserved) {
            return Some(ReplyRun { receivers: 0, left: u32::MAX });
        }
        let mut receivers = self.room();
        if receivers == 0 {
            // An empty block is freed only where it is in the way.
            self.out.free_empty();
            receivers = self.room();
        }
        self.reserved += receivers;
        (receivers > 0).then_some(ReplyRun { receivers, left: receivers })
    }

    /// The receivers that fit beside all the account holds.
    fn room(&self) -> u32 {
        // Canary: the room reads the unsent bytes, not the blocks that hold them.
        let unsent = cfg!(inf_canary_reply_prefix_uncharged);
        let out = if unsent { self.out.len() } else { self.out.capacity() };
        let held = self.reserved as usize * REPLY_CHUNK_BYTES_MAX + self.held(out);
        let bound = self.receivers as usize * REPLY_CHUNK_BYTES_MAX;
        let free = bound.saturating_sub(held) / REPLY_CHUNK_BYTES_MAX;
        u32::try_from(free).unwrap_or(self.receivers)
    }

    /// The run's replies are written as all its receivers leave, in the one
    /// borrow of the account they are written through.
    pub(in crate::plane) fn write_run(&mut self, run: ReplyRun) -> RunReplies<'_> {
        self.release(ReplyGrant { charge: Charge::Receivers(run.receivers) }, 0);
        match self.out.lend() {
            Some(blocks) => RunReplies::Out(blocks),
            None => RunReplies::Dropped(DroppedReplies::new()),
        }
    }

    /// Promises `wants` whatever room there is, as a push is written: a
    /// subscriber's command waits for none (ADR-0249 D8), and what it will
    /// hold is charged all the same.
    #[inline]
    pub(in crate::plane) fn promise(&mut self, wants: Wants) -> ReplyGrant {
        self.reserved += wants.receivers;
        ReplyGrant { charge: Charge::Receivers(wants.receivers) }
    }

    /// The grant's charge leaves the account; `waited` is the capacity of
    /// the frames a [`Charge::Frames`] was charged.
    #[inline]
    fn release(&mut self, grant: ReplyGrant, waited: usize) {
        match grant.charge {
            Charge::Receivers(receivers) => {
                debug_assert!(self.reserved >= receivers, "an account releases what it promised");
                self.reserved -= receivers;
            }
            Charge::Frames => {
                debug_assert!(self.frames_bytes() >= waited, "frames leave as they were charged");
                self.waiting().bytes -= waited;
            }
        }
    }

    /// The account in whole chunks: what a reply of at most a chunk leaves
    /// as it was, since the chunk it may add to `out` was its receiver.
    fn chunks(&self) -> usize {
        self.reserved as usize + self.out.capacity().div_ceil(REPLY_CHUNK_BYTES_MAX)
    }

    /// A command's reply enters `out` as its receivers leave, in one step.
    /// Whether `out` holds more than it did: only then can the charge be
    /// more than it was, which its caller notes.
    #[inline]
    pub(in crate::plane) fn settle(&mut self, grant: ReplyGrant, reply: &OwnedReply) -> bool {
        let (chunks, promised) = (self.chunks(), matches!(grant.charge, Charge::Receivers(1..)));
        let held = self.out.capacity();
        self.release(grant, reply.capacity());
        if !self.out.emit(reply) {
            return false;
        }
        let eager = reply.bytes().len() > REPLY_CHUNK_BYTES_MAX;
        debug_assert!(
            eager || !promised || self.chunks() <= chunks,
            "a reply of at most a chunk took more than its receiver"
        );
        self.out.capacity() > held
    }

    /// A command's reply rendered in place as its receivers leave: `f` is
    /// lent the open reply.
    #[inline]
    pub(in crate::plane) fn write<R>(
        &mut self,
        grant: ReplyGrant,
        f: impl FnOnce(&mut ReplyBuf) -> R,
    ) -> R {
        let mut unsent = None;
        f(self.open(grant, &mut unsent))
    }

    /// The reply [`ConnReplyBytes::write`] lends, opened as the grant's
    /// receivers leave; a cut output's is rendered in `unsent`.
    #[inline]
    fn open<'a>(
        &'a mut self,
        grant: ReplyGrant,
        unsent: &'a mut Option<OpenReply>,
    ) -> &'a mut ReplyBuf {
        self.release(grant, 0);
        match self.out.open() {
            Some(out) => out,
            None => unsent.insert(OpenReply::new(Vec::new())).reply(),
        }
    }

    /// The stream whose frame is open was lost: no byte follows its last
    /// chunk, since the frame's length would count that byte in, so what is
    /// settled or pushed from here on is dropped (ADR-0249 D4). The pushes
    /// that waited behind the frame go with it. That chunk left `out` before
    /// the lost step was asked for, so the account holds its promises alone,
    /// and a command still finds the room it waits for.
    pub(in crate::plane) fn cut(&mut self) {
        debug_assert!(self.out.is_empty(), "a stream is lost at a step past its last chunk");
        if let Some(waiting) = self.waiting.as_deref_mut()
            && let Some(behind) = waiting.behind_frame.take()
        {
            waiting.bytes -= behind.capacity();
        }
        self.out.cut();
    }

    /// Whether a lost stream's open frame ends what this output will hold.
    #[inline]
    pub(in crate::plane) fn is_cut(&self) -> bool {
        self.out.is_cut()
    }

    /// A grant nothing was written for: a refused send's, or a stream's that
    /// ended with no chunk of its own left to copy.
    pub(in crate::plane) fn give_back(&mut self, grant: ReplyGrant) {
        self.release(grant, 0);
    }

    /// Charges a publisher's own frames, which wait in the pump's window
    /// behind their publish's reply, by their buffer.
    pub(in crate::plane) fn hold_frames(&mut self, frames: &OwnedReply) -> ReplyGrant {
        self.waiting().bytes += frames.capacity();
        ReplyGrant { charge: Charge::Frames }
    }

    /// One push: written at once, never refused and never paced, behind an
    /// open bulk frame while there is one (ADR-0249 D2, D8).
    pub(in crate::plane) fn push(&mut self, write: impl FnOnce(&mut ReplyBuf)) {
        // Canary: the push splits the frame.
        if let Some(waiting) = self.waiting.as_deref_mut()
            && let Some(behind) = waiting.behind_frame.as_mut()
            && !cfg!(inf_canary_reply_push_splits_frame)
        {
            let held = behind.capacity();
            write(behind.open());
            waiting.bytes += behind.capacity() - held;
            return;
        }
        if let Some(out) = self.out.open() {
            write(out);
        }
    }

    /// Stashes the publisher's own frames of remote publish `sequence`.
    pub(in crate::plane) fn stash_self_push(&mut self, sequence: u64, frames: Vec<u8>) {
        let waiting = self.waiting();
        waiting.bytes += frames.capacity();
        waiting.self_push.push((sequence, frames));
    }

    /// Takes the stashed frames of remote publish `sequence`, if any.
    pub(in crate::plane) fn take_self_push(&mut self, sequence: u64) -> Option<Vec<u8>> {
        let waiting = self.waiting.as_deref_mut()?;
        let at = waiting.self_push.iter().position(|(held, _)| *held == sequence)?;
        let frames = waiting.self_push.swap_remove(at).1;
        waiting.bytes -= frames.capacity();
        Some(frames)
    }

    /// A stream's nonterminal chunk copied into `out`, after `head`, the
    /// bytes its reply writes before the stream's frame. The charge moves
    /// with the bytes: the stream's receiver leaves the account, and its
    /// caller frees the buffer, unless both fit. Whether the receiver stays.
    pub(in crate::plane) fn copy_chunk(
        &mut self,
        grant: &ReplyGrant,
        proto: Protocol,
        head: Option<&[u8]>,
        chunk: &[u8],
    ) -> bool {
        self.append(proto, head, chunk);
        self.waiting().behind_frame.get_or_insert_with(|| ReplyStream::new(Vec::new()));
        debug_assert!(self.out.chunk_left.is_none(), "one chunk a stream is in `out`");
        self.out.chunk_left = NonZeroU64::new(self.out.len() as u64);
        let Charge::Receivers(receivers) = grant.charge else {
            debug_assert!(false, "a stream holds a receiver, not frames");
            return true;
        };
        // Canary: the chunk is copied and its receiver stays whatever fits.
        if self.charged() <= self.receivers as usize * REPLY_CHUNK_BYTES_MAX
            || cfg!(inf_canary_reply_copy_keeps_receiver)
        {
            return true;
        }
        self.reserved -= receivers;
        self.out.chunk_receivers = receivers;
        false
    }

    /// A stream's last chunk copied into `out` as its receiver leaves: the
    /// frame is whole, and the pushes written meanwhile follow it.
    pub(in crate::plane) fn copy_last_chunk(
        &mut self,
        grant: ReplyGrant,
        proto: Protocol,
        head: Option<&[u8]>,
        chunk: &[u8],
    ) {
        self.release(grant, 0);
        self.append(proto, head, chunk);
        if let Some(waiting) = self.waiting.as_deref_mut()
            && let Some(behind) = waiting.behind_frame.take()
        {
            waiting.bytes -= behind.capacity();
            self.append(proto, None, behind.as_bytes());
        }
    }

    fn append(&mut self, proto: Protocol, head: Option<&[u8]>, chunk: &[u8]) {
        debug_assert!(!self.out.is_cut(), "a chunk is copied behind a cut frame");
        for bytes in head.into_iter().chain([chunk]) {
            if let Some(out) = self.out.open() {
                RespWriter::new(out, proto).encoded(bytes);
            }
        }
    }

    /// Whether a stream's copied chunk is still in `out`.
    pub(in crate::plane) fn chunk_waits(&self) -> bool {
        self.out.chunk_left.is_some()
    }

    /// The front block's unsent bytes, which RESPOND offers next.
    pub(in crate::plane) fn unsent(&self) -> &[u8] {
        self.out.unsent()
    }

    /// RESPOND copied the first `n` of [`ConnReplyBytes::unsent`] into a
    /// send buffer: a block is freed with its last byte, and the only one is
    /// kept up to [`CONN_OUT_KEEP_BYTES`]. Whether a stream's copied chunk
    /// left whole with them: a receiver that left with it is promised again
    /// here, with no test, since the chunk was `out`'s last byte and `out`
    /// is empty.
    pub(in crate::plane) fn sent(&mut self, n: usize) -> bool {
        self.out.sent(n);
        if self.out.is_empty() && self.out.capacity() > CONN_OUT_KEEP_BYTES {
            self.out.free_empty();
        }
        let Some(left) = self.out.chunk_left else { return false };
        self.out.chunk_left = NonZeroU64::new(left.get().saturating_sub(n as u64));
        if self.out.chunk_left.is_some() {
            return false;
        }
        self.reserved += core::mem::take(&mut self.out.chunk_receivers);
        if self.charged() > self.receivers as usize * REPLY_CHUNK_BYTES_MAX {
            self.out.free_empty();
        }
        true
    }

    /// Whether nothing is staged in `out`.
    pub(in crate::plane) fn out_is_empty(&self) -> bool {
        self.out.is_empty()
    }

    /// Whether every charge but the output's own was given back: what a pump
    /// that owes nothing leaves, or its connection stands still for good once
    /// what was kept fills the account.
    pub(in crate::plane) fn owes_nothing(&self) -> bool {
        self.reserved == 0 && self.frames_bytes() == 0 && self.out.chunk_left.is_none()
    }

    /// The unsent bytes the output cap judges: `out`'s, and the pushes
    /// waiting behind an open frame.
    pub(in crate::plane) fn unsent_bytes(&self) -> usize {
        let behind = self.waiting.as_ref().and_then(|waiting| waiting.behind_frame.as_ref());
        self.out.len() + behind.map_or(0, ReplyStream::len)
    }

    /// The bytes the account's buffers hold, for the connection's state.
    pub(in crate::plane) fn state_bytes(&self) -> usize {
        let waiting = self.waiting.as_ref().map_or(0, |_| size_of::<WaitingFrames>());
        self.out.capacity() + self.out.list_bytes() + waiting + self.frames_bytes()
    }

    /// The buffers' capacities read from the buffers, never from the sums
    /// the charge is made of: the simulator's walk.
    pub(in crate::plane) fn walked_bytes(&self) -> usize {
        let frames = self.waiting.as_ref().map_or(0, |waiting| {
            waiting.behind_frame.as_ref().map_or(0, ReplyStream::capacity)
                + waiting.self_push.iter().map(|(_, frames)| frames.capacity()).sum::<usize>()
        });
        self.out.walked_capacity() + frames
    }

    /// A reply written with no grant, by a test or a canary.
    #[cfg(any(
        test,
        inf_canary_closing_slot_sends,
        inf_canary_reply_early_bulk_header,
        inf_canary_flushing_takes_delivery
    ))]
    pub(in crate::plane) fn open_for_plant(&mut self) -> &mut ReplyBuf {
        self.out.open_for_plant()
    }
}

/// Where PARSE writes the replies of the frames it executes itself.
pub(in crate::plane) enum ReplySink<'a> {
    /// A slot that can send: its account.
    Account(&'a mut ConnReplyBytes),
    /// A closing or draining slot, which holds no output: each reply is
    /// rendered over the one before it and none is sent.
    Dropped(&'a mut OpenReply),
}

impl ReplySink<'_> {
    pub(in crate::plane) fn reserve(&mut self, wants: Wants) -> Result<ReplyGrant, Wants> {
        match self {
            ReplySink::Account(account) => account.reserve(wants),
            ReplySink::Dropped(_) => Ok(ReplyGrant::unlinked(wants)),
        }
    }

    pub(in crate::plane) fn promise(&mut self, wants: Wants) -> ReplyGrant {
        match self {
            ReplySink::Account(account) => account.promise(wants),
            ReplySink::Dropped(_) => ReplyGrant::unlinked(wants),
        }
    }

    /// [`ConnReplyBytes::reserve_run`]; where nothing fits and the
    /// connection is `unpaced`, a run of one, promised all the same.
    pub(in crate::plane) fn reserve_run(&mut self, unpaced: bool) -> ReplyRun {
        let run = match self {
            ReplySink::Account(account) => account.reserve_run().or_else(|| {
                unpaced.then(|| {
                    account.reserved += 1;
                    ReplyRun { receivers: 1, left: 1 }
                })
            }),
            // It reserves nothing (ADR-0249 D10).
            ReplySink::Dropped(_) => Some(ReplyRun { receivers: 0, left: u32::MAX }),
        };
        run.unwrap_or_default()
    }

    /// [`ConnReplyBytes::write_run`].
    pub(in crate::plane) fn write_run(&mut self, run: ReplyRun) -> RunReplies<'_> {
        match self {
            ReplySink::Account(account) => account.write_run(run),
            ReplySink::Dropped(_) => RunReplies::Dropped(DroppedReplies::new()),
        }
    }

    pub(in crate::plane) fn write<R>(
        &mut self,
        grant: ReplyGrant,
        f: impl FnOnce(&mut ReplyBuf) -> R,
    ) -> R {
        let mut unsent = None;
        // One call of `f` whatever the sink: a second would leave a caller's
        // closure, a command's whole execution, out of line.
        f(match self {
            ReplySink::Account(account) => account.open(grant, &mut unsent),
            ReplySink::Dropped(dropped) => {
                dropped.clear();
                dropped.reply()
            }
        })
    }
}

#[cfg(test)]
#[path = "account_tests.rs"]
mod account_tests;
