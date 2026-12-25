//! RESP2/RESP3 reply serializer (M0-S11). Writes one reply into a
//! [`ReplyBuf`], a buffer that lives beside its reply's start and outcome —
//! a connection's output held by [`ReplyBlocks`], an owner's scratch held by
//! a [`ReplyStream`], or a pool buffer held by an [`OpenReply`] — which
//! grows by one rule; integers format through a stack buffer (no
//! `format!`). The protocol version is chosen per connection at `HELLO` and
//! threaded through [`RespWriter::new`]. A reply carries its outcome beside
//! its bytes (ADR-0190 D1): the writer sets it where it writes an error line
//! at the reply's start, and no reader decides from the bytes.
// ADR-0144 D2/D3: a decoder scope; docs/lint-scopes.tsv names its tier per lint family.
#![cfg_attr(
    not(test),
    deny(clippy::cast_possible_truncation, clippy::cast_sign_loss, clippy::cast_possible_wrap)
)]

use crate::limits::INLINE_TEXT_BYTES_MAX;

/// Negotiated protocol for one connection.
#[derive(Copy, Clone, PartialEq, Eq, Debug, Default)]
pub enum Protocol {
    #[default]
    Resp2,
    Resp3,
}

/// What one reply answered (ADR-0190 D1): `Error` iff the reply's
/// top-level frame is an error line. Two outcomes, one byte.
#[derive(Copy, Clone, PartialEq, Eq, Debug)]
pub enum ReplyOutcome {
    Success,
    Error,
}

/// One open reply over a buffer it owns, with where the reply began and its
/// outcome (ADR-0190 A1.1). It has no public constructor, no `Default` and
/// no `Clone`: a caller reaches it only as `&mut ReplyBuf`, from
/// [`ReplyBlocks::open`] and [`ReplyStream::open`] (the next reply at the
/// buffer's end) or [`OpenReply::reply`] (an owned reply at 0), so a reply's start is set only
/// where a reply opens. It exposes no `&mut Vec<u8>`: bytes enter only
/// through [`RespWriter`], so no caller can write past the writer or
/// truncate without resetting the outcome. No struct literal outside this
/// crate builds one:
///
/// ```compile_fail,E0451
/// let outcome = inf_wire::ReplyOutcome::Success;
/// let reply = inf_wire::ReplyBuf { bytes: Vec::new(), start: 0, outcome };
/// ```
#[derive(Debug)]
pub struct ReplyBuf {
    bytes: Vec<u8>,
    start: usize,
    outcome: ReplyOutcome,
}

impl ReplyBuf {
    /// The reply's outcome so far.
    pub fn outcome(&self) -> ReplyOutcome {
        self.outcome
    }

    pub fn is_error(&self) -> bool {
        self.outcome == ReplyOutcome::Error
    }

    /// The reply's bytes so far: the buffer from the reply's start.
    pub fn bytes(&self) -> &[u8] {
        &self.bytes[self.start..]
    }

    /// The rollback to the reply's start: the buffer truncated to it and the
    /// outcome reset to `Success`; every byte before the start (an earlier
    /// pipelined reply) stays.
    pub fn clear(&mut self) {
        self.bytes.truncate(self.start);
        self.outcome = ReplyOutcome::Success;
    }

    /// A reply's close over a buffer that outlives it: the reply's bytes
    /// copied with its outcome; the buffer is left at the reply's start,
    /// `Success`.
    pub fn detach(&mut self) -> OwnedReply {
        let bytes = self.bytes[self.start..].to_vec();
        self.bytes.truncate(self.start);
        let outcome = core::mem::replace(&mut self.outcome, ReplyOutcome::Success);
        OwnedReply { bytes, outcome }
    }

    /// Appends `bytes`, the buffer grown by [`grown_capacity`]'s rule alone:
    /// no append reaches the allocator's own. Two paths, so the append with
    /// room tests it once.
    #[inline]
    fn put(&mut self, bytes: &[u8]) {
        if self.bytes.spare_capacity_mut().len() >= bytes.len() {
            self.bytes.extend_from_slice(bytes);
        } else {
            self.put_grown(bytes);
        }
    }

    #[inline]
    fn put_byte(&mut self, byte: u8) {
        self.put(&[byte]);
    }

    #[cold]
    #[inline(never)]
    fn put_grown(&mut self, bytes: &[u8]) {
        self.grow(bytes.len());
        self.bytes.extend_from_slice(bytes);
    }

    /// Room for `length_bytes` more, grown to at once: for an insert that is no
    /// append, and for a writer of many appends, whose buffer then ends as
    /// one append of them all leaves it.
    pub fn room(&mut self, length_bytes: usize) {
        if self.bytes.spare_capacity_mut().len() < length_bytes {
            self.grow(length_bytes);
        }
    }

    fn grow(&mut self, length_bytes: usize) {
        #[cfg(test)]
        tests::note_moved(self.bytes.len());
        let needed = self.bytes.len().saturating_add(length_bytes);
        let to = grown_capacity(self.bytes.capacity(), needed);
        self.bytes.reserve_exact(to.saturating_sub(self.bytes.len()));
    }

    /// A builder that was lent the bare buffer grew it by the allocator's
    /// rule: its capacity is cut back to [`grown_capacity`]'s classes.
    fn conform(&mut self) {
        let (length, capacity) = (self.bytes.len(), self.bytes.capacity());
        let whole = length > REPLY_BLOCK_BYTES && capacity.is_multiple_of(REPLY_BLOCK_BYTES);
        if capacity > REPLY_BLOCK_BYTES && !whole {
            let to = length.max(1).next_multiple_of(REPLY_BLOCK_BYTES);
            #[cfg(test)]
            tests::note_moved(length);
            self.bytes.shrink_to(to);
            self.bytes.reserve_exact(to.saturating_sub(length));
        }
    }
}

/// A reply block's length at which it closes, and the step its capacity
/// takes past one: the reply chunk, which the account counts receivers in
/// (ADR-0229 D8). The fabric owns the chunk's const; the server asserts the
/// two are one.
pub const REPLY_BLOCK_BYTES: usize = 65_536;

/// The capacity a reply buffer of `capacity` grows to for `needed` bytes,
/// more than it holds: doubled through the powers of two up to a chunk while
/// a chunk is enough; past it whole chunks, the needed ones once and then
/// doubled. So a reply of at most a chunk never holds more than its receiver,
/// a block past a chunk is whole chunks (ADR-0229 D8), and a byte of small
/// replies moves at most twice: a capacity off the powers of two would be
/// clipped at the chunk, a third move for a few bytes of room.
fn grown_capacity(capacity: usize, needed: usize) -> usize {
    // Canary: one buffer that grows a chunk at a time.
    if cfg!(inf_canary_reply_one_buffer) {
        return needed.next_multiple_of(REPLY_BLOCK_BYTES);
    }
    if needed <= REPLY_BLOCK_BYTES {
        return needed
            .max(capacity.saturating_mul(2))
            .next_power_of_two()
            .clamp(8, REPLY_BLOCK_BYTES);
    }
    let doubled = if capacity > REPLY_BLOCK_BYTES { capacity.saturating_mul(2) } else { 0 };
    needed.max(doubled).next_multiple_of(REPLY_BLOCK_BYTES)
}

/// A buffer of successive replies, an owner's reply scratch, holding the one
/// [`ReplyBuf`] its replies are written through (ADR-0190 A1.1).
/// [`ReplyStream::open`] starts each reply at the buffer's end; the buffer
/// itself is read and emptied only between replies, while no reply is
/// borrowed, so a reply's start is its own.
#[derive(Debug)]
pub struct ReplyStream {
    reply: ReplyBuf,
}

const _: () = assert!(size_of::<ReplyStream>() == 40, "a reply stream is five words");

impl ReplyStream {
    /// A stream over `buf`, which is cleared first.
    pub fn new(mut buf: Vec<u8>) -> ReplyStream {
        buf.clear();
        ReplyStream { reply: ReplyBuf { bytes: buf, start: 0, outcome: ReplyOutcome::Success } }
    }

    /// Opens the next reply at the buffer's end, `Success`, nothing written:
    /// two stores, whatever the previous reply left.
    #[inline]
    pub fn open(&mut self) -> &mut ReplyBuf {
        self.reply.start = self.reply.bytes.len();
        self.reply.outcome = ReplyOutcome::Success;
        &mut self.reply
    }

    /// Every reply written so far.
    pub fn as_bytes(&self) -> &[u8] {
        &self.reply.bytes
    }

    pub fn len(&self) -> usize {
        self.reply.bytes.len()
    }

    pub fn is_empty(&self) -> bool {
        self.reply.bytes.is_empty()
    }

    /// The buffer's allocation.
    pub fn capacity(&self) -> usize {
        self.reply.bytes.capacity()
    }

    /// Every buffered byte dropped: a scratch's reset between rounds.
    pub fn discard(&mut self) {
        self.reply.bytes.clear();
    }

    /// The buffer with every byte written.
    pub fn into_vec(self) -> Vec<u8> {
        self.reply.bytes
    }
}

/// A connection's output: a list of blocks, each a buffer of whole replies,
/// so what it holds is its blocks' capacities and no byte moves at a send
/// (ADR-0229 D8). A reply is written in the last block while that block's
/// length, sent bytes counted, is under [`REPLY_BLOCK_BYTES`], else in a new
/// one; the front block alone is offered to a send, and it is freed with its
/// last byte. The only block, emptied, is kept for the next reply until
/// [`ReplyBlocks::free_empty`].
///
/// A message a publish delivers is written by [`ReplyBlocks::push`] alone, so
/// the list knows what each block holds and [`ReplyBlocks::columns`] reads
/// it: no caller states a block's kind, nor moves a byte between columns
/// (ADR-0249 D8).
///
/// ```compile_fail,E0616
/// let mut blocks = inf_wire::ReplyBlocks::new();
/// blocks.marks = None;
/// ```
#[derive(Debug)]
pub struct ReplyBlocks {
    /// The last block, the one a reply opens in.
    last: ReplyBuf,
    /// The blocks before it that hold an unsent byte, oldest at `front`; an
    /// index under `front` is a freed block's place.
    closed: Vec<ClosedBlock>,
    front: usize,
    /// The front block's prefix already copied to a send, under its length.
    sent: usize,
    /// The closed blocks' lengths and capacities, summed.
    closed_length: usize,
    closed_capacity: usize,
    /// What the messages take of the blocks; `None` until the first, so a
    /// connection that never has one pays a word.
    marks: Option<Box<PushMarks>>,
}

