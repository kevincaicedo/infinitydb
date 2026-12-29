//! Batch frame layouts **v1** (M2-S01, ADR-0011), **v2** (M2.5-S12,
//! ADR-0031), and **v3** (M4.5-S34, ADR-0086 D3). One frame per
//! reactor-loop iteration groups that iteration's records so the log is
//! written with one `writev` and replayed validate-then-apply per frame
//! (L3). The writer emits v2 on buffered segments and v3 on `O_DIRECT`
//! segments; the decoder accepts all three forever on the alpha line
//! (ADR-0031 D2).
//!
//! ```text
//! frame   := header · body · trailer [· padding]
//! header  := magic: [u8;4] = "IFR1" | "IFR2" | "IFR3"
//!            frame_len: u32 LE       — total bytes, header+body+trailer (padding excluded)
//!            record_count: u32 LE    — ≥ 1 (empty iterations emit no frame)
//!            first_lsn: u32 LE × 2   — (segment, offset) of the FIRST record
//!            -- v2/v3 only (ADR-0031 D1) --
//!            epoch: u32 LE           — log life this frame belongs to (≥ 1)
//!            seq: u64 LE             — frame ordinal within the epoch (from 1)
//!            covered_lsn: u64 LE     — durability watermark at seal (Lsn::to_u64)
//! body    := record_count records (record.rs)
//! trailer := CRC32C(header · body): u32 LE
//! padding := v3 only — zero bytes up to the next FRAME_ALIGN boundary
//! ```
//!
//! A record's LSN is the byte offset of its length prefix within the
//! segment; the first record therefore sits at `frame offset + header
//! length` (20 for v1, 40 for v2/v3), and the iterator derives every
//! subsequent LSN from record extents. All-zero magic means preallocated,
//! never-written bytes — the end of the active segment's tail
//! (M2-S04/S14 build tail policy on that signal).
//!
//! **v3 is v2 with an aligned successor** (ADR-0086 D3): the layout and
//! the CRC are identical; only the magic differs, and the next frame
//! begins at `align_up(base + frame_len, FRAME_ALIGN)` instead of at
//! `base + frame_len`. That is what lets a frame be one `O_DIRECT`
//! write-through (FUA-class) write: aligned offset, aligned length,
//! zeroed padding written by the frame's own write. The reader rounds up
//! after a v3 frame and applies the end-of-log rule at the boundary; it
//! does **not** validate the padding bytes — the frame's CRC is the
//! evidence, a padding sector that did not land is not.
//!
//! The v2 stamp is what lets recovery distinguish a torn un-covered tail
//! from covered bytes the disk lost (the ADR-0021 D3 refusal class):
//! `covered_lsn` is a CRC-protected attestation of the watermark, `epoch`
//! separates log lives so discarded residue can never re-enter a replay
//! prefix, and `seq` pins writer continuity (ADR-0031 D3–D5).

// ADR-0144 D2/D3: bytes from a log file enter here first.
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

use inf_simd::crc32c;

use crate::lsn::{Lsn, SegmentId};
use crate::record::{RecordDecodeError, RecordView, decode_record};

/// Legacy v1 magic — read support only (ADR-0031 D2).
pub const FRAME_MAGIC_V1: [u8; 4] = *b"IFR1";
/// The v2 magic — what the writer emits on buffered segments
/// ([`FrameLayout::Packed`]).
pub const FRAME_MAGIC: [u8; 4] = *b"IFR2";
/// The v3 magic (ADR-0086 D3) — the v2 layout whose successor is
/// [`FRAME_ALIGN`]-aligned; what the writer emits on `O_DIRECT` segments
/// ([`FrameLayout::Aligned`]).
pub const FRAME_MAGIC_V3: [u8; 4] = *b"IFR3";
/// Successor alignment of a v3 frame: the device's physical page and the
/// `O_DIRECT` offset/length/memory alignment every realistic device
/// accepts (ADR-0086 D3 — a constant, not a probed value).
pub const FRAME_ALIGN: u32 = 4096;
pub const FRAME_HEADER_LEN_V1: usize = 20;
/// Header length of the current (v2/v3) format.
pub const FRAME_HEADER_LEN: usize = 40;
pub const FRAME_TRAILER_LEN: usize = 4;
/// Smallest well-formed v1 frame: header + one minimal record + CRC.
pub const MIN_FRAME_LEN_V1: u32 = 28;
const _: () = assert!(
    MIN_FRAME_LEN_V1 as usize == FRAME_HEADER_LEN_V1 + 4 + FRAME_TRAILER_LEN,
    "MIN_FRAME_LEN_V1 is header + minimal record + trailer"
);
/// Smallest well-formed frame of the current format.
pub const MIN_FRAME_LEN: u32 = 48;
const _: () = assert!(
    MIN_FRAME_LEN as usize == FRAME_HEADER_LEN + 4 + FRAME_TRAILER_LEN,
    "MIN_FRAME_LEN is header + minimal record + trailer"
);
/// Leading + trailing alignment slack of a [`FrameBuilder`] buffer.
const BUILDER_SLACK_LEN: usize = 2 * FRAME_ALIGN as usize;
/// Default decoder bound on a single frame. Real frames are bounded by the
/// staging ring capacity (M2-S03); the decoder cap exists so a corrupt
/// length field cannot command absurd skips.
pub const DEFAULT_MAX_FRAME_LEN: u32 = 64 << 20;

/// The v2 per-frame stamp (ADR-0031 D1): which log life wrote the frame
/// (`epoch`), where in that life (`seq`, from 1, +1 per frame), and what
/// the group-commit durability watermark attested at seal time
/// (`covered_lsn` = `Lsn::to_u64`, 0 = nothing covered yet).
#[derive(Copy, Clone, PartialEq, Eq, Debug)]
pub struct FrameStamp {
    pub epoch: u32,
    pub seq: u64,
    pub covered_lsn: u64,
}

/// Header length for a frame carrying (or not carrying) a stamp.
#[must_use]
pub const fn frame_header_len(has_stamp: bool) -> usize {
    if has_stamp { FRAME_HEADER_LEN } else { FRAME_HEADER_LEN_V1 }
}

