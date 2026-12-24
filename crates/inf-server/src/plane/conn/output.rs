//! A connection's output (ADR-0249 D8), and the one place its writes end: a
//! stream lost with a byte of its reply out leaves a frame no later byte may
//! enter (ADR-0249 D4).

use core::num::NonZeroU64;
use core::ops::Deref;

use inf_wire::{OwnedReply, ReplyBlocks, ReplyBuf};

/// The replies' bytes until RESPOND copied them into a send buffer. Read as
/// its [`ReplyBlocks`]; written through [`Output::open`] and [`Output::emit`]
/// alone, which answer a cut output's writer that nothing was, so no writer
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
    pub(super) fn open(&mut self) -> Option<&mut ReplyBuf> {
        if self.cut { None } else { Some(self.blocks.open()) }
    }

    /// The blocks, lent for a run of replies, each opened behind every byte
    /// written so far; `None` once cut, and nothing cuts them while lent.
    #[inline]
    pub(super) fn lend(&mut self) -> Option<&mut ReplyBlocks> {
        if self.cut { None } else { Some(&mut self.blocks) }
    }

    /// A whole reply queued behind every byte written so far; whether it was.
    #[inline]
    pub(super) fn emit(&mut self, reply: &OwnedReply) -> bool {
        if !self.cut {
            self.blocks.emit(reply);
        }
        !self.cut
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