/// A block no reply opens in any more, with the bytes of it that messages
/// wrote, sent ones counted.
#[derive(Debug, Default)]
struct ClosedBlock {
    bytes: Vec<u8>,
    pushed: usize,
}

impl ClosedBlock {
    /// A block a message entered is mixed until it is freed.
    fn is_mixed(&self) -> bool {
        self.pushed > 0
    }

    fn reply_bytes(&self) -> usize {
        self.bytes.len().saturating_sub(self.pushed)
    }
}

/// The mixed blocks' shares, kept beside the blocks so that a reading of the
/// columns walks none.
#[derive(Debug, Default)]
struct PushMarks {
    /// The bytes messages wrote in the last block, sent ones counted: it is
    /// mixed while there is one.
    last: usize,
    /// The closed mixed blocks' reply bytes and capacities, summed.
    mixed_replies: usize,
    mixed_capacity: usize,
}

/// What the blocks hold, by whose bytes entered them, in bytes: the
/// capacities of the blocks that hold replies alone, the reply bytes of the
/// mixed ones, and the rest of those, which is the messages' (ADR-0249 D8).
/// Read from the list, which derives it from its blocks: a caller adds to no
/// column and takes from none.
///
/// ```compile_fail,E0616
/// let mut columns = inf_wire::ReplyBlocks::new().columns();
/// columns.whole -= 1;
/// ```
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Columns {
    whole: usize,
    mixed: usize,
    pushes: usize,
}

impl Columns {
    /// The capacities of the blocks no message entered: all the replies'.
    #[inline]
    pub fn whole(self) -> usize {
        self.whole
    }

    /// The reply bytes of the blocks a message entered, sent ones counted.
    #[inline]
    pub fn mixed(self) -> usize {
        self.mixed
    }

    /// The rest of the capacity of the blocks a message entered.
    #[inline]
    pub fn pushes(self) -> usize {
        self.pushes
    }
}

impl ReplyBlocks {
    /// No block allocated.
    pub fn new() -> ReplyBlocks {
        ReplyBlocks {
            last: ReplyBuf { bytes: Vec::new(), start: 0, outcome: ReplyOutcome::Success },
            closed: Vec::new(),
            front: 0,
            sent: 0,
            closed_length: 0,
            closed_capacity: 0,
            marks: None,
        }
    }

    /// Opens the next reply, `Success`, nothing written, behind every byte
    /// written so far.
    #[inline]
    pub fn open(&mut self) -> &mut ReplyBuf {
        if self.last.bytes.len() >= REPLY_BLOCK_BYTES && !cfg!(inf_canary_reply_one_buffer) {
            self.close_last();
        }
        self.last.start = self.last.bytes.len();
        self.last.outcome = ReplyOutcome::Success;
        &mut self.last
    }

    /// The last block joins the closed ones and an empty one takes its place.
    #[cold]
    fn close_last(&mut self) {
        let bytes = core::mem::take(&mut self.last.bytes);
        let marks = self.marks.as_deref_mut();
        let pushed = marks.map_or(0, |marks| core::mem::take(&mut marks.last));
        let block = ClosedBlock { bytes, pushed };
        self.closed_length = self.closed_length.saturating_add(block.bytes.len());
        self.closed_capacity = self.closed_capacity.saturating_add(block.bytes.capacity());
        if block.is_mixed()
            && let Some(marks) = self.marks.as_deref_mut()
        {
            marks.mixed_replies = marks.mixed_replies.saturating_add(block.reply_bytes());
            marks.mixed_capacity = marks.mixed_capacity.saturating_add(block.bytes.capacity());
        }
        self.closed.push(block);
    }

    /// Writes messages a publish delivers behind every byte written so far:
    /// `write` is lent the next reply's place, and what it writes is the
    /// messages' (ADR-0249 D8).
    #[inline]
    pub fn push<R>(&mut self, write: impl FnOnce(&mut ReplyBuf) -> R) -> R {
        let message = self.open();
        let begin = message.bytes.len();
        let wrote = write(message);
        let written = message.bytes.len().saturating_sub(begin);
        self.mark(written);
        wrote
    }

    /// The last `written` bytes of the last block are messages'.
    #[inline]
    fn mark(&mut self, written: usize) {
        let marks = self.marks.get_or_insert_default();
        marks.last = marks.last.saturating_add(written);
    }

    /// What the blocks hold, by whose bytes entered them, in O(1).
    #[inline]
    pub fn columns(&self) -> Columns {
        match self.marks.as_deref() {
            None => Columns { whole: self.capacity(), mixed: 0, pushes: 0 },
            Some(marks) => self.columns_marked(marks),
        }
    }

    fn columns_marked(&self, marks: &PushMarks) -> Columns {
        let (length, capacity) = (self.last.bytes.len(), self.last.bytes.capacity());
        let closed = self.closed_capacity.saturating_sub(marks.mixed_capacity);
        let (whole, last_replies, last_capacity) = if marks.last == 0 {
            (closed.saturating_add(capacity), 0, 0)
        } else {
            (closed, length.saturating_sub(marks.last), capacity)
        };
        let mixed = marks.mixed_replies.saturating_add(last_replies);
        let held = marks.mixed_capacity.saturating_add(last_capacity);
        // Canary: a mixed block's whole capacity is the replies'.
        if cfg!(inf_canary_reply_push_block_whole) {
            return Columns { whole: whole.saturating_add(held), mixed: 0, pushes: 0 };
        }
        Columns { whole, mixed, pushes: held.saturating_sub(mixed) }
    }

    /// A closed reply's bytes queued to send after every byte written.
    pub fn emit(&mut self, reply: &OwnedReply) {
        self.open().put(&reply.bytes);
    }

    /// The front block's unsent bytes, the ones a send takes next: empty
    /// only when nothing is unsent.
    pub fn unsent(&self) -> &[u8] {
        let front = self.closed.get(self.front).map_or(&self.last.bytes, |front| &front.bytes);
        &front[self.sent..]
    }

    /// The first `n` of [`ReplyBlocks::unsent`] were copied to a send: the
    /// block is freed with its last byte, each column's share with it, or
    /// emptied when it is the only one, whole again whatever it held.
    pub fn sent(&mut self, n: usize) {
        debug_assert!(n <= self.unsent().len(), "a send takes the front block's bytes only");
        self.sent = self.sent.saturating_add(n);
        match self.closed.get_mut(self.front) {
            Some(front) if self.sent >= front.bytes.len() => {
                let freed = core::mem::take(front);
                let (length, capacity) = (freed.bytes.len(), freed.bytes.capacity());
                debug_assert!(self.closed_length >= length, "a length leaves once");
                debug_assert!(self.closed_capacity >= capacity, "a block leaves once");
                self.closed_length = self.closed_length.saturating_sub(length);
                self.closed_capacity = self.closed_capacity.saturating_sub(capacity);
                if freed.is_mixed()
                    && let Some(marks) = self.marks.as_deref_mut()
                {
                    let replies = freed.reply_bytes();
                    debug_assert!(marks.mixed_replies >= replies, "a share leaves once");
                    debug_assert!(marks.mixed_capacity >= capacity, "a mixed block leaves once");
                    marks.mixed_replies = marks.mixed_replies.saturating_sub(replies);
                    marks.mixed_capacity = marks.mixed_capacity.saturating_sub(capacity);
                }
                self.sent = 0;
                self.front = self.front.saturating_add(1);
                // The freed places leave once they are half the list, so a
                // place moves at most once a block freed.
                if self.front >= self.closed.len().div_ceil(2) {
                    self.closed.drain(..self.front);
                    self.front = 0;
                }
            }
            None if self.sent >= self.last.bytes.len() => {
                self.last.bytes.clear();
                self.sent = 0;
                if let Some(marks) = self.marks.as_deref_mut() {
                    marks.last = 0;
                }
            }
            // Canary: the one buffer is cut back at each send, the rest moved down.
            None if cfg!(inf_canary_reply_one_buffer) => {
                self.last.bytes.drain(..core::mem::take(&mut self.sent));
                let unsent = self.last.bytes.len();
                #[cfg(test)]
                tests::note_moved(unsent);
                self.last.bytes.shrink_to(unsent.next_multiple_of(REPLY_BLOCK_BYTES));
            }
            Some(_) | None => {}
        }
    }

