//! Fabric op codec **v0** (M0-S10) — frozen at M0 exit (interfaces-m0.md §4).
//!
//! Frame layout (all integers little-endian):
//!
//! ```text
//! header  { version: u8, op: u8, flags: u16, len: u32 }   // 8 bytes
//! payload { per-op, `len` bytes }
//! ```
//!
//! Header `flags` are reserved and must be zero at v0. Payload fields use
//! fixed-width encodings for routing-hot fields (token, slot) and
//! `inf_foundation::varint` for byte-slice lengths and counts. `Batch`
//! payloads nest complete non-batch frames, so M4's `LockOp`/`ExecOp` extend
//! the vocabulary by adding opcodes, not by reshaping the transport.
//! [`Op::ApplyNs`] (M2-S08, ADR-0015 D1) is the first such additive opcode:
//! existing wire layouts are untouched, v0 stays the frame version.
//!
//! [`decode`] is **total**: any byte input either parses or returns a typed
//! [`CodecError`] — no panics, no UB (fuzzed by `fuzz/fuzz_targets/
//! fabric_codec.rs`, which runs in the CI fuzz job). Decoding borrows all
//! byte payloads from the input — zero copies (the decode allocations are
//! the `Vec` of nested ops in `Batch`, flagged as an M1 optimization, and
//! the slice table of an `Apply`/`ApplyNs` wider than
//! [`MAX_INLINE_APPLY_ARGS`] — ADR-0120 D2, sized by the frame).
// ADR-0144 D2/D3: a decoder scope; docs/lint-scopes.tsv names its tier per lint family.
#![cfg_attr(
    not(test),
    deny(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        clippy::cast_possible_wrap,
        clippy::arithmetic_side_effects
    )
)]

use core::fmt;

use inf_foundation::time::Nanos;
use inf_foundation::{KeySlot, varint};

use core::num::{NonZeroU32, NonZeroU64};

use crate::limits::{COUNT_ENTRY_MEMBERS_MAX, PAGE_HEAD_BYTES_MAX, REPLY_CHUNK_BYTES_MAX};
use crate::msg::FabricToken;

// A `.SCAN` leg's position and answer (ADR-0237 A2).
mod scan;

pub use scan::{
    ScanBody, ScanCounts, ScanEnd, ScanItem, ScanItems, ScanPosition, ScanReply, ScanReplyWriter,
    decode_scan_count_reply, decode_scan_reply, encode_scan_reply, scan_reply_len,
};

/// Wire version emitted and accepted by this codec.
pub const CODEC_VERSION: u8 = 0;

/// Argument slices an [`ApplyArgs`] stores inline — the allocation-free
/// width every plane-composed program and every client command up to
/// this width rides (ADR-0120 D2; the codec's whole width before it).
pub const MAX_INLINE_APPLY_ARGS: usize = 16;

/// Maximum number of argument slices in an [`Op::Apply`] / [`Op::ApplyNs`]
/// — the client parser's argv bound (`inf_wire::ParserLimits::max_args`;
/// `inf-server` asserts this is not narrower), so every argv a client
/// can present ships whole to its owner whatever cell it lands on
/// (ADR-0120 D1, review of 2026-08-30 F-L17-15). Wider argvs beyond
/// the inline width spill to one exact-sized table (D2).
pub const MAX_APPLY_ARGS: usize = 1024;

/// Maximum number of nested ops in an [`Op::Batch`].
pub const MAX_BATCH_OPS: usize = 256;

const HEADER_LEN: usize = 8;

/// Header flag bit 0 (ADR-0115): the `Apply`/`ApplyNs` argv was composed
/// by a plane program, not copied from a client. The bit on any other opcode
/// is [`CodecError::FlagNotApplicable`]. Bits 1 to 15 are an `ApplyNs`'s
/// [`LaneNumber`], and reserved on every other opcode.
pub const FLAG_PROGRAM: u16 = 1;

/// Bits of an `ApplyNs` frame's flags that carry its lane number (ADR-0255
/// D3), above [`FLAG_PROGRAM`]. Crossing: past 2^15 connections a cell, two
/// share a number, so one may wait for the other; no order is lost.
pub const LANE_NUMBER_BITS: u32 = 15;

const _: () = assert!(LANE_NUMBER_BITS + 1 == u16::BITS, "the program bit and the lane number");

/// The number a connection's `ApplyNs` frames carry (ADR-0255 D3): its slot at
/// its origin cell, modulo 2^15. The owner keeps the commands of one origin
/// and number in the order they were sent.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct LaneNumber(u16);

impl LaneNumber {
    /// The number of the connection in `slot`.
    pub const fn of_slot(slot: u32) -> LaneNumber {
        LaneNumber((slot & ((1 << LANE_NUMBER_BITS) - 1)) as u16)
    }

    /// The number, under 2^15.
    pub const fn get(self) -> u16 {
        self.0
    }

    /// The header flags that carry it, bit 0 clear.
    const fn flags(self) -> u16 {
        self.0 << 1
    }

    /// The number `flags` carry, whatever bit 0 is.
    const fn from_flags(flags: u16) -> LaneNumber {
        LaneNumber(flags >> 1)
    }
}

const OP_READ: u8 = 1;
const OP_WRITE: u8 = 2;
const OP_APPLY: u8 = 3;
const OP_BATCH: u8 = 4;
const OP_REPLY: u8 = 5;
const OP_APPLY_NS: u8 = 6;
/// An accepted socket handed to another cell of the same process
/// (ADR-0128, lane L11 N19): the additive opcode reserved by ADR-0009 §4.
const OP_ADOPT_CONN: u8 = 7;
/// A stream's Next, Cancel or Keep on the progress lane (ADR-0212 D4, ADR-0249 D4).
const OP_STREAM_STEP: u8 = 8;
/// A producer's answer to a [`Op::StreamStep`] (ADR-0212 D4).
const OP_STREAM_RESULT: u8 = 9;

/// A leg of an index DDL program (ADR-0216 D3): the additive
/// opcode reserved by ADR-0009 §4.
const OP_IDX_LEG: u8 = 10;

const IDX_LEG_VALIDATE_CREATE: u8 = 1;
const IDX_LEG_APPLY: u8 = 2;
const IDX_LEG_RELEASE: u8 = 3;
const IDX_LEG_LIST: u8 = 4;
const IDX_LEG_VALIDATE_DROP: u8 = 5;
const IDX_LEG_VALIDATE_REBUILD: u8 = 6;

/// A leg of an `INF.QL` page (ADR-0141 D3, D4): opcode 11 at codec v0
/// (ADR-0237 D6.1).
const OP_QUERY_OP: u8 = 11;

const QUERY_LEG_RANGE: u8 = 1;
/// A count leg (ADR-0237 D7.1): a second leg kind under opcode 11.
const QUERY_LEG_COUNT: u8 = 2;
/// A fetch leg (ADR-0237 D8.1): one directed read of one record.
const QUERY_LEG_FETCH: u8 = 3;
/// A scan leg (ADR-0237 A2.1): one walk of a cell's record table.
const QUERY_LEG_SCAN: u8 = 4;

const RESUME_NONE: u8 = 0;
const RESUME_AFTER: u8 = 1;
const RESUME_AT: u8 = 2;
const RESUME_WITHIN: u8 = 3;

const LEG_END_EXHAUSTED: u8 = 0;
const LEG_END_LIMIT: u8 = 1;
const LEG_END_BUDGET: u8 = 2;
const LEG_END_UNBOUND: u8 = 3;
const LEG_END_CAPACITY_BUSY: u8 = 4;
const LEG_END_LIMIT_REACHED: u8 = 5;
const LEG_END_NOT_READY: u8 = 6;

// A count reply's ends, outside the page reply's, so a body read by the
// other reader is `InvalidTag` at its first byte (ADR-0237 D7.2).
const COUNT_END_EXHAUSTED: u8 = 8;
const COUNT_END_BUDGET: u8 = 9;
const COUNT_END_UNBOUND: u8 = 10;
const COUNT_END_CAPACITY_BUSY: u8 = 11;
const COUNT_END_LIMIT_REACHED: u8 = 12;
const COUNT_END_NOT_READY: u8 = 13;

const FRONTIER_NONE: u8 = 0;
const FRONTIER_SOME: u8 = 1;

const ITEM_INLINE: u8 = 0;
const ITEM_STUB: u8 = 1;

/// Smallest namespace id an [`Op::ApplyNs`] may carry: ids `0..16` are the
/// default namespaces (`db0..db15`) and ride [`Op::Apply`]'s packed `cmd`
/// byte — one canonical encoding per op (ADR-0015 D1).
const APPLY_NS_MIN: u32 = 16;

const OUTCOME_OK: u8 = 0;
const OUTCOME_BYTES: u8 = 1;
const OUTCOME_INT: u8 = 2;
const OUTCOME_NIL: u8 = 3;
const OUTCOME_BOOL: u8 = 4;
const OUTCOME_ERR: u8 = 5;
/// A reply over one chunk opened as a stream (ADR-0212 D4).
const OUTCOME_STREAM_READY: u8 = 6;
/// A leg's reply whose outcome is `Error` (ADR-0190 D3), encoded as
/// [`OUTCOME_BYTES`] is: one `const` for the encoder and the decoder.
const OUTCOME_ERROR_REPLY: u8 = 7;

const EXPIRE_NONE: u8 = 0;
const EXPIRE_AT: u8 = 1;

/// Write-op condition/behavior flags (wire-stable u8 bitset).
#[derive(Copy, Clone, PartialEq, Eq, Hash, Debug, Default)]
pub struct WriteFlags(u8);

impl WriteFlags {
    /// Unconditional write.
    pub const NONE: WriteFlags = WriteFlags(0);
    /// Apply only if the key is absent (`SETNX` shape).
    pub const IF_ABSENT: WriteFlags = WriteFlags(1);
    /// Apply only if the key is present (`SET XX` shape).
    pub const IF_PRESENT: WriteFlags = WriteFlags(1 << 1);
    /// Return the previous value in the reply (`SET GET` shape).
    pub const GET_OLD: WriteFlags = WriteFlags(1 << 2);

    const ALL: u8 = 0b111;

    /// Raw wire bits.
    #[inline]
    pub fn bits(self) -> u8 {
        self.0
    }

    /// Validates wire bits; `None` if any unknown bit is set.
    #[inline]
    pub fn from_bits(bits: u8) -> Option<WriteFlags> {
        (bits & !Self::ALL == 0).then_some(WriteFlags(bits))
    }

    /// True if every flag in `other` is set in `self`.
    #[inline]
    pub fn contains(self, other: WriteFlags) -> bool {
        self.0 & other.0 == other.0
    }
}

impl core::ops::BitOr for WriteFlags {
    type Output = WriteFlags;
    #[inline]
    fn bitor(self, rhs: WriteFlags) -> WriteFlags {
        WriteFlags(self.0 | rhs.0)
    }
}

/// Typed engine error carried in [`Outcome::Err`]. Wire values are stable;
/// codes this build does not know decode as [`ErrCode::Unknown`] (known codes
/// canonicalize on decode).
#[derive(Copy, Clone, PartialEq, Eq, Hash, Debug)]
pub enum ErrCode {
    /// Operation applied to a value of the wrong type.
    WrongType,
    /// Value is not an integer (INCR family).
    NotInt,
    /// Integer overflow/underflow.
    Overflow,
    /// Cell memory budget exhausted.
    OutOfMemory,
    /// A leg answered zero bytes: refused once, by the origin, where it
    /// builds the owned reply (ADR-0190 D3); every reply writes a frame.
    EmptyReply,
    /// Forward-compatibility escape hatch: an unrecognized wire code.
    Unknown(u16),
}

impl ErrCode {
    /// Stable wire value.
    #[inline]
    pub fn to_u16(self) -> u16 {
        match self {
            ErrCode::WrongType => 1,
            ErrCode::NotInt => 2,
            ErrCode::Overflow => 3,
            ErrCode::OutOfMemory => 4,
            ErrCode::EmptyReply => 5,
            ErrCode::Unknown(raw) => raw,
        }
    }

    /// Decodes a wire value; known codes canonicalize to their variant.
    #[inline]
    pub fn from_u16(raw: u16) -> ErrCode {
        match raw {
            1 => ErrCode::WrongType,
            2 => ErrCode::NotInt,
            3 => ErrCode::Overflow,
            4 => ErrCode::OutOfMemory,
            5 => ErrCode::EmptyReply,
            _ => ErrCode::Unknown(raw),
        }
    }
}

/// Result of a fabric data op, carried by [`Op::Reply`].
#[derive(Copy, Clone, PartialEq, Eq, Debug)]
pub enum Outcome<'a> {
    /// Success with no payload.
    Ok,
    /// Success with a value (borrowed from the encoded frame on decode): a
    /// reply whose outcome is `Success`.
    Bytes(&'a [u8]),
    /// A reply whose outcome is `Error`, set from the reply's outcome where
    /// the owner sends and read back into it where the origin decodes, never
    /// from the bytes (ADR-0190 D3).
    ErrorReply(&'a [u8]),
    /// Success with an integer.
    Int(i64),
    /// Key/value absent.
    Nil,
    /// Boolean result (EXISTS, EXPIRE, ...).
    Bool(bool),
    /// Typed failure.
    Err(ErrCode),
    /// The reply is a stream the owner holds (ADR-0212 D4); its bytes are
    /// pulled by [`Op::StreamStep`]. The opening data credit returns with it.
    StreamReady { stream: StreamId, length: StreamLength },
}

impl Outcome<'_> {
    /// The reply bytes a success or error reply carries, and 0 for every
    /// other outcome: a reply's size, read with no tag (ADR-0190 D3).
    #[must_use]
    pub fn reply_len(&self) -> usize {
        match self {
            Outcome::Bytes(bytes) | Outcome::ErrorReply(bytes) => bytes.len(),
            Outcome::Ok
            | Outcome::Int(_)
            | Outcome::Nil
            | Outcome::Bool(_)
            | Outcome::Err(_)
            | Outcome::StreamReady { .. } => 0,
        }
    }
}

/// A stream's identity (ADR-0212 D4): the opening request's token and the
/// owner slot's generation, never zero, so a stale generation cannot name
/// the slot's next occupant.
#[derive(Copy, Clone, PartialEq, Eq, Debug)]
pub struct StreamId {
    pub request_token: FabricToken,
    pub owner_generation: NonZeroU64,
}

/// A progress request's token (ADR-0212 D4): minted by the consumer's side
/// of a directed pair, one a [`Op::StreamStep`], never reused; its
/// [`Op::StreamResult`] carries it back.
#[derive(Copy, Clone, PartialEq, Eq, Debug)]
pub struct ProgressToken(pub u64);

/// The stream's whole encoded length when its producer measured it before
/// the first byte, as every `JSON.*` producer does (ADR-0212 D4).
#[derive(Copy, Clone, PartialEq, Eq, Debug)]
pub enum StreamLength {
    Unmeasured,
    Measured(u64),
}

/// What a [`Op::StreamStep`] asks of its producer.
#[derive(Copy, Clone, PartialEq, Eq, Debug)]
pub enum StreamAction {
    /// The chunk at the step's sequence, into the consumer's free receiver.
    Next,
    /// End the stream; its holds return (ADR-0212 D5).
    Cancel,
    /// No byte: the step's sequence is the next chunk's, and the producer
    /// reads the stream as asked for, as at a Next (ADR-0249 D9).
    Keep,
}

/// Why a read stream's producer ended it `Released` (ADR-0212 D4, A1.5).
#[derive(Copy, Clone, PartialEq, Eq, Debug)]
pub enum ReleaseCause {
    /// A cap or a flush took the source back.
    Capacity,
    /// The key set moved under a membership hold.
    Changed,
}

/// One chunk of a stream: at most [`REPLY_CHUNK_BYTES_MAX`] bytes, and
/// nonempty unless it is the last (ADR-0212 D4). [`Chunk::new`] is the one
/// constructor, so the encoder cannot write a chunk the decoder refuses.
#[derive(Copy, Clone, PartialEq, Eq, Debug)]
pub struct Chunk<'a> {
    last: bool,
    bytes: &'a [u8],
}

impl<'a> Chunk<'a> {
    /// The chunk, or the decode error its shape is.
    ///
    /// # Errors
    /// [`CodecError::OversizedChunk`] past the chunk bound;
    /// [`CodecError::EmptyChunk`] for an empty chunk that is not the last.
    pub fn new(last: bool, bytes: &'a [u8]) -> Result<Chunk<'a>, CodecError> {
        if bytes.len() > REPLY_CHUNK_BYTES_MAX {
            return Err(CodecError::OversizedChunk(bytes.len() as u64));
        }
        if bytes.is_empty() && !last {
            return Err(CodecError::EmptyChunk);
        }
        Ok(Chunk { last, bytes })
    }

    /// Whether the stream ends with this chunk.
    #[must_use]
    pub fn last(&self) -> bool {
        self.last
    }

    /// The chunk's bytes, borrowed from the frame on decode.
    #[must_use]
    pub fn bytes(&self) -> &'a [u8] {
        self.bytes
    }

    /// The bytes' length as the wire's `u32`; [`Chunk::new`] bounded it.
    fn wire_len(&self) -> u32 {
        u32::try_from(self.bytes.len()).unwrap_or(u32::MAX)
    }
}

/// A producer's answer to one step (ADR-0212 D4).
#[derive(Copy, Clone, PartialEq, Eq, Debug)]
pub enum StreamResult<'a> {
    Chunk(Chunk<'a>),
    /// The Cancel's terminal acknowledgement: the source is cleaned up.
    Cancelled,
    /// No live or retiring owner matches the step's stream.
    Stale,
    /// A read stream whose source was taken back, with its cause.
    Released(ReleaseCause),
    /// A Keep's answer: the stream stands, its sequence unmoved (ADR-0249
    /// D4).
    Kept,
}

/// Argument slices for [`Op::Apply`] / [`Op::ApplyNs`] — at most
/// [`MAX_APPLY_ARGS`]. Up to [`MAX_INLINE_APPLY_ARGS`] live inline (no
/// allocation on encode or decode — the shipped hot path, unchanged);
/// a wider argv lives in one exact-sized table (ADR-0120 D2).
#[derive(Clone)]
pub struct ApplyArgs<'a> {
    inline: [&'a [u8]; MAX_INLINE_APPLY_ARGS],
    len: u16,
    /// Every slice when `len > MAX_INLINE_APPLY_ARGS`; empty (never
    /// allocated) otherwise.
    spill: Vec<&'a [u8]>,
}

impl<'a> ApplyArgs<'a> {
    /// No arguments.
    pub const EMPTY: ApplyArgs<'static> =
        ApplyArgs { inline: [&[]; MAX_INLINE_APPLY_ARGS], len: 0, spill: Vec::new() };

    /// Builds from a slice of slices; `None` if more than [`MAX_APPLY_ARGS`].
    pub fn new(args: &[&'a [u8]]) -> Option<ApplyArgs<'a>> {
        if args.len() > MAX_APPLY_ARGS {
            return None;
        }
        let mut inline: [&'a [u8]; MAX_INLINE_APPLY_ARGS] = [&[]; MAX_INLINE_APPLY_ARGS];
        let spill = if args.len() <= MAX_INLINE_APPLY_ARGS {
            inline[..args.len()].copy_from_slice(args);
            Vec::new()
        } else {
            args.to_vec()
        };
        Some(ApplyArgs { inline, len: u16::try_from(args.len()).ok()?, spill })
    }

    /// The argument slices.
    #[inline]
    pub fn as_slice(&self) -> &[&'a [u8]] {
        if self.spill.is_empty() { &self.inline[..usize::from(self.len)] } else { &self.spill }
    }

    /// Number of arguments.
    #[inline]
    pub fn len(&self) -> usize {
        usize::from(self.len)
    }

    /// True when there are no arguments.
    #[inline]
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }
}

impl fmt::Debug for ApplyArgs<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_list().entries(self.as_slice()).finish()
    }
}

impl PartialEq for ApplyArgs<'_> {
    fn eq(&self, other: &Self) -> bool {
        self.as_slice() == other.as_slice()
    }
}

impl Eq for ApplyArgs<'_> {}

