//! A connection's reply account (ADR-0249 D8): what its replies hold is what
//! it charges. A command is promised a receiver of one chunk before its first
//! effect, a reply moves that charge into the output's blocks, and RESPOND
//! gives a block back with its last byte. A message a publish delivers holds
//! none of it: it is in a column of its own, which nothing waits for. No
//! other function reaches a block, a receiver's count or a frame that waits,
//! so nothing is written uncharged.

use core::num::NonZeroU64;

use inf_fabric::limits::REPLY_CHUNK_BYTES_MAX;
use inf_wire::{OpenReply, OwnedReply, Protocol, REPLY_BLOCK_BYTES, ReplyBuf};

use super::MessageFrame;
use super::column::{Charged, HeldPushes, Hold, RepliesHeld, ReplyGrant, ReplyRun, Spent, Wants};
use super::output::{Output, RunBlocks};
use crate::limits::CONN_OUT_KEEP_BYTES;

const _: () = assert!(
    REPLY_BLOCK_BYTES == REPLY_CHUNK_BYTES_MAX,
    "an output block closes at the chunk the account counts receivers in"
);

/// Where a run's replies go, decided once for the run.
pub(in crate::plane) enum RunReplies<'a> {
    Out(RunBlocks<'a>),
    /// A closing or draining slot's, or a cut output's.
    Dropped(DroppedReplies),
}

/// Replies opened one behind another, in the order their commands were
/// staged, each with the receiver its command took of the run.
pub(in crate::plane) trait OpenNext {
    fn open_next(&mut self, receiver: Spent) -> &mut ReplyBuf;
}

impl OpenNext for RunBlocks<'_> {
    #[inline]
    fn open_next(&mut self, receiver: Spent) -> &mut ReplyBuf {
        self.open(receiver)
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
    fn open_next(&mut self, _: Spent) -> &mut ReplyBuf {
        self.0.clear();
        self.0.reply()
    }
}

/// A connection's reply account and all it charges. Its replies' column, the
/// `reserved` chunks and what the blocks hold of replies, each term in whole
/// chunks, is at most `receivers` chunks, but for a reply over a chunk
/// rendered whole, past which nothing more is reserved until the account is
/// back under its bound. A message is in the other column, which the
/// connection's state bytes alone read.
pub(in crate::plane) struct ConnReplyBytes {
    /// The account's bound, in receivers.
    receivers: u32,
    /// Receivers promised to commands, their replies not yet in `out`.
    reserved: u32,
    /// The bytes until RESPOND copied them into a send buffer.
    out: Output,
    /// The frames that wait; `None` until the connection's first, so one
    /// that never has any pays a word.
    waiting: Option<Box<WaitingFrames>>,
}

/// A connection's frames that wait behind other bytes of its output.
#[derive(Default)]
struct WaitingFrames {
    /// A streamed reply's bulk frame is open in `out`, from its first
    /// chunk's copy to its last: the messages written meanwhile, which follow
    /// the frame, so a message never lands inside it.
    behind_frame: Option<HeldPushes>,
    /// The connection's own frames, keyed by the sequence of the publish
    /// that delivered them, until that publish's reply (ADR-0101 D3, D4).
    own: Vec<(u64, HeldPushes)>,
    /// What they hold and what of it is unsent, each a sum of theirs.
    held: Waiting,
}

/// What frames that wait hold.
#[derive(Clone, Copy, Default, PartialEq, Eq, Debug)]
struct Waiting {
    /// The capacities of their buffers.
    capacity: usize,
    /// Their bytes.
    unsent: usize,
}

impl Waiting {
    fn of(frames: &HeldPushes) -> Waiting {
        Waiting { capacity: frames.capacity(), unsent: frames.len() }
    }

    /// `frames` held `before`, and a message was rendered into them.
    fn grew(&mut self, before: Waiting, frames: &HeldPushes) {
        let now = Waiting::of(frames);
        self.capacity += now.capacity - before.capacity;
        self.unsent += now.unsent - before.unsent;
    }

    /// `frames` wait no more.
    fn left(&mut self, frames: &HeldPushes) {
        let held = Waiting::of(frames);
        self.capacity -= held.capacity;
        self.unsent -= held.unsent;
    }
}

/// One connection's reply account, as the simulator reads it.
pub struct ConnReplies<'a> {
    pub fd: std::os::fd::RawFd,
    pub buffers: ReplyBuffers<'a>,
    /// The capacities of the landed chunks its streams hold.
    pub receivers: usize,
    /// The receivers promised to commands, their replies not yet written.
    pub promised: u32,
    /// What the account says the buffers hold: the capacities of the blocks
    /// that hold replies alone, the reply bytes of the others, and the
    /// messages' part.
    pub columns: [usize; 3],
    /// The unsent bytes the output cap judges.
    pub unsent: usize,
    /// Its pump sleeps with a command that waits for its account's room.
    pub held_for_room: bool,
    /// Every stream entry of its is out.
    pub entries_full: bool,
}

