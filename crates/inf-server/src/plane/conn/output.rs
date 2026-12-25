//! A connection's output (ADR-0249 D8), and the one place its writes end: a
//! stream lost with a byte of its reply out leaves a frame no later byte may
//! enter (ADR-0249 D4).

use core::num::NonZeroU64;
use core::ops::Deref;

use inf_wire::{OwnedReply, Protocol, ReplyBlocks, ReplyBuf, RespWriter};

use super::MessageFrame;
use super::column::{Charged, HeldPushes, Spent, charge_message};

/// The connection's bytes until RESPOND copied them into a send buffer. Read
/// as its [`ReplyBlocks`]; a reply is written with the receiver [`Spent`] on
/// it, a message as a [`MessageFrame`] or as the [`HeldPushes`] that waited,
/// and a cut output's writer is answered that nothing was, so no writer
/// reaches past the cut.
pub(super) struct Output {
    blocks: ReplyBlocks,
    /// The bytes still to leave before a stream's copied chunk has left
    /// whole; `None` with no chunk among them.
    pub(super) chunk_left: Option<NonZeroU64>,
    /// The receivers that left the account's promises with that chunk,
    /// promised again when it left.
    pub(super) chunk_receivers: u32,
    cut: bool,
}

impl Deref for Output {
    type Target = ReplyBlocks;

    #[inline]
    fn deref(&self) -> &ReplyBlocks {
        &self.blocks
    }
}

impl Output {
    pub(super) fn new() -> Output {
        Output { blocks: ReplyBlocks::new(), chunk_left: None, chunk_receivers: 0, cut: false }
    }

    /// Opens the next reply behind every byte written so far; `None` once
    /// cut.
    #[inline]
    pub(super) fn open(&mut self, _: Spent) -> Option<&mut ReplyBuf> {
        if self.cut { None } else { Some(self.blocks.open()) }
    }

    /// The blocks, lent for a run of replies, each opened behind every byte
    /// written so far; `None` once cut, and nothing cuts them while lent.
    #[inline]
    pub(super) fn lend(&mut self) -> Option<RunBlocks<'_>> {
        if self.cut { None } else { Some(RunBlocks(&mut self.blocks)) }
    }

    /// A whole reply queued behind every byte written so far; whether it was.
    #[inline]
    pub(super) fn emit(&mut self, _: Spent, reply: &OwnedReply) -> bool {
        if !self.cut {
            self.blocks.emit(reply);
        }
        !self.cut
    }

    /// A stream's chunk, after `head`, the bytes its reply writes before the
    /// stream's frame.
    pub(super) fn copy(&mut self, _: Spent, proto: Protocol, head: Option<&[u8]>, chunk: &[u8]) {
        debug_assert!(!self.cut, "a chunk is copied behind a cut frame");
        if self.cut {
            return;
        }
        for bytes in head.into_iter().chain([chunk]) {
            RespWriter::new(self.blocks.open(), proto).encoded(bytes);
        }
    }

    /// One message, behind every byte written so far; dropped once cut.
    #[must_use = "a message charged to its connection is judged"]
    #[inline]
    pub(super) fn push(
        &mut self,
        proto: Protocol,
        write: impl FnOnce(MessageFrame<'_>),
    ) -> Option<Charged> {
        (!self.cut).then(|| self.blocks.push(|out| charge_message(out, proto, write)))
    }

    /// Messages that waited, in the order they were held.
    pub(super) fn push_held(&mut self, held: HeldPushes) {
        if !self.cut {
            // The bytes are encoded: no writer reads the protocol.
            self.blocks.push(|out| RespWriter::new(out, Protocol::Resp2).encoded(held.bytes()));
        }
    }

    /// A reply written as a message is.
    #[cfg(inf_canary_reply_confirm_is_push)]
    pub(super) fn push_reply_for_plant<R>(&mut self, f: impl FnOnce(&mut ReplyBuf) -> R) -> R {
        self.blocks.push(f)
    }

    /// Nothing is written from here on.
    pub(super) fn cut(&mut self) {
        // Canary: the replies behind it are written into its frame.
        self.cut = !cfg!(inf_canary_reply_cut_stream_followed);
    }

    #[inline]
    pub(super) fn is_cut(&self) -> bool {
        self.cut
    }

    /// [`ReplyBlocks::sent`].
    pub(super) fn sent(&mut self, n: usize) {
        self.blocks.sent(n);
    }

    /// [`ReplyBlocks::free_empty`].
    pub(super) fn free_empty(&mut self) {
        self.blocks.free_empty();
    }

    /// The next reply, whatever the output holds: a test's or a canary's.
    #[cfg(any(
        test,
        inf_canary_closing_slot_sends,
        inf_canary_reply_early_bulk_header,
        inf_canary_flushing_takes_delivery
    ))]
    pub(super) fn open_for_plant(&mut self) -> &mut ReplyBuf {
        self.blocks.open()
    }
}

/// An output's blocks, lent for a run of replies.
pub(in crate::plane) struct RunBlocks<'a>(&'a mut ReplyBlocks);

impl RunBlocks<'_> {
    /// Opens the run's next reply behind every byte written so far.
    #[inline]
    pub(super) fn open(&mut self, _: Spent) -> &mut ReplyBuf {
        self.0.open()
    }
}