/// Fabric op vocabulary v0 (master plan §6.2). Decoded values borrow all
/// byte payloads from the input frame.
// `Apply` and `ApplyNs` dominate the size (their `ApplyArgs` holds the inline
// argument slices); boxing them would put an allocation on the decode path of
// every fabric apply — ops are transient stack values consumed inside one
// drain callback, so the size spread is free.
//
// `repr(u8)` keeps the tag a byte of its own: each hop matches on it several
// times, and left to itself the compiler folds it into the spill list's unused
// capacities, three instructions more a match. The fields then lie as they are
// declared, so `ApplyNs`, the largest, opens with the lane number, beside the
// tag.
#[allow(clippy::large_enum_variant)]
#[repr(u8)]
#[derive(Clone, PartialEq, Eq, Debug)]
pub enum Op<'a> {
    /// Point read of `key` on the owning cell.
    Read { token: FabricToken, slot: KeySlot, key: &'a [u8] },
    /// Point write of `key` on the owning cell.
    Write {
        token: FabricToken,
        slot: KeySlot,
        key: &'a [u8],
        value: &'a [u8],
        expire_at: Option<Nanos>,
        flags: WriteFlags,
    },
    /// Generic remote command execution — M0-experimental (M4 reshapes into
    /// `ExecOp`). `program` is the header's [`FLAG_PROGRAM`] (ADR-0115).
    Apply { token: FabricToken, slot: KeySlot, cmd: u8, program: bool, args: ApplyArgs<'a> },
    /// Generic remote command execution in a **named** namespace (M2-S08,
    /// ADR-0015 D1) — the additive opcode reserved by ADR-0009 §4. Mirrors
    /// [`Op::Apply`] with the namespace id as an explicit `u32`
    /// (little-endian, fixed width) placed right after `cmd`; `cmd` keeps
    /// the `{0:4 | proto:4}` packing (the db nibble is always zero here).
    ///
    /// `ns` must be `>= 16`: ids `0..16` are the default namespaces and
    /// ride [`Op::Apply`] — one canonical encoding per op (ADR-0015 D1).
    /// [`decode`] rejects `ns < 16` with [`CodecError::ApplyNsDefault`].
    ApplyNs {
        /// Its connection's number, in the header's flags (ADR-0255 D3).
        lane: LaneNumber,
        token: FabricToken,
        slot: KeySlot,
        cmd: u8,
        program: bool,
        ns: u32,
        args: ApplyArgs<'a>,
    },
    /// Per-destination coalescing of non-batch data ops (one destination).
    /// `Reply` and nested `Batch` are rejected by [`encode`]/[`decode`].
    /// The op count is bounded on the **receiver** only: [`decode`]
    /// refuses more than [`MAX_BATCH_OPS`], while construction and
    /// [`encode`] accept any `Vec` (review B64-65-R05 — no constructor
    /// enforces the cap). No shipped sender builds a `Batch` today; the
    /// story that activates one (M6's lock/unlock hops, L3) owns a
    /// construction-side bound, ADR-first, before the first send.
    Batch { ops: Vec<Op<'a>> },
    /// Routed back to `token.origin_cell()`; returns one data-op credit.
    Reply { token: FabricToken, outcome: Outcome<'a> },
    /// An accepted socket the origin cell hands to `to` (ADR-0128): the
    /// fd is process-global, the adopter registers it as its own accept
    /// and answers `Reply { Ok }` to return the credit. A data op for
    /// credit purposes; never nested in a `Batch` (a control op, one
    /// canonical shape).
    AdoptConn { token: FabricToken, fd: u32 },
    /// A stream's Next or Cancel (ADR-0212 D4): spends a progress credit,
    /// never a data credit; never nested in a `Batch`.
    StreamStep { progress: ProgressToken, stream: StreamId, sequence: u64, action: StreamAction },
    /// The producer's answer to a step: returns exactly its progress
    /// credit; never nested in a `Batch`.
    StreamResult {
        progress: ProgressToken,
        stream: StreamId,
        sequence: u64,
        result: StreamResult<'a>,
    },
    /// A leg of an index DDL program to one peer (ADR-0216 D3):
    /// answered by `Reply` (`Ok`, or the peer's refusal or rows as bytes).
    /// A data op for credit purposes; never nested in a `Batch`.
    IdxLeg { token: FabricToken, leg: IdxLeg<'a> },
    /// A leg of an `INF.QL` page to one cell (ADR-0141 D3, D4): answered
    /// by `Reply` whose `Bytes` are a [`PageReply`]. A data op for credit
    /// purposes; never nested in a `Batch`.
    QueryOp { token: FabricToken, leg: QueryLeg<'a> },
}

const _: () = assert!(size_of::<Op<'_>>() == 312, "an op is its largest arguments and 24 bytes");

/// The legs of an index DDL program (ADR-0216 D3): the
/// validate leg that checks and reserves, the apply leg that takes the
/// reservation by the delta's receipt, the release leg that returns it, and
/// `LIST`'s fold leg. The peer reads the fields; the codec checks their
/// framing alone.
#[derive(Copy, Clone, PartialEq, Eq, Debug)]
pub enum IdxLeg<'a> {
    /// A `CREATE`'s validate leg: the declaration the peer checks and
    /// reserves the room for. `key_type` is the catalog's byte.
    ValidateCreate {
        id: u32,
        generation: u64,
        ns: u32,
        key_type: u8,
        name: &'a [u8],
        program: &'a [u8],
    },
    /// A `DROP`'s validate leg: the exact pair the peer checks is declared,
    /// and for which it finds a reclaim slot.
    ValidateDrop { id: u32, generation: u64 },
    /// A `REBUILD`'s validate leg: the peer checks the index is at `old`.
    ValidateRebuild { id: u32, old: u64, new: u64 },
    /// The apply leg of the delta the writer accepted for `(id,
    /// generation)` at `epoch`, a rebuild's new generation: the peer mints
    /// its receipt from it, for the verb its validate leg reserved.
    Apply { id: u32, generation: u64, epoch: u64 },
    /// The release leg: the peer returns what its validate leg reserved.
    Release,
    /// `LIST`'s leg: the peer answers its rows.
    List,
}

/// A leg of an `INF.QL` page. The peer validates the program and reads its
/// range, residual and binding from it; the codec checks framing alone.
#[derive(Copy, Clone, PartialEq, Eq, Debug)]
pub enum QueryLeg<'a> {
    /// A first round's or a refill's leg: at most `items` matches from
    /// `resume`, or from the range's lower edge; `limit` is the statement's
    /// `LIMIT` left (`None`: no `LIMIT`). Both are nonzero by type: a leg
    /// asks for an item, and a spent `LIMIT` asks no leg.
    Range {
        program: &'a [u8],
        resume: Option<QueryResume<'a>>,
        items: NonZeroU32,
        limit: Option<NonZeroU32>,
    },
    /// A count page's leg (ADR-0237 D7.1): from `resume`, sought strictly
    /// after its entry on the leg's own cell, or from the range's lower
    /// edge, examining at most `bound` entries, what the page has left of
    /// its quota. No items and no `LIMIT`: it buffers no match.
    Count { program: &'a [u8], resume: Option<LegPosition<'a>>, bound: NonZeroU32 },
    /// One record read at its owner (ADR-0237 D8.1): a `$key` point when
    /// `at` is `None`, a stub's document at `at` otherwise. It seeks
    /// nothing; whether `program` and `at` pair is the peer's to check.
    Fetch { program: &'a [u8], at: Option<LegPosition<'a>> },
    /// One walk of the record table of `program`'s namespace on the cell it
    /// is sent to (ADR-0237 A2.1), from `at` (`None`: the table's first home
    /// group), under `work`, and for a documents leg at most `items`
    /// matches (`None`: a `COUNT(*)` leg). Whether they suit the program
    /// and the live table is the peer's.
    Scan {
        program: &'a [u8],
        at: Option<ScanPosition>,
        work: NonZeroU32,
        items: Option<NonZeroU32>,
    },
}

/// Where a leg starts: a position `(key, pk)`, the whole of one (ADR-0141
/// D2); the peer re-derives the entry's ref from `pk`.
#[derive(Copy, Clone, PartialEq, Eq, Debug)]
pub struct QueryResume<'a> {
    pub seek: QuerySeek,
    pub key: &'a [u8],
    pub pk: &'a [u8],
}

/// How a leg seeks its resume position (ADR-0141 D2, D4).
#[derive(Copy, Clone, PartialEq, Eq, Debug)]
pub enum QuerySeek {
    /// Strictly after the entry at the pair: a cell under the position's.
    After,
    /// At the entry: a cell above the position's, which has not consumed it.
    At,
    /// At the entry, its alias-group members up to `pk` passed: the
    /// position's own cell, since inside a group resume goes by the full
    /// primary key.
    Within,
}

/// A query leg's answer, the bytes of the `Reply` to an [`Op::QueryOp`]
/// (ADR-0141 D3, D4): why the leg ended, its frontier `F` (the last
/// position it consumed) and its matches in the order T. A refused leg
/// carries neither. [`decode_page_reply`] is its only reader.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct PageReply<'a> {
    pub end: LegEnd,
    pub frontier: Option<LegPosition<'a>>,
    pub items: Vec<PageItem<'a>>,
}

/// Why a leg ended. Only `Exhausted` and `Limit` say its range holds no
/// more; a refusal is the statement's, by the class the coordinator renders.
#[derive(Copy, Clone, PartialEq, Eq, Debug)]
pub enum LegEnd {
    Exhausted,
    Limit,
    Budget,
    Refused(LegRefusal),
}

/// A leg that read nothing: the index cannot serve on the leg's cell.
#[derive(Copy, Clone, PartialEq, Eq, Debug)]
pub enum LegRefusal {
    /// The statement's binding no longer holds: dropped, or rebuilt.
    Unbound,
    /// The binding holds, and the leg's cell does not serve the index yet: a
    /// boot or a build whose cells flip to `Ready` one after another
    /// (ADR-0216 D7).
    NotReady,
    /// The index's rebuild walks by itself (`TRYAGAIN`).
    CapacityBusy,
    /// Parked, or an alias walk passed a limit (`ERR`).
    LimitReached,
}

/// A position in a leg's tree, `(key, pk)`.
#[derive(Copy, Clone, PartialEq, Eq, Debug)]
pub struct LegPosition<'a> {
    pub key: &'a [u8],
    pub pk: &'a [u8],
}

/// One match a leg buffered.
#[derive(Copy, Clone, PartialEq, Eq, Debug)]
pub struct PageItem<'a> {
    pub at: LegPosition<'a>,
    pub body: ItemBody<'a>,
}

/// A match's bytes: the document's stored bytes inline, or, for a first
/// match over the leg's allowance, its stored length alone (a stub).
#[derive(Copy, Clone, PartialEq, Eq, Debug)]
pub enum ItemBody<'a> {
    Inline(&'a [u8]),
    Stub { stored_len: u64 },
}

/// A count leg's answer, the bytes of the `Reply` to a [`QueryLeg::Count`]
/// (ADR-0237 D7.2): why it ended, the last record it consumed, and what it
/// matched and examined. [`decode_count_reply`] is its only reader, under
/// the bound the leg was sent.
#[derive(Copy, Clone, PartialEq, Eq, Debug)]
pub struct CountReply<'a> {
    pub end: CountEnd,
    /// The last record consumed, `(key, pk)`: present whenever an entry was
    /// examined, since an examined entry holds a member the leg consumed.
    pub position: Option<LegPosition<'a>>,
    /// Group members matched (ADR-0141 D2), not entries.
    pub matched: u32,
    /// Index entries charged against the bound.
    pub examined: u32,
}

/// Why a count leg ended: no `Limit`, by type, since a count has no `LIMIT`.
#[derive(Copy, Clone, PartialEq, Eq, Debug)]
pub enum CountEnd {
    Exhausted,
    /// The bound is spent.
    Budget,
    Refused(LegRefusal),
}

impl LegPosition<'_> {
    /// The bytes [`encode_page_reply`] writes for this position.
    #[must_use]
    pub fn encoded_len(&self) -> usize {
        bytes_len(self.key).saturating_add(bytes_len(self.pk))
    }
}

impl PageItem<'_> {
    /// The bytes [`encode_page_reply`] writes for this item.
    #[must_use]
    pub fn encoded_len(&self) -> usize {
        let body = match self.body {
            ItemBody::Inline(bytes) => Some(bytes.len()),
            ItemBody::Stub { .. } => None,
        };
        page_item_len(self.at.key.len(), self.at.pk.len(), body)
    }
}

/// The fewest bytes a page item takes: an empty key's and pk's length
/// varints, its tag, and an empty inline body's length varint (a stub's
/// body is 8 bytes).
const PAGE_ITEM_BYTES_MIN: usize = 2 * varint_len(0) + 1 + varint_len(0);

/// The bytes [`encode_page_reply`] writes for an item of these lengths:
/// its position, its tag, and its stored bytes (`Some`) or a stub's 8-byte
/// length (`None`). A leg sizes its allowance by it before it copies, and
/// a bound on a whole item is a `const` of it.
#[must_use]
pub const fn page_item_len(key_len: usize, pk_len: usize, stored_len: Option<usize>) -> usize {
    let body = match stored_len {
        Some(len) => prefixed_len(len),
        None => 8,
    };
    prefixed_len(key_len)
        .saturating_add(prefixed_len(pk_len))
        .saturating_add(1)
        .saturating_add(body)
}

/// A field's bytes behind its varint length prefix.
const fn prefixed_len(len: usize) -> usize {
    varint_len(len as u64).saturating_add(len)
}

impl Op<'_> {
    fn header_flags(&self) -> u16 {
        match self {
            Op::Apply { program, .. } => u16::from(*program) * FLAG_PROGRAM,
            Op::ApplyNs { program, lane, .. } => {
                (u16::from(*program) * FLAG_PROGRAM) | lane.flags()
            }
            Op::Read { .. }
            | Op::Write { .. }
            | Op::Batch { .. }
            | Op::Reply { .. }
            | Op::AdoptConn { .. }
            | Op::StreamStep { .. }
            | Op::StreamResult { .. }
            | Op::IdxLeg { .. }
            | Op::QueryOp { .. } => 0,
        }
    }

    fn opcode(&self) -> u8 {
        match self {
            Op::Read { .. } => OP_READ,
            Op::Write { .. } => OP_WRITE,
            Op::Apply { .. } => OP_APPLY,
            Op::ApplyNs { .. } => OP_APPLY_NS,
            Op::Batch { .. } => OP_BATCH,
            Op::Reply { .. } => OP_REPLY,
            Op::AdoptConn { .. } => OP_ADOPT_CONN,
            Op::StreamStep { .. } => OP_STREAM_STEP,
            Op::StreamResult { .. } => OP_STREAM_RESULT,
            Op::IdxLeg { .. } => OP_IDX_LEG,
            Op::QueryOp { .. } => OP_QUERY_OP,
        }
    }
}

/// Typed decode failure — the full set of ways arbitrary bytes can fail to
/// be a v0 frame.
#[derive(Copy, Clone, PartialEq, Eq, Debug)]
pub enum CodecError {
    /// Input ends before the header or declared payload length.
    Truncated,
    /// Frame version is not [`CODEC_VERSION`].
    UnknownVersion(u8),
    /// Unrecognized opcode.
    UnknownOp(u8),
    /// Reserved header flags were non-zero.
    ReservedFlags(u16),
    /// The program flag on an opcode that has no program origin.
    FlagNotApplicable(u8),
    /// Bytes remain after a complete frame (or inside a payload).
    TrailingBytes,
    /// Malformed varint.
    BadVarint,
    /// Slot value outside `0..16384`.
    InvalidSlot(u16),
    /// Unknown [`WriteFlags`] bits.
    InvalidWriteFlags(u8),
    /// Invalid tag byte (expire/outcome/bool).
    InvalidTag(u8),
    /// `Apply`/`ApplyNs` declared more than [`MAX_APPLY_ARGS`] arguments.
    TooManyArgs(u64),
    /// `ApplyNs` named a default namespace (`ns < 16`). Defaults ride
    /// [`Op::Apply`] — one canonical encoding per op (ADR-0015 D1).
    ApplyNsDefault(u32),
    /// `Batch` declared more than [`MAX_BATCH_OPS`] ops.
    TooManyBatchOps(u64),
    /// `Batch` nested inside `Batch`.
    NestedBatch,
    /// `Reply` nested inside `Batch`.
    ReplyInBatch,
    /// `AdoptConn` nested inside `Batch` (ADR-0128: one canonical shape).
    AdoptConnInBatch,
    /// A `StreamStep` or `StreamResult` nested inside `Batch` (ADR-0212 D4).
    ProgressInBatch,
    /// A stream's owner generation of zero (ADR-0212 D4).
    ZeroGeneration,
    /// `StreamReady` unmeasured with a nonzero length (ADR-0212 D4).
    UnmeasuredLength(u64),
    /// A chunk longer than `REPLY_CHUNK_BYTES_MAX`.
    OversizedChunk(u64),
    /// An empty chunk that is not the stream's last.
    EmptyChunk,
    /// `IdxLeg` nested inside `Batch` (one canonical shape).
    IdxLegInBatch,
    /// `QueryOp` nested inside `Batch` (one canonical shape).
    QueryOpInBatch,
    /// A page reply refused by its leg carries a frontier or items.
    RefusedLegCarries,
    /// A leg that ended `Budget` or `Limit` names no frontier: the next
    /// page would have no place to resume.
    OpenLegWithoutFrontier,
    /// A leg's items with no frontier: a buffered match is consumed.
    ItemsWithoutFrontier,
    /// A stub beside another item, or on a leg not ended `Budget`: a stub
    /// is a leg's first match over its allowance, and the leg ends on it.
    StubNotAlone,
    /// A query leg that asks for no item: a leg asks for at least one.
    ZeroItems,
    /// A count leg that may examine no entry.
    CountBound,
    /// A count reply that examined more than its bound, or ended `Budget`
    /// under it.
    ExaminedOffBound,
    /// A count reply whose position does not follow what it examined: a
    /// position is the last member of an examined entry, so a reply names
    /// one exactly when it examined an entry.
    PositionOffExamined,
    /// A count reply that matched more records than its examined entries
    /// denote (`COUNT_ENTRY_MEMBERS_MAX` an entry).
    MatchedOverExamined,
    /// A fetch's page that ends `Budget` or `Limit`: a fetch reads one
    /// record, so nothing follows its page.
    FetchOpenEnd,
    /// A fetch's page with a second item, or a frontier or an item at
    /// another position than the record the fetch named.
    FetchOffRecord,
    /// A scan leg that may do no work (ADR-0237 A2.1).
    ScanWorkZero,
    /// A scan position whose `instance` is 0, which no table stamps.
    ScanInstanceZero,
    /// A scan reply that walked its table to its end and names a position.
    ExhaustedWithPosition,
    /// A scan reply's item with a key: a scan's item is at `(b"", pk)`.
    ScanItemKeyed,
    /// A scan reply with more items than its leg asked or its work paid
    /// for, or a count that examined more than its work.
    ScanOffBudget,
}

impl fmt::Display for CodecError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            CodecError::Truncated => write!(f, "frame truncated"),
            CodecError::UnknownVersion(v) => write!(f, "unknown codec version {v}"),
            CodecError::UnknownOp(op) => write!(f, "unknown opcode {op}"),
            CodecError::ReservedFlags(flags) => write!(f, "reserved header flags {flags:#06x}"),
            CodecError::FlagNotApplicable(op) => write!(f, "program flag on opcode {op}"),
            CodecError::TrailingBytes => write!(f, "trailing bytes after frame"),
            CodecError::BadVarint => write!(f, "malformed varint"),
            CodecError::InvalidSlot(slot) => write!(f, "slot {slot} out of range"),
            CodecError::InvalidWriteFlags(bits) => write!(f, "invalid write flags {bits:#04x}"),
            CodecError::InvalidTag(tag) => write!(f, "invalid tag byte {tag}"),
            CodecError::TooManyArgs(n) => write!(f, "apply args {n} > {MAX_APPLY_ARGS}"),
            CodecError::ApplyNsDefault(ns) => {
                write!(f, "apply-ns namespace {ns} is a default (< {APPLY_NS_MIN})")
            }
            CodecError::TooManyBatchOps(n) => write!(f, "batch ops {n} > {MAX_BATCH_OPS}"),
            CodecError::NestedBatch => write!(f, "batch nested inside batch"),
            CodecError::ReplyInBatch => write!(f, "reply nested inside batch"),
            CodecError::AdoptConnInBatch => write!(f, "adopt-conn nested inside batch"),
            CodecError::ProgressInBatch => write!(f, "stream step or result nested inside batch"),
            CodecError::ZeroGeneration => write!(f, "stream owner generation zero"),
            CodecError::UnmeasuredLength(n) => write!(f, "unmeasured stream with length {n}"),
            CodecError::OversizedChunk(n) => {
                write!(f, "stream chunk {n} bytes > {REPLY_CHUNK_BYTES_MAX}")
            }
            CodecError::EmptyChunk => write!(f, "empty stream chunk before the last"),
            CodecError::IdxLegInBatch => write!(f, "index leg nested inside batch"),
            CodecError::QueryOpInBatch => write!(f, "query leg nested inside batch"),
            CodecError::RefusedLegCarries => write!(f, "refused query leg carries a position"),
            CodecError::OpenLegWithoutFrontier => write!(f, "open query leg has no frontier"),
            CodecError::ItemsWithoutFrontier => write!(f, "query leg items have no frontier"),
            CodecError::StubNotAlone => write!(f, "query leg stub is not its page's one item"),
            CodecError::ZeroItems => write!(f, "query leg asks for zero items"),
            CodecError::CountBound => write!(f, "count leg may examine no entry"),
            CodecError::ExaminedOffBound => write!(f, "count leg examined off its bound"),
            CodecError::PositionOffExamined => {
                write!(f, "count leg position does not follow what it examined")
            }
            CodecError::MatchedOverExamined => {
                write!(f, "count leg matched more than its entries denote")
            }
            CodecError::FetchOpenEnd => write!(f, "fetch leg page has an open end"),
            CodecError::FetchOffRecord => write!(f, "fetch leg page holds another record"),
            CodecError::ScanWorkZero => write!(f, "scan leg may do no work"),
            CodecError::ScanInstanceZero => write!(f, "scan position names table instance 0"),
            CodecError::ExhaustedWithPosition => write!(f, "exhausted scan leg names a position"),
            CodecError::ScanItemKeyed => write!(f, "scan leg item has a key"),
            CodecError::ScanOffBudget => write!(f, "scan leg reply is off its budget"),
        }
    }
}

impl std::error::Error for CodecError {}

/// Appends the complete encoded frame for `op` to `out`.
///
/// # Panics
///
/// Panics if a `Batch` nests another `Batch`, a `Reply` or an
/// `AdoptConn`, or if an
/// `ApplyNs` names a default namespace (`ns < 16` — defaults ride
/// `Op::Apply`; ADR-0015 D1); both are rejected before any bytes are
/// written, mirroring what [`decode`] refuses. Also panics if a payload
/// exceeds `u32::MAX` bytes: a request payload cannot (the parser bounds a
/// frame); a reply payload has no such bound here (a remote `KEYS` or `SCAN`
/// leg encodes its whole reply as one frame).
pub fn encode(op: &Op<'_>, out: &mut Vec<u8>) {
    if let Op::Batch { ops } = op {
        for nested in ops {
            match nested {
                Op::Batch { .. } => panic!("Batch must not nest Batch (codec v0)"),
                Op::Reply { .. } => panic!("Batch must not nest Reply (codec v0)"),
                Op::AdoptConn { .. } => panic!("Batch must not nest AdoptConn (ADR-0128)"),
                Op::StreamStep { .. } | Op::StreamResult { .. } => {
                    panic!("Batch must not nest a progress op (ADR-0212 D4)")
                }
                Op::IdxLeg { .. } => panic!("Batch must not nest IdxLeg"),
                Op::QueryOp { .. } => panic!("Batch must not nest QueryOp"),
                Op::Read { .. } | Op::Write { .. } | Op::Apply { .. } | Op::ApplyNs { .. } => {}
            }
        }
    }
    if let Op::ApplyNs { ns, .. } = op {
        assert!(*ns >= APPLY_NS_MIN, "ApplyNs ns {ns} is a default namespace (rides Op::Apply)");
    }
    let start = begin_frame(op, out);
    encode_payload(op, out);
    finish_frame(out, start);
}