/// The buffers of one connection's output, for a walk that sums no account.
pub struct ReplyBuffers<'a> {
    /// Each block's bytes, sent ones counted, and its capacity, oldest first.
    pub blocks: Vec<(&'a [u8], usize)>,
    /// The bytes of the first already sent.
    pub sent: usize,
    /// Each buffer of messages that wait: its bytes' count and its capacity.
    pub waiting: Vec<(usize, usize)>,
}

impl ConnReplyBytes {
    pub(in crate::plane) fn new(receivers: u32) -> ConnReplyBytes {
        ConnReplyBytes { receivers, reserved: 0, out: Output::new(), waiting: None }
    }

    /// The account's bound, what the widest want of its commands may be.
    pub(in crate::plane) fn receivers(&self) -> u32 {
        self.receivers
    }

    /// The replies' column in bytes, which its gauge reads.
    #[inline]
    pub(in crate::plane) fn charged(&self) -> usize {
        self.held().bytes()
    }

    /// The replies' column.
    #[inline]
    fn held(&self) -> RepliesHeld {
        RepliesHeld::new(self.reserved, self.out.columns())
    }

    /// The column a reservation is tested against.
    #[inline]
    fn tested(&self) -> RepliesHeld {
        let held = self.held();
        // Canary: the test reads the unsent bytes, not the blocks that hold them.
        #[cfg(inf_canary_reply_prefix_uncharged)]
        let held = held.with_whole_for_plant(self.out.len());
        // Canary: the test reads both columns, so a message takes a command's room.
        #[cfg(inf_canary_reply_push_takes_room)]
        let held = {
            let [whole, _, pushes] = self.columns();
            held.with_whole_for_plant(whole + pushes)
        };
        held
    }

    /// The capacities of the frames that wait.
    #[inline]
    fn frames_bytes(&self) -> usize {
        // Canary: a frame that waits is held uncharged.
        if cfg!(inf_canary_reply_push_uncharged) {
            return 0;
        }
        self.waiting.as_ref().map_or(0, |waiting| waiting.held.capacity)
    }

    fn waiting(&mut self) -> &mut WaitingFrames {
        self.waiting.get_or_insert_default()
    }

    /// Whether `wants` fits: every receiver of the whole command, an empty
    /// block counted as room, since [`ConnReplyBytes::reserve`] frees it.
    /// The one test of a reservation and of the wake it waits for.
    #[inline]
    pub(in crate::plane) fn fits(&self, wants: Wants) -> bool {
        let empty = self.out.is_empty();
        let held = if empty { RepliesHeld::beside_nothing(self.reserved) } else { self.tested() };
        held.fits(wants, self.receivers)
    }