/// `len` rounded up to the next [`FRAME_ALIGN`] multiple — the on-disk
/// extent of a v3 frame and the base of its successor. Saturates at
/// `u32::MAX` for the top 4095 values (review 2026-08-30 F-L02-04: the
/// plain multiply wrapped to 0 there); a frame the decoder admits never
/// reaches saturation — `decode_frame` refuses any frame whose padded
/// extent does not fit a u32 segment (ADR-0126 D1 as amended).
#[must_use]
pub const fn align_up_frame(len: u32) -> u32 {
    match len.checked_next_multiple_of(FRAME_ALIGN) {
        Some(padded) => padded,
        None => u32::MAX,
    }
}

/// How a sealed frame lies on the device (ADR-0086 D3). The segment's I/O
/// mode picks it at seal time: buffered segments pack (v2), `O_DIRECT`
/// segments align (v3).
#[derive(Copy, Clone, PartialEq, Eq, Debug)]
pub enum FrameLayout {
    /// v2: the successor begins exactly at `base + frame_len`.
    Packed,
    /// v3: zero-padded to [`FRAME_ALIGN`]; the successor begins at
    /// `align_up(base + frame_len)`.
    Aligned,
}

impl FrameLayout {
    /// Bytes the frame occupies on the device under this layout.
    #[must_use]
    pub const fn padded_len(self, frame_len: u32) -> u32 {
        match self {
            FrameLayout::Packed => frame_len,
            FrameLayout::Aligned => align_up_frame(frame_len),
        }
    }
}

/// Accumulates one iteration's records and seals them into a v2 or v3
/// frame. The buffer is allocated once with [`FRAME_ALIGN`] slack on both
/// ends and the frame is built at its first aligned offset, so the
/// sealed bytes are a legal `O_DIRECT` source (ADR-0086 D6 — the
/// ADR-0054 D2 `align_offset` shape, no unsafe); it never reallocates
/// while the owner respects `capacity` (the staging ring refuses beyond
/// it), and it is reused across iterations (`reset`) — zero steady-state
/// allocation on the append path (L5; asserted end-to-end in M2-S03).
#[derive(Debug)]
pub struct FrameBuilder {
    buf: Vec<u8>,
    /// First aligned offset inside `buf`: the frame base.
    at: usize,
    record_count: u32,
    sealed: bool,
    /// Bytes of the sealed frame including padding (valid while sealed).
    sealed_len: usize,
}

impl Default for FrameBuilder {
    fn default() -> Self {
        FrameBuilder::new()
    }
}

/// What an append asks for ahead of the next one: 16 lines, as many as a core
/// waits for at once. A longer record's later lines are a run the CPU follows
/// by itself.
const NEXT_RECORD_BYTES_MAX: usize = 1024;
const CACHE_LINE_BYTES: usize = 64;

impl FrameBuilder {
    #[must_use]
    pub fn new() -> FrameBuilder {
        FrameBuilder::with_capacity(0)
    }

    /// A builder for frames of up to `capacity` bytes (header + records +
    /// trailer). Allocation: `capacity + 2 × FRAME_ALIGN` — one alignment
    /// of leading slack (the aligned base lands inside it) and one of
    /// trailing slack (the v3 padding) — so a `capacity`-bounded owner can
    /// never make the buffer grow.
    #[must_use]
    pub fn with_capacity(capacity: usize) -> FrameBuilder {
        let align = FRAME_ALIGN as usize;
        // Saturating: a capacity no allocation can serve is the allocator's
        // capacity fail-stop, never a wrapped (small) buffer.
        let mut buf =
            Vec::with_capacity(capacity.max(FRAME_HEADER_LEN).saturating_add(BUILDER_SLACK_LEN));
        buf.resize(align, 0);
        let at = buf.as_ptr().align_offset(align);
        debug_assert!(at < align, "an aligned base fits the leading slack");
        buf.truncate(at);
        buf.extend_from_slice(&[0; FRAME_HEADER_LEN]);
        FrameBuilder { buf, at, record_count: 0, sealed: false, sealed_len: 0 }
    }

    #[must_use]
    pub fn record_count(&self) -> u32 {
        self.record_count
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.record_count == 0
    }