/// The bytes [`encode`] appends for `op`, measured without writing them: a
/// sender charges a request's frame to its account before it stages it
/// (ADR-0212 D7). The same two-level walk as the encoder, each field's
/// width as `encode_leaf_payload` writes it; the round-trip tests hold the
/// two to one length. The widths add by `saturating_add` (ADR-0165 D1,
/// refuse): every operand is the length of bytes in memory or a constant,
/// so the sum stays far below `usize::MAX`, which no frame could reach.
#[must_use]
pub fn encoded_len(op: &Op<'_>) -> usize {
    let Op::Batch { ops } = op else { return HEADER_LEN.saturating_add(leaf_payload_len(op)) };
    let mut len = HEADER_LEN.saturating_add(varint_len(ops.len() as u64));
    for nested in ops {
        len = len.saturating_add(HEADER_LEN).saturating_add(leaf_payload_len(nested));
    }
    len
}

/// The payload bytes `encode_leaf_payload` writes for `op`.
fn leaf_payload_len(op: &Op<'_>) -> usize {
    // token u64, slot u16, cmd u8
    const APPLY_FIXED: usize = 8 + 2 + 1;
    match op {
        Op::Read { key, .. } => (8usize + 2).saturating_add(bytes_len(key)),
        Op::Write { key, value, expire_at, .. } => {
            let expire = if expire_at.is_some() { 1 + 8 } else { 1 };
            (8usize + 2 + 1)
                .saturating_add(expire)
                .saturating_add(bytes_len(key))
                .saturating_add(bytes_len(value))
        }
        Op::Apply { args, .. } => APPLY_FIXED.saturating_add(args_len(args)),
        Op::ApplyNs { args, .. } => (APPLY_FIXED + 4).saturating_add(args_len(args)),
        Op::Batch { .. } => 0,
        Op::Reply { outcome, .. } => 8usize.saturating_add(outcome_len(outcome)),
        Op::AdoptConn { .. } => 8 + 4,
        Op::StreamStep { .. } => STREAM_FIXED + 1,
        Op::StreamResult { result, .. } => match result {
            StreamResult::Chunk(chunk) => {
                crate::limits::STREAM_RESULT_HEADER_BYTES.saturating_add(chunk.bytes.len())
            }
            StreamResult::Cancelled | StreamResult::Stale | StreamResult::Kept => STREAM_FIXED + 1,
            StreamResult::Released(_) => STREAM_FIXED + 1 + 1,
        },
        Op::IdxLeg { leg, .. } => (8usize + 1).saturating_add(idx_leg_len(leg)),
        Op::QueryOp { leg, .. } => (8usize + 1).saturating_add(query_leg_len(leg)),
    }
}

fn query_leg_len(leg: &QueryLeg<'_>) -> usize {
    match leg {
        QueryLeg::Range { program, resume, .. } => {
            let resume = resume.map_or(0, |r| bytes_len(r.key).saturating_add(bytes_len(r.pk)));
            (1usize + 4 + 4).saturating_add(bytes_len(program)).saturating_add(resume)
        }
        QueryLeg::Count { program, resume, .. } => {
            let resume = resume.map_or(0, |r| r.encoded_len());
            (1usize + 4).saturating_add(bytes_len(program)).saturating_add(resume)
        }
        QueryLeg::Fetch { program, at } => {
            let at = at.map_or(0, |at| at.encoded_len());
            1usize.saturating_add(bytes_len(program)).saturating_add(at)
        }
        // `at`'s measure holds its tag byte.
        QueryLeg::Scan { program, at, .. } => {
            (4usize + 4).saturating_add(bytes_len(program)).saturating_add(scan::scan_at_len(*at))
        }
    }
}

fn idx_leg_len(leg: &IdxLeg<'_>) -> usize {
    match leg {
        IdxLeg::ValidateCreate { name, program, .. } => {
            (4usize + 8 + 4 + 1).saturating_add(bytes_len(name)).saturating_add(bytes_len(program))
        }
        IdxLeg::ValidateDrop { .. } => 4 + 8,
        IdxLeg::ValidateRebuild { .. } | IdxLeg::Apply { .. } => 4 + 8 + 8,
        IdxLeg::Release | IdxLeg::List => 0,
    }
}

/// A progress op's fixed fields: the progress token, the stream (request
/// token and generation) and the sequence, each a little-endian `u64`.
const STREAM_FIXED: usize = 8 + 8 + 8 + 8;

fn args_len(args: &ApplyArgs<'_>) -> usize {
    let mut len = varint_len(args.len() as u64);
    for arg in args.as_slice() {
        len = len.saturating_add(bytes_len(arg));
    }
    len
}

fn bytes_len(bytes: &[u8]) -> usize {
    varint_len(bytes.len() as u64).saturating_add(bytes.len())
}

fn outcome_len(outcome: &Outcome<'_>) -> usize {
    match outcome {
        Outcome::Ok | Outcome::Nil => 1,
        Outcome::Bytes(bytes) | Outcome::ErrorReply(bytes) => {
            1usize.saturating_add(bytes_len(bytes))
        }
        Outcome::Int(_) => 1 + 8,
        Outcome::Bool(_) => 1 + 1,
        Outcome::Err(_) => 1 + 2,
        Outcome::StreamReady { .. } => 1 + 8 + 8 + 1 + 8,
    }
}

/// The LEB128 width of `v`: one byte for every 7 bits, at least one.
const fn varint_len(v: u64) -> usize {
    // `v | 1` is not zero, so its log is at most 63 and the width at most 10.
    (((v | 1).ilog2() / 7) as usize).saturating_add(1)
}

/// Writes the header with a `len` placeholder; returns the frame start.
fn begin_frame(op: &Op<'_>, out: &mut Vec<u8>) -> usize {
    let start = out.len();
    let flags = op.header_flags().to_le_bytes();
    // The length is `finish_frame`'s.
    let header = [CODEC_VERSION, op.opcode(), flags[0], flags[1], 0, 0, 0, 0];
    out.extend_from_slice(&header);
    start
}

/// Patches the `len` field once the payload is written.
fn finish_frame(out: &mut [u8], start: usize) {
    // `begin_frame` wrote the header at `start`; the payload follows it.
    let (header, payload) = out[start..].split_at_mut(HEADER_LEN);
    let len = u32::try_from(payload.len()).expect("fabric frame payload exceeds u32::MAX");
    header[4..8].copy_from_slice(&len.to_le_bytes());
}

/// A `Batch` payload is a loop of framed leaves — one level, never a
/// self-call (ADR-0125 A4: encoder and decoder are both two-level walks).
fn encode_payload(op: &Op<'_>, out: &mut Vec<u8>) {
    let Op::Batch { ops } = op else { return encode_leaf_payload(op, out) };
    varint::encode_u64(ops.len() as u64, out);
    for nested in ops {
        let start = begin_frame(nested, out);
        encode_leaf_payload(nested, out);
        finish_frame(out, start);
    }
}

fn encode_leaf_payload(op: &Op<'_>, out: &mut Vec<u8>) {
    match op {
        Op::Read { token, slot, key } => {
            out.extend_from_slice(&token.0.to_le_bytes());
            out.extend_from_slice(&slot.get().to_le_bytes());
            encode_bytes(key, out);
        }
        Op::Write { token, slot, key, value, expire_at, flags } => {
            out.extend_from_slice(&token.0.to_le_bytes());
            out.extend_from_slice(&slot.get().to_le_bytes());
            out.push(flags.bits());
            match expire_at {
                None => out.push(EXPIRE_NONE),
                Some(at) => {
                    out.push(EXPIRE_AT);
                    out.extend_from_slice(&at.0.to_le_bytes());
                }
            }
            encode_bytes(key, out);
            encode_bytes(value, out);
        }
        Op::Apply { token, slot, cmd, args, .. } => {
            out.extend_from_slice(&token.0.to_le_bytes());
            out.extend_from_slice(&slot.get().to_le_bytes());
            out.push(*cmd);
            varint::encode_u64(args.len() as u64, out);
            for arg in args.as_slice() {
                encode_bytes(arg, out);
            }
        }
        Op::ApplyNs { token, slot, cmd, ns, args, .. } => {
            out.extend_from_slice(&token.0.to_le_bytes());
            out.extend_from_slice(&slot.get().to_le_bytes());
            out.push(*cmd);
            out.extend_from_slice(&ns.to_le_bytes());
            varint::encode_u64(args.len() as u64, out);
            for arg in args.as_slice() {
                encode_bytes(arg, out);
            }
        }
        Op::Batch { .. } => unreachable!("encode refused a nested batch before writing"),
        Op::Reply { token, outcome } => {
            out.extend_from_slice(&token.0.to_le_bytes());
            encode_outcome(outcome, out);
        }
        Op::AdoptConn { token, fd } => {
            out.extend_from_slice(&token.0.to_le_bytes());
            out.extend_from_slice(&fd.to_le_bytes());
        }
        Op::StreamStep { progress, stream, sequence, action } => {
            encode_stream_fixed(*progress, *stream, *sequence, out);
            out.push(match action {
                StreamAction::Next => STEP_NEXT,
                StreamAction::Cancel => STEP_CANCEL,
                StreamAction::Keep => STEP_KEEP,
            });
        }
        Op::StreamResult { progress, stream, sequence, result } => {
            encode_stream_fixed(*progress, *stream, *sequence, out);
            encode_stream_result(result, out);
        }
        Op::IdxLeg { token, leg } => {
            out.extend_from_slice(&token.0.to_le_bytes());
            encode_idx_leg(leg, out);
        }
        Op::QueryOp { token, leg } => encode_query_leg(*token, leg, out),
    }
}

fn encode_query_leg(token: FabricToken, leg: &QueryLeg<'_>, out: &mut Vec<u8>) {
    out.extend_from_slice(&token.0.to_le_bytes());
    match *leg {
        QueryLeg::Range { program, resume, items, limit } => {
            out.push(QUERY_LEG_RANGE);
            encode_bytes(program, out);
            match resume {
                None => out.push(RESUME_NONE),
                Some(QueryResume { seek, key, pk }) => {
                    out.push(match seek {
                        QuerySeek::After => RESUME_AFTER,
                        QuerySeek::At => RESUME_AT,
                        QuerySeek::Within => RESUME_WITHIN,
                    });
                    encode_bytes(key, out);
                    encode_bytes(pk, out);
                }
            }
            out.extend_from_slice(&items.get().to_le_bytes());
            out.extend_from_slice(&limit.map_or(0, NonZeroU32::get).to_le_bytes());
        }
        QueryLeg::Count { program, resume, bound } => {
            out.push(QUERY_LEG_COUNT);
            encode_bytes(program, out);
            encode_optional_position(resume, out);
            out.extend_from_slice(&bound.get().to_le_bytes());
        }
        QueryLeg::Fetch { program, at } => {
            out.push(QUERY_LEG_FETCH);
            encode_bytes(program, out);
            encode_optional_position(at, out);
        }
        QueryLeg::Scan { program, at, work, items } => {
            out.push(QUERY_LEG_SCAN);
            encode_bytes(program, out);
            scan::encode_scan_at(at, out);
            out.extend_from_slice(&work.get().to_le_bytes());
            out.extend_from_slice(&items.map_or(0, NonZeroU32::get).to_le_bytes());
        }
    }
}

/// A count leg's resume or a fetch's record: `RESUME_NONE`, or
/// `RESUME_AFTER` and the position. One writer for both kinds (ADR-0237
/// D8.1); on a fetch the tag reads "a position follows" and seeks nothing.
fn encode_optional_position(position: Option<LegPosition<'_>>, out: &mut Vec<u8>) {
    match position {
        None => out.push(RESUME_NONE),
        Some(at) => {
            out.push(RESUME_AFTER);
            encode_position(at, out);
        }
    }
}

/// Appends `page`'s bytes to `out`: its end, its frontier, then its items.
/// The whole-reply form of [`PageReplyWriter`], the layout's one writer: a
/// gap of exactly the head's length, so the head lands where it starts.
pub fn encode_page_reply(page: &PageReply<'_>, out: &mut Vec<u8>) {
    debug_assert_eq!(page_shape(page), Ok(()), "a leg's page has its shape");
    let base = out.len();
    let head = page_head_len(page.frontier, page.items.len());
    // The whole form's items are in hand: it charges no allowance of its own.
    let mut writer = PageReplyWriter::begin(out, head, usize::MAX);
    for item in &page.items {
        let written = match item.body {
            ItemBody::Inline(bytes) => writer
                .inline_item(item.at, bytes.len(), |out| {
                    out.extend_from_slice(bytes);
                    Ok::<(), core::convert::Infallible>(())
                })
                .is_ok(),
            ItemBody::Stub { stored_len } => writer.stub_item(item.at, stored_len).is_ok(),
        };
        debug_assert!(written, "a page of its shape is written whole");
    }
    let start = writer.finish(page.end, page.frontier);
    debug_assert_eq!(start, Ok(base), "an exact gap holds the head where the reply starts");
}

/// A leg's page reply written in steps into one frame the caller reuses
/// (ADR-0237 D6.2): a gap for the head, then each item as the leg consumes
/// it, its stored bytes appended by their owner straight into the frame;
/// then the head (end, frontier, item count), known last, right-aligned in
/// the gap. The reply is `out[start..]`, `start` the head's first byte, in
/// [`encode_page_reply`]'s layout, which [`decode_page_reply`] reads.
///
/// The writer holds the items' allowance (ADR-0142 A1.3): an item, a stub
/// included, is charged its encoded bytes before a byte of it is written,
/// and one past the allowance is refused, typed. So a reply whose caller
/// sized the gap and the allowance to one chunk cannot be written past it.
/// An inline item's body is written by its owner inside the writer's call
/// and measured there against the length its prefix states, so no reply
/// states a body other than the one it carries.
pub struct PageReplyWriter<'b> {
    out: &'b mut Vec<u8>,
    /// The gap's first byte in `out`, and the first byte past it.
    base: usize,
    gap_end: usize,
    /// The items' bytes the reply may still carry.
    room: usize,
    items: usize,
    stub: bool,
}

/// The head did not fit the gap [`PageReplyWriter::begin`] left: the
/// caller's head bound is not the frontier's. The frame is not a reply.
#[derive(Copy, Clone, PartialEq, Eq, Debug)]
pub struct HeadOverGap;

/// An item the step writer refused before writing a byte of it.
#[derive(Copy, Clone, PartialEq, Eq, Debug)]
pub enum ItemRefused {
    /// Its encoded bytes are past the items' allowance left.
    OverAllowance,
    /// A stub beside another item: a stub is its page's one item (ADR-0141
    /// D4), the leg's first match over its allowance.
    NotAlone,
}

/// An inline item the step writer holds no part of: the frame is cut back
/// to its first byte and its charge returned, so the frame holds the items
/// before it.
#[derive(Copy, Clone, PartialEq, Eq, Debug)]
pub enum InlineRefused<E> {
    /// Refused before a byte of it was written.
    Item(ItemRefused),
    /// Its owner's write failed.
    Write(E),
    /// Its owner wrote other than the length its prefix states: the reply
    /// would state a body it does not carry.
    BodyLength,
}

impl<'b> PageReplyWriter<'b> {
    /// A writer that appends to `out` behind a gap of `head_bytes_max`, the
    /// longest head the caller's leg can end with, whose items may carry
    /// `items_bytes_max` encoded bytes.
    pub fn begin(
        out: &'b mut Vec<u8>,
        head_bytes_max: usize,
        items_bytes_max: usize,
    ) -> PageReplyWriter<'b> {
        debug_assert!(head_bytes_max <= PAGE_HEAD_BYTES_MAX, "a head is inside one chunk");
        let base = out.len();
        // Saturation is unreachable: `out` is a `Vec` (at most `isize::MAX`
        // bytes) and the gap at most `PAGE_HEAD_BYTES_MAX`.
        let gap_end = base.saturating_add(head_bytes_max);
        out.resize(gap_end, 0);
        let room = items_bytes_max;
        PageReplyWriter { out, base, gap_end, room, items: 0, stub: false }
    }

    /// An inline item at `at` whose stored bytes are `stored_len` long: its
    /// position, tag and length are written, then `body` appends the stored
    /// bytes to the frame and is measured against `stored_len`, one
    /// subtraction an item, in every build.
    ///
    /// # Errors
    /// [`InlineRefused`]: the item is past the allowance or follows a stub
    /// (nothing of it written), or `body` failed or wrote another length
    /// (the item cut back). An owner that cuts the frame below the item's
    /// first byte spoils the items before it, and the frame is no reply.
    pub fn inline_item<E>(
        &mut self,
        at: LegPosition<'_>,
        stored_len: usize,
        body: impl FnOnce(&mut Vec<u8>) -> Result<(), E>,
    ) -> Result<(), InlineRefused<E>> {
        let room = self.room;
        self.charge(page_item_len(at.key.len(), at.pk.len(), Some(stored_len)), self.stub)
            .map_err(InlineRefused::Item)?;
        let item_start = self.out.len();
        encode_position(at, self.out);
        self.out.push(ITEM_INLINE);
        varint::encode_u64(stored_len as u64, self.out);
        let body_start = self.out.len();
        let refused = match body(self.out) {
            Err(error) => InlineRefused::Write(error),
            Ok(()) => {
                let written = self.out.len().checked_sub(body_start);
                // The plant: the body is taken at its word, so the reply
                // states a length its body does not carry.
                if written == Some(stored_len) || cfg!(inf_canary_page_body_unchecked) {
                    self.count();
                    return Ok(());
                }
                InlineRefused::BodyLength
            }
        };
        self.out.truncate(item_start);
        self.room = room;
        Err(refused)
    }

    /// A stub at `at`: its position and stored length alone.
    ///
    /// # Errors
    /// [`ItemRefused`]: the page holds an item, or the stub is past the
    /// allowance; nothing of it is written.
    pub fn stub_item(&mut self, at: LegPosition<'_>, stored_len: u64) -> Result<(), ItemRefused> {
        self.charge(page_item_len(at.key.len(), at.pk.len(), None), self.items > 0)?;
        encode_position(at, self.out);
        self.out.push(ITEM_STUB);
        self.out.extend_from_slice(&stored_len.to_le_bytes());
        self.count();
        self.stub = true;
        Ok(())
    }

    /// Charges an item's `len` encoded bytes to the allowance, unless it may
    /// not stand beside the page's other items (`crowded`).
    fn charge(&mut self, len: usize, crowded: bool) -> Result<(), ItemRefused> {
        // The plant: a stub stands beside the page's items.
        if crowded && !cfg!(inf_canary_page_stub_crowded) {
            return Err(ItemRefused::NotAlone);
        }
        // The plant: the allowance is not charged, so an item past it is written.
        if cfg!(inf_canary_page_allowance_uncharged) {
            return Ok(());
        }
        self.room = self.room.checked_sub(len).ok_or(ItemRefused::OverAllowance)?;
        Ok(())
    }

    /// Writes the head right-aligned in the gap and returns the reply's
    /// first byte in `out`.
    ///
    /// # Errors
    /// [`HeadOverGap`] when the head is longer than the gap.
    pub fn finish(
        self,
        end: LegEnd,
        frontier: Option<LegPosition<'_>>,
    ) -> Result<usize, HeadOverGap> {
        debug_assert_eq!(
            head_shape(end, frontier.is_some(), self.items, usize::from(self.stub)),
            Ok(()),
            "a leg's page has its shape"
        );
        let items = self.items;
        self.place_head(page_head_len(frontier, items), |out| {
            out.push(end_tag(end));
            match frontier {
                None => out.push(FRONTIER_NONE),
                Some(at) => {
                    out.push(FRONTIER_SOME);
                    encode_position(at, out);
                }
            }
            varint::encode_u64(items as u64, out);
        })
    }

    /// Writes a head of `head_len` bytes by `write` right-aligned in the
    /// gap, a page's or a scan reply's, and returns the reply's first byte.
    fn place_head(
        self,
        head_len: usize,
        write: impl FnOnce(&mut Vec<u8>),
    ) -> Result<usize, HeadOverGap> {
        let tail = self.out.len();
        let start = self.gap_end.checked_sub(head_len);
        let Some(start) = start.filter(|&start| start >= self.base) else {
            return Err(HeadOverGap);
        };
        // The plant: the head at the gap's first byte, so the gap's spare
        // bytes stand between it and the items.
        let start = if cfg!(inf_canary_page_head_left_aligned) { self.base } else { start };
        write(self.out);
        debug_assert_eq!(self.out.len().checked_sub(tail), Some(head_len), "the head's length");
        self.out.copy_within(tail.., start);
        self.out.truncate(tail);
        Ok(start)
    }

    /// One more item.
    #[allow(
        clippy::arithmetic_side_effects,
        reason = "bound: each item is at least a byte of `out`, a `Vec` of at most `isize::MAX`"
    )]
    fn count(&mut self) {
        self.items += 1;
    }
}

fn end_tag(end: LegEnd) -> u8 {
    match end {
        LegEnd::Exhausted => LEG_END_EXHAUSTED,
        LegEnd::Limit => LEG_END_LIMIT,
        LegEnd::Budget => LEG_END_BUDGET,
        LegEnd::Refused(LegRefusal::Unbound) => LEG_END_UNBOUND,
        LegEnd::Refused(LegRefusal::NotReady) => LEG_END_NOT_READY,
        LegEnd::Refused(LegRefusal::CapacityBusy) => LEG_END_CAPACITY_BUSY,
        LegEnd::Refused(LegRefusal::LimitReached) => LEG_END_LIMIT_REACHED,
    }
}

/// The bytes of a page reply's head: its end and frontier tags, the
/// frontier, and the item count's varint.
fn page_head_len(frontier: Option<LegPosition<'_>>, items: usize) -> usize {
    let frontier = frontier.map_or(0, |at| at.encoded_len());
    (1usize + 1).saturating_add(frontier).saturating_add(varint_len(items as u64))
}

/// The bytes [`encode_page_reply`] writes for `page`.
#[must_use]
pub fn page_reply_len(page: &PageReply<'_>) -> usize {
    let mut len = page_head_len(page.frontier, page.items.len());
    for item in &page.items {
        len = len.saturating_add(item.encoded_len());
    }
    len
}

fn encode_position(at: LegPosition<'_>, out: &mut Vec<u8>) {
    encode_bytes(at.key, out);
    encode_bytes(at.pk, out);
}