    /// Whether RESPOND's send made the room a held command waits for.
    pub(in crate::plane) fn made_room(&self, wants: Wants) -> bool {
        // Canary: the test counts the empty block a reservation would free.
        if cfg!(inf_canary_reply_wake_counts_kept) {
            #[cfg(inf_canary_reply_wake_counts_kept)]
            {
                let kept = self.out.columns().whole().max(CONN_OUT_KEEP_BYTES);
                return self.held().with_whole_for_plant(kept).fits(wants, self.receivers);
            }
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
        #[cfg(inf_canary_reply_receiver_unreserved)]
        return Ok(ReplyGrant::unreserved_for_plant());
        if !self.tested().fits(wants, self.receivers) {
            self.make_room(wants)?;
        }
        // Canary: the promise is a buffer, allocated and freed a command.
        #[cfg(inf_canary_reply_reserve_allocates)]
        drop(core::hint::black_box(vec![0u8; REPLY_CHUNK_BYTES_MAX]));
        Ok(ReplyGrant::promise(wants, &mut self.reserved))
    }

    /// An empty block is freed only where it is in the way; `wants` given back
    /// where the room is not its.
    #[cold]
    fn make_room(&mut self, wants: Wants) -> Result<(), Wants> {
        if !self.fits(wants) {
            return Err(wants);
        }
        self.out.free_empty();
        Ok(())
    }

    /// A dispatched command's grant widened to `wants`, before its first leg;
    /// where the rest does not fit, what it holds goes back with them.
    pub(in crate::plane) fn widen(
        &mut self,
        grant: ReplyGrant,
        wants: Wants,
    ) -> Result<ReplyGrant, Hold> {
        let more = wants.beyond(&grant);
        if more == Wants::NONE {
            return Ok(grant);
        }
        match self.reserve(more) {
            Ok(more) => Ok(grant.join(more)),
            Err(_) => {
                // Canary: the held command keeps the receiver it was popped with.
                if !cfg!(inf_canary_reply_held_keeps_one) {
                    self.give_back(grant);
                }
                Err(Hold::new(wants))
            }
        }
    }

    /// A dispatched command's grant widened toward `most` by what fits now.
    pub(in crate::plane) fn widen_to_fit(&mut self, grant: ReplyGrant, most: Wants) -> ReplyGrant {
        let more = most.beyond(&grant);
        if !self.tested().fits(more, self.receivers) {
            // An empty block is freed only where it is in the way.
            self.out.free_empty();
        }
        let room = self.tested().room(self.receivers);
        // Canary: a receiver a leg, whatever fits.
        let room = if cfg!(inf_canary_reply_fold_takes_all) { u32::MAX } else { room };
        grant.join(ReplyGrant::promise(more.within(room), &mut self.reserved))
    }

    /// A dispatched command's grant keeps `wants` of its receivers.
    #[cfg(any(test, feature = "query"))]
    pub(in crate::plane) fn narrow(&mut self, grant: &mut ReplyGrant, wants: Wants) {
        grant.narrow(wants, &mut self.reserved);
    }

    /// Promises a run every receiver that fits, or `None` with nothing taken
    /// where none does.
    #[must_use = "a promised receiver returns to its connection's account"]
    pub(in crate::plane) fn reserve_run(&mut self) -> Option<ReplyRun> {
        // Canary: the run's commands leave with no receiver reserved.
        if cfg!(inf_canary_reply_receiver_unreserved) {
            return Some(ReplyRun::unreserved());
        }
        let mut receivers = self.tested().room(self.receivers);
        if receivers == 0 {
            // An empty block is freed only where it is in the way.
            self.out.free_empty();
            receivers = self.tested().room(self.receivers);
        }
        ReplyRun::promise(receivers, &mut self.reserved)
    }

    /// The run's replies are written as all its receivers leave, in the one
    /// borrow of the account they are written through.
    pub(in crate::plane) fn write_run(&mut self, run: ReplyRun) -> RunReplies<'_> {
        run.leave(&mut self.reserved);
        match self.out.lend() {
            Some(blocks) => RunReplies::Out(blocks),
            None => RunReplies::Dropped(DroppedReplies::new()),
        }
    }