    /// Every unsent byte's count.
    pub fn len(&self) -> usize {
        self.closed_length.saturating_add(self.last.bytes.len()).saturating_sub(self.sent)
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// The blocks' allocations, sent bytes a block still holds and an empty
    /// block included: what the output holds.
    #[inline]
    pub fn capacity(&self) -> usize {
        self.closed_capacity.saturating_add(self.last.bytes.capacity())
    }

    /// The blocks' allocations read from the blocks, not from the sum: the
    /// independent reading an audit compares.
    pub fn walked_capacity(&self) -> usize {
        self.blocks().map(|(_, capacity)| capacity).sum()
    }

    /// Each block's bytes, sent ones counted, and its capacity, oldest first,
    /// for an audit's own reading of the columns.
    pub fn blocks(&self) -> impl Iterator<Item = (&[u8], usize)> {
        let closed = self.closed[self.front..].iter().map(|block| &block.bytes);
        let last = Some(&self.last.bytes).filter(|bytes| bytes.capacity() > 0);
        closed.chain(last).map(|bytes| (&bytes[..], bytes.capacity()))
    }

    /// The first block's bytes already sent, for the same audit.
    pub fn front_sent(&self) -> usize {
        self.sent
    }

    /// The list's own allocations, beside its blocks'.
    pub fn list_bytes(&self) -> usize {
        let marks = self.marks.as_ref().map_or(0, |_| size_of::<PushMarks>());
        self.closed.capacity().saturating_mul(size_of::<ClosedBlock>()).saturating_add(marks)
    }

    /// The kept empty block freed; nothing when a byte is unsent.
    pub fn free_empty(&mut self) {
        if self.is_empty() {
            self.last.bytes = Vec::new();
        }
    }
}

impl Default for ReplyBlocks {
    fn default() -> ReplyBlocks {
        ReplyBlocks::new()
    }
}

/// One reply over an owned pool buffer, opened at 0 and closed by
/// [`OpenReply::finish`] (ADR-0190 A1.1). [`OpenReply::reply`] lends its
/// [`ReplyBuf`] to a reply parameter: the outcome lives in one place, so
/// nothing is written back.
#[derive(Debug)]
pub struct OpenReply {
    reply: ReplyBuf,
}

const _: () = assert!(size_of::<OpenReply>() == 40, "an open reply is five words");

impl OpenReply {
    /// Opens a reply over `buf`, which is cleared first: the owned form
    /// never carries a stale prefix.
    pub fn new(mut buf: Vec<u8>) -> OpenReply {
        buf.clear();
        OpenReply { reply: ReplyBuf { bytes: buf, start: 0, outcome: ReplyOutcome::Success } }
    }

    /// The reply, for a writer or a reply parameter.
    #[inline]
    pub fn reply(&mut self) -> &mut ReplyBuf {
        &mut self.reply
    }

    /// The reply's outcome so far.
    pub fn outcome(&self) -> ReplyOutcome {
        self.reply.outcome
    }

    pub fn is_error(&self) -> bool {
        self.reply.is_error()
    }

    /// The reply's bytes so far.
    pub fn bytes(&self) -> &[u8] {
        self.reply.bytes()
    }

    /// Empties the reply and resets its outcome to `Success`.
    pub fn clear(&mut self) {
        self.reply.clear();
    }

    /// The writer's close: bytes and outcome move together, no copy. An
    /// owned reply starts at 0 (`new`, `reopen`); one that does not holds a
    /// reply swapped in from a stream (`mem::swap` of two replies, the one
    /// move no type stops), whose prefix is another reply's, so it trips.
    pub fn finish(self) -> OwnedReply {
        debug_assert_eq!(self.reply.start, 0, "an owned reply starts at 0");
        OwnedReply { bytes: self.reply.bytes, outcome: self.reply.outcome }
    }
}

/// A closed reply: its bytes and its outcome, built only by
/// [`OpenReply::finish`], [`ReplyBuf::detach`] and [`OwnedReply::received`]
/// (ADR-0190 D1).
#[derive(Debug, PartialEq, Eq)]
pub struct OwnedReply {
    bytes: Vec<u8>,
    outcome: ReplyOutcome,
}

/// A zero-byte reply [`OwnedReply::received`] refused, with the buffer it
/// was handed returned for recycling.
#[derive(Debug, PartialEq, Eq)]
pub struct ZeroByteReply(pub Vec<u8>);

impl OwnedReply {
    /// A reply received from another cell, its outcome read from the wire's
    /// variant, never from its bytes. Zero bytes are refused: every reply
    /// writes at least one frame.
    pub fn received(bytes: Vec<u8>, outcome: ReplyOutcome) -> Result<OwnedReply, ZeroByteReply> {
        if bytes.is_empty() {
            return Err(ZeroByteReply(bytes));
        }
        Ok(OwnedReply { bytes, outcome })
    }

    pub fn outcome(&self) -> ReplyOutcome {
        self.outcome
    }

    pub fn is_error(&self) -> bool {
        self.outcome == ReplyOutcome::Error
    }

    pub fn bytes(&self) -> &[u8] {
        &self.bytes
    }

    /// The buffer's allocation, which its holder is charged.
    pub fn capacity(&self) -> usize {
        self.bytes.capacity()
    }

    /// The bytes alone, for the pool's recycle.
    pub fn into_bytes(self) -> Vec<u8> {
        self.bytes
    }

    /// [`OpenReply::finish`]'s inverse: bytes and outcome kept, for frames
    /// appended after the reply through [`RespWriter::encoded`].
    pub fn reopen(self) -> OpenReply {
        OpenReply { reply: ReplyBuf { bytes: self.bytes, start: 0, outcome: self.outcome } }
    }

    /// The reply's bytes as a [`SuccessView`] when its outcome is `Success`;
    /// an `Error` reply is [`ErrorPassthrough`]: its holder answers it whole.
    /// The one way to a view, so a decoder that takes one never reads a
    /// reply whose outcome was not read (ADR-0190 A1.2).
    pub fn success(&self) -> Result<SuccessView<'_>, ErrorPassthrough> {
        match self.outcome {
            ReplyOutcome::Success => Ok(SuccessView { bytes: &self.bytes }),
            ReplyOutcome::Error => Err(ErrorPassthrough),
        }
    }
}

/// A reply's bytes whose outcome was read as `Success` (ADR-0190 A1.2): a
/// value decoder of another cell's reply takes one, never raw bytes, so its
/// refusal means a malformed success and never a missed error. Built only
/// by [`OwnedReply::success`]; no struct literal outside this crate does:
///
/// ```compile_fail,E0451
/// let view = inf_wire::SuccessView { bytes: b"+OK\r\n" };
/// ```
#[derive(Copy, Clone, Debug)]
pub struct SuccessView<'r> {
    bytes: &'r [u8],
}

impl<'r> SuccessView<'r> {
    /// The viewed reply's bytes, whole.
    pub fn bytes(self) -> &'r [u8] {
        self.bytes
    }
}

/// [`OwnedReply::success`]'s answer for an `Error` reply: the reply is the
/// answer, passed through whole by its holder.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct ErrorPassthrough;

/// A text whose bulk form is at most one reply block: the one text that a
/// row which may stream writes whole, through [`RespWriter::inline_bulk`]
/// (ADR-0249 D1). [`InlineText::of`] is the one test of that length, and a
/// longer text has no such value, so an arm that answers with one cannot
/// hand on a text that streams. [`RespWriter::bulk`] still takes any length.
///
/// ```compile_fail,E0423
/// let over = inf_wire::InlineText(&[b't'; 70_000]);
/// ```
#[derive(Copy, Clone, PartialEq, Eq, Debug)]
pub struct InlineText<'a>(&'a [u8]);

impl<'a> InlineText<'a> {
    /// `text`, unless it is over [`INLINE_TEXT_BYTES_MAX`]: its reply
    /// streams.
    #[inline]
    #[must_use]
    pub const fn of(text: &'a [u8]) -> Option<InlineText<'a>> {
        if text.len() > INLINE_TEXT_BYTES_MAX { None } else { Some(InlineText(text)) }
    }
}

/// Reply writer over one [`ReplyBuf`]: the reply and the protocol, two
/// fields, so every frame method reaches the buffer at one pointer's depth
/// and nothing per reply is built beside it (ADR-0190 A1.1).
#[derive(Debug)]
pub struct RespWriter<'b> {
    r: &'b mut ReplyBuf,
    proto: Protocol,
}

/// Where one command's reply starts in the send buffer (ADR-0099 A1): the
/// point [`RespWriter::rollback`] truncates back to, so a reply refused
/// part-way leaves no byte behind while earlier pipelined replies stay.
/// Only [`RespWriter::mark`] makes one; not `Copy`, and its offset is
/// private, so a reply holds its own mark rather than a loose offset.
#[derive(Debug)]
pub struct ReplyMark {
    offset_bytes: usize,
}