    /// Total frame size (header + records so far + trailer, **padding
    /// excluded**) — what `SegmentRotor::begin_frame` reserves under
    /// [`FrameLayout::Packed`]; the rotor pads it for `Aligned`.
    #[must_use]
    #[allow(
        clippy::arithmetic_side_effects,
        reason = "bound: buf holds at + FRAME_HEADER_LEN bytes since new/reset, and a Vec's \
                  length (<= isize::MAX) plus the 4-byte trailer fits usize; try_from owns u32"
    )]
    pub fn frame_len(&self) -> u32 {
        u32::try_from(self.buf.len() - self.at + FRAME_TRAILER_LEN).expect("frame exceeds u32")
    }

    /// Append one record, encoding directly into the frame buffer.
    ///
    /// # Panics
    /// If called after `finalize` without `reset` — an internal invariant
    /// of the LOG step, not a runtime condition.
    #[allow(
        clippy::arithmetic_side_effects,
        reason = "bound: a record is >= 1 byte, so a count past u32::MAX is a frame past \
                  u32::MAX bytes, which finalize's frame_len refuses before it reads the count; \
                  encoding only grows the buffer"
    )]
    pub fn append(&mut self, record: &RecordView<'_>) {
        assert!(!self.sealed, "append on a sealed frame (missing reset)");
        let from = self.buf.len();
        record.encode_into(&mut self.buf);
        self.record_count += 1;
        // The lines after it were last this buffer's frame before, long out of
        // the cache. The next record is as long as this one more often than
        // not: its lines arrive while its command runs.
        let lines = (self.buf.len() - from).min(NEXT_RECORD_BYTES_MAX).div_ceil(CACHE_LINE_BYTES);
        for line in self.buf.spare_capacity_mut().chunks(CACHE_LINE_BYTES).take(lines) {
            inf_simd::prefetch_read(line.as_ptr().cast());
        }
    }

    /// Seal the frame: patch the header with `first_record_lsn` (the LSN of
    /// the first record — frame base + [`FRAME_HEADER_LEN`]) and the
    /// `stamp`, append the CRC32C trailer, and — under
    /// [`FrameLayout::Aligned`] — zero-pad to the next [`FRAME_ALIGN`]
    /// boundary (every padding byte is written, never left over from a
    /// previous frame: the "zero every padding byte that crosses a trust
    /// boundary" rule). Returns the finished frame bytes, padding included.
    ///
    /// # Panics
    /// On an empty frame — record_count ≥ 1 is a format invariant; callers
    /// never seal an iteration that staged nothing. Also if the stamp is
    /// malformed (`epoch == 0` or `seq == 0` — reserved by ADR-0031 D1) or
    /// the covered watermark leads the frame's own records (it can never
    /// lead the append cursor).
    #[allow(
        clippy::arithmetic_side_effects,
        reason = "bound: buf.len() >= at (new/reset), at <= buf.len() <= isize::MAX and the \
                  padded length is a u32, so each sum fits the 64-bit usize inf-foundation \
                  asserts; FRAME_ALIGN is a non-zero const"
    )]
    pub fn finalize(
        &mut self,
        first_record_lsn: Lsn,
        stamp: FrameStamp,
        layout: FrameLayout,
    ) -> &[u8] {
        assert!(self.record_count > 0, "finalize of an empty frame");
        assert!(!self.sealed, "double finalize (missing reset)");
        assert!(stamp.epoch > 0, "frame epoch 0 is reserved (ADR-0031 D1)");
        assert!(stamp.seq > 0, "frame seq 0 is reserved (ADR-0031 D1)");
        assert!(
            stamp.covered_lsn <= first_record_lsn.to_u64(),
            "covered watermark leads the frame's own records"
        );
        let frame_len = self.frame_len();
        let magic = match layout {
            FrameLayout::Packed => FRAME_MAGIC,
            FrameLayout::Aligned => FRAME_MAGIC_V3,
        };
        let at = self.at;
        let header = &mut self.buf[at..];
        header[0..4].copy_from_slice(&magic);
        header[4..8].copy_from_slice(&frame_len.to_le_bytes());
        header[8..12].copy_from_slice(&self.record_count.to_le_bytes());
        header[12..16].copy_from_slice(&first_record_lsn.segment.0.to_le_bytes());
        header[16..20].copy_from_slice(&first_record_lsn.offset.to_le_bytes());
        header[20..24].copy_from_slice(&stamp.epoch.to_le_bytes());
        header[24..32].copy_from_slice(&stamp.seq.to_le_bytes());
        header[32..40].copy_from_slice(&stamp.covered_lsn.to_le_bytes());
        let crc = crc32c(&self.buf[at..]);
        self.buf.extend_from_slice(&crc.to_le_bytes());
        debug_assert_eq!(self.buf.len() - at, frame_len as usize, "frame_len accounts the trailer");
        let padded = layout.padded_len(frame_len) as usize;
        self.buf.resize(at + padded, 0);
        self.sealed = true;
        self.sealed_len = padded;
        if layout == FrameLayout::Aligned {
            debug_assert_eq!(self.buf[at..].as_ptr() as usize % FRAME_ALIGN as usize, 0);
            debug_assert!(self.buf[at + frame_len as usize..].iter().all(|&b| b == 0));
        }
        &self.buf[at..]
    }

    /// The finished frame bytes (padding included), available from
    /// `finalize` until `reset` — what an in-flight write (the M2-S03
    /// staging lease) hands to the `writev`.
    ///
    /// # Panics
    /// If the frame has not been finalized — an internal invariant of the
    /// LOG step.
    #[must_use]
    pub fn sealed_frame(&self) -> &[u8] {
        assert!(self.sealed, "sealed_frame before finalize");
        &self.buf[self.at..][..self.sealed_len]
    }

    /// The finished frame's length (padding included), 0 before
    /// `finalize` — an observability read that never panics.
    #[must_use]
    pub fn sealed_len(&self) -> usize {
        self.sealed_len
    }

    /// Clear for the next iteration, keeping the allocation. O(1): only the
    /// header is re-zeroed; a later `finalize` rewrites every byte it
    /// emits (padding included).
    pub fn reset(&mut self) {
        self.buf.truncate(self.at);
        self.buf.extend_from_slice(&[0; FRAME_HEADER_LEN]);
        self.record_count = 0;
        self.sealed = false;
        self.sealed_len = 0;
    }
}

/// Why a frame failed to decode. `ZeroMagic` is the *expected* end of an
/// active segment's preallocated tail; every other variant is a torn write
/// or corruption, and M2-S14 owns the torn-final vs interior-corruption
/// policy split.
#[derive(Copy, Clone, PartialEq, Eq, Debug)]
pub enum FrameDecodeError {
    /// Fewer bytes available than the frame (or header) claims — the
    /// torn-tail candidate.
    Truncated {
        needed: usize,
        available: usize,
    },
    /// Magic is all zeroes: preallocated, never-written region.
    ZeroMagic,
    BadMagic {
        found: [u8; 4],
    },
    /// `frame_len` below the version's minimum or above the configured cap.
    BadLength {
        len: u32,
    },
    /// CRC-valid writers never emit zero records; corruption.
    ZeroRecordCount,
    /// v2 stamps never carry epoch 0, seq 0, or an attestation past the
    /// frame's own first record (ADR-0031 D1); corruption.
    BadStamp,
    CrcMismatch {
        stored: u32,
        computed: u32,
    },
    /// `first_lsn.offset` cannot be a frame's own record cursor: it sits
    /// below one header length, or the frame's bytes would run past the
    /// `u32` offset ceiling. Honest writers derive it as `base + header_len`
    /// (20 for v1, 40 for v2) inside a segment — ADR-0011 D2 as restated
    /// per-version by ADR-0126 D1 — so either shape is corruption.
    BadFirstLsn {
        offset: u32,
    },
}

impl fmt::Display for FrameDecodeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            FrameDecodeError::Truncated { needed, available } => {
                write!(f, "frame truncated: needs {needed} bytes, {available} available")
            }
            FrameDecodeError::ZeroMagic => write!(f, "zero magic (preallocated tail)"),
            FrameDecodeError::BadMagic { found } => write!(f, "bad frame magic {found:02x?}"),
            FrameDecodeError::BadLength { len } => write!(f, "bad frame length {len}"),
            FrameDecodeError::ZeroRecordCount => write!(f, "frame with zero records"),
            FrameDecodeError::BadStamp => write!(f, "frame stamp with reserved epoch/seq 0"),
            FrameDecodeError::CrcMismatch { stored, computed } => {
                write!(f, "frame CRC mismatch: stored {stored:#010x}, computed {computed:#010x}")
            }
            FrameDecodeError::BadFirstLsn { offset } => {
                write!(f, "frame first_lsn offset {offset} cannot address this frame's records")
            }
        }
    }
}

