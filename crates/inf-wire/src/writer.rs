//! RESP2/RESP3 reply serializer (M0-S11). Writes one reply into a
//! [`ReplyBuf`], a buffer that lives beside its reply's start and outcome —
//! a connection's send buffer or an owner's scratch held by a
//! [`ReplyStream`], or a pool buffer held by an [`OpenReply`] — with no
//! internal allocation; integers format through a stack buffer (no
//! `format!`). The protocol version is chosen per connection at `HELLO` and
//! threaded through [`RespWriter::new`]. A reply carries its outcome beside
//! its bytes (ADR-0190 D1): the writer sets it where it writes an error line
//! at the reply's start, and no reader decides from the bytes.
// ADR-0144 D2/D3: a decoder scope; docs/lint-scopes.tsv names its tier per lint family.
#![cfg_attr(
    not(test),
    deny(clippy::cast_possible_truncation, clippy::cast_sign_loss, clippy::cast_possible_wrap)
)]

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
/// [`ReplyStream::open`] (the next reply at the buffer's end) or
/// [`OpenReply::reply`] (an owned reply at 0), so a reply's start is set only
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
}

/// A buffer of successive replies — a connection's output, an owner's reply
/// scratch — holding the one [`ReplyBuf`] its replies are written through
/// (ADR-0190 A1.1). [`ReplyStream::open`] starts each reply at the buffer's
/// end; the buffer itself is read, sent, appended to and emptied only
/// between replies, while no reply is borrowed, so a reply's start is its
/// own. Every read of it starts past the bytes already sent.
#[derive(Debug)]
pub struct ReplyStream {
    reply: ReplyBuf,
    /// The buffer's prefix already copied to a send, never more than it
    /// holds; [`ReplyStream::consume`] alone decides when the rest moves over it.
    sent: usize,
}

// The buffer's three words, the reply's start, its outcome and the sent
// prefix: a field added to either type grows every connection's output and
// every owner's scratch.
const _: () = assert!(size_of::<ReplyStream>() == 48, "a reply stream is six words");

impl ReplyStream {
    /// A stream over `buf`, which is cleared first.
    pub fn new(mut buf: Vec<u8>) -> ReplyStream {
        buf.clear();
        let reply = ReplyBuf { bytes: buf, start: 0, outcome: ReplyOutcome::Success };
        ReplyStream { reply, sent: 0 }
    }

    /// Opens the next reply at the buffer's end, `Success`, nothing written:
    /// two stores, whatever the previous reply left.
    #[inline]
    pub fn open(&mut self) -> &mut ReplyBuf {
        self.reply.start = self.reply.bytes.len();
        self.reply.outcome = ReplyOutcome::Success;
        &mut self.reply
    }

    /// Every unsent byte, every reply written so far.
    pub fn as_bytes(&self) -> &[u8] {
        &self.reply.bytes[self.sent..]
    }

    /// The unsent bytes.
    pub fn len(&self) -> usize {
        self.reply.bytes.len().saturating_sub(self.sent)
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// The buffer's allocation, a sent prefix it still holds included, for
    /// the connection's memory sum.
    pub fn capacity(&self) -> usize {
        self.reply.bytes.capacity()
    }

    /// The first `n` unsent bytes, sent. The rest moves to the front only
    /// once it is no larger than the sent prefix it moves over, so a stream
    /// moves at most the bytes it sends, whatever a peer pipelines, and holds
    /// under twice its unsent bytes. `n` is at most [`ReplyStream::len`], as
    /// the send path takes it.
    pub fn consume(&mut self, n: usize) {
        debug_assert!(n <= self.len(), "a send takes unsent bytes only");
        let sent = self.sent.saturating_add(n);
        let rest = self.reply.bytes.len().saturating_sub(sent);
        if rest == 0 {
            self.discard();
        } else if rest <= sent || cfg!(inf_canary_reply_compact_every_send) {
            self.reply.bytes.drain(..sent);
            self.sent = 0;
        } else {
            self.sent = sent;
        }
    }

    /// A closed reply's bytes queued to send after every buffered byte.
    pub fn emit(&mut self, reply: &OwnedReply) {
        self.reply.bytes.extend_from_slice(&reply.bytes);
    }

    /// Every buffered byte dropped: a scratch's reset between rounds.
    pub fn discard(&mut self) {
        self.reply.bytes.clear();
        self.sent = 0;
    }

    /// The buffer, every unsent byte kept and no other.
    pub fn into_vec(mut self) -> Vec<u8> {
        self.reply.bytes.drain(..self.sent);
        self.reply.bytes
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
        self.r.bytes.extend_from_slice(bytes);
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
            self.r.bytes.push(b'!');
            self.raw_len(text.len());
            self.r.bytes.extend_from_slice(b"\r\n");
            self.r.bytes.extend_from_slice(text);
            self.r.bytes.extend_from_slice(b"\r\n");
            return;
        }
        self.push_line(b'-', text);
    }