fn encode_idx_leg(leg: &IdxLeg<'_>, out: &mut Vec<u8>) {
    match *leg {
        IdxLeg::ValidateCreate { id, generation, ns, key_type, name, program } => {
            out.push(IDX_LEG_VALIDATE_CREATE);
            out.extend_from_slice(&id.to_le_bytes());
            out.extend_from_slice(&generation.to_le_bytes());
            out.extend_from_slice(&ns.to_le_bytes());
            out.push(key_type);
            encode_bytes(name, out);
            encode_bytes(program, out);
        }
        IdxLeg::ValidateDrop { id, generation } => {
            out.push(IDX_LEG_VALIDATE_DROP);
            out.extend_from_slice(&id.to_le_bytes());
            out.extend_from_slice(&generation.to_le_bytes());
        }
        IdxLeg::ValidateRebuild { id, old, new } => {
            out.push(IDX_LEG_VALIDATE_REBUILD);
            out.extend_from_slice(&id.to_le_bytes());
            out.extend_from_slice(&old.to_le_bytes());
            out.extend_from_slice(&new.to_le_bytes());
        }
        IdxLeg::Apply { id, generation, epoch } => {
            out.push(IDX_LEG_APPLY);
            out.extend_from_slice(&id.to_le_bytes());
            out.extend_from_slice(&generation.to_le_bytes());
            out.extend_from_slice(&epoch.to_le_bytes());
        }
        IdxLeg::Release => out.push(IDX_LEG_RELEASE),
        IdxLeg::List => out.push(IDX_LEG_LIST),
    }
}

fn encode_stream_result(result: &StreamResult<'_>, out: &mut Vec<u8>) {
    match result {
        StreamResult::Chunk(chunk) => {
            out.push(RESULT_CHUNK);
            out.push(u8::from(chunk.last));
            out.extend_from_slice(&chunk.wire_len().to_le_bytes());
            out.extend_from_slice(chunk.bytes);
        }
        StreamResult::Cancelled => out.push(RESULT_CANCELLED),
        StreamResult::Stale => out.push(RESULT_STALE),
        StreamResult::Released(cause) => {
            out.push(RESULT_RELEASED);
            out.push(match cause {
                ReleaseCause::Capacity => CAUSE_CAPACITY,
                ReleaseCause::Changed => CAUSE_CHANGED,
            });
        }
        StreamResult::Kept => out.push(RESULT_KEPT),
    }
}

const STEP_NEXT: u8 = 0;
const STEP_CANCEL: u8 = 1;
const STEP_KEEP: u8 = 2;
const RESULT_CHUNK: u8 = 0;
const RESULT_CANCELLED: u8 = 1;
const RESULT_STALE: u8 = 2;
const RESULT_RELEASED: u8 = 3;
const RESULT_KEPT: u8 = 4;
const CAUSE_CAPACITY: u8 = 0;
const CAUSE_CHANGED: u8 = 1;

fn encode_stream_id(stream: StreamId, out: &mut Vec<u8>) {
    out.extend_from_slice(&stream.request_token.0.to_le_bytes());
    out.extend_from_slice(&stream.owner_generation.get().to_le_bytes());
}

fn encode_stream_fixed(
    progress: ProgressToken,
    stream: StreamId,
    sequence: u64,
    out: &mut Vec<u8>,
) {
    out.extend_from_slice(&progress.0.to_le_bytes());
    encode_stream_id(stream, out);
    out.extend_from_slice(&sequence.to_le_bytes());
}

fn encode_bytes(bytes: &[u8], out: &mut Vec<u8>) {
    varint::encode_u64(bytes.len() as u64, out);
    out.extend_from_slice(bytes);
}

fn encode_outcome(outcome: &Outcome<'_>, out: &mut Vec<u8>) {
    match outcome {
        Outcome::Ok => out.push(OUTCOME_OK),
        Outcome::Bytes(bytes) => {
            out.push(OUTCOME_BYTES);
            encode_bytes(bytes, out);
        }
        Outcome::ErrorReply(bytes) => {
            out.push(OUTCOME_ERROR_REPLY);
            encode_bytes(bytes, out);
        }
        Outcome::Int(v) => {
            out.push(OUTCOME_INT);
            out.extend_from_slice(&v.to_le_bytes());
        }
        Outcome::Nil => out.push(OUTCOME_NIL),
        Outcome::Bool(b) => {
            out.push(OUTCOME_BOOL);
            out.push(u8::from(*b));
        }
        Outcome::Err(code) => {
            out.push(OUTCOME_ERR);
            out.extend_from_slice(&code.to_u16().to_le_bytes());
        }
        Outcome::StreamReady { stream, length } => {
            out.push(OUTCOME_STREAM_READY);
            encode_stream_id(*stream, out);
            let (measured, length) = match length {
                StreamLength::Unmeasured => (0u8, 0u64),
                StreamLength::Measured(length) => (1, *length),
            };
            out.push(measured);
            out.extend_from_slice(&length.to_le_bytes());
        }
    }
}

/// Decodes exactly one frame; all byte payloads borrow from `frame`.
///
/// Total over arbitrary input: every failure is a typed [`CodecError`] —
/// unknown versions/opcodes, truncated frames, lengths exceeding the buffer,
/// reserved flags, and trailing bytes are all rejected.
///
/// # Errors
///
/// Returns the first [`CodecError`] encountered, including
/// [`CodecError::TrailingBytes`] when `frame` extends past the encoded frame.
pub fn decode(frame: &[u8]) -> Result<Op<'_>, CodecError> {
    let (op, used) = decode_frame(frame)?;
    if used != frame.len() {
        return Err(CodecError::TrailingBytes);
    }
    Ok(op)
}

/// Decodes one frame from the front of `buf`, returning the op and the
/// bytes consumed — the transport-packing entry (M0-R1): a ring slot may
/// carry several concatenated frames, each self-delimiting via the header
/// `len`. The frame *format* is exactly [`decode`]'s; only the
/// one-frame-per-buffer expectation is relaxed.
///
/// # Errors
/// Same conditions as [`decode`], except trailing bytes are the caller's
/// remaining frames, not an error.
pub fn decode_prefix(buf: &[u8]) -> Result<(Op<'_>, usize), CodecError> {
    decode_frame(buf)
}

/// Decodes one frame from the front of `buf`; returns the op and the
/// bytes consumed. A `Batch` payload is a loop over [`decode_leaf`] —
/// one level, never a self-call, so the decoder is iterative as
/// INFINITY_STYLE requires (ADR-0125 A4); the codec's nesting rule is
/// enforced where a leaf meets `OP_BATCH`.
fn decode_frame(buf: &[u8]) -> Result<(Op<'_>, usize), CodecError> {
    let header = decode_header(buf)?;
    if header.opcode != OP_BATCH {
        let op = decode_leaf(header)?;
        return Ok((op, header.end));
    }
    let mut reader = Reader { buf: header.payload };
    let count = reader.varint()?;
    if count > MAX_BATCH_OPS as u64 {
        return Err(CodecError::TooManyBatchOps(count));
    }
    let capacity = usize::try_from(count).map_err(|_| CodecError::TooManyBatchOps(count))?;
    let mut ops = Vec::with_capacity(capacity);
    for _ in 0..count {
        let inner = decode_header(reader.buf)?;
        if inner.opcode == OP_BATCH {
            return Err(CodecError::NestedBatch);
        }
        let nested_op = decode_leaf(inner)?;
        if matches!(nested_op, Op::Reply { .. }) {
            return Err(CodecError::ReplyInBatch);
        }
        if matches!(nested_op, Op::AdoptConn { .. }) {
            return Err(CodecError::AdoptConnInBatch);
        }
        if matches!(nested_op, Op::StreamStep { .. } | Op::StreamResult { .. }) {
            return Err(CodecError::ProgressInBatch);
        }
        if matches!(nested_op, Op::IdxLeg { .. }) {
            return Err(CodecError::IdxLegInBatch);
        }
        if matches!(nested_op, Op::QueryOp { .. }) {
            return Err(CodecError::QueryOpInBatch);
        }
        reader.buf = &reader.buf[inner.end..];
        ops.push(nested_op);
    }
    if !reader.buf.is_empty() {
        return Err(CodecError::TrailingBytes);
    }
    Ok((Op::Batch { ops }, header.end))
}

/// One validated frame header: the opcode, its flags (the program bit and an
/// `ApplyNs`'s lane number), and the payload it delimits; `end` is the frame's
/// total length in the buffer.
#[derive(Clone, Copy)]
struct FrameHeader<'a> {
    opcode: u8,
    flags: u16,
    payload: &'a [u8],
    end: usize,
}

fn decode_header(buf: &[u8]) -> Result<FrameHeader<'_>, CodecError> {
    if buf.len() < HEADER_LEN {
        return Err(CodecError::Truncated);
    }
    let version = buf[0];
    if version != CODEC_VERSION {
        return Err(CodecError::UnknownVersion(version));
    }
    let opcode = buf[1];
    let flags = u16::from_le_bytes([buf[2], buf[3]]);
    if flags != 0 && opcode != OP_APPLY_NS {
        if flags != FLAG_PROGRAM {
            return Err(CodecError::ReservedFlags(flags));
        }
        if opcode != OP_APPLY {
            return Err(CodecError::FlagNotApplicable(opcode));
        }
    }
    let len = u32::from_le_bytes([buf[4], buf[5], buf[6], buf[7]]) as usize;
    let end = HEADER_LEN.checked_add(len).ok_or(CodecError::Truncated)?;
    let payload = buf.get(HEADER_LEN..end).ok_or(CodecError::Truncated)?;
    Ok(FrameHeader { opcode, flags, payload, end })
}

/// Decodes a non-batch payload; the caller has already routed `OP_BATCH`.
fn decode_leaf(header: FrameHeader<'_>) -> Result<Op<'_>, CodecError> {
    let FrameHeader { opcode, flags, payload, .. } = header;
    let program = flags & FLAG_PROGRAM != 0;
    let mut reader = Reader { buf: payload };
    let op = match opcode {
        OP_READ => {
            let token = reader.token()?;
            let slot = reader.slot()?;
            let key = reader.bytes()?;
            Op::Read { token, slot, key }
        }
        OP_WRITE => {
            let token = reader.token()?;
            let slot = reader.slot()?;
            let flags = WriteFlags::from_bits(reader.u8()?).ok_or_else(|| {
                CodecError::InvalidWriteFlags(payload[10]) // byte just read
            })?;
            let expire_at = match reader.u8()? {
                EXPIRE_NONE => None,
                EXPIRE_AT => Some(Nanos(reader.u64_le()?)),
                tag => return Err(CodecError::InvalidTag(tag)),
            };
            let key = reader.bytes()?;
            let value = reader.bytes()?;
            Op::Write { token, slot, key, value, expire_at, flags }
        }
        OP_APPLY => {
            let token = reader.token()?;
            let slot = reader.slot()?;
            let cmd = reader.u8()?;
            let args = reader.apply_args()?;
            Op::Apply { token, slot, cmd, args, program }
        }
        OP_APPLY_NS => {
            let token = reader.token()?;
            let slot = reader.slot()?;
            let cmd = reader.u8()?;
            let ns = reader.u32_le()?;
            if ns < APPLY_NS_MIN {
                return Err(CodecError::ApplyNsDefault(ns));
            }
            let args = reader.apply_args()?;
            let lane = LaneNumber::from_flags(flags);
            Op::ApplyNs { token, slot, cmd, ns, args, program, lane }
        }
        OP_BATCH => return Err(CodecError::NestedBatch),
        OP_REPLY => {
            let token = reader.token()?;
            let outcome = reader.outcome()?;
            Op::Reply { token, outcome }
        }
        OP_ADOPT_CONN => {
            let token = reader.token()?;
            let fd = reader.u32_le()?;
            Op::AdoptConn { token, fd }
        }
        OP_STREAM_STEP => reader.stream_step()?,
        OP_STREAM_RESULT => {
            let (progress, stream, sequence) = reader.stream_fixed()?;
            let result = reader.stream_result()?;
            Op::StreamResult { progress, stream, sequence, result }
        }
        // A struct expression evaluates its fields in the order written:
        // the token, then the leg.
        OP_IDX_LEG => Op::IdxLeg { token: reader.token()?, leg: reader.idx_leg()? },
        OP_QUERY_OP => Op::QueryOp { token: reader.token()?, leg: reader.query_leg()? },
        other => return Err(CodecError::UnknownOp(other)),
    };
    if !reader.buf.is_empty() {
        return Err(CodecError::TrailingBytes);
    }
    Ok(op)
}

/// Decodes a query leg's answer, the bytes of its `Reply`. **Total**, as
/// [`decode`] is: any input parses or returns a typed [`CodecError`]. The
/// item list is sized only after the bytes prove they can carry that many
/// items, each at least one byte, so a hostile count is `Truncated`, never
/// an allocation.
///
/// # Errors
/// A typed [`CodecError`] for bytes that are not one page reply.
pub fn decode_page_reply(bytes: &[u8]) -> Result<PageReply<'_>, CodecError> {
    let mut reader = Reader { buf: bytes };
    let end = match reader.u8()? {
        LEG_END_EXHAUSTED => LegEnd::Exhausted,
        LEG_END_LIMIT => LegEnd::Limit,
        LEG_END_BUDGET => LegEnd::Budget,
        LEG_END_UNBOUND => LegEnd::Refused(LegRefusal::Unbound),
        LEG_END_CAPACITY_BUSY => LegEnd::Refused(LegRefusal::CapacityBusy),
        LEG_END_LIMIT_REACHED => LegEnd::Refused(LegRefusal::LimitReached),
        LEG_END_NOT_READY => LegEnd::Refused(LegRefusal::NotReady),
        other => return Err(CodecError::InvalidTag(other)),
    };
    let frontier = match reader.u8()? {
        FRONTIER_NONE => None,
        FRONTIER_SOME => Some(reader.position()?),
        other => return Err(CodecError::InvalidTag(other)),
    };
    let count = reader.varint()?;
    // Each item takes at least `PAGE_ITEM_BYTES_MIN` bytes, so a count the
    // bytes left cannot hold is refused before its items are allocated.
    let count = usize::try_from(count)
        .ok()
        .filter(|&count| count <= reader.buf.len() / PAGE_ITEM_BYTES_MIN)
        .ok_or(CodecError::Truncated)?;
    if matches!(end, LegEnd::Refused(_)) && (frontier.is_some() || count > 0) {
        return Err(CodecError::RefusedLegCarries);
    }
    let mut items = Vec::with_capacity(count);
    for _ in 0..count {
        let at = reader.position()?;
        let body = match reader.u8()? {
            ITEM_INLINE => ItemBody::Inline(reader.bytes()?),
            ITEM_STUB => ItemBody::Stub { stored_len: reader.u64_le()? },
            other => return Err(CodecError::InvalidTag(other)),
        };
        items.push(PageItem { at, body });
    }
    if !reader.buf.is_empty() {
        return Err(CodecError::TrailingBytes);
    }
    let page = PageReply { end, frontier, items };
    page_shape(&page)?;
    Ok(page)
}

/// Decodes a fetch leg's page (ADR-0237 D8.5), read by the record `at` the
/// fetch named: a stub's `(key, pk)`, or `(b"", key)` for a point. It is
/// [`decode_page_reply`] and its shape, then a fetch's own: no open end,
/// since a fetch reads one record, and nothing at another position than
/// `at`, at most one item. **Total**: any bytes and any `at` answer a page
/// or a typed error.
///
/// # Errors
/// [`decode_page_reply`]'s, then `FetchOpenEnd`, then `FetchOffRecord`.
pub fn decode_fetch_reply<'a>(
    bytes: &'a [u8],
    at: LegPosition<'_>,
) -> Result<PageReply<'a>, CodecError> {
    let page = decode_page_reply(bytes)?;
    match page.end {
        LegEnd::Budget | LegEnd::Limit => return Err(CodecError::FetchOpenEnd),
        LegEnd::Exhausted | LegEnd::Refused(_) => {}
    }
    // The plant: a page at another record passes, as one leg's would.
    let checked = !cfg!(inf_canary_fetch_reply_off_record);
    let off = |position: &LegPosition<'_>| position.key != at.key || position.pk != at.pk;
    let frontier_off = page.frontier.as_ref().is_some_and(off);
    let item_off = page.items.iter().any(|item| off(&item.at));
    if checked && (page.items.len() > 1 || frontier_off || item_off) {
        return Err(CodecError::FetchOffRecord);
    }
    Ok(page)
}

/// The shape a leg's page holds (ADR-0141 D4): an open end names its
/// frontier, items imply one, and a stub is the leg's one item, on which it
/// ended `Budget`. The decoder refuses another shape; the encoder asserts it.
fn page_shape(page: &PageReply<'_>) -> Result<(), CodecError> {
    let stubs = page.items.iter().filter(|item| matches!(item.body, ItemBody::Stub { .. }));
    head_shape(page.end, page.frontier.is_some(), page.items.len(), stubs.count())
}

/// [`page_shape`] over a head's facts, so the step writer asserts what the
/// decoder refuses. A refused leg carries no position.
fn head_shape(end: LegEnd, frontier: bool, items: usize, stubs: usize) -> Result<(), CodecError> {
    let open = match end {
        LegEnd::Budget | LegEnd::Limit => true,
        LegEnd::Exhausted | LegEnd::Refused(_) => false,
    };
    if matches!(end, LegEnd::Refused(_)) && (frontier || items > 0) {
        return Err(CodecError::RefusedLegCarries);
    }
    // The plant: an open end with no frontier passes, so the next page has
    // no place to resume.
    if open && !frontier && !cfg!(inf_canary_page_open_without_frontier) {
        return Err(CodecError::OpenLegWithoutFrontier);
    }
    if items > 0 && !frontier {
        return Err(CodecError::ItemsWithoutFrontier);
    }
    let alone = items == 1 && end == LegEnd::Budget;
    if stubs > 0 && !alone {
        return Err(CodecError::StubNotAlone);
    }
    Ok(())
}

/// Appends `reply`'s bytes to `out` (ADR-0237 D7.2): its end, its position
/// tag and the position, then `matched` and `examined`, each a
/// little-endian `u32`. The one writer of a count reply.
pub fn encode_count_reply(reply: &CountReply<'_>, out: &mut Vec<u8>) {
    debug_assert_eq!(count_shape(reply, None), Ok(()), "a count leg's shape");
    out.push(match reply.end {
        CountEnd::Exhausted => COUNT_END_EXHAUSTED,
        CountEnd::Budget => COUNT_END_BUDGET,
        CountEnd::Refused(LegRefusal::Unbound) => COUNT_END_UNBOUND,
        CountEnd::Refused(LegRefusal::NotReady) => COUNT_END_NOT_READY,
        CountEnd::Refused(LegRefusal::CapacityBusy) => COUNT_END_CAPACITY_BUSY,
        CountEnd::Refused(LegRefusal::LimitReached) => COUNT_END_LIMIT_REACHED,
    });
    match reply.position {
        None => out.push(FRONTIER_NONE),
        Some(at) => {
            out.push(FRONTIER_SOME);
            encode_position(at, out);
        }
    }
    out.extend_from_slice(&reply.matched.to_le_bytes());
    out.extend_from_slice(&reply.examined.to_le_bytes());
}

/// The bytes [`encode_count_reply`] writes for `reply`.
#[must_use]
pub fn count_reply_len(reply: &CountReply<'_>) -> usize {
    let position = reply.position.map_or(0, |at| at.encoded_len());
    (1usize + 1 + 4 + 4).saturating_add(position)
}

/// Decodes one count leg's reply, read under `bound`, the bound the leg was
/// sent. Total: any bytes and any bound answer a reply or a typed error; the
/// shape is fixed, so nothing is allocated.
///
/// # Errors
/// A typed [`CodecError`] for bytes that are not one count reply under
/// `bound`: the bytes first, then a refused leg that carries anything, a
/// count off its bound, and a count with no position (ADR-0237 D7.4).
pub fn decode_count_reply(bytes: &[u8], bound: NonZeroU32) -> Result<CountReply<'_>, CodecError> {
    let mut reader = Reader { buf: bytes };
    let end = match reader.u8()? {
        COUNT_END_EXHAUSTED => CountEnd::Exhausted,
        COUNT_END_BUDGET => CountEnd::Budget,
        COUNT_END_UNBOUND => CountEnd::Refused(LegRefusal::Unbound),
        COUNT_END_CAPACITY_BUSY => CountEnd::Refused(LegRefusal::CapacityBusy),
        COUNT_END_LIMIT_REACHED => CountEnd::Refused(LegRefusal::LimitReached),
        COUNT_END_NOT_READY => CountEnd::Refused(LegRefusal::NotReady),
        other => return Err(CodecError::InvalidTag(other)),
    };
    let position = match reader.u8()? {
        FRONTIER_NONE => None,
        FRONTIER_SOME => Some(reader.position()?),
        other => return Err(CodecError::InvalidTag(other)),
    };
    let matched = reader.u32_le()?;
    let examined = reader.u32_le()?;
    if !reader.buf.is_empty() {
        return Err(CodecError::TrailingBytes);
    }
    let reply = CountReply { end, position, matched, examined };
    count_shape(&reply, Some(bound))?;
    Ok(reply)
}

/// The shape a count leg answers (ADR-0237 D7.4), in the table's order: a
/// refused leg carries nothing; it examined at most its bound, and all of it
/// at `Budget`; a leg names a position exactly when it examined an entry;
/// it matched at most the records its entries denote. `bound` is the
/// decoder's; the encoder, which has none, asserts the rest.
fn count_shape(reply: &CountReply<'_>, bound: Option<NonZeroU32>) -> Result<(), CodecError> {
    let counted = reply.matched > 0 || reply.examined > 0;
    if matches!(reply.end, CountEnd::Refused(_)) && (reply.position.is_some() || counted) {
        return Err(CodecError::RefusedLegCarries);
    }
    if let Some(bound) = bound {
        let spent = reply.examined == bound.get();
        if reply.examined > bound.get() || (reply.end == CountEnd::Budget && !spent) {
            return Err(CodecError::ExaminedOffBound);
        }
    }
    if reply.position.is_some() != (reply.examined > 0) {
        return Err(CodecError::PositionOffExamined);
    }
    // A `u32` times a `u32` is a `u64` with room: `checked_mul` never refuses.
    let denoted = u64::from(reply.examined).checked_mul(u64::from(COUNT_ENTRY_MEMBERS_MAX));
    if denoted.is_none_or(|denoted| u64::from(reply.matched) > denoted) {
        return Err(CodecError::MatchedOverExamined);
    }
    Ok(())
}