impl std::error::Error for FrameDecodeError {}

/// A validated frame borrowing the underlying bytes. Constructed only by
/// [`decode_frame`] after the CRC check — holding a `FrameRef` means
/// header+body integrity already passed. `stamp` is `None` for v1 frames
/// (they attest nothing — ADR-0031 D4).
#[derive(Copy, Clone, Debug)]
pub struct FrameRef<'a> {
    first_lsn: Lsn,
    record_count: u32,
    stamp: Option<FrameStamp>,
    layout: FrameLayout,
    frame_len: u32,
    body: &'a [u8],
}

impl<'a> FrameRef<'a> {
    #[must_use]
    pub fn first_lsn(&self) -> Lsn {
        self.first_lsn
    }

    #[must_use]
    pub fn record_count(&self) -> u32 {
        self.record_count
    }

    /// The v2/v3 stamp, `None` on a legacy v1 frame.
    #[must_use]
    pub fn stamp(&self) -> Option<FrameStamp> {
        self.stamp
    }

    /// How this frame lies on the device: `Aligned` for v3 (the successor
    /// is [`FRAME_ALIGN`]-aligned), `Packed` otherwise.
    #[must_use]
    pub fn layout(&self) -> FrameLayout {
        self.layout
    }

    /// Header + body + trailer bytes (the `frame_len` field).
    #[must_use]
    pub fn frame_len(&self) -> u32 {
        self.frame_len
    }

    /// Bytes from this frame's base to its successor's base — the reader's
    /// advance (ADR-0086 D3): `frame_len` for v1/v2, the aligned extent for
    /// v3.
    #[must_use]
    pub fn padded_len(&self) -> u32 {
        self.layout.padded_len(self.frame_len)
    }

    /// This frame's header length (version-dependent) — the distance from
    /// the frame base to `first_lsn`.
    #[must_use]
    pub fn header_len(&self) -> usize {
        frame_header_len(self.stamp.is_some())
    }

    /// Iterate `(lsn, record)` pairs. Any `Err` inside a CRC-valid frame is
    /// corruption-or-bug: replay fail-stops (§8.4), never skips.
    #[must_use]
    pub fn records(&self) -> RecordIter<'a> {
        RecordIter {
            body: self.body,
            offset: 0,
            declared: self.record_count,
            remaining: self.record_count,
            first_lsn: self.first_lsn,
            next_lsn: self.first_lsn,
            failed: false,
        }
    }

    /// The record walk again from `cursor`, a position this frame's own
    /// iterator produced ([`RecordIter::cursor`]): the next record decodes
    /// at the cursor's body offset with the LSN the unparked walk gives it,
    /// so a walk parked after every record yields what one walk yields,
    /// errors included (ADR-0174 A1: the segment reader re-issues the frame
    /// it holds for a cursor its record iterator produced).
    ///
    /// # Errors
    /// [`CursorMismatch`] for a cursor of another frame (its first LSN
    /// differs) or one past this frame's body or record count — no input
    /// reaches it from a cursor this frame's iterator made.
    pub fn records_from(&self, cursor: &RecordCursor) -> Result<RecordIter<'a>, CursorMismatch> {
        let offset = usize::try_from(cursor.offset).map_err(|_| CursorMismatch)?;
        if cursor.first_lsn != self.first_lsn
            || offset > self.body.len()
            || cursor.remaining > self.record_count
        {
            return Err(CursorMismatch);
        }
        let next_offset = self.first_lsn.offset.checked_add(cursor.offset).ok_or(CursorMismatch)?;
        Ok(RecordIter {
            body: self.body,
            offset,
            declared: self.record_count,
            remaining: cursor.remaining,
            first_lsn: self.first_lsn,
            next_lsn: Lsn::new(self.first_lsn.segment, next_offset),
            failed: false,
        })
    }

    /// The header facts the segment reader keeps to re-issue this frame
    /// without a second CRC pass ([`FrameHead::reissue`]).
    pub(crate) fn head(&self) -> FrameHead {
        FrameHead {
            first_lsn: self.first_lsn,
            record_count: self.record_count,
            stamp: self.stamp,
            layout: self.layout,
            frame_len: self.frame_len,
        }
    }
}

/// A decoded frame's header facts, without its bytes: what the segment
/// reader keeps of the frame it last returned, so that frame can be handed
/// out again over the same buffer bytes, which `decode_frame` already
/// CRC-checked and nothing rewrites before the reader's next step.
#[derive(Copy, Clone, Debug)]
pub(crate) struct FrameHead {
    first_lsn: Lsn,
    record_count: u32,
    stamp: Option<FrameStamp>,
    layout: FrameLayout,
    frame_len: u32,
}

impl FrameHead {
    /// The frame over `frame`, the bytes from its base on that
    /// [`decode_frame`] validated: `None` when they are shorter than the
    /// frame, which no reader that keeps its buffer reaches.
    pub(crate) fn reissue(self, frame: &[u8]) -> Option<FrameRef<'_>> {
        let header_len = frame_header_len(self.stamp.is_some());
        let body_end = usize::try_from(self.frame_len).ok()?.checked_sub(FRAME_TRAILER_LEN)?;
        let body = frame.get(header_len..body_end)?;
        Some(FrameRef {
            first_lsn: self.first_lsn,
            record_count: self.record_count,
            stamp: self.stamp,
            layout: self.layout,
            frame_len: self.frame_len,
            body,
        })
    }
}

/// Where one frame's record walk stands, made only by
/// [`RecordIter::cursor`]: the frame's first LSN, the body offset of the
/// next record and the records not yet yielded. Plain data, so it is held
/// across a suspension where a borrow of the frame cannot be;
/// [`FrameRef::records_from`] resumes from it on the same frame and refuses
/// it on any other. Neither `Clone` nor `Copy`: a copy saved before a move
/// and written back after it would rewind the walk.
#[derive(Debug, PartialEq, Eq)]
pub struct RecordCursor {
    first_lsn: Lsn,
    offset: u32,
    remaining: u32,
}