    /// `:N\r\n`.
    pub fn int(&mut self, value: i64) {
        self.r.bytes.push(b':');
        self.raw_int(value);
        self.r.bytes.extend_from_slice(b"\r\n");
    }

    /// `$len\r\n<bytes>\r\n`.
    pub fn bulk(&mut self, bytes: &[u8]) {
        self.r.bytes.push(b'$');
        self.raw_len(bytes.len());
        self.r.bytes.extend_from_slice(b"\r\n");
        self.r.bytes.extend_from_slice(bytes);
        self.r.bytes.extend_from_slice(b"\r\n");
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
        self.r.bytes.push(b'$');
        let digits_at = self.r.bytes.len();
        self.r.bytes.extend_from_slice(b"00000000\r\n");
        let payload_at = digits_at + PATCHED_DIGITS + 2;
        if let Err(e) = build(&mut self.r.bytes) {
            self.r.bytes.truncate(frame_at);
            return Err(e);
        }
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
            widen_patched_header(&mut self.r.bytes, digits_at, payload_at, text);
        }
        self.r.bytes.extend_from_slice(b"\r\n");
        Ok(())
    }

    /// Null: `$-1\r\n` (RESP2) / `_\r\n` (RESP3).
    pub fn null(&mut self) {
        match self.proto {
            Protocol::Resp2 => self.r.bytes.extend_from_slice(b"$-1\r\n"),
            Protocol::Resp3 => self.r.bytes.extend_from_slice(b"_\r\n"),
        }
    }

    /// Null array reply (e.g. timed-out blocking ops): `*-1\r\n` / `_\r\n`.
    pub fn null_array(&mut self) {
        match self.proto {
            Protocol::Resp2 => self.r.bytes.extend_from_slice(b"*-1\r\n"),
            Protocol::Resp3 => self.r.bytes.extend_from_slice(b"_\r\n"),
        }
    }

    /// `*N\r\n` — N replies follow.
    pub fn array_header(&mut self, n: usize) {
        self.r.bytes.push(b'*');
        self.raw_len(n);
        self.r.bytes.extend_from_slice(b"\r\n");
    }

    /// Push frame of N elements: `>N\r\n` (RESP3) or a flat array (RESP2) —
    /// pub/sub confirmations and message delivery (M1-S10).
    pub fn push_header(&mut self, n: usize) {
        match self.proto {
            Protocol::Resp2 => self.array_header(n),
            Protocol::Resp3 => {
                self.r.bytes.push(b'>');
                self.raw_len(n);
                self.r.bytes.extend_from_slice(b"\r\n");
            }
        }
    }

    /// Map of N pairs: `%N\r\n` (RESP3) or a flattened `*2N\r\n` (RESP2) —
    /// 2N key/value replies follow either way.
    pub fn map_header(&mut self, pairs: usize) {
        match self.proto {
            Protocol::Resp2 => self.array_header(pairs * 2),
            Protocol::Resp3 => {
                self.r.bytes.push(b'%');
                self.raw_len(pairs);
                self.r.bytes.extend_from_slice(b"\r\n");
            }
        }
    }

    /// Boolean: `#t/#f` (RESP3) or `:1/:0` (RESP2).
    pub fn bool(&mut self, value: bool) {
        match self.proto {
            Protocol::Resp2 => self.int(i64::from(value)),
            Protocol::Resp3 => {
                self.r.bytes.extend_from_slice(if value { b"#t\r\n" } else { b"#f\r\n" });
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
                self.r.bytes.push(b',');
                self.r.bytes.extend_from_slice(text.as_bytes());
                self.r.bytes.extend_from_slice(b"\r\n");
            }
        }
    }

    /// Verbatim string `=len\r\nxxx:<text>\r\n` (RESP3) or plain bulk
    /// (RESP2). `kind` is the 3-byte format tag (`txt`, `mkd`).
    pub fn verbatim(&mut self, kind: &[u8; 3], text: &[u8]) {
        match self.proto {
            Protocol::Resp2 => self.bulk(text),
            Protocol::Resp3 => {
                self.r.bytes.push(b'=');
                self.raw_len(text.len() + 4);
                self.r.bytes.extend_from_slice(b"\r\n");
                self.r.bytes.extend_from_slice(kind);
                self.r.bytes.push(b':');
                self.r.bytes.extend_from_slice(text);
                self.r.bytes.extend_from_slice(b"\r\n");
            }
        }
    }

    /// Big number `(N\r\n` (RESP3) or bulk (RESP2) — INCR overflow surface.
    pub fn big_number(&mut self, digits: &str) {
        debug_assert!(digits.bytes().all(|b| b.is_ascii_digit() || b == b'-'));
        match self.proto {
            Protocol::Resp2 => self.bulk(digits.as_bytes()),
            Protocol::Resp3 => {
                self.r.bytes.push(b'(');
                self.r.bytes.extend_from_slice(digits.as_bytes());
                self.r.bytes.extend_from_slice(b"\r\n");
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
        self.r.bytes.push(tag);
        self.r.bytes.extend_from_slice(text);
        self.r.bytes.extend_from_slice(b"\r\n");
    }

    /// The CR/LF-carrying half of [`RespWriter::push_line`]: trim a
    /// leading/trailing run, map what is left to spaces. Out of line — no
    /// engine-controlled reply reaches it, only client bytes do.
    #[cold]
    #[inline(never)]
    fn push_line_sanitized(&mut self, tag: u8, text: &[u8]) {
        let start = text.iter().position(|b| *b != b'\r' && *b != b'\n').unwrap_or(text.len());
        let end = text.iter().rposition(|b| *b != b'\r' && *b != b'\n').map_or(start, |i| i + 1);
        self.r.bytes.push(tag);
        let at = self.r.bytes.len();
        self.r.bytes.extend_from_slice(&text[start..end]);
        for byte in &mut self.r.bytes[at..] {
            if *byte == b'\r' || *byte == b'\n' {
                *byte = b' ';
            }
        }
        // Postcondition: the terminator below is the only CRLF in this
        // reply — the property the whole connection's framing rests on.
        debug_assert!(!self.r.bytes[at..].iter().any(|b| *b == b'\r' || *b == b'\n'));
        self.r.bytes.extend_from_slice(b"\r\n");
    }

    /// Integer → ASCII via a stack buffer (no allocation, no `format!`).
    fn raw_int(&mut self, value: i64) {
        let mut buf = [0u8; 20];
        let text = itoa(value, &mut buf);
        self.r.bytes.extend_from_slice(text);
    }

    /// A length or element count → ASCII. Formatted unsigned: `usize`
    /// widens to `u64` losslessly, so no reply header is ever narrowed.
    fn raw_len(&mut self, len: usize) {
        let mut buf = [0u8; 20];
        let text = utoa(len as u64, false, &mut buf);
        self.r.bytes.extend_from_slice(text);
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

    /// The pool buffer a turn copies out of a stream, at its default size.
    const SEND_BYTES: usize = 4096;

    /// Sends `n` bytes and answers how many bytes that moved: a call that shortens the buffer
    /// moves what is unsent after it, one that does not moves none. The buffer's own length says
    /// which, not the stream's count of what it sent.
    fn send(stream: &mut ReplyStream, n: usize) -> u64 {
        let held = stream.reply.bytes.len();
        stream.consume(n);
        if stream.reply.bytes.len() < held { stream.len() as u64 } else { 0 }
    }

    /// A pipeline answered whole before its first send: over the drain, the bytes moved down the
    /// buffer are at most the bytes sent. A rest moved at every send is 610 bytes a byte sent.
    #[test]
    fn a_pipeline_moves_at_most_the_bytes_it_sends() {
        let mut stream = ReplyStream::new(Vec::new());
        for _ in 0..1_000_000 {
            RespWriter::new(stream.open(), Protocol::Resp2).simple("OK");
        }
        let (mut sent, mut moved) = (0u64, 0u64);
        while !stream.is_empty() {
            let n = stream.len().min(SEND_BYTES);
            moved += send(&mut stream, n);
            sent += n as u64;
        }
        assert_eq!(sent, 5_000_000);
        assert!(moved > 0, "VACUOUS: no send moved the rest down");
        assert!(moved <= sent, "a pipeline moved more than it sent: {moved} of {sent}");
    }

    /// A reader slower than its replies: 64 KiB stay unsent while each turn queues what it
    /// sends. The bytes moved are at most the bytes sent; a rest moved at every send is 16 a byte.
    #[test]
    fn a_held_backlog_moves_at_most_the_bytes_it_sends() {
        let reply = OwnedReply::received(vec![b'x'; SEND_BYTES], ReplyOutcome::Success);
        let reply = reply.expect("a reply has bytes");
        let mut stream = ReplyStream::new(Vec::new());
        for _ in 0..16 {
            stream.emit(&reply);
        }
        let (mut sent, mut moved) = (0u64, 0u64);
        for _ in 0..4_000 {
            stream.emit(&reply);
            moved += send(&mut stream, SEND_BYTES);
            sent += SEND_BYTES as u64;
        }
        assert_eq!(stream.len(), 16 * SEND_BYTES, "the backlog is held");
        assert!(moved > 0, "VACUOUS: no send moved the rest down");
        assert!(moved <= sent, "a held backlog moved more than it sent: {moved} of {sent}");
    }

    #[derive(Clone, Debug)]
    enum StreamStep {
        Reply(usize),
        RolledBack(usize),
        Emit(usize),
        /// A send of this many thousandths of the unsent bytes.
        Send(usize),
        Discard,
    }

    fn stream_step() -> impl Strategy<Value = StreamStep> {
        prop_oneof![
            8 => (0usize..600).prop_map(StreamStep::Reply),
            2 => (0usize..600).prop_map(StreamStep::RolledBack),
            4 => (1usize..600).prop_map(StreamStep::Emit),
            10 => prop_oneof![4 => 0usize..=1000, 1 => Just(0), 1 => Just(1000)]
                .prop_map(StreamStep::Send),
            1 => Just(StreamStep::Discard),
        ]
    }

    /// Bytes no other reply of the run holds at their place, so a read from a wrong offset shows.
    fn body(next: &mut u64, length_bytes: usize) -> Vec<u8> {
        let bytes: Vec<u8> = (*next..).take(length_bytes).map(|at| (at % 251) as u8).collect();
        *next += length_bytes as u64;
        bytes
    }

    /// A stream beside a plain vector cut at every send: what is unsent, its length, whether any
    /// is and the vector it closes into are the model's after each step, and the buffer holds
    /// under twice its unsent bytes or no sent byte.
    #[test]
    fn a_stream_reads_as_its_model() {
        let [sends, rests] = [0u32; 2].map(core::cell::Cell::new);
        let mut runner = TestRunner::new(ProptestConfig::with_source_file(file!()));
        let run = runner.run(&prop::collection::vec(stream_step(), 1..200), |steps| {
            let (mut stream, mut model) = (ReplyStream::new(Vec::new()), Vec::<u8>::new());
            let mut next = 0u64;
            for step in steps {
                match step {
                    StreamStep::Reply(length_bytes) => {
                        let bytes = body(&mut next, length_bytes);
                        RespWriter::new(stream.open(), Protocol::Resp2).encoded(&bytes);
                        prop_assert_eq!(stream.reply.bytes(), &bytes[..]);
                        model.extend_from_slice(&bytes);
                    }
                    StreamStep::RolledBack(length_bytes) => {
                        let reply = stream.open();
                        RespWriter::new(reply, Protocol::Resp2)
                            .encoded(&body(&mut next, length_bytes));
                        reply.clear();
                    }
                    StreamStep::Emit(length_bytes) => {
                        let bytes = body(&mut next, length_bytes);
                        model.extend_from_slice(&bytes);
                        let reply = OwnedReply::received(bytes, ReplyOutcome::Success);
                        stream.emit(&reply.expect("a reply has bytes"));
                    }
                    StreamStep::Send(thousandths) => {
                        let n = model.len() * thousandths / 1000;
                        stream.consume(n);
                        model.drain(..n);
                        sends.set(sends.get() + 1);
                        rests.set(rests.get() + u32::from(n > 0 && model.len() > n));
                    }
                    StreamStep::Discard => {
                        stream.discard();
                        model.clear();
                    }
                }
                prop_assert_eq!(stream.as_bytes(), &model[..]);
                prop_assert_eq!(stream.len(), model.len());
                prop_assert_eq!(stream.is_empty(), model.is_empty());
                let held = stream.reply.bytes.len();
                prop_assert!(
                    held == model.len() || held < 2 * model.len(),
                    "{} bytes held for {} unsent",
                    held,
                    model.len()
                );
            }
            prop_assert_eq!(stream.into_vec(), model);
            Ok(())
        });
        if let Err(failed) = run {
            panic!("{failed}");
        }
        let (sends, rests) = (sends.get(), rests.get());
        assert!(rests * 10 > sends, "VACUOUS: {rests} of {sends} sends left more than they sent");
    }
}