/// Cursor over a frame payload; every read is bounds-checked and returns a
/// typed error on truncation.
struct Reader<'a> {
    buf: &'a [u8],
}

impl<'a> Reader<'a> {
    fn take(&mut self, n: usize) -> Result<&'a [u8], CodecError> {
        if self.buf.len() < n {
            return Err(CodecError::Truncated);
        }
        let (head, rest) = self.buf.split_at(n);
        self.buf = rest;
        Ok(head)
    }

    fn u8(&mut self) -> Result<u8, CodecError> {
        Ok(self.take(1)?[0])
    }

    fn u16_le(&mut self) -> Result<u16, CodecError> {
        let b = self.take(2)?;
        Ok(u16::from_le_bytes([b[0], b[1]]))
    }

    fn u32_le(&mut self) -> Result<u32, CodecError> {
        let b = self.take(4)?;
        Ok(u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
    }

    fn u64_le(&mut self) -> Result<u64, CodecError> {
        let b = self.take(8)?;
        Ok(u64::from_le_bytes([b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7]]))
    }

    fn i64_le(&mut self) -> Result<i64, CodecError> {
        Ok(self.u64_le()?.cast_signed())
    }

    fn varint(&mut self) -> Result<u64, CodecError> {
        let (value, used) = varint::decode_u64(self.buf).ok_or(CodecError::BadVarint)?;
        self.buf = &self.buf[used..];
        Ok(value)
    }

    fn bytes(&mut self) -> Result<&'a [u8], CodecError> {
        let len = self.varint()?;
        let len = usize::try_from(len).map_err(|_| CodecError::Truncated)?;
        self.take(len)
    }

    /// `argc` then `argc` byte slices. The spill table (ADR-0120 D2) is
    /// sized only after the frame proves it can carry that many slices
    /// — every slice costs at least its one-byte length — so a hostile
    /// argc is `Truncated`, never an allocation.
    fn apply_args(&mut self) -> Result<ApplyArgs<'a>, CodecError> {
        let argc = self.varint()?;
        if argc > MAX_APPLY_ARGS as u64 {
            return Err(CodecError::TooManyArgs(argc));
        }
        let len = u16::try_from(argc).map_err(|_| CodecError::TooManyArgs(argc))?;
        let argc = usize::from(len);
        if argc > self.buf.len() {
            return Err(CodecError::Truncated);
        }
        let mut inline: [&'a [u8]; MAX_INLINE_APPLY_ARGS] = [&[]; MAX_INLINE_APPLY_ARGS];
        let spill = if argc <= MAX_INLINE_APPLY_ARGS {
            for arg in inline.iter_mut().take(argc) {
                *arg = self.bytes()?;
            }
            Vec::new()
        } else {
            let mut spill = Vec::with_capacity(argc);
            for _ in 0..argc {
                spill.push(self.bytes()?);
            }
            spill
        };
        Ok(ApplyArgs { inline, len, spill })
    }

    /// An [`IdxLeg`]: its tag, then the fields its tag has.
    fn idx_leg(&mut self) -> Result<IdxLeg<'a>, CodecError> {
        Ok(match self.u8()? {
            IDX_LEG_VALIDATE_CREATE => IdxLeg::ValidateCreate {
                id: self.u32_le()?,
                generation: self.u64_le()?,
                ns: self.u32_le()?,
                key_type: self.u8()?,
                name: self.bytes()?,
                program: self.bytes()?,
            },
            IDX_LEG_APPLY => IdxLeg::Apply {
                id: self.u32_le()?,
                generation: self.u64_le()?,
                epoch: self.u64_le()?,
            },
            IDX_LEG_RELEASE => IdxLeg::Release,
            IDX_LEG_LIST => IdxLeg::List,
            IDX_LEG_VALIDATE_DROP => {
                IdxLeg::ValidateDrop { id: self.u32_le()?, generation: self.u64_le()? }
            }
            IDX_LEG_VALIDATE_REBUILD => IdxLeg::ValidateRebuild {
                id: self.u32_le()?,
                old: self.u64_le()?,
                new: self.u64_le()?,
            },
            other => return Err(CodecError::InvalidTag(other)),
        })
    }

    /// A [`QueryLeg`]: its tag, then the fields its tag has.
    fn query_leg(&mut self) -> Result<QueryLeg<'a>, CodecError> {
        match self.u8()? {
            QUERY_LEG_RANGE => {
                let program = self.bytes()?;
                let seek = match self.u8()? {
                    RESUME_NONE => None,
                    RESUME_AFTER => Some(QuerySeek::After),
                    RESUME_AT => Some(QuerySeek::At),
                    RESUME_WITHIN => Some(QuerySeek::Within),
                    other => return Err(CodecError::InvalidTag(other)),
                };
                let resume = match seek {
                    None => None,
                    Some(seek) => Some(QueryResume { seek, key: self.bytes()?, pk: self.bytes()? }),
                };
                let items = NonZeroU32::new(self.u32_le()?).ok_or(CodecError::ZeroItems)?;
                let limit = NonZeroU32::new(self.u32_le()?);
                Ok(QueryLeg::Range { program, resume, items, limit })
            }
            QUERY_LEG_COUNT => {
                let program = self.bytes()?;
                let resume = self.optional_position()?;
                let bound = NonZeroU32::new(self.u32_le()?).ok_or(CodecError::CountBound)?;
                Ok(QueryLeg::Count { program, resume, bound })
            }
            QUERY_LEG_FETCH => {
                let program = self.bytes()?;
                let at = self.optional_position()?;
                Ok(QueryLeg::Fetch { program, at })
            }
            QUERY_LEG_SCAN => {
                let program = self.bytes()?;
                let (at, work, items) = self.scan_leg_tail()?;
                Ok(QueryLeg::Scan { program, at, work, items })
            }
            other => Err(CodecError::InvalidTag(other)),
        }
    }

    /// A count leg's resume or a fetch's record (ADR-0237 D7.1, D8.1): a
    /// count leg seeks `After` by its kind and a fetch seeks nothing, so
    /// `RESUME_AT` and `RESUME_WITHIN` are neither's.
    fn optional_position(&mut self) -> Result<Option<LegPosition<'a>>, CodecError> {
        match self.u8()? {
            RESUME_NONE => Ok(None),
            RESUME_AFTER => Ok(Some(self.position()?)),
            other => Err(CodecError::InvalidTag(other)),
        }
    }

    fn position(&mut self) -> Result<LegPosition<'a>, CodecError> {
        Ok(LegPosition { key: self.bytes()?, pk: self.bytes()? })
    }

    fn token(&mut self) -> Result<FabricToken, CodecError> {
        Ok(FabricToken(self.u64_le()?))
    }

    fn slot(&mut self) -> Result<KeySlot, CodecError> {
        let raw = self.u16_le()?;
        KeySlot::new(raw).ok_or(CodecError::InvalidSlot(raw))
    }

    fn outcome(&mut self) -> Result<Outcome<'a>, CodecError> {
        match self.u8()? {
            OUTCOME_OK => Ok(Outcome::Ok),
            OUTCOME_BYTES => Ok(Outcome::Bytes(self.bytes()?)),
            OUTCOME_ERROR_REPLY => Ok(Outcome::ErrorReply(self.bytes()?)),
            OUTCOME_INT => Ok(Outcome::Int(self.i64_le()?)),
            OUTCOME_NIL => Ok(Outcome::Nil),
            OUTCOME_BOOL => match self.u8()? {
                0 => Ok(Outcome::Bool(false)),
                1 => Ok(Outcome::Bool(true)),
                tag => Err(CodecError::InvalidTag(tag)),
            },
            OUTCOME_ERR => Ok(Outcome::Err(ErrCode::from_u16(self.u16_le()?))),
            OUTCOME_STREAM_READY => {
                let stream = self.stream_id()?;
                let measured = self.u8()?;
                let length = self.u64_le()?;
                let length = match (measured, length) {
                    (0, 0) => StreamLength::Unmeasured,
                    (0, length) => return Err(CodecError::UnmeasuredLength(length)),
                    (1, length) => StreamLength::Measured(length),
                    (tag, _) => return Err(CodecError::InvalidTag(tag)),
                };
                Ok(Outcome::StreamReady { stream, length })
            }
            tag => Err(CodecError::InvalidTag(tag)),
        }
    }

    fn stream_id(&mut self) -> Result<StreamId, CodecError> {
        let request_token = self.token()?;
        let generation = NonZeroU64::new(self.u64_le()?).ok_or(CodecError::ZeroGeneration)?;
        Ok(StreamId { request_token, owner_generation: generation })
    }

    fn stream_fixed(&mut self) -> Result<(ProgressToken, StreamId, u64), CodecError> {
        let progress = ProgressToken(self.u64_le()?);
        let stream = self.stream_id()?;
        let sequence = self.u64_le()?;
        Ok((progress, stream, sequence))
    }

    fn stream_step(&mut self) -> Result<Op<'a>, CodecError> {
        let (progress, stream, sequence) = self.stream_fixed()?;
        let action = match self.u8()? {
            STEP_NEXT => StreamAction::Next,
            STEP_CANCEL => StreamAction::Cancel,
            STEP_KEEP => StreamAction::Keep,
            tag => return Err(CodecError::InvalidTag(tag)),
        };
        Ok(Op::StreamStep { progress, stream, sequence, action })
    }

    fn stream_result(&mut self) -> Result<StreamResult<'a>, CodecError> {
        match self.u8()? {
            RESULT_CHUNK => {
                let last = match self.u8()? {
                    0 => false,
                    1 => true,
                    tag => return Err(CodecError::InvalidTag(tag)),
                };
                let length = self.u32_le()?;
                if u64::from(length) > REPLY_CHUNK_BYTES_MAX as u64 {
                    return Err(CodecError::OversizedChunk(u64::from(length)));
                }
                let length = usize::try_from(length).map_err(|_| CodecError::Truncated)?;
                Ok(StreamResult::Chunk(Chunk::new(last, self.take(length)?)?))
            }
            RESULT_CANCELLED => Ok(StreamResult::Cancelled),
            RESULT_STALE => Ok(StreamResult::Stale),
            RESULT_RELEASED => match self.u8()? {
                CAUSE_CAPACITY => Ok(StreamResult::Released(ReleaseCause::Capacity)),
                CAUSE_CHANGED => Ok(StreamResult::Released(ReleaseCause::Changed)),
                tag => Err(CodecError::InvalidTag(tag)),
            },
            RESULT_KEPT => Ok(StreamResult::Kept),
            tag => Err(CodecError::InvalidTag(tag)),
        }
    }
}

#[cfg(all(test, not(loom)))]
mod tests {
    use inf_foundation::CellId;
    use proptest::prelude::*;

    use super::*;

    fn slot(raw: u16) -> KeySlot {
        KeySlot::new(raw).unwrap()
    }

    fn token(origin: u16, seq: u64) -> FabricToken {
        FabricToken::new(CellId(origin), seq)
    }

    fn round_trip(op: &Op<'_>) -> Vec<u8> {
        let mut out = Vec::new();
        encode(op, &mut out);
        let decoded = decode(&out).expect("round trip decode");
        assert_eq!(&decoded, op);
        assert_eq!(encoded_len(op), out.len(), "the measure is the encoder's length");
        out
    }

    /// An `ApplyNs` of `MAX_APPLY_ARGS` empty arguments is the widest frame
    /// header: its length less one byte an argument is the overhead const,
    /// and a narrower `Apply` adds no more.
    #[test]
    fn apply_frame_overhead_is_the_widest_header() {
        use crate::limits::APPLY_FRAME_OVERHEAD_BYTES_MAX;
        for argc in [0, 1, 127, 128, MAX_APPLY_ARGS] {
            let slices = vec![b"".as_slice(); argc];
            let args = || ApplyArgs::new(&slices).unwrap();
            let ns = Op::ApplyNs {
                token: token(1, 2),
                slot: slot(3),
                cmd: 0,
                ns: 16,
                args: args(),
                program: false,
                lane: LaneNumber::default(),
            };
            let apply = Op::Apply {
                token: token(1, 2),
                slot: slot(3),
                cmd: 0,
                args: args(),
                program: false,
            };
            assert!(encoded_len(&apply) - argc <= encoded_len(&ns) - argc);
            assert!(encoded_len(&ns) - argc <= APPLY_FRAME_OVERHEAD_BYTES_MAX, "{argc}");
        }
        let slices = vec![b"".as_slice(); MAX_APPLY_ARGS];
        let args = ApplyArgs::new(&slices).unwrap();
        let widest = Op::ApplyNs {
            token: token(1, 2),
            slot: slot(3),
            cmd: 0,
            ns: 16,
            args,
            program: false,
            lane: LaneNumber::default(),
        };
        assert_eq!(encoded_len(&widest) - MAX_APPLY_ARGS, APPLY_FRAME_OVERHEAD_BYTES_MAX);
    }

    /// The measure's varint width at each LEB128 byte boundary, read
    /// against the encoder it stands beside.
    #[test]
    fn a_page_item_is_at_least_its_least_bytes_and_a_count_past_them_is_refused() {
        assert_eq!(page_item_len(0, 0, Some(0)), PAGE_ITEM_BYTES_MIN, "an empty inline item");
        assert!(page_item_len(0, 0, None) > PAGE_ITEM_BYTES_MIN, "a stub is longer");
        // A head claiming more items than its bytes hold at the least: no
        // `Vec` of that many is allocated before the refusal.
        let mut claim = vec![LEG_END_EXHAUSTED, FRONTIER_SOME, 0, 0];
        varint::encode_u64(65_000, &mut claim);
        claim.resize(claim.len() + 4 * 1_000, 0);
        assert_eq!(decode_page_reply(&claim), Err(CodecError::Truncated));
    }