impl RecordCursor {
    /// The first LSN of the frame this cursor walks.
    #[must_use]
    pub fn first_lsn(&self) -> Lsn {
        self.first_lsn
    }

    /// The body offset of the next record: the frame's body bytes the walk
    /// has passed.
    #[must_use]
    pub fn body_offset(&self) -> u32 {
        self.offset
    }

    /// Records the walk has not yielded yet.
    #[must_use]
    pub fn remaining(&self) -> u32 {
        self.remaining
    }
}

/// A [`RecordCursor`] presented to a frame it does not belong to.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct CursorMismatch;

impl fmt::Display for CursorMismatch {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "a record cursor presented to a frame it does not walk")
    }
}

impl std::error::Error for CursorMismatch {}

/// Record-level errors surfaced while walking a CRC-valid frame.
#[derive(Copy, Clone, PartialEq, Eq, Debug)]
pub enum FrameRecordError {
    Record(RecordDecodeError),
    /// Body bytes remain after `record_count` records.
    TrailingBytes {
        at: usize,
    },
    /// Body ended before `record_count` records were read.
    MissingRecords {
        decoded: u32,
        declared: u32,
    },
}

impl fmt::Display for FrameRecordError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            FrameRecordError::Record(err) => write!(f, "record error in frame: {err}"),
            FrameRecordError::TrailingBytes { at } => {
                write!(f, "trailing bytes after last record at body offset {at}")
            }
            FrameRecordError::MissingRecords { decoded, declared } => {
                write!(f, "frame body ended after {decoded} of {declared} records")
            }
        }
    }
}

impl std::error::Error for FrameRecordError {}

/// Iterator over the records of one frame. Fused: after the first error or
/// the final record it yields `None` forever.
#[derive(Debug)]
pub struct RecordIter<'a> {
    body: &'a [u8],
    offset: usize,
    declared: u32,
    remaining: u32,
    first_lsn: Lsn,
    next_lsn: Lsn,
    failed: bool,
}

impl RecordIter<'_> {
    /// Where the walk stands: the next record's body offset and the records
    /// left, for [`FrameRef::records_from`] to resume at.
    #[must_use]
    pub fn cursor(&self) -> RecordCursor {
        RecordCursor {
            first_lsn: self.first_lsn,
            // The body is part of a frame whose length is a u32, so the
            // offset fits; a value that did not would name no record and
            // `records_from` would refuse it.
            offset: u32::try_from(self.offset).unwrap_or(u32::MAX),
            remaining: self.remaining,
        }
    }
}

impl<'a> Iterator for RecordIter<'a> {
    type Item = Result<(Lsn, RecordView<'a>), FrameRecordError>;

    #[allow(
        clippy::arithmetic_side_effects,
        clippy::cast_possible_truncation,
        reason = "bound: remaining starts at declared and only falls, and is non-zero where it \
                  is decremented; decode_record consumes <= the slice it was given, so offset \
                  stays <= body.len(), and the body is part of a frame whose length is a u32"
    )]
    fn next(&mut self) -> Option<Self::Item> {
        if self.failed {
            return None;
        }
        if self.remaining == 0 {
            if self.offset != self.body.len() {
                self.failed = true;
                return Some(Err(FrameRecordError::TrailingBytes { at: self.offset }));
            }
            return None;
        }
        if self.offset == self.body.len() {
            self.failed = true;
            return Some(Err(FrameRecordError::MissingRecords {
                decoded: self.declared - self.remaining,
                declared: self.declared,
            }));
        }
        match decode_record(&self.body[self.offset..]) {
            Ok((view, consumed)) => {
                let lsn = self.next_lsn;
                self.offset += consumed;
                self.next_lsn = self.next_lsn.advance(consumed as u32);
                self.remaining -= 1;
                Some(Ok((lsn, view)))
            }
            Err(err) => {
                self.failed = true;
                Some(Err(FrameRecordError::Record(err)))
            }
        }
    }
}

/// Header facts shared by the decoder and the readers' window sizing:
/// which version the magic names, that version's header/minimum bounds,
/// and how the frame lies on the device.
pub(crate) struct FrameShape {
    pub header_len: usize,
    pub min_frame_len: u32,
    pub has_stamp: bool,
    pub layout: FrameLayout,
}

/// Classify the 4-byte magic. `Ok(None)` = all-zero (preallocated tail).
pub(crate) fn frame_shape(magic: [u8; 4]) -> Result<Option<FrameShape>, FrameDecodeError> {
    if magic == [0; 4] {
        return Ok(None);
    }
    if magic == FRAME_MAGIC {
        return Ok(Some(FrameShape {
            header_len: FRAME_HEADER_LEN,
            min_frame_len: MIN_FRAME_LEN,
            has_stamp: true,
            layout: FrameLayout::Packed,
        }));
    }
    if magic == FRAME_MAGIC_V3 {
        return Ok(Some(FrameShape {
            header_len: FRAME_HEADER_LEN,
            min_frame_len: MIN_FRAME_LEN,
            has_stamp: true,
            layout: FrameLayout::Aligned,
        }));
    }
    if magic == FRAME_MAGIC_V1 {
        return Ok(Some(FrameShape {
            header_len: FRAME_HEADER_LEN_V1,
            min_frame_len: MIN_FRAME_LEN_V1,
            has_stamp: false,
            layout: FrameLayout::Packed,
        }));
    }
    Err(FrameDecodeError::BadMagic { found: magic })
}