    /// A command's reply enters `out` as its receivers leave, in one step.
    /// Whether the column can hold more than it did, which its caller notes:
    /// a reply its receivers cover takes no more of `out` where no block grew.
    #[inline]
    pub(in crate::plane) fn settle(&mut self, grant: ReplyGrant, reply: &OwnedReply) -> bool {
        let covered = reply.bytes().len() <= grant.bytes();
        let (chunks, capacity) = (self.held().chunks(), self.out.capacity());
        let receiver = grant.spend(&mut self.reserved);
        let written = self.out.emit(receiver, reply);
        debug_assert!(
            !covered || self.held().chunks() <= chunks,
            "a reply its receivers cover took more than they"
        );
        written && (!covered || self.out.capacity() > capacity)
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

    /// A window's confirmations rendered in place, one reply of at most
    /// `bytes`, as its receivers leave. Their block's room is asked for once,
    /// before the first, so it takes no more than the receivers gave back:
    /// grown a name at a time it would double past two chunks (ADR-0249 D2).
    pub(in crate::plane) fn write_window(
        &mut self,
        grant: ReplyGrant,
        bytes: usize,
        write: impl FnOnce(&mut ReplyBuf),
    ) {
        let (covered, chunks) = (bytes <= grant.bytes(), self.held().chunks());
        self.write(grant, |out| {
            ask_room(out, bytes);
            write(out);
        });
        debug_assert!(
            !covered || self.held().chunks() <= chunks,
            "confirm-grown: a window of confirmations took more than its receivers"
        );
    }

    /// The reply [`ConnReplyBytes::write`] lends, opened as the grant's
    /// receivers leave; a cut output's is rendered in `unsent`.
    #[inline]
    fn open<'a>(
        &'a mut self,
        grant: ReplyGrant,
        unsent: &'a mut Option<OpenReply>,
    ) -> &'a mut ReplyBuf {
        let receiver = grant.spend(&mut self.reserved);
        match self.out.open(receiver) {
            Some(out) => out,
            None => unsent.insert(OpenReply::new(Vec::new())).reply(),
        }
    }

    /// A reply written as a message is: no reply byte of its block's.
    #[cfg(inf_canary_reply_confirm_is_push)]
    pub(in crate::plane) fn write_as_push_for_plant<R>(
        &mut self,
        grant: ReplyGrant,
        f: impl FnOnce(&mut ReplyBuf) -> R,
    ) -> R {
        let _ = grant.spend(&mut self.reserved);
        self.out.push_reply_for_plant(f)
    }

    /// The stream whose frame is open was lost: no byte follows its last
    /// chunk, since the frame's length would count that byte in, so what is
    /// settled or pushed from here on is dropped (ADR-0249 D4). The messages
    /// that waited behind the frame go with it. That chunk left `out` before
    /// the lost step was asked for, so the account holds its promises alone,
    /// and a command still finds the room it waits for.
    pub(in crate::plane) fn cut(&mut self) {
        debug_assert!(self.out.is_empty(), "a stream is lost at a step past its last chunk");
        if let Some(waiting) = self.waiting.as_deref_mut()
            && let Some(behind) = waiting.behind_frame.take()
        {
            waiting.held.left(&behind);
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
        let _ = grant.spend(&mut self.reserved);
    }

    /// One message: written at once, never refused and never paced, behind an
    /// open bulk frame while there is one (ADR-0249 D2, D8). `None` once the
    /// output is cut, which holds none.
    #[must_use = "a message charged to its connection is judged"]
    #[inline]
    pub(in crate::plane) fn push(
        &mut self,
        proto: Protocol,
        write: impl FnOnce(MessageFrame<'_>),
    ) -> Option<Charged> {
        // Canary: the push splits the frame.
        if let Some(waiting) = self.waiting.as_deref_mut()
            && let Some(behind) = waiting.behind_frame.as_mut()
            && !cfg!(inf_canary_reply_push_splits_frame)
        {
            let before = Waiting::of(behind);
            let charged = behind.push(proto, write);
            waiting.held.grew(before, behind);
            return Some(charged);
        }
        self.out.push(proto, write)
    }

    /// One of the connection's own frames, which its publish `sequence`
    /// delivered: it waits for that publish's reply.
    pub(in crate::plane) fn hold_own(
        &mut self,
        sequence: u64,
        proto: Protocol,
        write: impl FnOnce(MessageFrame<'_>),
    ) -> Charged {
        let waiting = self.waiting();
        let at = waiting.own.iter().position(|(held, _)| *held == sequence);
        let at = at.unwrap_or_else(|| {
            waiting.own.push((sequence, HeldPushes::new()));
            waiting.own.len() - 1
        });
        let (_, frames) = &mut waiting.own[at];
        let before = Waiting::of(frames);
        let charged = frames.push(proto, write);
        waiting.held.grew(before, frames);
        charged
    }

    /// Messages held apart from the account, written behind `out`.
    #[cfg(inf_canary_push_hold_behind_pending)]
    pub(in crate::plane) fn push_held(&mut self, held: HeldPushes) {
        self.out.push_held(held);
    }

    /// The reply of publish `sequence` is in `out`: the connection's own
    /// frames of it follow.
    pub(in crate::plane) fn push_own(&mut self, sequence: u64) {
        let Some(waiting) = self.waiting.as_deref_mut() else { return };
        let Some(at) = waiting.own.iter().position(|(held, _)| *held == sequence) else {
            return;
        };
        let (_, frames) = waiting.own.swap_remove(at);
        waiting.held.left(&frames);
        self.out.push_held(frames);
    }

    /// A stream's nonterminal chunk copied into `out`, after `head`, the
    /// bytes its reply writes before the stream's frame, whose receiver leaves
    /// the account with them. The stream's own leaves it too, and its caller
    /// frees the buffer, unless the chunk and it both fit. Whether it stays.
    pub(in crate::plane) fn copy_chunk(
        &mut self,
        grant: &mut ReplyGrant,
        proto: Protocol,
        head: Option<&[u8]>,
        chunk: &[u8],
    ) -> bool {
        self.out.copy(grant.chunk(), proto, head, chunk);
        grant.narrow(Wants::ONE, &mut self.reserved);
        self.waiting().behind_frame.get_or_insert_with(HeldPushes::new);
        debug_assert!(self.out.chunk_left.is_none(), "one chunk a stream is in `out`");
        self.out.chunk_left = NonZeroU64::new(self.out.len() as u64);
        // Canary: the chunk is copied and its receiver stays whatever fits.
        if self.held().fits(Wants::NONE, self.receivers)
            || cfg!(inf_canary_reply_copy_keeps_receiver)
        {
            return true;
        }
        self.reserved -= grant.receivers();
        self.out.chunk_receivers = grant.receivers();
        false
    }

    /// A stream's last chunk copied into `out` as its receiver leaves: the
    /// frame is whole, and the messages written meanwhile follow it.
    pub(in crate::plane) fn copy_last_chunk(
        &mut self,
        grant: ReplyGrant,
        proto: Protocol,
        head: Option<&[u8]>,
        chunk: &[u8],
    ) {
        let receiver = grant.spend(&mut self.reserved);
        self.out.copy(receiver, proto, head, chunk);
        if let Some(waiting) = self.waiting.as_deref_mut()
            && let Some(behind) = waiting.behind_frame.take()
        {
            waiting.held.left(&behind);
            self.out.push_held(behind);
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
    /// kept up to [`CONN_OUT_KEEP_BYTES`] where it fits beside the promised
    /// receivers. Whether a stream's copied chunk left whole with them: a
    /// receiver that left with it is promised again here, with no test,
    /// since the chunk was `out`'s last byte and `out` is empty.
    pub(in crate::plane) fn sent(&mut self, n: usize) -> bool {
        self.out.sent(n);
        let mut left = false;
        if let Some(unsent) = self.out.chunk_left {
            self.out.chunk_left = NonZeroU64::new(unsent.get().saturating_sub(n as u64));
            left = self.out.chunk_left.is_none();
        }
        if left {
            self.reserved += core::mem::take(&mut self.out.chunk_receivers);
        }
        if self.out.is_empty() && !self.keeps_emptied() {
            self.out.free_empty();
        }
        left
    }

    /// Whether the emptied block stays for the next reply. It is all the
    /// replies' again, whatever it held.
    fn keeps_emptied(&self) -> bool {
        // Canary: it stays beside a full column.
        let fits = self.held().fits(Wants::NONE, self.receivers)
            || cfg!(inf_canary_reply_emptied_block_kept);
        self.out.capacity() <= CONN_OUT_KEEP_BYTES && fits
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

    /// The unsent bytes the output limit judges (ADR-0249 D10): `out`'s, and
    /// every message's that waits, behind an open frame or its own publish's
    /// reply.
    #[inline]
    pub(in crate::plane) fn unsent_bytes(&self) -> usize {
        self.out.len() + self.waiting.as_ref().map_or(0, |waiting| waiting.held.unsent)
    }

    /// The bytes the account's buffers hold, for the connection's state.
    pub(in crate::plane) fn state_bytes(&self) -> usize {
        let waiting = self.waiting.as_ref().map_or(0, |_| size_of::<WaitingFrames>());
        self.out.capacity() + self.out.list_bytes() + waiting + self.frames_bytes()
    }

    /// The buffers the account charges, each read from itself and never from
    /// a sum, for the simulator's walk.
    pub(in crate::plane) fn buffers(&self) -> ReplyBuffers<'_> {
        let waiting = self.waiting.iter().flat_map(|waiting| {
            waiting.behind_frame.iter().chain(waiting.own.iter().map(|(_, frames)| frames))
        });
        ReplyBuffers {
            blocks: self.out.blocks().collect(),
            sent: self.out.front_sent(),
            waiting: waiting.map(|frames| (frames.len(), frames.capacity())).collect(),
        }
    }

    /// The receivers promised and not yet spent, for the simulator.
    pub(in crate::plane) fn promised(&self) -> u32 {
        self.reserved
    }

    /// What the account says its buffers hold, by column: the capacities of
    /// the replies' blocks, the reply bytes of the mixed ones, and the
    /// messages' part.
    pub(in crate::plane) fn columns(&self) -> [usize; 3] {
        let out = self.out.columns();
        [out.whole(), out.mixed(), out.pushes() + self.frames_bytes()]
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

/// A window of confirmations asks its buffer for all of them before the first.
pub(in crate::plane) fn ask_room(out: &mut ReplyBuf, bytes: usize) {
    // Canary: the buffer grows as each name's is appended.
    if !cfg!(inf_canary_reply_window_grows_by_names) {
        out.room(bytes);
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

    /// [`ConnReplyBytes::reserve_run`]; empty where nothing fits.
    pub(in crate::plane) fn reserve_run(&mut self) -> ReplyRun {
        match self {
            ReplySink::Account(account) => account.reserve_run().unwrap_or_default(),
            // It reserves nothing (ADR-0249 D10).
            ReplySink::Dropped(_) => ReplyRun::unreserved(),
        }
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