impl<'b> RespWriter<'b> {
    /// The writer's only constructor: a writer over a bare buffer does not
    /// exist, so no reply is written without its outcome.
    #[inline]
    pub fn new(reply: &'b mut ReplyBuf, proto: Protocol) -> RespWriter<'b> {
        RespWriter { r: reply, proto }
    }

    pub fn protocol(&self) -> Protocol {
        self.proto
    }

    /// Marks the current end of the buffer as the start of a reply.
    pub fn mark(&self) -> ReplyMark {
        ReplyMark { offset_bytes: self.r.bytes.len() }
    }

    /// Discards every byte written since `mark`; bytes before it (earlier
    /// pipelined replies) are untouched. A rollback to the reply's start
    /// also resets its outcome; one past it discards a nested frame and
    /// leaves the outcome (ADR-0190 D1).
    pub fn rollback(&mut self, mark: &ReplyMark) {
        debug_assert!(mark.offset_bytes <= self.r.bytes.len(), "a mark lies inside its buffer");
        debug_assert!(mark.offset_bytes >= self.r.start, "a mark lies inside its own reply");
        self.r.bytes.truncate(mark.offset_bytes);
        if mark.offset_bytes == self.r.start {
            self.r.outcome = ReplyOutcome::Success;
        }
    }

    /// Bytes another writer already encoded — a nested element, a frame
    /// after the reply's first — appended as written, the outcome untouched.
    /// The one way pre-encoded bytes enter a reply; a whole reply is moved
    /// as an [`OwnedReply`], never pasted (ADR-0190 D1).
    pub fn encoded(&mut self, bytes: &[u8]) {
        self.r.put(bytes);
    }

    /// The buffer's end, an offset: the bytes written between two reads are
    /// their difference. Every earlier reply counts, one already sent too
    /// while the buffer holds it.
    pub fn buffered_bytes(&self) -> usize {
        self.r.bytes.len()
    }

    /// `+OK\r\n`. The text is written as one protocol line — see
    /// [`RespWriter::error`] for the sanitization both line-framed writers
    /// share.
    #[inline]
    pub fn simple(&mut self, text: &str) {
        self.push_line(b'+', text.as_bytes());
    }

    /// `-ERR ...\r\n`.
    ///
    /// Simple strings and errors are the only replies whose frame boundary
    /// **is** a CRLF in the payload; every other reply this writer emits is
    /// length-prefixed. So `text` is sanitized on the way out rather than
    /// asserted clean: a leading/trailing run of CR/LF is trimmed and any
    /// remaining CR or LF becomes a space — byte-for-byte what
    /// redis-server 8.0.5 does in `addReplyErrorFormatInternal`
    /// (`sdstrim(s, "\r\n")` then `sdsmapchars(s, "\r\n", "  ", 2)`).
    ///
    /// ADR-0097 (review 2026-08-30, finding C6). The previous contract —
    /// *"`text` must not contain CR/LF (debug-asserted; replies are
    /// engine-controlled constants)"* — was false for twelve live call
    /// sites that interpolate client bytes, and `debug_assert!` is compiled
    /// out of the shipping profile: a client could open a second RESP frame
    /// inside its own error reply and so forge the reply to the *next*
    /// pipelined command. Enforcing the invariant here closes the class for
    /// every caller, present and future.
    #[inline]
    pub fn error(&mut self, text: &str) {
        self.error_bytes(text.as_bytes());
    }

    /// [`RespWriter::error`] for error text that interpolates raw client
    /// bytes: argv contents need not be UTF-8, and a lossy conversion would
    /// both change the byte budget a caller bounds against and diverge from
    /// the oracle's bytes.
    ///
    /// Written at the reply's start, the error is the reply's top-level
    /// frame and sets the outcome to `Error`; past it, it is a nested error
    /// element and leaves the outcome (ADR-0190 D1).
    #[inline]
    pub fn error_bytes(&mut self, text: &[u8]) {
        // Canary `inf_canary_reply_outcome_untagged`: the error leaves the
        // outcome `Success`, so a consumer that reads the outcome takes it
        // for a success (the oracle: the client's reply bytes).
        if self.r.bytes.len() == self.r.start && !cfg!(inf_canary_reply_outcome_untagged) {
            self.r.outcome = ReplyOutcome::Error;
        }
        // Canary `inf_canary_resp3_blob_error`: the error in RESP3's second
        // encoding, `!<len>`, so a consumer that reads the first byte takes
        // it for a success.
        if cfg!(inf_canary_resp3_blob_error) {
            self.r.put_byte(b'!');
            self.raw_len(text.len());
            self.r.put(b"\r\n");
            self.r.put(text);
            self.r.put(b"\r\n");
            return;
        }
        self.push_line(b'-', text);
    }

    /// `:N\r\n`.
    pub fn int(&mut self, value: i64) {
        self.r.put_byte(b':');
        self.raw_int(value);
        self.r.put(b"\r\n");
    }

    /// `$len\r\n<bytes>\r\n`.
    pub fn bulk(&mut self, bytes: &[u8]) {
        self.r.put_byte(b'$');
        self.raw_len(bytes.len());
        self.r.put(b"\r\n");
        self.r.put(bytes);
        self.r.put(b"\r\n");
    }

    /// A bulk string of at most one reply block: how a row that may stream
    /// writes a text whole (ADR-0249 D1).
    #[inline]
    pub fn inline_bulk(&mut self, text: InlineText<'_>) {
        self.bulk(text.0);
    }

    /// Bulk string of unknown length (ADR-0039 D1's wire half, built at
    /// M3-S11 per ADR-0041 D10): reserve the common length-header width,
    /// let `build` append the payload once, back-patch the digits, and
    /// close the gap with one overlapping `copy_within` of the payload.
    /// The move is O(payload) — ~tens of ns at the 1 KiB gate shape;
    /// rejected alternatives (scratch-buffer double write; deferred-length
    /// iovec chains) are recorded in the ADR.
    ///
    /// The header patch is **total** (ADR-0099, review 2026-08-30 C9): a
    /// serialized reply is not bounded by the 16 MiB−1 document cap
    /// (multi-path `JSON.GET`, formatting separators, `\u00xx` escape
    /// amplification), so a payload needing more than the reserved
    /// 8 digits takes a cold path that widens the header in place. The
    /// previous `debug_assert!` on the payload size documented the bound
    /// while release builds wrapped `MAX_DIGITS - text.len()` and
    /// panicked inside `copy_within` — a client-drivable quantity is not
    /// an internal invariant.
    pub fn bulk_patched(&mut self, build: impl FnOnce(&mut Vec<u8>)) {
        let Ok(()) = self.try_bulk_patched(|out| {
            build(out);
            Ok::<(), core::convert::Infallible>(())
        });
    }

    /// [`RespWriter::bulk_patched`] with a fallible builder (ADR-0099 D2):
    /// when `build` errors — a reply-byte budget refusing mid-serialization
    /// — the buffer is truncated back to the frame start, so no partial
    /// frame can escape and the caller answers an error reply instead.
    pub fn try_bulk_patched<E>(
        &mut self,
        build: impl FnOnce(&mut Vec<u8>) -> Result<(), E>,
    ) -> Result<(), E> {
        let frame_at = self.r.bytes.len();
        self.r.put_byte(b'$');
        let digits_at = self.r.bytes.len();
        self.r.put(b"00000000\r\n");
        let payload_at = digits_at + PATCHED_DIGITS + 2;
        let built = build(&mut self.r.bytes);
        if built.is_err() {
            self.r.bytes.truncate(frame_at);
        }
        self.r.conform();
        built?;
        let len = self.r.bytes.len() - payload_at;
        let mut buf = [0u8; 20];
        let text = utoa(len as u64, false, &mut buf);
        if text.len() <= PATCHED_DIGITS {
            let gap = PATCHED_DIGITS - text.len();
            self.r.bytes[digits_at..digits_at + text.len()].copy_from_slice(text);
            self.r.bytes[digits_at + text.len()..digits_at + text.len() + 2]
                .copy_from_slice(b"\r\n");
            if gap > 0 {
                self.r.bytes.copy_within(payload_at.., payload_at - gap);
                self.r.bytes.truncate(self.r.bytes.len() - gap);
            }
        } else {
            self.r.room(text.len().saturating_sub(PATCHED_DIGITS));
            widen_patched_header(&mut self.r.bytes, digits_at, payload_at, text);
        }
        self.r.put(b"\r\n");
        Ok(())
    }

    /// Null: `$-1\r\n` (RESP2) / `_\r\n` (RESP3).
    pub fn null(&mut self) {
        match self.proto {
            Protocol::Resp2 => self.r.put(b"$-1\r\n"),
            Protocol::Resp3 => self.r.put(b"_\r\n"),
        }
    }

    /// Null array reply (e.g. timed-out blocking ops): `*-1\r\n` / `_\r\n`.
    pub fn null_array(&mut self) {
        match self.proto {
            Protocol::Resp2 => self.r.put(b"*-1\r\n"),
            Protocol::Resp3 => self.r.put(b"_\r\n"),
        }
    }

    /// `*N\r\n` — N replies follow.
    pub fn array_header(&mut self, n: usize) {
        self.r.put_byte(b'*');
        self.raw_len(n);
        self.r.put(b"\r\n");
    }

    /// Push frame of N elements: `>N\r\n` (RESP3) or a flat array (RESP2) —
    /// pub/sub confirmations and message delivery (M1-S10).
    pub fn push_header(&mut self, n: usize) {
        match self.proto {
            Protocol::Resp2 => self.array_header(n),
            Protocol::Resp3 => {
                self.r.put_byte(b'>');
                self.raw_len(n);
                self.r.put(b"\r\n");
            }
        }
    }

    /// Map of N pairs: `%N\r\n` (RESP3) or a flattened `*2N\r\n` (RESP2) —
    /// 2N key/value replies follow either way.
    pub fn map_header(&mut self, pairs: usize) {
        match self.proto {
            Protocol::Resp2 => self.array_header(pairs * 2),
            Protocol::Resp3 => {
                self.r.put_byte(b'%');
                self.raw_len(pairs);
                self.r.put(b"\r\n");
            }
        }
    }

    /// Boolean: `#t/#f` (RESP3) or `:1/:0` (RESP2).
    pub fn bool(&mut self, value: bool) {
        match self.proto {
            Protocol::Resp2 => self.int(i64::from(value)),
            Protocol::Resp3 => {
                self.r.put(if value { b"#t\r\n" } else { b"#f\r\n" });
            }
        }
    }

    /// Double: `,3.14\r\n` (RESP3) or a bulk string (RESP2).
    pub fn double(&mut self, value: f64) {
        let mut buf = FmtBuf::default();
        let text = buf.format(format_args!("{value}"));
        match self.proto {
            Protocol::Resp2 => self.bulk(text.as_bytes()),
            Protocol::Resp3 => {
                self.r.put_byte(b',');
                self.r.put(text.as_bytes());
                self.r.put(b"\r\n");
            }
        }
    }

    /// Verbatim string `=len\r\nxxx:<text>\r\n` (RESP3) or plain bulk
    /// (RESP2). `kind` is the 3-byte format tag (`txt`, `mkd`).
    pub fn verbatim(&mut self, kind: &[u8; 3], text: &[u8]) {
        match self.proto {
            Protocol::Resp2 => self.bulk(text),
            Protocol::Resp3 => {
                self.r.put_byte(b'=');
                self.raw_len(text.len() + 4);
                self.r.put(b"\r\n");
                self.r.put(kind);
                self.r.put_byte(b':');
                self.r.put(text);
                self.r.put(b"\r\n");
            }
        }
    }

    /// Big number `(N\r\n` (RESP3) or bulk (RESP2) — INCR overflow surface.
    pub fn big_number(&mut self, digits: &str) {
        debug_assert!(digits.bytes().all(|b| b.is_ascii_digit() || b == b'-'));
        match self.proto {
            Protocol::Resp2 => self.bulk(digits.as_bytes()),
            Protocol::Resp3 => {
                self.r.put_byte(b'(');
                self.r.put(digits.as_bytes());
                self.r.put(b"\r\n");
            }
        }
    }

    /// Writes one line-framed reply: `tag`, the body, `\r\n`. The body is
    /// sanitized so it cannot open a second frame (see [`RespWriter::error`]).
    ///
    /// Clean text — every engine constant, and so the whole hot reply path
    /// (`+OK`, `+PONG`) — takes the straight-line branch: one scan, then the
    /// same three appends the writer did before sanitization existed. Text
    /// that really carries CR/LF goes to a cold, out-of-line path.
    #[inline]
    fn push_line(&mut self, tag: u8, text: &[u8]) {
        if contains_line_break(text) {
            self.push_line_sanitized(tag, text);
            return;
        }
        self.r.put_byte(tag);
        self.r.put(text);
        self.r.put(b"\r\n");
    }

    /// The CR/LF-carrying half of [`RespWriter::push_line`]: trim a
    /// leading/trailing run, map what is left to spaces. Out of line — no
    /// engine-controlled reply reaches it, only client bytes do.
    #[cold]
    #[inline(never)]
    fn push_line_sanitized(&mut self, tag: u8, text: &[u8]) {
        let start = text.iter().position(|b| *b != b'\r' && *b != b'\n').unwrap_or(text.len());
        let end = text.iter().rposition(|b| *b != b'\r' && *b != b'\n').map_or(start, |i| i + 1);
        self.r.put_byte(tag);
        let at = self.r.bytes.len();
        self.r.put(&text[start..end]);
        for byte in &mut self.r.bytes[at..] {
            if *byte == b'\r' || *byte == b'\n' {
                *byte = b' ';
            }
        }
        // Postcondition: the terminator below is the only CRLF in this
        // reply — the property the whole connection's framing rests on.
        debug_assert!(!self.r.bytes[at..].iter().any(|b| *b == b'\r' || *b == b'\n'));
        self.r.put(b"\r\n");
    }

    /// Integer → ASCII via a stack buffer (no allocation, no `format!`).
    fn raw_int(&mut self, value: i64) {
        let mut buf = [0u8; 20];
        let text = itoa(value, &mut buf);
        self.r.put(text);
    }

    /// A length or element count → ASCII. Formatted unsigned: `usize`
    /// widens to `u64` losslessly, so no reply header is ever narrowed.
    fn raw_len(&mut self, len: usize) {
        let mut buf = [0u8; 20];
        let text = utoa(len as u64, false, &mut buf);
        self.r.put(text);
    }
}

/// Reserved length-header width of a patched bulk: 8 digits cover every
/// payload under 100 MB — all of them but the near-boundary amplified
/// replies that take [`widen_patched_header`].
pub(crate) const PATCHED_DIGITS: usize = 8;

/// The ≥ 100 MB half of the total header patch (ADR-0099 D1): extend by
/// the extra digit count, shift the payload right once, write the digits
/// and CRLF over the old reserve. O(payload), on a frame that is ≥ 100 MB
/// by construction — out of line so the fast path stays the D10 bytes.
#[cold]
#[inline(never)]
fn widen_patched_header(out: &mut Vec<u8>, digits_at: usize, payload_at: usize, text: &[u8]) {
    let extra = text.len() - PATCHED_DIGITS;
    let old_len = out.len();
    out.resize(old_len + extra, 0);
    out.copy_within(payload_at..old_len, payload_at + extra);
    out[digits_at..digits_at + text.len()].copy_from_slice(text);
    out[digits_at + text.len()..digits_at + text.len() + 2].copy_from_slice(b"\r\n");
}

/// Whether `text` holds a CR or an LF — the only bytes that can end a
/// line-framed reply early.
///
/// SWAR, eight bytes per step: the fast path of every `+`/`-` reply runs
/// this, and a short-circuiting `iter().any()` costs a cycle per byte
/// (measured: +12.6 ns on a 44-byte error line, +580 % on the write bench).
#[inline(always)]
fn contains_line_break(text: &[u8]) -> bool {
    const ONES: u64 = 0x0101_0101_0101_0101;
    const HIGH: u64 = 0x8080_8080_8080_8080;
    /// Non-zero iff `word` contains a zero byte (Mycroft's bit trick).
    #[inline(always)]
    fn has_zero_byte(word: u64) -> u64 {
        word.wrapping_sub(ONES) & !word & HIGH
    }
    if text.len() < 8 {
        return text.iter().any(|b| *b == b'\r' || *b == b'\n');
    }
    let mut chunks = text.chunks_exact(8);
    for chunk in &mut chunks {
        let word = u64::from_le_bytes(chunk.try_into().expect("chunks_exact(8) yields 8 bytes"));
        let cr = has_zero_byte(word ^ (ONES * u64::from(b'\r')));
        let lf = has_zero_byte(word ^ (ONES * u64::from(b'\n')));
        if cr | lf != 0 {
            return true;
        }
    }
    chunks.remainder().iter().any(|b| *b == b'\r' || *b == b'\n')
}

/// Minimal signed-integer formatter into a caller stack buffer.
fn itoa(value: i64, buf: &mut [u8; 20]) -> &[u8] {
    // Two's-complement-safe magnitude (handles i64::MIN).
    utoa(value.unsigned_abs(), value < 0, buf)
}

/// Decimal digits of `magnitude`, signed by `negative`: 20 bytes hold the
/// 20 digits of `u64::MAX`, or a sign and the 19 digits of `i64::MIN`.
fn utoa(mut magnitude: u64, negative: bool, buf: &mut [u8; 20]) -> &[u8] {
    debug_assert!(!negative || magnitude <= i64::MIN.unsigned_abs(), "a sign needs a byte");
    let mut at = buf.len();
    loop {
        at -= 1;
        buf[at] = b'0' + (magnitude % 10) as u8;
        magnitude /= 10;
        if magnitude == 0 {
            break;
        }
    }
    if negative {
        at -= 1;
        buf[at] = b'-';
    }
    &buf[at..]
}

/// The longest `Display` an `f64` produces, in bytes. Rust's `{}` prints
/// the shortest round-trip digits (≤ 17) positioned without an exponent,
/// so the extremes are a 309-digit integer (`f64::MAX`) and `0.` followed
/// by 307 zeros and 17 digits (a negative near `f64::MIN_POSITIVE`:
/// `-1.1125369292536007e-308` is 327 bytes); `inf`/`NaN` are short. The
/// bound is enumerated by `f64_display_never_exceeds_fmtbuf` over every
/// binary exponent and its neighbours. A buffer below this bound kills the
/// cell: a RESP3 `JSON.NUMINCRBY` reply of `1e300` is 301 digits, so a
/// release `expect` that the display fits would be a claim about the
/// caller that client-supplied numbers falsify.
pub(crate) const F64_DISPLAY_MAX: usize = 336;

/// `fmt::Write` sink for double formatting: a stack buffer sized to the
/// worst case above, so `format` is total for every `f64`.
struct FmtBuf {
    buf: [u8; F64_DISPLAY_MAX],
    len: usize,
}

impl Default for FmtBuf {
    fn default() -> FmtBuf {
        FmtBuf { buf: [0; F64_DISPLAY_MAX], len: 0 }
    }
}

impl FmtBuf {
    fn format(&mut self, args: core::fmt::Arguments<'_>) -> &str {
        use core::fmt::Write;
        self.len = 0;
        // Total by construction: `F64_DISPLAY_MAX` covers every `f64`'s
        // `Display` (the sweep test is the proof) — an `Err` here would
        // be a change to `impl Display for f64`, not an input.
        self.write_fmt(args).expect("f64 display fits F64_DISPLAY_MAX bytes");
        core::str::from_utf8(&self.buf[..self.len]).expect("Display output is UTF-8")
    }
}

impl core::fmt::Write for FmtBuf {
    fn write_str(&mut self, s: &str) -> core::fmt::Result {
        let bytes = s.as_bytes();
        if self.len + bytes.len() > self.buf.len() {
            return Err(core::fmt::Error);
        }
        self.buf[self.len..self.len + bytes.len()].copy_from_slice(bytes);
        self.len += bytes.len();
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;
    use proptest::test_runner::TestRunner;

    use super::*;

    fn render(proto: Protocol, f: impl FnOnce(&mut RespWriter<'_>)) -> Vec<u8> {
        let mut out = ReplyStream::new(Vec::new());
        let mut writer = RespWriter::new(out.open(), proto);
        f(&mut writer);
        out.into_vec()
    }

    /// The bulk form's length, counted by hand.
    fn bulk_frame(text: &[u8]) -> Vec<u8> {
        [format!("${}\r\n", text.len()).as_bytes(), text, b"\r\n"].concat()
    }

    #[test]
    fn the_longest_inline_text_fills_one_block() {
        let text = vec![b't'; INLINE_TEXT_BYTES_MAX + 1];
        for length in [0, 1, INLINE_TEXT_BYTES_MAX - 1, INLINE_TEXT_BYTES_MAX] {
            let inline = InlineText::of(&text[..length]).expect("at most a block");
            let out = render(Protocol::Resp2, |w| w.inline_bulk(inline));
            assert_eq!(out, bulk_frame(&text[..length]));
        }
        assert_eq!(bulk_frame(&text[1..]).len(), REPLY_BLOCK_BYTES, "the longest fills it");
        assert_eq!(InlineText::of(&text), None, "one byte over it streams");
    }

    proptest! {
        /// A text is inline exactly where its bulk form, as the writer writes
        /// it, is at most one block, and then in the same bytes.
        #[test]
        fn a_text_is_inline_where_its_bulk_fits_a_block(
            length in prop_oneof![0..200usize, 65_400..65_700usize, 0..200_000usize],
            byte: u8,
            resp3: bool,
        ) {
            let text = vec![byte; length];
            let proto = if resp3 { Protocol::Resp3 } else { Protocol::Resp2 };
            let bulk = render(proto, |w| w.bulk(&text));
            let inline = InlineText::of(&text);
            prop_assert_eq!(inline.is_some(), bulk.len() <= REPLY_BLOCK_BYTES);
            if let Some(inline) = inline {
                prop_assert_eq!(render(proto, |w| w.inline_bulk(inline)), bulk);
            }
        }
    }

    /// The bound behind `F64_DISPLAY_MAX`: every binary exponent (both
    /// signs, plus the neighbouring representable values) and the named
    /// extremes. A future `impl Display for f64` that prints longer
    /// trips this before it trips `FmtBuf::format`'s expect.
    #[test]
    fn f64_display_never_exceeds_fmtbuf() {
        let mut longest = (0usize, 0.0f64);
        let mut consider = |v: f64| {
            let len = format!("{v}").len();
            if len > longest.0 {
                longest = (len, v);
            }
        };
        for exp in -1074i32..=1023 {
            // Exact powers of two by bit pattern (`powi` underflows the
            // deep subnormals to zero).
            let bits = if exp < -1022 { 1u64 << (exp + 1074) } else { ((exp + 1023) as u64) << 52 };
            let v = f64::from_bits(bits);
            for w in [v, f64::from_bits(bits + 1), f64::from_bits(bits - 1)] {
                consider(w);
                consider(-w);
            }
        }
        for v in [
            f64::MAX,
            f64::MIN,
            f64::MIN_POSITIVE,
            -f64::MIN_POSITIVE,
            5e-324,
            -5e-324,
            0.0,
            -0.0,
            f64::NAN,
            f64::INFINITY,
            f64::NEG_INFINITY,
        ] {
            consider(v);
        }
        assert!(
            longest.0 <= F64_DISPLAY_MAX,
            "f64 Display reaches {} bytes for {:e}; F64_DISPLAY_MAX is {}",
            longest.0,
            longest.1,
            F64_DISPLAY_MAX
        );
        // The bound is tight to within the margin: the sweep finds the
        // 327-byte extreme the constant was derived from.
        assert_eq!(longest.0, 327, "the extreme moved: {:e}", longest.1);
    }

    /// Batch 12 of the 2026-08-30 review: before the fix this panicked
    /// (`f64 display fits 40 bytes`) — a `JSON.NUMINCRBY` on a RESP3
    /// connection with `1e300` in the document killed the cell.
    #[test]
    fn double_is_total_at_the_extremes() {
        let plain_1e300 = format!("{}", 1e300);
        assert_eq!(plain_1e300.len(), 301);
        assert_eq!(
            render(Protocol::Resp3, |w| w.double(1e300)),
            format!(",{plain_1e300}\r\n").as_bytes()
        );
        assert_eq!(
            render(Protocol::Resp2, |w| w.double(1e300)),
            format!("$301\r\n{plain_1e300}\r\n").as_bytes()
        );
        for v in [f64::MAX, f64::MIN, 5e-324, -f64::MIN_POSITIVE, f64::INFINITY, f64::NAN] {
            let text = format!("{v}");
            assert_eq!(render(Protocol::Resp3, |w| w.double(v)), format!(",{text}\r\n").as_bytes());
        }
        // The ordinary values keep their bytes.
        assert_eq!(render(Protocol::Resp3, |w| w.double(1.75)), b",1.75\r\n");
        assert_eq!(render(Protocol::Resp2, |w| w.double(-2.5)), b"$4\r\n-2.5\r\n");
    }

    #[test]
    fn resp2_surface_is_byte_exact() {
        assert_eq!(render(Protocol::Resp2, |w| w.simple("OK")), b"+OK\r\n");
        assert_eq!(render(Protocol::Resp2, |w| w.error("ERR boom")), b"-ERR boom\r\n");
        assert_eq!(render(Protocol::Resp2, |w| w.int(-42)), b":-42\r\n");
        assert_eq!(render(Protocol::Resp2, |w| w.int(i64::MIN)), b":-9223372036854775808\r\n");
        assert_eq!(render(Protocol::Resp2, |w| w.bulk(b"hi")), b"$2\r\nhi\r\n");
        assert_eq!(render(Protocol::Resp2, |w| w.bulk(b"")), b"$0\r\n\r\n");
        assert_eq!(render(Protocol::Resp2, |w| w.null()), b"$-1\r\n");
        assert_eq!(render(Protocol::Resp2, |w| w.null_array()), b"*-1\r\n");
        assert_eq!(render(Protocol::Resp2, |w| w.array_header(3)), b"*3\r\n");
        assert_eq!(render(Protocol::Resp2, |w| w.map_header(2)), b"*4\r\n");
        assert_eq!(render(Protocol::Resp2, |w| w.bool(true)), b":1\r\n");
        assert_eq!(render(Protocol::Resp2, |w| w.double(2.5)), b"$3\r\n2.5\r\n");
        assert_eq!(render(Protocol::Resp2, |w| w.verbatim(b"txt", b"hi")), b"$2\r\nhi\r\n");
    }

    #[test]
    fn resp3_surface_is_byte_exact() {
        assert_eq!(render(Protocol::Resp3, |w| w.null()), b"_\r\n");
        assert_eq!(render(Protocol::Resp3, |w| w.null_array()), b"_\r\n");
        assert_eq!(render(Protocol::Resp3, |w| w.map_header(2)), b"%2\r\n");
        assert_eq!(render(Protocol::Resp3, |w| w.bool(true)), b"#t\r\n");
        assert_eq!(render(Protocol::Resp3, |w| w.bool(false)), b"#f\r\n");
        assert_eq!(render(Protocol::Resp3, |w| w.double(2.5)), b",2.5\r\n");
        assert_eq!(
            render(Protocol::Resp3, |w| w.verbatim(b"txt", b"hello")),
            b"=9\r\ntxt:hello\r\n"
        );
        assert_eq!(render(Protocol::Resp3, |w| w.big_number("123456")), b"(123456\r\n");
    }

    #[test]
    fn bulk_patched_matches_bulk_byte_for_byte() {
        for payload in [&b""[..], b"x", b"hello", &[b'y'; 12_345_678]] {
            let plain = render(Protocol::Resp2, |w| w.bulk(payload));
            let patched = render(Protocol::Resp2, |w| {
                w.bulk_patched(|out| out.extend_from_slice(payload));
            });
            assert_eq!(plain, patched, "len {}", payload.len());
        }
        // Mid-stream: earlier and later replies stay untouched.
        let out = render(Protocol::Resp2, |w| {
            w.int(1);
            w.bulk_patched(|out| out.extend_from_slice(b"abc"));
            w.simple("OK");
        });
        assert_eq!(out, b":1\r\n$3\r\nabc\r\n+OK\r\n");
    }

    /// C6 (review 2026-08-30): a line-framed reply must never gain a frame
    /// boundary from its payload. The pinned bytes are what
    /// **redis-server 8.0.5** answers for the same message text — its
    /// `addReplyErrorFormatInternal` runs `sdstrim(s, "\r\n")` then
    /// `sdsmapchars(s, "\r\n", "  ", 2)`, and both halves are observable
    /// (`EXPIRE k 100 <opt>` puts client bytes at the very end of the
    /// message, `unknown command` puts them in the middle).
    #[test]
    fn error_line_is_sanitized_like_the_redis_oracle() {
        // Interior CR/LF -> one space each (oracle: `EXPIRE k 100 B\r\nAD`).
        assert_eq!(
            render(Protocol::Resp2, |w| w.error("ERR Unsupported option B\r\nAD")),
            b"-ERR Unsupported option B  AD\r\n"
        );
        // Trailing run trimmed, not mapped (oracle: `... BAD\r\n` -> `BAD`).
        assert_eq!(
            render(Protocol::Resp2, |w| w.error("ERR Unsupported option BAD\r\n")),
            b"-ERR Unsupported option BAD\r\n"
        );
        assert_eq!(
            render(Protocol::Resp2, |w| w.error("ERR Unsupported option BAD\n")),
            b"-ERR Unsupported option BAD\r\n"
        );
        // An all-CR/LF tail leaves the message empty behind it.
        assert_eq!(
            render(Protocol::Resp2, |w| w.error("ERR Unsupported option \r\n")),
            b"-ERR Unsupported option \r\n"
        );
        // Lone CR and lone LF map too — RESP framing accepts a bare LF.
        assert_eq!(render(Protocol::Resp2, |w| w.error("ERR a\nb")), b"-ERR a b\r\n");
        assert_eq!(render(Protocol::Resp2, |w| w.error("ERR a\rb")), b"-ERR a b\r\n");
        // Simple strings are line-framed too, and get the same treatment.
        assert_eq!(render(Protocol::Resp2, |w| w.simple("O\r\nK")), b"+O  K\r\n");
        // Clean text is byte-identical to before the sanitizer existed.
        assert_eq!(render(Protocol::Resp2, |w| w.error("ERR boom")), b"-ERR boom\r\n");
        assert_eq!(render(Protocol::Resp2, |w| w.simple("OK")), b"+OK\r\n");
    }

    /// The attacker's half of C6: the reply forgery is a *framing* claim, so
    /// assert framing, not the text. Every byte, at every position of a
    /// short body, through both line-framed writers: exactly one CRLF, at
    /// the end.
    #[test]
    fn no_byte_in_a_line_reply_can_open_a_second_frame() {
        for byte in 0u8..=255 {
            for position in 0..3usize {
                let mut body = *b"abc";
                body[position] = byte;
                // Only valid UTF-8 can reach the `&str` writers; the raw
                // form takes the rest (`error_bytes`, the argv path).
                let cases: [Vec<u8>; 2] = [body.to_vec(), {
                    let mut v = b"ERR ".to_vec();
                    v.extend_from_slice(&body);
                    v.extend_from_slice(b" tail");
                    v
                }];
                for case in cases {
                    let out = render(Protocol::Resp2, |w| w.error_bytes(&case));
                    assert!(out.ends_with(b"\r\n"), "byte {byte:#04x} pos {position}: {out:?}");
                    let body = &out[1..out.len() - 2];
                    assert!(
                        !body.contains(&b'\r') && !body.contains(&b'\n'),
                        "byte {byte:#04x} pos {position} left a frame boundary: {out:?}"
                    );
                    if let Ok(text) = std::str::from_utf8(&case) {
                        assert_eq!(render(Protocol::Resp2, |w| w.error(text)), out);
                        let simple = render(Protocol::Resp2, |w| w.simple(text));
                        assert_eq!(&simple[1..], &out[1..], "simple/error must agree");
                    }
                }
            }
        }
    }

    /// C9 (review 2026-08-30, F-L12-03/F-L15-01): the length header must
    /// be correct for ANY payload the builder produces. The old code
    /// reserved 8 digits sized to the 16 MiB−1 *document* cap, but a
    /// serialized reply is not bounded by the document cap (multi-path
    /// `JSON.GET`, `INDENT`/`NEWLINE` repetition, `\u00xx` escape
    /// amplification: 6 × 16 MiB−1 ≈ 100.66 MB already crosses it), and
    /// `MAX_DIGITS - text.len()` underflowed at len ≥ 100,000,000 —
    /// `debug_assert` in this profile, wrapped `copy_within` panic and a
    /// whole-node `exit(101)` in release.
    #[test]
    fn bulk_patched_widens_the_header_past_the_reserve() {
        // One past the 8-digit reserve: 100,000,000 bytes → 9 digits.
        let payload_len = 100_000_000usize;
        let out = render(Protocol::Resp2, |w| {
            w.bulk_patched(|out| {
                let at = out.len();
                out.resize(at + payload_len, b'x');
            });
        });
        let header = b"$100000000\r\n";
        assert_eq!(&out[..header.len()], header);
        assert_eq!(out.len(), header.len() + payload_len + 2);
        assert!(out.ends_with(b"\r\n"));
        assert!(out[header.len()..header.len() + payload_len].iter().all(|b| *b == b'x'));
        // Mid-stream: an earlier reply is untouched and the next reply
        // lands after the widened frame.
        let out = render(Protocol::Resp2, |w| {
            w.int(7);
            w.bulk_patched(|out| {
                let at = out.len();
                out.resize(at + payload_len, b'y');
            });
            w.simple("OK");
        });
        assert_eq!(&out[..4], b":7\r\n");
        assert_eq!(&out[4..4 + header.len()], header);
        assert_eq!(&out[out.len() - 5..], b"+OK\r\n");
    }

    /// ADR-0099 D2: a failing builder must leave the buffer exactly as it
    /// was before the frame opened — earlier replies intact, no partial
    /// `$`-header — so the caller's error reply lands where the bulk
    /// would have.
    #[test]
    fn try_bulk_patched_rolls_back_the_whole_frame_on_error() {
        let out = render(Protocol::Resp2, |w| {
            w.int(1);
            let result = w.try_bulk_patched(|out| {
                out.extend_from_slice(b"partial payload the budget refused");
                Err::<(), &str>("too large")
            });
            assert_eq!(result, Err("too large"));
            w.error("ERR reply too large");
        });
        assert_eq!(out, b":1\r\n-ERR reply too large\r\n");
        // The Ok arm is byte-identical to the infallible method.
        let out = render(Protocol::Resp2, |w| {
            w.try_bulk_patched(|out| {
                out.extend_from_slice(b"abc");
                Ok::<(), &str>(())
            })
            .expect("infallible builder");
        });
        assert_eq!(out, b"$3\r\nabc\r\n");
    }

    /// ADR-0099 A1: a mark taken after an earlier pipelined reply rolls a
    /// whole multi-frame reply back — array header, patched bulk and all —
    /// and keeps the earlier reply byte-exact; `buffered_bytes` counts the
    /// whole buffer, earlier replies included.
    #[test]
    fn rollback_to_a_mid_buffer_mark_keeps_the_earlier_reply() {
        let out = render(Protocol::Resp2, |w| {
            w.simple("OK");
            assert_eq!(w.buffered_bytes(), 5);
            let mark = w.mark();
            w.array_header(2);
            w.bulk_patched(|out| out.extend_from_slice(b"[1,2]"));
            w.int(3);
            assert_eq!(w.buffered_bytes(), 5 + 4 + 11 + 4);
            w.rollback(&mark);
            assert_eq!(w.buffered_bytes(), 5);
            w.error("ERR reply too large");
        });
        assert_eq!(out, b"+OK\r\n-ERR reply too large\r\n");
        // Rolling back to a mark taken at the end removes nothing.
        let out = render(Protocol::Resp3, |w| {
            w.null();
            let mark = w.mark();
            w.rollback(&mark);
        });
        assert_eq!(out, b"_\r\n");
    }

    /// The rollback covers a patched bulk whose header was patched in
    /// place (the gap closed) and one whose header was widened past the
    /// reserve (≥ 10⁸ bytes, the cold path).
    #[test]
    fn rollback_removes_a_patched_and_a_widened_bulk() {
        for payload_len in [3usize, 100_000_000] {
            let out = render(Protocol::Resp2, |w| {
                w.int(9);
                let mark = w.mark();
                w.bulk_patched(|out| {
                    let at = out.len();
                    out.resize(at + payload_len, b'z');
                });
                assert!(w.buffered_bytes() > 4 + payload_len, "the frame was written");
                w.rollback(&mark);
            });
            assert_eq!(out, b":9\r\n", "payload {payload_len}");
        }
    }

    #[test]
    fn reply_frame_limits_match_the_writer() {
        use crate::limits::{DOUBLE_REPLY_BYTES_MAX, PATCHED_HEADER_SLACK_BYTES};
        let shrunk = render(Protocol::Resp2, |w| w.bulk_patched(|out| out.push(b'x')));
        let reserved = 1 + PATCHED_DIGITS + 2 + 1 + 2;
        assert_eq!(reserved - shrunk.len(), PATCHED_HEADER_SLACK_BYTES);
        let widest = -1.1125369292536007e-308_f64;
        for proto in [Protocol::Resp2, Protocol::Resp3] {
            let frame = render(proto, |w| w.double(widest));
            assert!(frame.len() <= DOUBLE_REPLY_BYTES_MAX, "{proto:?}: {}", frame.len());
        }
        assert_eq!(format!("{widest}").len(), 327, "the longest display the sweep found");
        assert_eq!(render(Protocol::Resp2, |w| w.double(widest)).len(), 1 + 3 + 2 + 327 + 2);
    }

    /// SWAR kernel against a scalar oracle, every length across the
    /// eight-byte step and every position — the word path is invisible to
    /// the byte-sweep test above, which only builds short bodies.
    #[test]
    fn contains_line_break_matches_the_scalar_oracle() {
        fn scalar(text: &[u8]) -> bool {
            text.iter().any(|b| *b == b'\r' || *b == b'\n')
        }
        for len in 0..=24usize {
            let clean = vec![b'x'; len];
            assert!(!contains_line_break(&clean), "len {len}");
            for position in 0..len {
                for byte in [b'\r', b'\n', b'\t', 0x00, 0x0c, 0x8d, 0xff] {
                    let mut body = clean.clone();
                    body[position] = byte;
                    assert_eq!(
                        contains_line_break(&body),
                        scalar(&body),
                        "len {len} position {position} byte {byte:#04x}"
                    );
                }
            }
        }
    }

    /// Length-prefixed replies are *not* sanitized — CR/LF in a bulk body is
    /// legal wire content and truncating it would corrupt values. This is
    /// the negative half of the C6 contract (assert the space you forbid).
    #[test]
    fn length_prefixed_replies_still_carry_crlf_verbatim() {
        assert_eq!(render(Protocol::Resp2, |w| w.bulk(b"a\r\nb")), b"$4\r\na\r\nb\r\n");
        assert_eq!(
            render(Protocol::Resp3, |w| w.verbatim(b"txt", b"a\r\nb")),
            b"=8\r\ntxt:a\r\nb\r\n"
        );
    }

    #[test]
    fn itoa_edge_values() {
        let mut buf = [0u8; 20];
        assert_eq!(itoa(0, &mut buf), b"0");
        assert_eq!(itoa(7, &mut buf), b"7");
        assert_eq!(itoa(-1, &mut buf), b"-1");
        assert_eq!(itoa(i64::MAX, &mut buf), b"9223372036854775807");
        assert_eq!(itoa(i64::MIN, &mut buf), b"-9223372036854775808");
        // Lengths format unsigned: the widest one fills the buffer exactly.
        assert_eq!(utoa(0, false, &mut buf), b"0");
        assert_eq!(utoa(i64::MAX as u64 + 1, false, &mut buf), b"9223372036854775808");
        assert_eq!(utoa(u64::MAX, false, &mut buf), b"18446744073709551615");
    }

    std::thread_local! {
        /// The bytes this thread's reply buffers moved as they grew: the
        /// block list's own count, exact.
        static MOVED: core::cell::Cell<u64> = const { core::cell::Cell::new(0) };
    }

    /// A buffer of `length_bytes` grows, so its bytes move.
    pub(super) fn note_moved(length_bytes: usize) {
        MOVED.with(|moved| moved.set(moved.get() + length_bytes as u64));
    }

    fn moved() -> u64 {
        MOVED.with(core::cell::Cell::get)
    }

    /// The send buffer a turn copies the front block into, at its default size.
    const SEND_BYTES: usize = 4096;

    /// One send of the front block's first bytes, their count.
    fn send(blocks: &mut ReplyBlocks) -> u64 {
        let n = blocks.unsent().len().min(SEND_BYTES);
        blocks.sent(n);
        n as u64
    }

    /// A pipeline answered whole before its first send: a byte moves only as its block grows, so
    /// at most twice, and none at a send. One buffer grown a chunk at a time and cut back at each
    /// send moves each 648 times.
    #[test]
    fn a_pipeline_moves_a_byte_at_most_twice() {
        let (mut blocks, begin) = (ReplyBlocks::new(), moved());
        for _ in 0..1_000_000 {
            RespWriter::new(blocks.open(), Protocol::Resp2).simple("OK");
        }
        let (moved_whole, mut sent) = (moved() - begin, 0);
        while !blocks.is_empty() {
            sent += send(&mut blocks);
        }
        assert_eq!(sent, 5_000_000);
        let moved = moved() - begin;
        assert!(moved_whole > 0, "VACUOUS: no block grew");
        assert!(moved <= 2 * sent, "moved past twice: {moved} of {sent}");
        assert_eq!(moved, moved_whole, "a send moved a byte");
    }

    /// A paced pipeline, replies of 1 B to a chunk: a backlog stays under two chunks while each
    /// turn sends a buffer. A byte moves at most twice, whatever the replies' length.
    #[test]
    fn a_paced_pipeline_moves_a_byte_at_most_twice() {
        let chunk = REPLY_BLOCK_BYTES;
        for length in [1, 5, 64, 1_000, 4_096, 16_384, 61_440, chunk - 1, chunk] {
            let reply = OwnedReply::received(vec![b'x'; length], ReplyOutcome::Success);
            let reply = reply.expect("a reply has bytes");
            let (mut blocks, begin, mut sent) = (ReplyBlocks::new(), moved(), 0);
            while sent < 4 << 20 {
                while blocks.len() < 2 * chunk {
                    blocks.emit(&reply);
                }
                sent += send(&mut blocks);
            }
            let (moved, written) = (moved() - begin, sent + blocks.len() as u64);
            // A reply of a whole chunk is its block, written once.
            assert_eq!(moved > 0, length < chunk, "VACUOUS: no block grew at {length} B");
            assert!(moved <= 2 * written, "moved past twice at {length} B: {moved} of {written}");
        }
    }

    /// A reply rendered apart holds no more than its receiver: at most a chunk for one of at most
    /// a chunk, whole chunks past it, whatever the frames it was written by, a builder that grew
    /// the bare buffer by the allocator's rule among them.
    #[test]
    fn an_owned_reply_holds_no_more_than_its_receivers() {
        let chunk = REPLY_BLOCK_BYTES;
        let lengths = [1, 3_000, chunk / 2 + 9, chunk - 100, chunk, chunk + 1, 3 * chunk + 7];
        for (length, pooled) in lengths.into_iter().flat_map(|l| [(l, 0), (l, 3_000)]) {
            let mut writes: Vec<OpenReply> =
                (0..3).map(|_| OpenReply::new(Vec::with_capacity(pooled))).collect();
            RespWriter::new(writes[0].reply(), Protocol::Resp2).encoded(&vec![b'x'; length]);
            for _ in 0..length {
                RespWriter::new(writes[1].reply(), Protocol::Resp2).encoded(b"x");
            }
            RespWriter::new(writes[2].reply(), Protocol::Resp2).bulk_patched(|out| {
                (0..length.div_ceil(700)).for_each(|_| out.extend_from_slice(&[b'x'; 700]));
            });
            for reply in writes {
                let (length, capacity) = (reply.bytes().len(), reply.finish().capacity());
                if length <= chunk {
                    assert!(capacity <= chunk, "{length} B hold {capacity}");
                } else {
                    assert_eq!(capacity % chunk, 0, "{length} B hold {capacity}");
                }
            }
        }
    }

    #[derive(Clone, Debug)]
    enum BlockStep {
        Reply(usize),
        RolledBack(usize),
        Emit(usize),
        /// A message a publish delivers.
        Push(usize),
        /// A send of this many thousandths of the front block's unsent bytes.
        Send(usize),
        FreeEmpty,
    }

    fn block_step() -> impl Strategy<Value = BlockStep> {
        let length = || prop_oneof![6 => 1usize..600, 3 => 20_000usize..=REPLY_BLOCK_BYTES];
        prop_oneof![
            8 => length().prop_map(BlockStep::Reply),
            2 => length().prop_map(BlockStep::RolledBack),
            4 => length().prop_map(BlockStep::Emit),
            6 => length().prop_map(BlockStep::Push),
            14 => prop_oneof![2 => 0usize..=1000, 1 => Just(0), 4 => Just(1000)]
                .prop_map(BlockStep::Send),
            1 => Just(BlockStep::FreeEmpty),
        ]
    }

    /// Bytes no other reply of the run holds at their place, so a read from a wrong offset shows.
    fn body(next: &mut u64, length_bytes: usize) -> Vec<u8> {
        let bytes: Vec<u8> = (*next..).take(length_bytes).map(|at| (at % 251) as u8).collect();
        *next += length_bytes as u64;
        bytes
    }

    /// Whose bytes each block holds, read from the blocks and from the whole run's writes, never
    /// from the list's sums: `writes` says of each byte written whether a message's.
    fn walked_columns(blocks: &ReplyBlocks, writes: &[bool]) -> Columns {
        let held: usize = blocks.blocks().map(|(bytes, _)| bytes.len()).sum();
        let mut rest = &writes[writes.len() - held..];
        let mut columns = Columns { whole: 0, mixed: 0, pushes: 0 };
        for (bytes, capacity) in blocks.blocks() {
            let (block, after) = rest.split_at(bytes.len());
            rest = after;
            let replies = block.iter().filter(|&&message| !message).count();
            if replies == block.len() {
                columns.whole += capacity;
            } else {
                columns.mixed += replies;
                columns.pushes += capacity - replies;
            }
        }
        columns
    }

    /// The replies' part of the columns in whole chunks, each term rounded alone.
    fn reply_chunks(columns: Columns) -> usize {
        columns.whole.div_ceil(REPLY_BLOCK_BYTES) + columns.mixed.div_ceil(REPLY_BLOCK_BYTES)
    }

    /// The blocks beside a plain vector cut at every send: the front block's unsent bytes are the
    /// model's first, their count and the walked capacity are the blocks' sums, a reply of at
    /// most a chunk adds at most a chunk to the capacity in whole chunks, and what is held past
    /// the unsent bytes is one block's sent prefix and one block's room. The columns are the walk's
    /// at every step; a reply of at most a chunk adds at most one to the replies', and no message
    /// adds any, nor a send that leaves a byte.
    #[test]
    fn blocks_read_as_their_model() {
        let [sends, closes, mixes] = [0u32; 3].map(core::cell::Cell::new);
        let mut runner = TestRunner::new(ProptestConfig {
            failure_persistence: None,
            ..ProptestConfig::default()
        });
        let run = runner.run(&prop::collection::vec(block_step(), 1..200), |steps| {
            let (mut blocks, mut model) = (ReplyBlocks::new(), Vec::<u8>::new());
            let mut next = 0u64;
            let mut writes = Vec::new();
            for step in steps {
                let chunks = blocks.capacity().div_ceil(REPLY_BLOCK_BYTES);
                let replies = reply_chunks(blocks.columns());
                let raises = usize::from(match step {
                    BlockStep::Reply(_) | BlockStep::RolledBack(_) | BlockStep::Emit(_) => true,
                    BlockStep::Push(_) | BlockStep::Send(_) | BlockStep::FreeEmpty => false,
                });
                match step {
                    BlockStep::Reply(length_bytes) => {
                        let bytes = body(&mut next, length_bytes);
                        let reply = blocks.open();
                        RespWriter::new(reply, Protocol::Resp2).encoded(&bytes);
                        prop_assert_eq!(reply.bytes(), &bytes[..]);
                        model.extend_from_slice(&bytes);
                        writes.resize(writes.len() + length_bytes, false);
                    }
                    BlockStep::Push(length_bytes) => {
                        let bytes = body(&mut next, length_bytes);
                        blocks.push(|out| RespWriter::new(out, Protocol::Resp2).encoded(&bytes));
                        model.extend_from_slice(&bytes);
                        writes.resize(writes.len() + length_bytes, true);
                    }
                    BlockStep::RolledBack(length_bytes) => {
                        let reply = blocks.open();
                        RespWriter::new(reply, Protocol::Resp2)
                            .encoded(&body(&mut next, length_bytes));
                        reply.clear();
                    }
                    BlockStep::Emit(length_bytes) => {
                        let bytes = body(&mut next, length_bytes);
                        model.extend_from_slice(&bytes);
                        writes.resize(writes.len() + length_bytes, false);
                        let reply = OwnedReply::received(bytes, ReplyOutcome::Success);
                        blocks.emit(&reply.expect("a reply has bytes"));
                    }
                    BlockStep::Send(thousandths) => {
                        let n = blocks.unsent().len() * thousandths / 1000;
                        blocks.sent(n);
                        model.drain(..n);
                        sends.set(sends.get() + 1);
                    }
                    BlockStep::FreeEmpty => blocks.free_empty(),
                }
                prop_assert!(model.starts_with(blocks.unsent()));
                prop_assert_eq!(blocks.unsent().is_empty(), model.is_empty());
                prop_assert_eq!(blocks.len(), model.len());
                prop_assert_eq!(blocks.capacity(), blocks.walked_capacity());
                let columns = blocks.columns();
                prop_assert_eq!(columns, walked_columns(&blocks, &writes), "columns-walked");
                // The only block, emptied, is whole again whatever it held: the account frees it
                // where it is in the way.
                let kept = blocks.is_empty() || reply_chunks(columns) <= replies + raises;
                prop_assert!(kept, "a push raised the replies");
                mixes.set(mixes.get() + u32::from(columns.mixed > 0));
                prop_assert!(blocks.capacity().div_ceil(REPLY_BLOCK_BYTES) <= chunks + 1);
                prop_assert!(blocks.capacity() <= 2 * model.len() + 4 * REPLY_BLOCK_BYTES);
                closes.set(closes.get() + u32::from(blocks.closed_length > 0));
            }
            Ok(())
        });
        if let Err(failed) = run {
            panic!("{failed}");
        }
        assert!(closes.get() * 10 > sends.get(), "VACUOUS: few steps held a closed block");
        assert!(mixes.get() * 10 > sends.get(), "VACUOUS: few steps held a mixed block");
    }
}