/// Decode and CRC-validate one frame (any format) from the front of
/// `buf`. Returns the frame view and the bytes consumed **by the frame
/// itself** (`frame_len`) — a v3 frame's padding is not required to be
/// present (`FrameRef::padded_len` is the successor distance; the
/// callers that walk a segment advance by it and treat a short padding
/// region like any short tail).
pub fn decode_frame(
    buf: &[u8],
    max_frame_len: u32,
) -> Result<(FrameRef<'_>, usize), FrameDecodeError> {
    if buf.len() < 4 {
        if buf.iter().all(|&b| b == 0) {
            return Err(FrameDecodeError::ZeroMagic);
        }
        return Err(FrameDecodeError::Truncated { needed: 4, available: buf.len() });
    }
    let magic: [u8; 4] = buf[0..4].try_into().expect("4-byte slice");
    let Some(shape) = frame_shape(magic)? else {
        return Err(FrameDecodeError::ZeroMagic);
    };
    if buf.len() < shape.header_len {
        return Err(FrameDecodeError::Truncated { needed: shape.header_len, available: buf.len() });
    }
    let frame_len = u32::from_le_bytes(buf[4..8].try_into().expect("4-byte slice"));
    if frame_len < shape.min_frame_len || frame_len > max_frame_len {
        return Err(FrameDecodeError::BadLength { len: frame_len });
    }
    // The on-device extent (ADR-0126 D1 as amended, F-L02-04): a v3
    // frame occupies `align_up(frame_len)`, and that is what the successor
    // address and every segment cursor advance by — so it, not
    // `frame_len`, is what must fit a u32-addressed segment.
    let Some(extent) = (match shape.layout {
        FrameLayout::Packed => Some(frame_len),
        FrameLayout::Aligned => frame_len.checked_next_multiple_of(FRAME_ALIGN),
    }) else {
        return Err(FrameDecodeError::BadLength { len: frame_len });
    };
    let frame_len_usize = frame_len as usize;
    if buf.len() < frame_len_usize {
        return Err(FrameDecodeError::Truncated { needed: frame_len_usize, available: buf.len() });
    }
    let frame = &buf[..frame_len_usize];
    // `frame_len >= min_frame_len` (checked above) covers the trailer.
    let Some((covered, trailer)) = frame.split_last_chunk::<FRAME_TRAILER_LEN>() else {
        return Err(FrameDecodeError::BadLength { len: frame_len });
    };
    let stored = u32::from_le_bytes(*trailer);
    let computed = crc32c(covered);
    if stored != computed {
        return Err(FrameDecodeError::CrcMismatch { stored, computed });
    }
    let record_count = u32::from_le_bytes(frame[8..12].try_into().expect("4-byte slice"));
    if record_count == 0 {
        return Err(FrameDecodeError::ZeroRecordCount);
    }
    let first_lsn = Lsn::new(
        SegmentId(u32::from_le_bytes(frame[12..16].try_into().expect("4-byte slice"))),
        u32::from_le_bytes(frame[16..20].try_into().expect("4-byte slice")),
    );
    // An honest writer derives the first record's offset as `base +
    // header_len` — 20 for v1, 40 for v2/v3 — and the whole frame, padding
    // included, sits inside a u32-addressed segment (ADR-0011 D2 as
    // restated per-version by ADR-0126 D1, extent as amended for v3;
    // D2's own text says "+ 20", which is v1-era wording). So the offset
    // is at least one header in and the frame's on-device bytes fit below
    // the ceiling. Without this bound a CRC-valid frame declaring a
    // near-`u32::MAX` offset makes `RecordIter` advance the record cursor
    // past the ceiling and panic in `Lsn::advance`, makes `Phase::Replay`'s
    // `first_lsn.offset - header_len` frame-base subtraction underflow,
    // and (v3) lets the successor address wrap past the ceiling.
    let fits_segment = u64::from(first_lsn.offset)
        .checked_sub(shape.header_len as u64)
        .and_then(|base| base.checked_add(u64::from(extent)))
        .is_some_and(|end| end <= u64::from(u32::MAX));
    if !fits_segment {
        return Err(FrameDecodeError::BadFirstLsn { offset: first_lsn.offset });
    }
    let stamp = if shape.has_stamp {
        let stamp = FrameStamp {
            epoch: u32::from_le_bytes(frame[20..24].try_into().expect("4-byte slice")),
            seq: u64::from_le_bytes(frame[24..32].try_into().expect("8-byte slice")),
            covered_lsn: u64::from_le_bytes(frame[32..40].try_into().expect("8-byte slice")),
        };
        // Epoch/seq 0 are reserved, and the covered watermark can never
        // lead the append cursor (ADR-0031 D1): a CRC-valid frame carrying
        // either was never written by an honest writer.
        if stamp.epoch == 0 || stamp.seq == 0 || stamp.covered_lsn > first_lsn.to_u64() {
            return Err(FrameDecodeError::BadStamp);
        }
        Some(stamp)
    } else {
        None
    };
    let body = &covered[shape.header_len..];
    let frame = FrameRef { first_lsn, record_count, stamp, layout: shape.layout, frame_len, body };
    Ok((frame, frame_len_usize))
}

/// Sequential frame iterator over a contiguous byte region (a segment
/// image). Validates-then-yields whole frames; stops cleanly at zero magic
/// (the preallocated tail) and fuses after the first error. `offset()`
/// reports bytes consumed — the tail-scan input for M2-S04/S14.
#[derive(Debug)]
pub struct FrameIter<'a> {
    buf: &'a [u8],
    offset: usize,
    max_frame_len: u32,
    done: bool,
}