    #[test]
    fn the_reply_seeds_reach_the_accepted_path_and_each_refusal() {
        macro_rules! seed {
            ($name:literal) => {
                include_bytes!(concat!("../fuzz/seeds/fabric_codec/", $name)).as_slice()
            };
        }
        assert!(decode_page_reply(seed!("page_reply_inline")).is_ok(), "an inline item");
        assert!(decode_page_reply(seed!("page_reply_lone_stub")).is_ok(), "a lone stub");
        let pages = [
            (seed!("page_reply"), CodecError::StubNotAlone),
            (seed!("page_reply_refused_carries"), CodecError::RefusedLegCarries),
            (seed!("page_reply_open_no_frontier"), CodecError::OpenLegWithoutFrontier),
            (seed!("page_reply_items_no_frontier"), CodecError::ItemsWithoutFrontier),
            // A body stated a byte longer, then shorter, than the reply holds:
            // what a writer that took its owner's word would emit.
            (seed!("page_reply_body_over"), CodecError::Truncated),
            (seed!("page_reply_body_under"), CodecError::TrailingBytes),
        ];
        for (bytes, error) in pages {
            assert_eq!(decode_page_reply(bytes), Err(error));
        }
        let counts = [
            (seed!("count_reply_position_unexamined"), CodecError::PositionOffExamined),
            (seed!("count_reply_matched_over"), CodecError::MatchedOverExamined),
        ];
        for (bytes, error) in counts {
            let bound = nz(u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]));
            assert_eq!(decode_count_reply(&bytes[4..], bound), Err(error));
        }
        // A fetch's seeds: the record read at, two varint-prefixed fields,
        // then the reply (the fuzz target's fourth arm).
        let fetch = |bytes: &'static [u8]| {
            let mut reader = Reader { buf: bytes };
            let at = reader.position().expect("a seed's record");
            decode_fetch_reply(reader.buf, at).map(|page| page.items.len())
        };
        assert_eq!(fetch(seed!("fetch_reply")), Ok(1), "one inline item at its record");
        assert_eq!(fetch(seed!("fetch_reply_off_record")), Err(CodecError::FetchOffRecord));
        assert_eq!(fetch(seed!("fetch_reply_open_end")), Err(CodecError::FetchOpenEnd));
    }

    #[test]
    fn varint_len_is_the_encoders_width_at_every_boundary() {
        let mut values = vec![0, 1, u64::MAX];
        for bits in (7..64).step_by(7) {
            values.extend([(1u64 << bits) - 1, 1u64 << bits]);
        }
        for value in values {
            let mut out = Vec::new();
            varint::encode_u64(value, &mut out);
            assert_eq!(varint_len(value), out.len(), "{value}");
        }
    }

    #[test]
    fn apply_argument_counts_check_the_cap_before_reading_or_allocating() {
        for argc in [MAX_APPLY_ARGS - 1, MAX_APPLY_ARGS] {
            let slices = vec![b"".as_slice(); argc];
            let args = ApplyArgs::new(&slices).unwrap();
            round_trip(&Op::Apply {
                token: token(0, 1),
                slot: slot(0),
                cmd: 0,
                args,
                program: false,
            });
        }
        assert!(ApplyArgs::new(&vec![b"".as_slice(); MAX_APPLY_ARGS + 1]).is_none());
        for argc in [MAX_APPLY_ARGS as u64 + 1, u64::MAX] {
            let mut bytes = Vec::new();
            varint::encode_u64(argc, &mut bytes);
            let mut reader = Reader { buf: &bytes };
            assert_eq!(reader.apply_args(), Err(CodecError::TooManyArgs(argc)));
        }
    }

    #[test]
    fn batch_counts_check_the_cap_before_reading_or_allocating() {
        let ops = (0..MAX_BATCH_OPS)
            .map(|seq| Op::Read { token: token(0, seq as u64), slot: slot(0), key: b"k" })
            .collect();
        round_trip(&Op::Batch { ops });
        for count in [MAX_BATCH_OPS as u64 + 1, u64::MAX] {
            let mut payload = Vec::new();
            varint::encode_u64(count, &mut payload);
            assert_eq!(
                decode(&frame_with(OP_BATCH, &payload)),
                Err(CodecError::TooManyBatchOps(count))
            );
        }
    }

    #[test]
    fn round_trip_every_variant() {
        round_trip(&Op::Read { token: token(3, 9), slot: slot(42), key: b"user:1" });
        round_trip(&Op::Write {
            token: token(0, u64::from(u32::MAX)),
            slot: slot(16383),
            key: b"k",
            value: &[0u8; 300],
            expire_at: Some(Nanos::from_secs(30)),
            flags: WriteFlags::IF_ABSENT | WriteFlags::GET_OLD,
        });
        round_trip(&Op::Write {
            token: token(1, 0),
            slot: slot(0),
            key: b"",
            value: b"",
            expire_at: None,
            flags: WriteFlags::NONE,
        });
        for program in [false, true] {
            round_trip(&Op::Apply {
                token: token(7, 1),
                slot: slot(100),
                cmd: 0xEE,
                args: ApplyArgs::new(&[b"a".as_slice(), b"".as_slice(), b"ccc".as_slice()])
                    .unwrap(),
                program,
            });
            round_trip(&Op::ApplyNs {
                token: token(7, 2),
                slot: slot(100),
                cmd: 0x02,
                ns: 16,
                args: ApplyArgs::new(&[b"a".as_slice(), b"".as_slice(), b"ccc".as_slice()])
                    .unwrap(),
                program,
                lane: LaneNumber::default(),
            });
        }
        round_trip(&Op::Batch {
            ops: vec![
                Op::Read { token: token(2, 5), slot: slot(7), key: b"x" },
                Op::Apply {
                    token: token(2, 6),
                    slot: slot(8),
                    cmd: 1,
                    args: ApplyArgs::EMPTY,
                    program: true,
                },
                Op::ApplyNs {
                    token: token(2, 7),
                    slot: slot(9),
                    cmd: 2,
                    ns: u32::MAX,
                    program: false,
                    args: ApplyArgs::EMPTY,
                    lane: LaneNumber::default(),
                },
            ],
        });
        round_trip(&Op::Batch { ops: Vec::new() });
        for outcome in [
            Outcome::Ok,
            Outcome::Bytes(b"value"),
            Outcome::ErrorReply(b"-ERR boom\r\n"),
            Outcome::ErrorReply(b""),
            Outcome::Int(-42),
            Outcome::Int(i64::MIN),
            Outcome::Nil,
            Outcome::Bool(true),
            Outcome::Bool(false),
            Outcome::Err(ErrCode::WrongType),
            Outcome::Err(ErrCode::EmptyReply),
            Outcome::Err(ErrCode::Unknown(999)),
        ] {
            round_trip(&Op::Reply { token: token(9, 1 << 40), outcome });
        }
    }

    #[test]
    fn rejects_malformed_frames() {
        let mut good = Vec::new();
        encode(&Op::Read { token: token(1, 2), slot: slot(3), key: b"key" }, &mut good);

        assert_eq!(decode(&[]), Err(CodecError::Truncated));
        assert_eq!(decode(&good[..7]), Err(CodecError::Truncated));
        assert_eq!(decode(&good[..good.len() - 1]), Err(CodecError::Truncated));

        let mut bad_version = good.clone();
        bad_version[0] = 1;
        assert_eq!(decode(&bad_version), Err(CodecError::UnknownVersion(1)));

        let mut bad_op = good.clone();
        bad_op[1] = 0;
        assert_eq!(decode(&bad_op), Err(CodecError::UnknownOp(0)));
        // 6 is OP_APPLY_NS (M2-S08), 7 OP_ADOPT_CONN (ADR-0128), 8 and 9 the
        // progress lane's (ADR-0212 D4), 10 OP_IDX_LEG (ADR-0216 D3), 11
        // OP_QUERY_OP (ADR-0141 D3).
        bad_op[1] = 12;
        assert_eq!(decode(&bad_op), Err(CodecError::UnknownOp(12)));

        // Bit 0 is the Apply-only program mark (ADR-0115); on a Read it is
        // not applicable, and every higher bit stays reserved.
        let mut bad_flags = good.clone();
        bad_flags[2] = 1;
        assert_eq!(decode(&bad_flags), Err(CodecError::FlagNotApplicable(OP_READ)));
        bad_flags[2] = 2;
        assert_eq!(decode(&bad_flags), Err(CodecError::ReservedFlags(2)));

        let mut trailing = good.clone();
        trailing.push(0);
        assert_eq!(decode(&trailing), Err(CodecError::TrailingBytes));

        // Slot 16384 is out of range: bytes 8..16 token, 16..18 slot.
        let mut bad_slot = good.clone();
        bad_slot[16..18].copy_from_slice(&16384u16.to_le_bytes());
        assert_eq!(decode(&bad_slot), Err(CodecError::InvalidSlot(16384)));

        // Declared length larger than the buffer.
        let mut huge_len = good;
        huge_len[4..8].copy_from_slice(&u32::MAX.to_le_bytes());
        assert_eq!(decode(&huge_len), Err(CodecError::Truncated));
    }

    #[test]
    fn rejects_invalid_payload_fields() {
        let mut frame = Vec::new();
        encode(
            &Op::Write {
                token: token(1, 1),
                slot: slot(1),
                key: b"k",
                value: b"v",
                expire_at: None,
                flags: WriteFlags::NONE,
            },
            &mut frame,
        );
        // Payload layout: token(8) slot(2) flags(1) expire_tag(1) ...
        let mut bad_wflags = frame.clone();
        bad_wflags[HEADER_LEN + 10] = 0xFF;
        assert_eq!(decode(&bad_wflags), Err(CodecError::InvalidWriteFlags(0xFF)));

        let mut bad_expire = frame;
        bad_expire[HEADER_LEN + 11] = 9;
        assert_eq!(decode(&bad_expire), Err(CodecError::InvalidTag(9)));

        let mut reply = Vec::new();
        encode(&Op::Reply { token: token(1, 1), outcome: Outcome::Bool(true) }, &mut reply);
        let mut bad_bool = reply.clone();
        *bad_bool.last_mut().unwrap() = 2;
        assert_eq!(decode(&bad_bool), Err(CodecError::InvalidTag(2)));
        let mut bad_outcome = reply;
        bad_outcome[HEADER_LEN + 8] = 77;
        assert_eq!(decode(&bad_outcome), Err(CodecError::InvalidTag(77)));
    }

    #[test]
    fn rejects_invalid_batches() {
        // Hand-build a batch nesting a reply: count=1 then a Reply frame.
        let mut inner = Vec::new();
        encode(&Op::Reply { token: token(1, 1), outcome: Outcome::Ok }, &mut inner);
        let mut payload = Vec::new();
        varint::encode_u64(1, &mut payload);
        payload.extend_from_slice(&inner);
        let frame = frame_with(OP_BATCH, &payload);
        assert_eq!(decode(&frame), Err(CodecError::ReplyInBatch));

        // Batch nesting a batch.
        let mut inner = Vec::new();
        encode(&Op::Batch { ops: Vec::new() }, &mut inner);
        let mut payload = Vec::new();
        varint::encode_u64(1, &mut payload);
        payload.extend_from_slice(&inner);
        let frame = frame_with(OP_BATCH, &payload);
        assert_eq!(decode(&frame), Err(CodecError::NestedBatch));

        // Count over the cap.
        let mut payload = Vec::new();
        varint::encode_u64(MAX_BATCH_OPS as u64 + 1, &mut payload);
        let frame = frame_with(OP_BATCH, &payload);
        assert_eq!(decode(&frame), Err(CodecError::TooManyBatchOps(MAX_BATCH_OPS as u64 + 1)));
    }

    /// ADR-0115: the program mark is header bit 0 on `Apply`/`ApplyNs`,
    /// canonical (set iff `program`), refused on every other opcode and
    /// alongside any reserved bit.
    #[test]
    fn program_flag_is_canonical_and_apply_only() {
        let op = Op::Apply {
            token: token(2, 0x91),
            slot: slot(5),
            cmd: 0x23,
            args: ApplyArgs::new(&[b"ab".as_slice()]).unwrap(),
            program: true,
        };
        let golden: &[u8] = &[
            0, 3, 1, 0, 15, 0, 0, 0, // header: v0, Apply, flags 1 (program), len 15
            0x91, 0, 0, 0, 0, 0, 2, 0, // token: seq 0x91, origin 2
            5, 0,    // slot
            0x23, // cmd
            1,    // argc
            2, b'a', b'b', // arg0
        ];
        let mut out = Vec::new();
        encode(&op, &mut out);
        assert_eq!(out.as_slice(), golden);
        assert_eq!(decode(golden), Ok(op));
        let mut unmarked = golden.to_vec();
        unmarked[2] = 0;
        assert!(matches!(decode(&unmarked), Ok(Op::Apply { program: false, .. })));
        // Bit 0 on a Read / Reply / Batch frame: not applicable.
        for op in [
            Op::Read { token: token(1, 2), slot: slot(3), key: b"key" },
            Op::Reply { token: token(1, 1), outcome: Outcome::Ok },
            Op::Batch { ops: Vec::new() },
        ] {
            let mut frame = Vec::new();
            encode(&op, &mut frame);
            frame[2] = 1;
            assert_eq!(decode(&frame), Err(CodecError::FlagNotApplicable(frame[1])), "{op:?}");
        }
        // A lane number's bit beside the program bit is an `ApplyNs`'s alone.
        let mut reserved = golden.to_vec();
        reserved[2] = 3;
        assert_eq!(decode(&reserved), Err(CodecError::ReservedFlags(3)));
    }

    /// ADR-0255 D3: an `ApplyNs` carries its connection's lane number in
    /// header bits 1 to 15, beside the program bit, and no byte more; the
    /// number of every other opcode is a reserved flag. Hostile values: 0, 1,
    /// the largest number, the first two slots that share one.
    #[test]
    fn a_lane_number_rides_an_apply_ns_in_its_flags_alone() {
        let argv = [b"ab".as_slice()];
        let frame = |lane: LaneNumber, program: bool| {
            let args = ApplyArgs::new(&argv).unwrap();
            let op = Op::ApplyNs {
                token: token(2, 0x91),
                slot: slot(5),
                cmd: 0x23,
                ns: 16,
                args,
                program,
                lane,
            };
            let mut out = Vec::new();
            encode(&op, &mut out);
            assert_eq!(out.len(), encoded_len(&op));
            assert_eq!(decode(&out), Ok(op), "{lane:?}, program {program}");
            out
        };
        let last = (1 << LANE_NUMBER_BITS) - 1;
        let golden: [(u32, bool, [u8; 2]); 6] = [
            (0, false, [0, 0]),
            (0, true, [1, 0]),
            (1, false, [2, 0]),
            (0x1234, true, [0x69, 0x24]),
            (last, false, [0xFE, 0xFF]),
            (last, true, [0xFF, 0xFF]),
        ];
        let bare = frame(LaneNumber::default(), false);
        for (slot, program, flags) in golden {
            let out = frame(LaneNumber::of_slot(slot), program);
            assert_eq!(out[2..4], flags, "slot {slot}, program {program}");
            assert_eq!((&out[..2], &out[4..]), (&bare[..2], &bare[4..]), "the flags alone move");
        }
        // The fuzz corpus starts from both ends of the number's range.
        let seeds: [(&[u8], u32, bool); 2] = [
            (include_bytes!("../fuzz/seeds/fabric_codec/apply_ns_lane"), 1, false),
            (include_bytes!("../fuzz/seeds/fabric_codec/apply_ns_lane_last_program"), last, true),
        ];
        for (seed, slot, origin) in seeds {
            let Ok(Op::ApplyNs { lane, program, .. }) = decode(seed) else { panic!("{seed:?}") };
            assert_eq!((lane, program), (LaneNumber::of_slot(slot), origin));
        }
        assert_eq!(LaneNumber::of_slot(last + 1), LaneNumber::of_slot(0));
        assert_eq!(LaneNumber::of_slot(last + 2).get(), 1);
        assert_eq!(LaneNumber::of_slot(u32::MAX).get(), last as u16);
        for op in [
            Op::Read { token: token(1, 2), slot: slot(3), key: b"key" },
            Op::Reply { token: token(1, 1), outcome: Outcome::Ok },
            Op::Batch { ops: Vec::new() },
            Op::AdoptConn { token: token(0, 1), fd: 9 },
        ] {
            let mut out = Vec::new();
            encode(&op, &mut out);
            out[2] = 2;
            assert_eq!(decode(&out), Err(CodecError::ReservedFlags(2)), "{op:?}");
        }
    }

    #[test]
    fn rejects_too_many_apply_args() {
        let mut payload = Vec::new();
        payload.extend_from_slice(&token(1, 1).0.to_le_bytes());
        payload.extend_from_slice(&1u16.to_le_bytes());
        payload.push(0); // cmd
        varint::encode_u64(MAX_APPLY_ARGS as u64 + 1, &mut payload);
        let frame = frame_with(OP_APPLY, &payload);
        assert_eq!(decode(&frame), Err(CodecError::TooManyArgs(MAX_APPLY_ARGS as u64 + 1)));

        // Same cap on the ApplyNs path (argc sits after the ns word).
        let mut payload = Vec::new();
        payload.extend_from_slice(&token(1, 1).0.to_le_bytes());
        payload.extend_from_slice(&1u16.to_le_bytes());
        payload.push(0); // cmd
        payload.extend_from_slice(&16u32.to_le_bytes()); // ns
        varint::encode_u64(MAX_APPLY_ARGS as u64 + 1, &mut payload);
        let frame = frame_with(OP_APPLY_NS, &payload);
        assert_eq!(decode(&frame), Err(CodecError::TooManyArgs(MAX_APPLY_ARGS as u64 + 1)));
    }

    /// M2-S08 AC: `ApplyNs` round-trips at the argument extremes (0, 1, and
    /// [`MAX_APPLY_ARGS`] args) and at both ns boundaries (16, `u32::MAX`).
    #[test]
    fn apply_ns_round_trips_arg_extremes() {
        round_trip(&Op::ApplyNs {
            token: token(3, 9),
            slot: slot(42),
            cmd: 0x03,
            ns: 16,
            program: false,
            args: ApplyArgs::EMPTY,
            lane: LaneNumber::default(),
        });
        round_trip(&Op::ApplyNs {
            token: token(0, u64::from(u32::MAX)),
            slot: slot(16383),
            cmd: 0x02,
            ns: u32::MAX,
            program: false,
            args: ApplyArgs::new(&[b"key".as_slice()]).unwrap(),
            lane: LaneNumber::default(),
        });
        let owned: Vec<Vec<u8>> = (0..MAX_APPLY_ARGS).map(|i| vec![i as u8; i]).collect();
        let slices: Vec<&[u8]> = owned.iter().map(Vec::as_slice).collect();
        round_trip(&Op::ApplyNs {
            token: token(1, 0),
            slot: slot(0),
            cmd: 0,
            ns: 1 << 20,
            program: false,
            args: ApplyArgs::new(&slices).unwrap(),
            lane: LaneNumber::default(),
        });
    }

    /// Review of 2026-08-30, F-L17-15 (ADR-0120): the apply bound follows
    /// the client parser, not the inline array — an argv one past the
    /// inline width, and one at the full bound, ship whole on both opcodes
    /// (byte-exact round trip; the spilled slices decode to the same
    /// values). Red on the 16-slice codec: `ApplyArgs::new` answered
    /// `None` and `decode` answered `TooManyArgs(17)`.
    #[test]
    fn apply_args_beyond_the_inline_width_round_trip() {
        for argc in [17, 64, MAX_APPLY_ARGS] {
            let owned: Vec<Vec<u8>> = (0..argc).map(|i| vec![(i % 251) as u8; i % 7]).collect();
            let slices: Vec<&[u8]> = owned.iter().map(Vec::as_slice).collect();
            let args = ApplyArgs::new(&slices).unwrap_or_else(|| panic!("{argc} args refused"));
            assert_eq!(args.len(), argc);
            assert_eq!(args.as_slice(), slices.as_slice());
            let frame = round_trip(&Op::Apply {
                token: token(2, 7),
                slot: slot(9),
                cmd: 0x13,
                args: args.clone(),
                program: false,
            });
            let decoded = decode(&frame).expect("decodes");
            let Op::Apply { args: back, .. } = decoded else { panic!("opcode") };
            assert_eq!(back.as_slice(), slices.as_slice(), "argc {argc}");
            round_trip(&Op::ApplyNs {
                token: token(2, 8),
                slot: slot(9),
                cmd: 0x03,
                ns: 16,
                args,
                program: true,
                lane: LaneNumber::default(),
            });
        }
    }

    /// The decoder's spill is bounded by the frame: an argc past the bytes
    /// that could carry it is `Truncated` before any allocation (a hostile
    /// argc never sizes a table — L9).
    #[test]
    fn hostile_argc_is_truncated_before_any_spill() {
        let mut payload = Vec::new();
        payload.extend_from_slice(&token(1, 1).0.to_le_bytes());
        payload.extend_from_slice(&1u16.to_le_bytes());
        payload.push(0); // cmd
        varint::encode_u64(MAX_APPLY_ARGS as u64, &mut payload);
        payload.push(0); // one empty arg; the other 1023 are missing
        let frame = frame_with(OP_APPLY, &payload);
        assert_eq!(decode(&frame), Err(CodecError::Truncated));
    }

    /// ADR-0015 D1: defaults ride `Op::Apply` — an `ApplyNs` frame naming a
    /// default namespace (`ns < 16`) has no canonical meaning and is a typed
    /// decode error, not a silent alias.
    #[test]
    fn rejects_apply_ns_default_namespace() {
        for ns in [0u32, 15] {
            let mut payload = Vec::new();
            payload.extend_from_slice(&token(1, 1).0.to_le_bytes());
            payload.extend_from_slice(&1u16.to_le_bytes());
            payload.push(0x02); // cmd
            payload.extend_from_slice(&ns.to_le_bytes());
            varint::encode_u64(0, &mut payload); // argc
            let frame = frame_with(OP_APPLY_NS, &payload);
            assert_eq!(decode(&frame), Err(CodecError::ApplyNsDefault(ns)));
        }
    }

    /// Golden wire layout for `ApplyNs` (M2-S08, ADR-0015 D1): pins the
    /// byte-level encoding — `token(8) slot(2) cmd(1) ns(4, LE) argc(varint)
    /// args…` — so drift is caught as a diff here, not on a peer.
    #[test]
    fn apply_ns_golden_wire_layout() {
        let op = Op::ApplyNs {
            token: token(2, 0x91),
            slot: slot(5),
            cmd: 0x23,
            ns: 16,
            program: false,
            args: ApplyArgs::new(&[b"ab".as_slice()]).unwrap(),
            lane: LaneNumber::default(),
        };
        let golden: &[u8] = &[
            0, 6, 0, 0, 19, 0, 0, 0, // header: v0, ApplyNs, flags 0, len 19
            145, 0, 0, 0, 0, 0, 2, 0, // token: {origin:16, seq:48} = cell 2, seq 0x91
            5, 0,    // slot
            0x23, // cmd {0:4 | proto:4}
            16, 0, 0, 0, // ns (u32 LE) — first non-default id
            1, // argc (varint)
            2, // arg0 len (varint)
            b'a', b'b', // arg0
        ];
        let mut out = Vec::new();
        encode(&op, &mut out);
        assert_eq!(out.as_slice(), golden);
        assert_eq!(decode(golden), Ok(op));
    }

    #[test]
    #[should_panic(expected = "default namespace")]
    fn encode_rejects_apply_ns_default() {
        let mut out = Vec::new();
        encode(
            &Op::ApplyNs {
                token: token(0, 0),
                slot: slot(0),
                cmd: 0,
                ns: 15,
                program: false,
                args: ApplyArgs::EMPTY,
                lane: LaneNumber::default(),
            },
            &mut out,
        );
    }

    /// ADR-0128: the hand-off op round-trips and never rides a batch.
    #[test]
    fn adopt_conn_round_trips_and_is_refused_in_a_batch() {
        round_trip(&Op::AdoptConn { token: token(2, 77), fd: 4_000_000_001 });
        let mut out = Vec::new();
        encode(&Op::AdoptConn { token: token(0, 1), fd: 9 }, &mut out);
        assert_eq!(out[1], OP_ADOPT_CONN);
        assert_eq!(out.len(), HEADER_LEN + 8 + 4, "token + fd, nothing else");
        // A batch whose one op is the adopt frame, spliced by hand (the
        // encoder refuses to build it).
        let mut spliced = vec![CODEC_VERSION, OP_BATCH, 0, 0, 0, 0, 0, 0, 1];
        spliced.extend_from_slice(&out);
        let len = (spliced.len() - HEADER_LEN) as u32;
        spliced[4..8].copy_from_slice(&len.to_le_bytes());
        assert_eq!(decode(&spliced), Err(CodecError::AdoptConnInBatch));
        // A program mark on the control op is not applicable.
        let mut flagged = out.clone();
        flagged[2] = FLAG_PROGRAM as u8;
        assert_eq!(decode(&flagged), Err(CodecError::FlagNotApplicable(OP_ADOPT_CONN)));
    }

    /// Each index leg round-trips, an unknown leg tag
    /// is refused, and the op never rides a batch or carries the mark.
    #[test]
    fn idx_legs_round_trip_and_are_refused_in_a_batch() {
        let legs = [
            IdxLeg::ValidateCreate {
                id: 7,
                generation: u64::MAX - 1,
                ns: 16,
                key_type: 3,
                name: b"by_price",
                program: &[1, 2, 3],
            },
            IdxLeg::ValidateDrop { id: 4, generation: u64::MAX },
            IdxLeg::ValidateRebuild { id: u32::MAX, old: 5, new: 6 },
            IdxLeg::Apply { id: 1, generation: 2, epoch: 3 },
            IdxLeg::Release,
            IdxLeg::List,
        ];
        for leg in legs {
            round_trip(&Op::IdxLeg { token: token(3, 9), leg });
        }
        let mut out = Vec::new();
        encode(&Op::IdxLeg { token: token(0, 1), leg: IdxLeg::List }, &mut out);
        assert_eq!((out[1], out.len()), (OP_IDX_LEG, HEADER_LEN + 8 + 1), "token + tag");
        let mut bad = out.clone();
        bad[HEADER_LEN + 8] = 9;
        assert_eq!(decode(&bad), Err(CodecError::InvalidTag(9)));
        let mut spliced = vec![CODEC_VERSION, OP_BATCH, 0, 0, 0, 0, 0, 0, 1];
        spliced.extend_from_slice(&out);
        let len = (spliced.len() - HEADER_LEN) as u32;
        spliced[4..8].copy_from_slice(&len.to_le_bytes());
        assert_eq!(decode(&spliced), Err(CodecError::IdxLegInBatch));
        let mut flagged = out.clone();
        flagged[2] = FLAG_PROGRAM as u8;
        assert_eq!(decode(&flagged), Err(CodecError::FlagNotApplicable(OP_IDX_LEG)));
    }

    /// Each query leg round-trips, its limit's zero is "no `LIMIT`", an
    /// unknown leg or seek tag is refused, and the op never rides a batch or
    /// carries the mark.
    #[test]
    fn query_legs_round_trip_and_are_refused_in_a_batch() {
        let resume = |seek| Some(QueryResume { seek, key: b"k", pk: b"doc:1" });
        let legs = [
            QueryLeg::Range { program: &[1, 2, 3], resume: None, items: nz(1), limit: None },
            QueryLeg::Range {
                program: &[],
                resume: resume(QuerySeek::After),
                items: nz(u32::MAX),
                limit: NonZeroU32::new(u32::MAX),
            },
            QueryLeg::Range {
                program: b"p",
                resume: resume(QuerySeek::At),
                items: nz(1),
                limit: NonZeroU32::new(1),
            },
            QueryLeg::Range {
                program: b"p",
                resume: resume(QuerySeek::Within),
                items: nz(7),
                limit: None,
            },
        ];
        for leg in legs {
            round_trip(&Op::QueryOp { token: token(3, 9), leg });
        }
        let leg = QueryLeg::Range { program: b"p", resume: None, items: nz(2), limit: None };
        let mut out = Vec::new();
        encode(&Op::QueryOp { token: token(0, 1), leg }, &mut out);
        let fixed = HEADER_LEN + 8 + 1 + 2 + 1 + 4 + 4;
        assert_eq!((out[1], out.len()), (OP_QUERY_OP, fixed), "token, tag, program, seek, two u32");
        let mut bad = out.clone();
        // Tags 1 to 4 are the range, count, fetch and scan legs; 5 is no leg's.
        bad[HEADER_LEN + 8] = 5;
        assert_eq!(decode(&bad), Err(CodecError::InvalidTag(5)));
        let mut bad = out.clone();
        bad[HEADER_LEN + 8 + 1 + 2] = 4;
        assert_eq!(decode(&bad), Err(CodecError::InvalidTag(4)));
        let mut spliced = vec![CODEC_VERSION, OP_BATCH, 0, 0, 0, 0, 0, 0, 1];
        spliced.extend_from_slice(&out);
        let len = (spliced.len() - HEADER_LEN) as u32;
        spliced[4..8].copy_from_slice(&len.to_le_bytes());
        assert_eq!(decode(&spliced), Err(CodecError::QueryOpInBatch));
        let mut flagged = out.clone();
        flagged[2] = FLAG_PROGRAM as u8;
        assert_eq!(decode(&flagged), Err(CodecError::FlagNotApplicable(OP_QUERY_OP)));
        // A leg asks for an item: zero items is refused typed, not a page.
        let mut zero = out.clone();
        zero[fixed - 8..fixed - 4].copy_from_slice(&0u32.to_le_bytes());
        assert_eq!(decode(&zero), Err(CodecError::ZeroItems));
    }

    fn nz(n: u32) -> NonZeroU32 {
        NonZeroU32::new(n).expect("a nonzero count")
    }

    fn position<'a>(key: &'a [u8], pk: &'a [u8]) -> LegPosition<'a> {
        LegPosition { key, pk }
    }

    #[test]
    fn fetch_legs_round_trip_and_refuse_a_seek_a_batch_and_a_byte_more() {
        for leg in [
            QueryLeg::Fetch { program: b"p", at: None },
            QueryLeg::Fetch { program: b"p", at: Some(position(b"k", b"doc:1")) },
            QueryLeg::Fetch { program: &[], at: Some(position(b"", b"doc:1")) },
        ] {
            round_trip(&Op::QueryOp { token: token(3, 9), leg });
        }
        let leg = QueryLeg::Fetch { program: b"p", at: Some(position(b"k", b"d")) };
        let mut out = Vec::new();
        encode(&Op::QueryOp { token: token(0, 1), leg }, &mut out);
        // The token, the tag, the program, `at`'s tag, the key and the pk.
        let at = HEADER_LEN + 8 + 1 + 2;
        assert_eq!(out.len(), at + 1 + 2 + 2, "nothing follows the record");
        assert_eq!((out[HEADER_LEN + 8], out[at]), (QUERY_LEG_FETCH, RESUME_AFTER));
        // A fetch names one record and seeks nothing.
        for tag in [RESUME_AT, RESUME_WITHIN, 4] {
            let mut bad = out.clone();
            bad[at] = tag;
            assert_eq!(decode(&bad), Err(CodecError::InvalidTag(tag)));
        }
        let mut longer = out.clone();
        longer.push(0);
        let len = (longer.len() - HEADER_LEN) as u32;
        longer[4..8].copy_from_slice(&len.to_le_bytes());
        assert_eq!(decode(&longer), Err(CodecError::TrailingBytes));
        let mut spliced = vec![CODEC_VERSION, OP_BATCH, 0, 0, 0, 0, 0, 0, 1];
        spliced.extend_from_slice(&out);
        let len = (spliced.len() - HEADER_LEN) as u32;
        spliced[4..8].copy_from_slice(&len.to_le_bytes());
        assert_eq!(decode(&spliced), Err(CodecError::QueryOpInBatch));
    }

    #[test]
    fn a_fetch_reply_is_one_record_at_its_position_under_a_closed_end() {
        let at = position(b"k", b"doc:1");
        let point = position(b"", b"doc:1");
        let page = |end, frontier, items| PageReply { end, frontier, items };
        let inline = |at| PageItem { at, body: ItemBody::Inline(b"{}") };
        let bytes = |reply: &PageReply<'_>| {
            let mut out = Vec::new();
            encode_page_reply(reply, &mut out);
            out
        };
        // Absent; read and rejected; a match; a stub's fetch the gate refused.
        for (reply, read_at) in [
            (page(LegEnd::Exhausted, None, vec![]), at),
            (page(LegEnd::Exhausted, Some(at), vec![]), at),
            (page(LegEnd::Exhausted, Some(at), vec![inline(at)]), at),
            (page(LegEnd::Exhausted, Some(point), vec![inline(point)]), point),
            (page(LegEnd::Refused(LegRefusal::CapacityBusy), None, vec![]), at),
        ] {
            assert_eq!(decode_fetch_reply(&bytes(&reply), read_at), Ok(reply));
        }
        let other = position(b"k", b"doc:2");
        let stub = PageItem { at, body: ItemBody::Stub { stored_len: 70_000 } };
        let refused = [
            (page(LegEnd::Budget, Some(at), vec![]), CodecError::FetchOpenEnd),
            (page(LegEnd::Limit, Some(at), vec![inline(at)]), CodecError::FetchOpenEnd),
            (page(LegEnd::Budget, Some(at), vec![stub]), CodecError::FetchOpenEnd),
            (page(LegEnd::Exhausted, Some(other), vec![]), CodecError::FetchOffRecord),
            (page(LegEnd::Exhausted, Some(at), vec![inline(other)]), CodecError::FetchOffRecord),
            (page(LegEnd::Exhausted, Some(at), vec![inline(at); 2]), CodecError::FetchOffRecord),
            (page(LegEnd::Exhausted, Some(point), vec![inline(point)]), CodecError::FetchOffRecord),
        ];
        for (reply, error) in refused {
            assert_eq!(decode_fetch_reply(&bytes(&reply), at), Err(error), "{reply:?}");
        }
        // The page's own refusals come first: a stub under a closed end.
        let mut stubbed = bytes(&page(LegEnd::Budget, Some(at), vec![stub]));
        stubbed[0] = LEG_END_EXHAUSTED;
        assert_eq!(decode_fetch_reply(&stubbed, at), Err(CodecError::StubNotAlone));
        assert_eq!(decode_fetch_reply(&[], at), Err(CodecError::Truncated));
    }

    #[test]
    fn count_legs_round_trip_with_and_without_a_resume() {
        let quota = nz(2048);
        for leg in [
            QueryLeg::Count { program: b"p", resume: None, bound: nz(1) },
            QueryLeg::Count { program: b"p", resume: Some(position(b"k", b"doc:1")), bound: quota },
        ] {
            let op = Op::QueryOp { token: FabricToken(9), leg };
            let mut out = Vec::new();
            encode(&op, &mut out);
            assert_eq!(out.len(), encoded_len(&op));
            assert_eq!(decode(&out), Ok(op));
        }
    }

    #[test]
    fn a_count_leg_refuses_a_zero_bound_and_a_seek_but_after() {
        let leg =
            QueryLeg::Count { program: b"p", resume: Some(position(b"k", b"d")), bound: nz(3) };
        let mut out = Vec::new();
        encode(&Op::QueryOp { token: FabricToken(1), leg }, &mut out);
        let mut zero = out.clone();
        let at = zero.len() - 4;
        zero[at..].copy_from_slice(&0u32.to_le_bytes());
        assert_eq!(decode(&zero), Err(CodecError::CountBound));
        // The resume tag sits after the token, the kind and the program.
        let tag = HEADER_LEN + 8 + 1 + 1 + 1;
        assert_eq!(out[tag], RESUME_AFTER);
        for seek in [RESUME_AT, RESUME_WITHIN] {
            let mut sought = out.clone();
            sought[tag] = seek;
            assert_eq!(decode(&sought), Err(CodecError::InvalidTag(seek)));
        }
    }

    #[test]
    fn count_replies_round_trip_at_each_end_at_their_length() {
        let at = position(b"k", b"doc:1");
        for reply in [
            CountReply { end: CountEnd::Exhausted, position: None, matched: 0, examined: 0 },
            CountReply { end: CountEnd::Exhausted, position: Some(at), matched: 3, examined: 2 },
            CountReply { end: CountEnd::Budget, position: Some(at), matched: 1, examined: 2 },
            CountReply {
                end: CountEnd::Refused(LegRefusal::Unbound),
                position: None,
                matched: 0,
                examined: 0,
            },
            CountReply {
                end: CountEnd::Refused(LegRefusal::NotReady),
                position: None,
                matched: 0,
                examined: 0,
            },
            CountReply {
                end: CountEnd::Refused(LegRefusal::CapacityBusy),
                position: None,
                matched: 0,
                examined: 0,
            },
            CountReply {
                end: CountEnd::Refused(LegRefusal::LimitReached),
                position: None,
                matched: 0,
                examined: 0,
            },
        ] {
            let mut out = Vec::new();
            encode_count_reply(&reply, &mut out);
            assert_eq!(out.len(), count_reply_len(&reply));
            assert_eq!(decode_count_reply(&out, nz(2)), Ok(reply));
        }
    }

    /// ADR-0237 D7.4's rows, each its typed error, the bytes written apart
    /// from the writer: end, position tag (and position), matched, examined.
    #[test]
    fn count_replies_refuse_a_shape_no_count_leg_sends() {
        let reply = |end: u8, position: bool, matched: u32, examined: u32| {
            let mut out = vec![end, u8::from(position)];
            if position {
                out.extend_from_slice(&[1, b'k', 1, b'd']);
            }
            out.extend_from_slice(&matched.to_le_bytes());
            out.extend_from_slice(&examined.to_le_bytes());
            out
        };
        let bound = nz(2);
        let refused = reply(COUNT_END_UNBOUND, false, 1, 0);
        assert_eq!(decode_count_reply(&refused, bound), Err(CodecError::RefusedLegCarries));
        let placed = reply(COUNT_END_LIMIT_REACHED, true, 0, 0);
        assert_eq!(decode_count_reply(&placed, bound), Err(CodecError::RefusedLegCarries));
        let over = reply(COUNT_END_EXHAUSTED, true, 1, 3);
        assert_eq!(decode_count_reply(&over, bound), Err(CodecError::ExaminedOffBound));
        let under = reply(COUNT_END_BUDGET, true, 1, 1);
        assert_eq!(decode_count_reply(&under, bound), Err(CodecError::ExaminedOffBound));
        let lost = reply(COUNT_END_EXHAUSTED, false, 0, 1);
        assert_eq!(decode_count_reply(&lost, bound), Err(CodecError::PositionOffExamined));
        // A position is a member of an examined entry: none examined, none.
        let unexamined = reply(COUNT_END_EXHAUSTED, true, 0, 0);
        let off = Err(CodecError::PositionOffExamined);
        assert_eq!(decode_count_reply(&unexamined, bound), off);
        // At most an alias group's records an entry: 16 over two, not 17.
        let most = reply(COUNT_END_BUDGET, true, 2 * COUNT_ENTRY_MEMBERS_MAX, 2);
        assert!(decode_count_reply(&most, bound).is_ok());
        let past = reply(COUNT_END_BUDGET, true, 2 * COUNT_ENTRY_MEMBERS_MAX + 1, 2);
        assert_eq!(decode_count_reply(&past, bound), Err(CodecError::MatchedOverExamined));
        // The bound spent at the range's last entry: `Exhausted`, admitted.
        let last = reply(COUNT_END_EXHAUSTED, true, 2, 2);
        assert!(decode_count_reply(&last, bound).is_ok());
        let mut trailing = reply(COUNT_END_EXHAUSTED, false, 0, 0);
        trailing.push(0);
        assert_eq!(decode_count_reply(&trailing, bound), Err(CodecError::TrailingBytes));
    }

    /// Each body's reader refuses the other's bytes at their first byte, a
    /// page's `Limit` among them (ADR-0237 D7.2).
    #[test]
    fn a_page_reply_and_a_count_reply_are_each_others_invalid_tag() {
        let page =
            PageReply { end: LegEnd::Limit, frontier: Some(position(b"k", b"d")), items: vec![] };
        let mut page_bytes = Vec::new();
        encode_page_reply(&page, &mut page_bytes);
        assert_eq!(
            decode_count_reply(&page_bytes, nz(1)),
            Err(CodecError::InvalidTag(LEG_END_LIMIT))
        );
        let count =
            CountReply { end: CountEnd::Exhausted, position: None, matched: 0, examined: 0 };
        let mut count_bytes = Vec::new();
        encode_count_reply(&count, &mut count_bytes);
        assert_eq!(
            decode_page_reply(&count_bytes),
            Err(CodecError::InvalidTag(COUNT_END_EXHAUSTED))
        );
    }

    /// The longest count reply, at the store's longest key and pk, is the
    /// server's `QL_COUNT_LEG_REPLY_BYTES_MAX`, 1,293 B.
    #[test]
    fn the_longest_count_reply_is_its_bound() {
        let key = [b'k'; 1024];
        let pk = [b'p'; 255];
        let reply = CountReply {
            end: CountEnd::Budget,
            position: Some(position(&key, &pk)),
            matched: u32::MAX,
            examined: u32::MAX,
        };
        let mut out = Vec::new();
        encode_count_reply(&reply, &mut out);
        assert_eq!(out.len(), 1_293);
    }

    #[test]
    #[should_panic(expected = "Batch must not nest QueryOp")]
    fn encode_rejects_query_op_in_batch() {
        let leg = QueryLeg::Range { program: b"p", resume: None, items: nz(1), limit: None };
        let mut out = Vec::new();
        encode(&Op::Batch { ops: vec![Op::QueryOp { token: token(0, 1), leg }] }, &mut out);
    }

    fn page_round_trip(page: &PageReply<'_>) -> Vec<u8> {
        let mut out = Vec::new();
        encode_page_reply(page, &mut out);
        assert_eq!(out.len(), page_reply_len(page), "the measure is the encoder's length");
        assert_eq!(decode_page_reply(&out).as_ref(), Ok(page));
        assert_eq!(stepped(page, 7), out, "the step writer's reply is the whole form's bytes");
        out
    }

    /// `page` written in steps behind a frame's earlier bytes, in a gap
    /// `slack` bytes wider than its head: the reply from the start
    /// `finish` returns.
    fn stepped(page: &PageReply<'_>, slack: usize) -> Vec<u8> {
        let mut frame = b"earlier".to_vec();
        let gap = page_head_len(page.frontier, page.items.len()) + slack;
        let items = page_reply_len(page) - page_head_len(page.frontier, page.items.len());
        let mut writer = PageReplyWriter::begin(&mut frame, gap, items);
        for item in &page.items {
            match item.body {
                ItemBody::Inline(bytes) => {
                    writer.inline_item(item.at, bytes.len(), put(bytes)).expect("inside its items");
                }
                ItemBody::Stub { stored_len } => {
                    writer.stub_item(item.at, stored_len).expect("a stub alone");
                }
            }
        }
        let start = writer.finish(page.end, page.frontier).expect("the gap holds the head");
        assert_eq!(&frame[..7], b"earlier", "the frame's earlier bytes stay");
        frame[start..].to_vec()
    }

    /// An inline item's owner that appends `bytes`.
    fn put(bytes: &[u8]) -> impl FnOnce(&mut Vec<u8>) -> Result<(), core::convert::Infallible> {
        move |out| {
            out.extend_from_slice(bytes);
            Ok(())
        }
    }

    /// An inline item's body is measured against its stated length in every
    /// build: one a byte short or long is refused typed and cut back, the
    /// items before it kept, and the reply written after it is the one the
    /// reader takes. A failed owner's item is cut back alike. Planted
    /// (`page_body_unchecked`), the body is taken at its word and the reply
    /// states a length the reader refuses.
    #[test]
    fn a_body_off_its_stated_length_is_refused_and_cut_back() {
        let at = LegPosition { key: b"key", pk: b"doc:1" };
        let one = page_item_len(at.key.len(), at.pk.len(), Some(2));
        for body in [&b"\x01"[..], &b"\x01\x02\x03"[..]] {
            let mut frame = Vec::new();
            let mut writer = PageReplyWriter::begin(&mut frame, PAGE_HEAD_BYTES_MAX, 2 * one);
            writer.inline_item(at, 2, put(b"\x01\x02")).expect("an item of its length");
            let refused = writer.inline_item(at, 2, put(body));
            assert_eq!(refused, Err(InlineRefused::BodyLength), "a body of {} bytes", body.len());
            let failed = writer.inline_item(at, 2, |out| {
                out.push(9);
                Err("the owner's error")
            });
            assert_eq!(failed, Err(InlineRefused::Write("the owner's error")));
            // Both charges returned: the allowance still holds the second item.
            writer.inline_item(at, 2, put(b"\x03\x04")).expect("the allowance returned");
            let start = writer.finish(LegEnd::Budget, Some(at)).expect("the gap holds the head");
            let page = decode_page_reply(&frame[start..]).expect("a reply the reader takes");
            let bodies: Vec<_> = page.items.iter().map(|item| item.body).collect();
            let kept = [ItemBody::Inline(b"\x01\x02"), ItemBody::Inline(b"\x03\x04")];
            assert_eq!(bodies, kept, "the refused items are cut back, the others kept");
        }
    }

    /// A head longer than the gap the writer left is refused typed, never
    /// written over the items.
    #[test]
    fn a_head_over_its_gap_is_refused() {
        let at = LegPosition { key: b"key", pk: b"doc:1" };
        let mut frame = Vec::new();
        let mut writer = PageReplyWriter::begin(&mut frame, 4, usize::MAX);
        writer.inline_item(at, 2, put(b"\x01\x02")).expect("no allowance");
        assert_eq!(writer.finish(LegEnd::Budget, Some(at)), Err(HeadOverGap));
    }

    /// The writer holds the items' allowance: an item is charged its
    /// encoded bytes before a byte is written, so one at the allowance's
    /// last byte is written and one past it refused with the frame as it
    /// was; a stub is charged alike. Planted (`page_allowance_uncharged`),
    /// the item past it is written.
    #[test]
    fn an_item_past_the_allowance_is_refused_before_it_writes() {
        let at = LegPosition { key: b"key", pk: b"doc:1" };
        let one = page_item_len(at.key.len(), at.pk.len(), Some(2));
        let mut frame = Vec::new();
        let mut writer = PageReplyWriter::begin(&mut frame, 0, one + one - 1);
        writer.inline_item(at, 2, put(b"\x01\x02")).expect("inside the allowance");
        let refused = writer.inline_item(at, 2, put(b"\x01\x02"));
        let over = Err(InlineRefused::Item(ItemRefused::OverAllowance));
        assert_eq!(refused, over, "one byte past the allowance");
        // The last byte's item is opened: all of it but the body its owner writes.
        let mut opened = 0;
        let last = writer.inline_item(at, 1, |out| {
            opened = out.len();
            out.push(7);
            Ok::<(), core::convert::Infallible>(())
        });
        assert_eq!((last, opened), (Ok(()), one + one - 2));
        let mut frame = Vec::new();
        let stub = page_item_len(at.key.len(), at.pk.len(), None);
        let mut writer = PageReplyWriter::begin(&mut frame, 0, stub - 1);
        assert_eq!(writer.stub_item(at, 9), Err(ItemRefused::OverAllowance), "a stub is charged");
        assert!(frame.is_empty(), "a refused item writes nothing");
    }

    /// A stub is its page's one item (ADR-0141 D4): the writer refuses one
    /// beside an item, and an item behind one, before either writes.
    /// Planted (`page_stub_crowded`), the stub follows the item.
    #[test]
    fn a_stub_stands_alone_in_its_page() {
        let at = LegPosition { key: b"key", pk: b"doc:1" };
        let mut frame = Vec::new();
        let mut writer = PageReplyWriter::begin(&mut frame, 0, usize::MAX);
        writer.inline_item(at, 1, put(&[7])).expect("an item");
        assert_eq!(writer.stub_item(at, 9), Err(ItemRefused::NotAlone), "a stub after an item");
        let written = frame.len();
        let mut frame = Vec::new();
        let mut writer = PageReplyWriter::begin(&mut frame, 0, usize::MAX);
        writer.stub_item(at, 9).expect("a stub alone");
        let behind = writer.inline_item(at, 1, put(&[7]));
        let alone = Err(InlineRefused::Item(ItemRefused::NotAlone));
        assert_eq!(behind, alone, "an item behind a stub");
        assert_eq!(written, page_item_len(at.key.len(), at.pk.len(), Some(1)));
    }

    /// Every end with its frontier and inline items, an exhausted leg that
    /// consumed nothing, and a stub alone round-trip, each at its measured
    /// length; a refused leg carries no position.
    #[test]
    fn page_replies_round_trip_at_their_measured_length() {
        let at = |key: &'static [u8], pk: &'static [u8]| LegPosition { key, pk };
        let items = vec![
            PageItem { at: at(b"a", b"doc:1"), body: ItemBody::Inline(b"\x01\x02") },
            PageItem { at: at(b"a", b"doc:2"), body: ItemBody::Inline(&[]) },
        ];
        for end in [LegEnd::Exhausted, LegEnd::Limit, LegEnd::Budget] {
            let frontier = Some(at(b"b", b"doc:9"));
            page_round_trip(&PageReply { end, frontier, items: Vec::new() });
            page_round_trip(&PageReply { end, frontier, items: items.clone() });
        }
        page_round_trip(&PageReply { end: LegEnd::Exhausted, frontier: None, items: vec![] });
        let stub = PageItem { at: at(&[], &[]), body: ItemBody::Stub { stored_len: u64::MAX } };
        let frontier = Some(stub.at);
        page_round_trip(&PageReply { end: LegEnd::Budget, frontier, items: vec![stub] });
        for refusal in [
            LegRefusal::Unbound,
            LegRefusal::NotReady,
            LegRefusal::CapacityBusy,
            LegRefusal::LimitReached,
        ] {
            let refused =
                PageReply { end: LegEnd::Refused(refusal), frontier: None, items: vec![] };
            assert_eq!(page_round_trip(&refused).len(), 3, "end, no frontier, no items");
        }
    }

    /// The page decoder is total: a refused leg with a position, an unknown
    /// tag, a count its bytes cannot carry, a short item and a trailing byte
    /// are each a typed error.
    #[test]
    fn page_replies_refuse_what_is_not_one_page() {
        let frontier = Some(LegPosition { key: b"k", pk: b"p" });
        let mut good = Vec::new();
        encode_page_reply(&PageReply { end: LegEnd::Budget, frontier, items: vec![] }, &mut good);
        let mut refused = good.clone();
        refused[0] = LEG_END_CAPACITY_BUSY;
        assert_eq!(decode_page_reply(&refused), Err(CodecError::RefusedLegCarries));
        assert_eq!(decode_page_reply(&[7, 0, 0]), Err(CodecError::InvalidTag(7)));
        assert_eq!(decode_page_reply(&[0, 2, 0]), Err(CodecError::InvalidTag(2)));
        assert_eq!(decode_page_reply(&[0, 0, 1]), Err(CodecError::Truncated));
        assert_eq!(decode_page_reply(&[0, 0, 0x80]), Err(CodecError::BadVarint));
        assert_eq!(decode_page_reply(&[0, 0, 1, 0, 0, 2, 0]), Err(CodecError::InvalidTag(2)));
        assert_eq!(decode_page_reply(&[0, 0, 1, 0, 0, 1, 0]), Err(CodecError::Truncated));
        assert_eq!(decode_page_reply(&[0, 0, 0, 0]), Err(CodecError::TrailingBytes));
        assert_eq!(decode_page_reply(&[]), Err(CodecError::Truncated));
    }

    /// The two guards before the item list: a count its bytes cannot carry
    /// is `Truncated` before any allocation, and a refused leg's item is
    /// refused before it is read.
    #[test]
    fn page_replies_refuse_a_huge_count_and_a_refused_legs_item() {
        // A count of 2^60 - 1 in a nine-byte varint: more items than bytes.
        let huge = [0, 0, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0x0f];
        assert_eq!(decode_page_reply(&huge), Err(CodecError::Truncated));
        let refused_item = [LEG_END_UNBOUND, 0, 1, 0, 0, 0, 0];
        assert_eq!(decode_page_reply(&refused_item), Err(CodecError::RefusedLegCarries));
    }

    /// A page's shape (ADR-0141 D4): an open end without a frontier, items
    /// without one, and a stub beside an item or on a leg not ended
    /// `Budget` are each a typed error.
    #[test]
    fn page_replies_refuse_a_shape_no_leg_sends() {
        let at = LegPosition { key: b"k", pk: b"p" };
        let inline = PageItem { at, body: ItemBody::Inline(b"x") };
        let stub = PageItem { at, body: ItemBody::Stub { stored_len: 7 } };
        let shape = |end, frontier, items: Vec<PageItem<'static>>| {
            let page = PageReply { end, frontier, items };
            let mut out = Vec::new();
            // The encoder asserts the shape; write the bytes field by field.
            out.push(match end {
                LegEnd::Budget => LEG_END_BUDGET,
                LegEnd::Limit => LEG_END_LIMIT,
                LegEnd::Exhausted | LegEnd::Refused(_) => LEG_END_EXHAUSTED,
            });
            match page.frontier {
                None => out.push(FRONTIER_NONE),
                Some(at) => {
                    out.push(FRONTIER_SOME);
                    encode_position(at, &mut out);
                }
            }
            varint::encode_u64(page.items.len() as u64, &mut out);
            for item in &page.items {
                encode_position(item.at, &mut out);
                match item.body {
                    ItemBody::Inline(bytes) => {
                        out.push(ITEM_INLINE);
                        encode_bytes(bytes, &mut out);
                    }
                    ItemBody::Stub { stored_len } => {
                        out.push(ITEM_STUB);
                        out.extend_from_slice(&stored_len.to_le_bytes());
                    }
                }
            }
            decode_page_reply(&out).map(|_| ())
        };
        let open = Err(CodecError::OpenLegWithoutFrontier);
        assert_eq!(shape(LegEnd::Budget, None, vec![]), open, "an open end names its frontier");
        assert_eq!(shape(LegEnd::Limit, None, vec![]), open);
        let bare = Err(CodecError::ItemsWithoutFrontier);
        assert_eq!(shape(LegEnd::Exhausted, None, vec![inline]), bare);
        let lone = Err(CodecError::StubNotAlone);
        assert_eq!(shape(LegEnd::Budget, Some(at), vec![inline, stub]), lone);
        assert_eq!(shape(LegEnd::Exhausted, Some(at), vec![stub]), lone);
        assert_eq!(shape(LegEnd::Limit, Some(at), vec![stub]), lone);
        assert_eq!(shape(LegEnd::Budget, Some(at), vec![stub]), Ok(()));
    }

    #[test]
    #[should_panic(expected = "Batch must not nest AdoptConn")]
    fn encode_rejects_adopt_conn_in_batch() {
        let mut out = Vec::new();
        encode(&Op::Batch { ops: vec![Op::AdoptConn { token: token(0, 1), fd: 3 }] }, &mut out);
    }

    #[test]
    #[should_panic(expected = "Batch must not nest Reply")]
    fn encode_rejects_reply_in_batch() {
        let mut out = Vec::new();
        encode(
            &Op::Batch { ops: vec![Op::Reply { token: token(0, 0), outcome: Outcome::Ok }] },
            &mut out,
        );
    }

    fn frame_with(opcode: u8, payload: &[u8]) -> Vec<u8> {
        let mut frame = vec![CODEC_VERSION, opcode, 0, 0];
        frame.extend_from_slice(&(payload.len() as u32).to_le_bytes());
        frame.extend_from_slice(payload);
        frame
    }

    // ---- proptest: arbitrary op sequences round-trip byte-exact (M0-S10 AC)

    #[derive(Debug, Clone)]
    enum OwnedOp {
        Read {
            token: u64,
            slot: u16,
            key: Vec<u8>,
        },
        Write {
            token: u64,
            slot: u16,
            key: Vec<u8>,
            value: Vec<u8>,
            expire: Option<u64>,
            flags: u8,
        },
        Apply {
            token: u64,
            slot: u16,
            cmd: u8,
            args: Vec<Vec<u8>>,
            program: bool,
        },
        ApplyNs {
            token: u64,
            slot: u16,
            cmd: u8,
            ns: u32,
            args: Vec<Vec<u8>>,
            program: bool,
            lane: u32,
        },
        Batch {
            ops: Vec<OwnedOp>,
        },
        Reply {
            token: u64,
            outcome: OwnedOutcome,
        },
    }

    #[derive(Debug, Clone)]
    enum OwnedOutcome {
        Ok,
        Bytes(Vec<u8>),
        ErrorReply(Vec<u8>),
        Int(i64),
        Nil,
        Bool(bool),
        Err(u16),
    }

    impl OwnedOp {
        fn to_op(&self) -> Op<'_> {
            match self {
                OwnedOp::Read { token, slot, key } => {
                    Op::Read { token: FabricToken(*token), slot: KeySlot::new(*slot).unwrap(), key }
                }
                OwnedOp::Write { token, slot, key, value, expire, flags } => Op::Write {
                    token: FabricToken(*token),
                    slot: KeySlot::new(*slot).unwrap(),
                    key,
                    value,
                    expire_at: expire.map(Nanos),
                    flags: WriteFlags::from_bits(*flags).unwrap(),
                },
                OwnedOp::Apply { token, slot, cmd, args, program } => {
                    let slices: Vec<&[u8]> = args.iter().map(Vec::as_slice).collect();
                    Op::Apply {
                        token: FabricToken(*token),
                        slot: KeySlot::new(*slot).unwrap(),
                        cmd: *cmd,
                        args: ApplyArgs::new(&slices).unwrap(),
                        program: *program,
                    }
                }
                OwnedOp::ApplyNs { token, slot, cmd, ns, args, program, lane } => {
                    let slices: Vec<&[u8]> = args.iter().map(Vec::as_slice).collect();
                    Op::ApplyNs {
                        token: FabricToken(*token),
                        slot: KeySlot::new(*slot).unwrap(),
                        cmd: *cmd,
                        ns: *ns,
                        args: ApplyArgs::new(&slices).unwrap(),
                        program: *program,
                        lane: LaneNumber::of_slot(*lane),
                    }
                }
                OwnedOp::Batch { ops } => Op::Batch { ops: ops.iter().map(Self::to_op).collect() },
                OwnedOp::Reply { token, outcome } => Op::Reply {
                    token: FabricToken(*token),
                    outcome: match outcome {
                        OwnedOutcome::Ok => Outcome::Ok,
                        OwnedOutcome::Bytes(b) => Outcome::Bytes(b),
                        OwnedOutcome::ErrorReply(b) => Outcome::ErrorReply(b),
                        OwnedOutcome::Int(v) => Outcome::Int(*v),
                        OwnedOutcome::Nil => Outcome::Nil,
                        OwnedOutcome::Bool(b) => Outcome::Bool(*b),
                        OwnedOutcome::Err(raw) => Outcome::Err(ErrCode::from_u16(*raw)),
                    },
                },
            }
        }
    }

    fn leaf_op() -> impl Strategy<Value = OwnedOp> {
        let bytes = prop::collection::vec(any::<u8>(), 0..64);
        prop_oneof![
            (any::<u64>(), 0..16384u16, bytes.clone())
                .prop_map(|(token, slot, key)| { OwnedOp::Read { token, slot, key } }),
            (any::<u64>(), 0..16384u16, bytes.clone(), bytes.clone(), any::<Option<u64>>(), 0..8u8)
                .prop_map(|(token, slot, key, value, expire, flags)| OwnedOp::Write {
                    token,
                    slot,
                    key,
                    value,
                    expire,
                    flags,
                }),
            (
                any::<u64>(),
                0..16384u16,
                any::<u8>(),
                prop::collection::vec(bytes.clone(), 0..3 * MAX_INLINE_APPLY_ARGS),
                any::<bool>()
            )
                .prop_map(|(token, slot, cmd, args, program)| OwnedOp::Apply {
                    token,
                    slot,
                    cmd,
                    args,
                    program
                }),
            (
                any::<u64>(),
                0..16384u16,
                any::<u8>(),
                16..=u32::MAX, // ns < 16 is not encodable (ADR-0015 D1)
                prop::collection::vec(bytes.clone(), 0..3 * MAX_INLINE_APPLY_ARGS),
                any::<bool>(),
                0..1u32 << LANE_NUMBER_BITS
            )
                .prop_map(|(token, slot, cmd, ns, args, program, lane)| {
                    OwnedOp::ApplyNs { token, slot, cmd, ns, args, program, lane }
                }),
            (any::<u64>(), outcome())
                .prop_map(|(token, outcome)| OwnedOp::Reply { token, outcome }),
        ]
    }

    fn outcome() -> impl Strategy<Value = OwnedOutcome> {
        prop_oneof![
            Just(OwnedOutcome::Ok),
            prop::collection::vec(any::<u8>(), 0..64).prop_map(OwnedOutcome::Bytes),
            prop::collection::vec(any::<u8>(), 0..64).prop_map(OwnedOutcome::ErrorReply),
            any::<i64>().prop_map(OwnedOutcome::Int),
            Just(OwnedOutcome::Nil),
            any::<bool>().prop_map(OwnedOutcome::Bool),
            any::<u16>().prop_map(OwnedOutcome::Err),
        ]
    }

    fn data_op() -> impl Strategy<Value = OwnedOp> {
        leaf_op()
            .prop_filter("batch nests data ops only", |op| !matches!(op, OwnedOp::Reply { .. }))
    }

    fn any_op() -> impl Strategy<Value = OwnedOp> {
        prop_oneof![
            4 => leaf_op(),
            1 => prop::collection::vec(data_op(), 0..8).prop_map(|ops| OwnedOp::Batch { ops }),
        ]
    }

    /// Fuzz regression (2026-06-11, first Linux hour): an `Apply` frame whose
    /// second arg length was the non-minimal varint `[0x80, 0x00]` decoded
    /// fine but re-encoded canonically — breaking decode→encode byte-exactness.
    /// Non-minimal varints are now `BadVarint`.
    #[test]
    fn non_minimal_varint_in_frame_is_rejected() {
        let crash: &[u8] = &[
            0, 3, 0, 0, 15, 0, 0, 0, // header: v0, Apply, flags 0, len 15
            0, 0, 145, 0, 0, 0, 2, 0, // token
            0, 0, // slot
            0, // cmd
            2, // argc
            0, // arg0 len (canonical 0)
            128, 0, // arg1 len: NON-MINIMAL encoding of 0
        ];
        assert_eq!(decode(crash), Err(CodecError::BadVarint));
    }

    proptest! {
        /// M0-S10 AC: arbitrary op sequences round-trip the codec byte-exact.
        /// Ignored under Miri: proptest's failure persistence needs `getcwd`,
        /// which Miri isolation forbids — and the codec is safe code whose
        /// totality is fuzz-covered (`fuzz_targets/fabric_codec.rs`); Miri's
        /// scope here is the unsafe ring (M0 §17.2 ladder).
        #[test]
        #[cfg_attr(miri, ignore)]
        fn op_sequences_round_trip_byte_exact(ops in prop::collection::vec(any_op(), 1..16)) {
            let mut stream = Vec::new();
            let mut frame_ends = Vec::new();
            for owned in &ops {
                encode(&owned.to_op(), &mut stream);
                frame_ends.push(stream.len());
            }
            let mut start = 0;
            for (owned, end) in ops.iter().zip(frame_ends) {
                let frame = &stream[start..end];
                let decoded = decode(frame).expect("decode");
                prop_assert_eq!(&decoded, &owned.to_op());
                let mut reencoded = Vec::new();
                encode(&decoded, &mut reencoded);
                prop_assert_eq!(reencoded.as_slice(), frame);
                start = end;
            }
        }

        /// Decode is total: arbitrary bytes never panic.
        #[test]
        #[cfg_attr(miri, ignore)] // see round-trip note: getcwd under isolation
        fn decode_is_total(bytes in prop::collection::vec(any::<u8>(), 0..256)) {
            let _ = decode(&bytes);
        }
    }
}