impl<'a> FrameIter<'a> {
    #[must_use]
    pub fn new(buf: &'a [u8], max_frame_len: u32) -> FrameIter<'a> {
        FrameIter { buf, offset: 0, max_frame_len, done: false }
    }

    /// Bytes consumed by fully-validated frames so far.
    #[must_use]
    pub fn offset(&self) -> usize {
        self.offset
    }
}

impl<'a> Iterator for FrameIter<'a> {
    type Item = Result<(usize, FrameRef<'a>), FrameDecodeError>;

    fn next(&mut self) -> Option<Self::Item> {
        if self.done || self.offset >= self.buf.len() {
            self.done = true;
            return None;
        }
        match decode_frame(&self.buf[self.offset..], self.max_frame_len) {
            Ok((frame, _consumed)) => {
                let at = self.offset;
                // v3: the successor sits at the aligned boundary (ADR-0086
                // D3); an image ending inside the padding ends the walk.
                // Saturating: a cursor at or past the image's end ends the walk.
                self.offset = self.offset.saturating_add(frame.padded_len() as usize);
                Some(Ok((at, frame)))
            }
            Err(FrameDecodeError::ZeroMagic) => {
                self.done = true;
                None
            }
            Err(err) => {
                self.done = true;
                Some(Err(err))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::record::NsId;

    /// A v2 frame of `count` records whose header declares `declared`,
    /// its trailer repaired: CRC-valid, so only the record walk sees a
    /// count that disagrees with the body.
    fn frame_declaring(count: u32, declared: u32) -> Vec<u8> {
        let mut builder = FrameBuilder::new();
        for i in 0..count {
            let key = format!("k{i}");
            builder.append(&RecordView::StringPostImage {
                ns: NsId(1),
                key: key.as_bytes(),
                value: b"v",
            });
        }
        let stamp = FrameStamp { epoch: 1, seq: 1, covered_lsn: 0 };
        let mut image = builder
            .finalize(Lsn::new(SegmentId(0), FRAME_HEADER_LEN as u32), stamp, FrameLayout::Packed)
            .to_vec();
        image[8..12].copy_from_slice(&declared.to_le_bytes());
        let end = image.len() - FRAME_TRAILER_LEN;
        let crc = crc32c(&image[..end]);
        image[end..].copy_from_slice(&crc.to_le_bytes());
        image
    }

    /// A walk that stops after every record and resumes from its cursor
    /// yields what one walk yields: every record with its LSN, then the
    /// iterator's end — `None` on an honest frame, the same typed error on
    /// one whose count is short or long.
    #[test]
    fn a_walk_resumed_at_every_record_yields_the_unparked_walk() {
        for (count, declared) in [(1, 1), (5, 5), (5, 4), (5, 6), (3, 1)] {
            let image = frame_declaring(count, declared);
            let (frame, _) = decode_frame(&image, DEFAULT_MAX_FRAME_LEN).expect("decodes");
            let whole: Vec<_> = frame.records().collect();
            let mut parked = Vec::new();
            let mut cursor = frame.records().cursor();
            loop {
                let mut walk = frame.records_from(&cursor).expect("its own cursor");
                let Some(item) = walk.next() else { break };
                let failed = item.is_err();
                parked.push(item);
                if failed {
                    break;
                }
                cursor = walk.cursor();
            }
            assert_eq!(parked, whole, "{count} records declared as {declared}");
        }
    }

    /// The cursor names its frame: another frame's walk, and a cursor past
    /// this frame's body or count, are refused typed.
    #[test]
    fn a_cursor_is_refused_by_a_frame_it_does_not_walk() {
        let image = frame_declaring(2, 2);
        let (frame, _) = decode_frame(&image, DEFAULT_MAX_FRAME_LEN).expect("decodes");
        let other = frame_with_first_offset(FRAME_HEADER_LEN as u32 + 64);
        let (other, _) = decode_frame(&other, DEFAULT_MAX_FRAME_LEN).expect("decodes");
        assert_eq!(other.records_from(&frame.records().cursor()).err(), Some(CursorMismatch));
        let past = RecordCursor { first_lsn: frame.first_lsn(), offset: u32::MAX, remaining: 0 };
        assert_eq!(frame.records_from(&past).err(), Some(CursorMismatch));
        let more = RecordCursor { first_lsn: frame.first_lsn(), offset: 0, remaining: 3 };
        assert_eq!(frame.records_from(&more).err(), Some(CursorMismatch));
    }

    /// One honest single-record v2 frame, then `first_lsn.offset` rewritten
    /// to `offset` with the trailer repaired — the frame stays CRC-valid,
    /// which is exactly what a misdirected write delivers (ADR-0011 D2).
    fn frame_with_first_offset(offset: u32) -> Vec<u8> {
        let mut builder = FrameBuilder::new();
        builder.append(&RecordView::StringPostImage { ns: NsId(1), key: b"k", value: b"v" });
        let stamp = FrameStamp { epoch: 1, seq: 1, covered_lsn: 0 };
        let mut image = builder
            .finalize(Lsn::new(SegmentId(0), FRAME_HEADER_LEN as u32), stamp, FrameLayout::Packed)
            .to_vec();
        image[16..20].copy_from_slice(&offset.to_le_bytes());
        let end = image.len() - FRAME_TRAILER_LEN;
        let crc = crc32c(&image[..end]);
        image[end..].copy_from_slice(&crc.to_le_bytes());
        image
    }

    /// A CRC-valid frame whose record cursor would run past the `u32` offset
    /// ceiling is refused at decode. Before this bound `decode_frame`
    /// admitted it and `RecordIter` panicked in `Lsn::advance` on the first
    /// record — nightly fuzz `frame_decode`, 2026-08-17.
    #[test]
    fn first_lsn_offset_past_the_offset_ceiling_is_a_decode_error() {
        let image = frame_with_first_offset(u32::MAX);
        assert!(matches!(
            decode_frame(&image, DEFAULT_MAX_FRAME_LEN),
            Err(FrameDecodeError::BadFirstLsn { offset: u32::MAX })
        ));
    }

    /// The mirror bound: a frame's first record never sits inside the
    /// frame's own header, so `Phase::Replay`'s `offset - header_len`
    /// frame-base subtraction cannot underflow.
    #[test]
    fn first_lsn_offset_inside_the_header_is_a_decode_error() {
        for offset in [0, 1, FRAME_HEADER_LEN as u32 - 1] {
            let image = frame_with_first_offset(offset);
            assert!(
                matches!(
                    decode_frame(&image, DEFAULT_MAX_FRAME_LEN),
                    Err(FrameDecodeError::BadFirstLsn { .. })
                ),
                "offset {offset} must not decode"
            );
        }
    }

    #[test]
    fn first_lsn_at_the_header_boundary_decodes_v1_and_v2() {
        let v2 = frame_with_first_offset(FRAME_HEADER_LEN as u32);
        let mut v1 = v2[..FRAME_HEADER_LEN_V1].to_vec();
        v1.extend_from_slice(&v2[FRAME_HEADER_LEN..v2.len() - FRAME_TRAILER_LEN]);
        v1[..4].copy_from_slice(&FRAME_MAGIC_V1);
        let frame_len = v1.len() as u32 + FRAME_TRAILER_LEN as u32;
        v1[4..8].copy_from_slice(&frame_len.to_le_bytes());
        v1[16..20].copy_from_slice(&(FRAME_HEADER_LEN_V1 as u32).to_le_bytes());
        let crc = crc32c(&v1);
        v1.extend_from_slice(&crc.to_le_bytes());
        for (image, header_len) in [(&v1, FRAME_HEADER_LEN_V1), (&v2, FRAME_HEADER_LEN)] {
            let (frame, consumed) = decode_frame(image, DEFAULT_MAX_FRAME_LEN).unwrap();
            assert_eq!(consumed, image.len());
            assert_eq!(frame.first_lsn().offset, header_len as u32);
            assert_eq!(frame.records().filter(|r| r.is_ok()).count(), 1);
        }
    }

    /// The bound admits the whole legal range: a frame ending exactly at the
    /// ceiling decodes, and every record walks without panicking.
    #[test]
    fn frame_ending_at_the_offset_ceiling_decodes_and_walks() {
        let frame_len = frame_with_first_offset(FRAME_HEADER_LEN as u32).len() as u32;
        let last = u32::MAX - frame_len + FRAME_HEADER_LEN as u32;
        let image = frame_with_first_offset(last);
        let (frame, consumed) =
            decode_frame(&image, DEFAULT_MAX_FRAME_LEN).expect("legal offset decodes");
        assert_eq!(consumed, frame_len as usize);
        assert_eq!(frame.first_lsn().offset, last);
        assert_eq!(frame.records().filter(|r| r.is_ok()).count(), 1);
    }

    /// One honest single-record v3 frame with `first_lsn.offset` rewritten
    /// (CRC repaired), padding included — the aligned shape whose extent
    /// is `align_up(frame_len)`, not `frame_len`.
    fn aligned_frame_with_first_offset(offset: u32) -> Vec<u8> {
        let mut builder = FrameBuilder::new();
        builder.append(&RecordView::StringPostImage { ns: NsId(1), key: b"k", value: b"v" });
        let stamp = FrameStamp { epoch: 1, seq: 1, covered_lsn: 0 };
        let frame_len = builder.frame_len() as usize;
        let mut image = builder
            .finalize(Lsn::new(SegmentId(0), FRAME_HEADER_LEN as u32), stamp, FrameLayout::Aligned)
            .to_vec();
        image[16..20].copy_from_slice(&offset.to_le_bytes());
        let end = frame_len - FRAME_TRAILER_LEN;
        let crc = crc32c(&image[..end]);
        image[end..frame_len].copy_from_slice(&crc.to_le_bytes());
        image
    }

    /// Review 2026-08-30 F-L02-04: the aligned round-up saturates instead
    /// of wrapping — `len.div_ceil(4096) * 4096` overflowed for the top
    /// 4095 values (a debug multiply panic; `0` in release, which made
    /// `FrameIter` re-decode the same frame forever).
    #[test]
    fn align_up_saturates_at_the_ceiling() {
        assert_eq!(align_up_frame(u32::MAX - 4094), u32::MAX);
        assert_eq!(align_up_frame(u32::MAX - 1), u32::MAX);
        assert_eq!(align_up_frame(u32::MAX), u32::MAX);
        assert_eq!(align_up_frame(u32::MAX - 4095), u32::MAX - 4095);
        assert_eq!(align_up_frame(1), FRAME_ALIGN);
        assert_eq!(align_up_frame(0), 0);
    }

    /// ADR-0126 D1 as amended (F-L02-04): the second inequality bounds
    /// the frame's **on-device extent**. A v3 frame whose `frame_len`
    /// fits below the ceiling but whose padded extent does not is refused
    /// — before this bound it decoded, and its successor address wrapped.
    #[test]
    fn aligned_frame_whose_padding_crosses_the_ceiling_is_a_decode_error() {
        let frame_len = aligned_frame_with_first_offset(FRAME_HEADER_LEN as u32)[4..8]
            .try_into()
            .map(u32::from_le_bytes)
            .expect("4-byte slice");
        assert!(frame_len < FRAME_ALIGN, "one-block test frame");
        // base + frame_len == u32::MAX: legal under the old bound, and the
        // padded extent base + 4096 crosses the ceiling.
        let base = u32::MAX - frame_len;
        let offset = base + FRAME_HEADER_LEN as u32;
        let image = aligned_frame_with_first_offset(offset);
        assert!(
            matches!(
                decode_frame(&image, DEFAULT_MAX_FRAME_LEN),
                Err(FrameDecodeError::BadFirstLsn { offset: o }) if o == offset
            ),
            "a v3 frame whose padded extent crosses the u32 ceiling must not decode"
        );
        // The last legal aligned base: the padded extent ends exactly at
        // the ceiling + 1 (`base + 4096 == 2^32` is one past — refused),
        // so `base + 4096 - 1 == u32::MAX` is the boundary that decodes.
        let last_base = u32::MAX - FRAME_ALIGN + 1;
        let last = aligned_frame_with_first_offset(last_base + FRAME_HEADER_LEN as u32);
        assert!(
            decode_frame(&last, DEFAULT_MAX_FRAME_LEN).is_err(),
            "an extent ending one past the ceiling is refused"
        );
        let legal_base = u32::MAX - 2 * FRAME_ALIGN + 1;
        let legal = aligned_frame_with_first_offset(legal_base + FRAME_HEADER_LEN as u32);
        let (frame, _) = decode_frame(&legal, DEFAULT_MAX_FRAME_LEN).expect("the last legal base");
        assert_eq!(
            u64::from(legal_base) + u64::from(frame.padded_len()),
            u64::from(u32::MAX) - FRAME_ALIGN as u64 + 1
        );
    }

    /// A v3 frame whose `frame_len` itself cannot be padded inside a u32
    /// is a bad length whatever its position (the saturating round-up
    /// must never be the only thing between the decoder and a wrap).
    #[test]
    fn aligned_frame_len_that_cannot_be_padded_is_a_bad_length() {
        let mut image = aligned_frame_with_first_offset(FRAME_HEADER_LEN as u32);
        let len = u32::MAX - 4094;
        image[4..8].copy_from_slice(&len.to_le_bytes());
        // Short buffer: the length bound must fire before the truncation
        // check reads a 4 GiB frame, and before the CRC.
        assert!(
            matches!(
                decode_frame(&image, u32::MAX),
                Err(FrameDecodeError::BadLength { len: l }) if l == len
            ),
            "an unpaddable frame_len is a BadLength under a permissive max_frame_len"
        );
    }
}