/// The progress lane's three payloads (ADR-0212 D4): round trips, the
/// header's width, the chunk's bounds and every decode error the decision
/// names, at its boundary.
#[cfg(all(test, not(loom)))]
mod stream_tests {
    use inf_foundation::CellId;

    use super::*;
    use crate::limits::STREAM_RESULT_HEADER_BYTES;

    fn stream() -> StreamId {
        let owner_generation = NonZeroU64::new(3).expect("nonzero");
        StreamId { request_token: FabricToken::new(CellId(2), 9), owner_generation }
    }

    fn round_trip(op: &Op<'_>) -> Vec<u8> {
        let mut out = Vec::new();
        encode(op, &mut out);
        assert_eq!(decode(&out).as_ref(), Ok(op));
        assert_eq!(encoded_len(op), out.len(), "the measure is the encoder's length");
        out
    }

    fn result(result: StreamResult<'_>) -> Op<'_> {
        Op::StreamResult { progress: ProgressToken(11), stream: stream(), sequence: 1, result }
    }

    fn frame(opcode: u8, payload: &[u8]) -> Vec<u8> {
        let mut out = vec![CODEC_VERSION, opcode, 0, 0];
        out.extend_from_slice(&u32::try_from(payload.len()).expect("small").to_le_bytes());
        out.extend_from_slice(payload);
        out
    }

    fn refusal(opcode: u8, payload: &[u8]) -> Option<CodecError> {
        decode(&frame(opcode, payload)).err()
    }

    #[test]
    fn every_payload_round_trips() {
        for length in
            [StreamLength::Unmeasured, StreamLength::Measured(0), StreamLength::Measured(u64::MAX)]
        {
            let outcome = Outcome::StreamReady { stream: stream(), length };
            round_trip(&Op::Reply { token: FabricToken::new(CellId(1), 4), outcome });
        }
        for action in [StreamAction::Next, StreamAction::Cancel, StreamAction::Keep] {
            let progress = ProgressToken(u64::MAX);
            round_trip(&Op::StreamStep { progress, stream: stream(), sequence: 0, action });
        }
        let max = vec![7u8; REPLY_CHUNK_BYTES_MAX];
        let chunks = [(false, &b"x"[..]), (true, &b""[..]), (true, &max[..]), (false, &max[..])];
        for (last, bytes) in chunks {
            round_trip(&result(StreamResult::Chunk(Chunk::new(last, bytes).expect("in bounds"))));
        }
        round_trip(&result(StreamResult::Cancelled));
        round_trip(&result(StreamResult::Stale));
        round_trip(&result(StreamResult::Released(ReleaseCause::Capacity)));
        round_trip(&result(StreamResult::Released(ReleaseCause::Changed)));
        round_trip(&result(StreamResult::Kept));
    }

    /// The header before a chunk's bytes is the 38 bytes the limit states,
    /// and a maximum chunk's frame is that plus the chunk.
    #[test]
    fn a_chunk_frame_is_its_header_and_its_bytes() {
        let empty = round_trip(&result(StreamResult::Chunk(Chunk::new(true, b"").unwrap())));
        assert_eq!(empty.len() - HEADER_LEN, STREAM_RESULT_HEADER_BYTES);
        let max = vec![0u8; REPLY_CHUNK_BYTES_MAX];
        let full = round_trip(&result(StreamResult::Chunk(Chunk::new(true, &max).unwrap())));
        assert_eq!(full.len() - HEADER_LEN, STREAM_RESULT_HEADER_BYTES + REPLY_CHUNK_BYTES_MAX);
    }

    /// 0, 1, limit − 1, limit and limit + 1 bytes; empty only as the last.
    #[test]
    fn the_chunk_bounds_are_its_constructor() {
        let bytes = vec![1u8; REPLY_CHUNK_BYTES_MAX + 1];
        assert_eq!(Chunk::new(false, &bytes[..0]), Err(CodecError::EmptyChunk));
        assert!(Chunk::new(true, &bytes[..0]).is_ok());
        for len in [1, REPLY_CHUNK_BYTES_MAX - 1, REPLY_CHUNK_BYTES_MAX] {
            assert!(Chunk::new(false, &bytes[..len]).is_ok(), "{len}");
        }
        let over = REPLY_CHUNK_BYTES_MAX as u64 + 1;
        assert_eq!(Chunk::new(true, &bytes), Err(CodecError::OversizedChunk(over)));
    }

    /// Each refusal D4 names, written by hand at the byte that carries it.
    #[test]
    fn every_named_decode_error() {
        let step = round_trip(&Op::StreamStep {
            progress: ProgressToken(1),
            stream: stream(),
            sequence: 2,
            action: StreamAction::Next,
        });
        let payload = &step[HEADER_LEN..];
        let patched = |at: usize, value: &[u8]| {
            let mut bytes = payload.to_vec();
            bytes[at..at + value.len()].copy_from_slice(value);
            refusal(OP_STREAM_STEP, &bytes)
        };
        assert_eq!(patched(16, &0u64.to_le_bytes()), Some(CodecError::ZeroGeneration));
        assert_eq!(patched(32, &[2]), None, "a Keep is the last action named");
        assert_eq!(patched(32, &[3]), Some(CodecError::InvalidTag(3)));
        let mut trailing = payload.to_vec();
        trailing.push(0);
        assert_eq!(refusal(OP_STREAM_STEP, &trailing), Some(CodecError::TrailingBytes));
        assert_eq!(refusal(OP_STREAM_STEP, &payload[..32]), Some(CodecError::Truncated));
        let mut flagged = step.clone();
        flagged[2] = 1;
        assert_eq!(decode(&flagged).err(), Some(CodecError::FlagNotApplicable(OP_STREAM_STEP)));

        let ready = round_trip(&Op::Reply {
            token: FabricToken(5),
            outcome: Outcome::StreamReady { stream: stream(), length: StreamLength::Unmeasured },
        });
        let ready = &ready[HEADER_LEN..];
        let patched = |at: usize, value: &[u8]| {
            let mut bytes = ready.to_vec();
            bytes[at..at + value.len()].copy_from_slice(value);
            refusal(OP_REPLY, &bytes)
        };
        assert_eq!(patched(17, &0u64.to_le_bytes()), Some(CodecError::ZeroGeneration));
        assert_eq!(patched(25, &[2]), Some(CodecError::InvalidTag(2)));
        assert_eq!(patched(26, &5u64.to_le_bytes()), Some(CodecError::UnmeasuredLength(5)));

        let chunk = round_trip(&result(StreamResult::Chunk(Chunk::new(false, b"ab").unwrap())));
        let chunk = &chunk[HEADER_LEN..];
        let patched = |at: usize, value: &[u8]| {
            let mut bytes = chunk.to_vec();
            bytes[at..at + value.len()].copy_from_slice(value);
            refusal(OP_STREAM_RESULT, &bytes)
        };
        assert_eq!(patched(32, &[4]), Some(CodecError::TrailingBytes), "a Kept carries no byte");
        assert_eq!(patched(32, &[5]), Some(CodecError::InvalidTag(5)));
        assert_eq!(patched(33, &[2]), Some(CodecError::InvalidTag(2)));
        let mut empty = chunk[..34].to_vec();
        empty.extend_from_slice(&0u32.to_le_bytes());
        assert_eq!(refusal(OP_STREAM_RESULT, &empty), Some(CodecError::EmptyChunk));
        let mut over = chunk[..34].to_vec();
        let wide = u32::try_from(REPLY_CHUNK_BYTES_MAX + 1).unwrap();
        over.extend_from_slice(&wide.to_le_bytes());
        over.resize(over.len() + REPLY_CHUNK_BYTES_MAX + 1, 0);
        let refused = refusal(OP_STREAM_RESULT, &over);
        assert_eq!(refused, Some(CodecError::OversizedChunk(u64::from(wide))));
        let released = round_trip(&result(StreamResult::Released(ReleaseCause::Changed)));
        let mut cause = released[HEADER_LEN..].to_vec();
        cause[33] = 2;
        assert_eq!(refusal(OP_STREAM_RESULT, &cause), Some(CodecError::InvalidTag(2)));
    }

    /// The new ops never nest in a batch: the decoder refuses the shape.
    #[test]
    fn a_progress_op_in_a_batch_is_refused() {
        for op in [
            Op::StreamStep {
                progress: ProgressToken(1),
                stream: stream(),
                sequence: 0,
                action: StreamAction::Cancel,
            },
            Op::StreamStep {
                progress: ProgressToken(1),
                stream: stream(),
                sequence: 0,
                action: StreamAction::Keep,
            },
            result(StreamResult::Stale),
            result(StreamResult::Kept),
        ] {
            let leaf = round_trip(&op);
            let mut payload = Vec::new();
            varint::encode_u64(1, &mut payload);
            payload.extend_from_slice(&leaf);
            assert_eq!(refusal(OP_BATCH, &payload), Some(CodecError::ProgressInBatch));
        }
    }

    /// The fuzz target's seeds for the three payloads decode, and to the
    /// shapes they were written for.
    #[test]
    fn the_fuzz_seeds_decode() {
        let ready = decode(include_bytes!("../fuzz/seeds/fabric_codec/stream_ready"));
        assert!(matches!(
            ready,
            Ok(Op::Reply {
                outcome: Outcome::StreamReady { length: StreamLength::Measured(70_000), .. },
                ..
            })
        ));
        let step = decode(include_bytes!("../fuzz/seeds/fabric_codec/stream_step"));
        assert!(matches!(step, Ok(Op::StreamStep { action: StreamAction::Next, sequence: 1, .. })));
        let chunk = decode(include_bytes!("../fuzz/seeds/fabric_codec/stream_result"));
        let Ok(Op::StreamResult { result: StreamResult::Chunk(chunk), .. }) = chunk else {
            panic!("a chunk: {chunk:?}");
        };
        assert!(chunk.last());
        assert_eq!(chunk.bytes(), b"$5\r\nhello\r\n");
        let keep = decode(include_bytes!("../fuzz/seeds/fabric_codec/stream_keep"));
        assert!(matches!(keep, Ok(Op::StreamStep { action: StreamAction::Keep, sequence: 1, .. })));
        let kept = decode(include_bytes!("../fuzz/seeds/fabric_codec/stream_kept"));
        assert!(matches!(
            kept,
            Ok(Op::StreamResult { result: StreamResult::Kept, sequence: 1, .. })
        ));
        let point = decode(include_bytes!("../fuzz/seeds/fabric_codec/fetch_point"));
        assert!(matches!(point, Ok(Op::QueryOp { leg: QueryLeg::Fetch { at: None, .. }, .. })));
        let stub = decode(include_bytes!("../fuzz/seeds/fabric_codec/fetch_stub"));
        let at = Some(LegPosition { key: b"k", pk: b"doc:1" });
        assert!(
            matches!(stub, Ok(Op::QueryOp { leg: QueryLeg::Fetch { at: a, .. }, .. }) if a == at)
        );
    }
}
