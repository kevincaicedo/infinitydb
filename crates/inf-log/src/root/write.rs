//! The encoder: a batch whose bytes its constructor summed, a frame's
//! content summed the same way before its first byte, and the one buffer a
//! frame is built in. The buffer is a phase machine by value:
//! `RootFrameBuffer` (free) → `RootFrameBuilder` (open) → `RootFrameWhole`
//! (every edit in) → `RootFrameLease` (sealed) → free again. A build goes a
//! slice at a time, resumed by a cursor the builder holds, and carries its
//! checksum, so the seal sums no byte. A sealed frame has no writer, so a
//! resend's bytes and offset are the first send's.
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

use std::collections::TryReserveError;
use std::fmt;

use inf_simd::{crc32c, crc32c_update};

use super::edit::{EditShape, Sink};
use super::{
    ROOT_FRAME_HEADER_BYTES, ROOT_FRAME_MAGIC, ROOT_FRAME_UNCOUNTED_BYTES, RootEdit, RootEpoch,
    RootFrame,
};
use crate::limits::{ROOT_FRAME_BYTES_MAX, ROOT_FRAME_EDITS_MAX};

/// Why edits are no batch, a batch joins no frame, or a build stops: the
/// frame would be one the reader fails or refuses.
#[derive(Copy, Clone, PartialEq, Eq, Debug)]
pub enum PastFrame {
    /// No edit: a frame holds one at least.
    Empty,
    /// More edits than `ROOT_FRAME_EDITS_MAX`.
    Edits { count: u64 },
    /// More bytes than `ROOT_FRAME_BYTES_MAX`, header in.
    Bytes { bytes: u64 },
    /// An `own` beside another edit: an `own` is a frame alone.
    OwnNotAlone,
    /// A batch handed to a build is not one the frame's content was fixed
    /// with: its edits or its bytes pass the content's or end short of it,
    /// or between two slices its counts moved, or the tag or a list's count
    /// of the edit the build stands in.
    NotAsFixed,
}

/// Edits that land together: every edit of a batch lands, or none. Its
/// constructor is the only way to one, and it sums the batch's bytes
/// against both rows, so the encoder cannot write a frame past either.
#[derive(Copy, Clone, Debug)]
pub struct RootBatch<'a> {
    edits: &'a [RootEdit<'a>],
    count: u32,
    edits_bytes: u32,
    frame_bytes: u32,
    own: bool,
}

impl<'a> RootBatch<'a> {
    /// The batch of `edits`, in their order.
    ///
    /// # Errors
    /// [`PastFrame`] where a frame of the batch alone would pass a row, hold
    /// no edit, or hold an `own` beside another edit.
    pub fn new(edits: &'a [RootEdit<'a>]) -> Result<RootBatch<'a>, PastFrame> {
        if edits.is_empty() {
            return Err(PastFrame::Empty);
        }
        let count = match u32::try_from(edits.len()) {
            Ok(count) if count <= ROOT_FRAME_EDITS_MAX => count,
            Ok(_) | Err(_) => return Err(PastFrame::Edits { count: edits.len() as u64 }),
        };
        let own = edits.iter().any(|edit| matches!(edit, RootEdit::Own { .. }));
        if own && count > 1 {
            return Err(PastFrame::OwnNotAlone);
        }
        let sum = edits.iter().try_fold(0u64, |sum, edit| sum.checked_add(edit.encoded_bytes()?));
        let framed = sum.and_then(|sum| sum.checked_add(u64::from(ROOT_FRAME_HEADER_BYTES)));
        // A sum past a `u64` is past the row: the refusal names no number.
        let Some((edits_bytes, bytes)) = sum.zip(framed) else {
            return Err(PastFrame::Bytes { bytes: u64::MAX });
        };
        match (u32::try_from(edits_bytes), u32::try_from(bytes)) {
            (Ok(edits_bytes), Ok(frame_bytes)) if frame_bytes <= ROOT_FRAME_BYTES_MAX => {
                Ok(RootBatch { edits, count, edits_bytes, frame_bytes, own })
            }
            (Ok(_) | Err(_), Ok(_) | Err(_)) => Err(PastFrame::Bytes { bytes }),
        }
    }

    /// The batch's edits.
    #[must_use]
    pub fn edits(&self) -> &'a [RootEdit<'a>] {
        self.edits
    }

    /// The bytes of a frame that holds this batch alone, header in.
    #[must_use]
    pub fn frame_bytes(&self) -> u32 {
        self.frame_bytes
    }
}

/// A frame's content as it is fixed: the batches that join it, in their
/// order, summed against both rows before the frame's first byte. Its
/// constructors are the only way to one, so a frame is begun only with a
/// count and a length the reader takes, and a build is held to both.
#[derive(Copy, Clone, PartialEq, Eq, Debug)]
pub struct RootContent {
    edits: u32,
    frame_bytes: u32,
    own: bool,
}

impl RootContent {
    /// The content of a frame `head` begins.
    #[must_use]
    pub fn of(head: &RootBatch<'_>) -> RootContent {
        RootContent { edits: head.count, frame_bytes: head.frame_bytes, own: head.own }
    }

    /// Joins `batch` behind the batches the content holds.
    ///
    /// # Errors
    /// [`PastFrame`] where the frame with the batch would pass a row or
    /// hold an `own` beside another edit. Nothing joined: the batch heads
    /// the next frame.
    pub fn join(&mut self, batch: &RootBatch<'_>) -> Result<(), PastFrame> {
        // Each term is at most its row, so each sum is a `u64`.
        let edits = u64::from(self.edits).checked_add(u64::from(batch.count));
        let count = match edits.map(u32::try_from) {
            Some(Ok(count)) if count <= ROOT_FRAME_EDITS_MAX => count,
            Some(Ok(_) | Err(_)) | None => {
                return Err(PastFrame::Edits { count: edits.unwrap_or(u64::MAX) });
            }
        };
        if self.own || batch.own {
            return Err(PastFrame::OwnNotAlone);
        }
        let bytes = u64::from(self.frame_bytes).checked_add(u64::from(batch.edits_bytes));
        match bytes.map(u32::try_from) {
            Some(Ok(frame_bytes)) if frame_bytes <= ROOT_FRAME_BYTES_MAX => {
                self.edits = count;
                self.frame_bytes = frame_bytes;
                Ok(())
            }
            Some(Ok(_) | Err(_)) | None => {
                Err(PastFrame::Bytes { bytes: bytes.unwrap_or(u64::MAX) })
            }
        }
    }

    /// The count of edits: what the frame's header states.
    #[must_use]
    pub fn edits(&self) -> u32 {
        self.edits
    }

    /// The frame's bytes, header in.
    #[must_use]
    pub fn frame_bytes(&self) -> u32 {
        self.frame_bytes
    }
}

/// Where a batch's build stands: `edit` of its edits are whole in the
/// frame, and `item` items of the next one's lists, counted over its lists
/// in body order. The builder holds it, so a build resumes nowhere else.
#[derive(Copy, Clone, PartialEq, Eq, Debug)]
pub struct RootCursor {
    edit: u32,
    item: u32,
}

impl RootCursor {
    /// Ahead of a batch's first byte.
    pub const START: RootCursor = RootCursor { edit: 0, item: 0 };

    /// The batch's edits that are whole in the frame.
    #[must_use]
    pub fn edit(self) -> u32 {
        self.edit
    }

    /// The items of the next edit's lists that are in the frame.
    #[must_use]
    pub fn item(self) -> u32 {
        self.item
    }
}

/// The buffer could not be reserved: a cell that cannot hold one frame does
/// not start.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct RootBufferRefused(pub TryReserveError);

/// The byte a fresh buffer is written with. It is not zero, so the write
/// touches every page and a zeroed allocation cannot stand in for it.
const RESIDENT_FILL: u8 = 0xA5;

/// The one buffer a cell builds its frames in, free: `ROOT_FRAME_BYTES_MAX`
/// bytes reserved and written once, so no page of it is first touched by a
/// frame. It is a vector no state grows or shrinks: its heap block is
/// reserved once and moves with none of the three states, so a lease's
/// bytes keep their address from the seal to the release.
pub struct RootFrameBuffer {
    bytes: Vec<u8>,
}

// The states print what they are and never the buffer's bytes.
impl fmt::Debug for RootFrameBuffer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RootFrameBuffer").finish_non_exhaustive()
    }
}

impl RootFrameBuffer {
    /// Reserves the buffer and writes it whole.
    ///
    /// # Errors
    /// [`RootBufferRefused`] where the allocation fails.
    pub fn reserve() -> Result<RootFrameBuffer, RootBufferRefused> {
        let mut bytes = Vec::new();
        bytes.try_reserve_exact(ROOT_FRAME_BYTES_MAX as usize).map_err(RootBufferRefused)?;
        bytes.resize(ROOT_FRAME_BYTES_MAX as usize, RESIDENT_FILL);
        Ok(RootFrameBuffer { bytes })
    }

    /// Opens a frame of `content` at `at`, the root's end: the header's
    /// magic and `epoch`, `durable = at`, and the content's count. One
    /// argument states the offset the frame is written at and the offset it
    /// states durable. The checksum covers the count, which stands ahead of
    /// the edits, so the count is written here and the sum starts over it.
    #[must_use]
    pub fn begin(self, at: u64, epoch: RootEpoch, content: &RootContent) -> RootFrameBuilder {
        let mut bytes = self.bytes;
        let mut header = Sink::new(&mut bytes, 0);
        header.put(&ROOT_FRAME_MAGIC);
        // `len` and `crc` are the seal's.
        header.put(&[0; 8]);
        header.put(&epoch.0.to_le_bytes());
        header.put(&at.to_le_bytes());
        header.put(&content.edits.to_le_bytes());
        debug_assert_eq!(header.end(), Some(ROOT_FRAME_HEADER_BYTES as usize));
        let summed = ROOT_FRAME_UNCOUNTED_BYTES as usize..ROOT_FRAME_HEADER_BYTES as usize;
        let crc = crc32c(bytes.get(summed).unwrap_or(&[]));
        RootFrameBuilder {
            bytes,
            at,
            epoch,
            content: *content,
            length: ROOT_FRAME_HEADER_BYTES as usize,
            crc,
            edits: 0,
            part: None,
        }
    }
}

/// A batch short of its end in the frame.
#[derive(Copy, Clone, Debug)]
struct Part {
    /// The batch's edits and bytes as its first slice read them: each later
    /// slice is handed the same batch.
    edits: u32,
    edits_bytes: u32,
    /// Where the batch's last byte lies in the frame.
    end: usize,
    /// Its edits whole in the frame, then the units and the items of the
    /// next one that are in.
    edit: u32,
    unit: u32,
    item: u32,
    /// The shape that edit's head was written with.
    shape: Option<EditShape>,
}

/// A frame being built: its content was fixed at its begin, and nothing
/// reads it until its seal. It holds the cursor of the batch it is short
/// of and the checksum of the bytes it holds.
pub struct RootFrameBuilder {
    bytes: Vec<u8>,
    at: u64,
    epoch: RootEpoch,
    content: RootContent,
    length: usize,
    /// The checksum over the bytes `len` counts, as far as they are written.
    crc: u32,
    /// The edits of whole batches in the frame.
    edits: u32,
    part: Option<Part>,
}

impl fmt::Debug for RootFrameBuilder {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let RootFrameBuilder { bytes: _, at, epoch, content, length, crc: _, edits, part } = self;
        let mut out = f.debug_struct("RootFrameBuilder");
        out.field("at", at).field("epoch", epoch).field("content", content);
        out.field("length", length).field("edits", edits).field("part", part);
        out.finish_non_exhaustive()
    }
}

/// What an append left. The buffer is in one of the three by value.
#[derive(Debug)]
pub enum RootBuild {
    /// The batch is short of its end: the room was spent. The next append
    /// is handed the same batch and resumes at the builder's cursor.
    More { builder: RootFrameBuilder, bytes: u32 },
    /// The batch is whole in the frame, and the content holds more edits.
    Joined { builder: RootFrameBuilder, bytes: u32 },
    /// The content's last edit is in.
    Whole { frame: RootFrameWhole, bytes: u32 },
}

/// A build that stopped. The frame's count and sum were written for the
/// content, so nothing of it is kept.
#[derive(Debug)]
pub struct RootUnbuilt {
    /// The buffer, free again.
    pub buffer: RootFrameBuffer,
    /// Why the batch is none of this frame's.
    pub why: PastFrame,
}

impl RootFrameBuilder {
    /// Where the batch the frame is short of resumes; [`RootCursor::START`]
    /// between two batches.
    #[must_use]
    pub fn cursor(&self) -> RootCursor {
        self.part.map_or(RootCursor::START, |part| RootCursor { edit: part.edit, item: part.item })
    }

    /// Appends `batch` from the cursor on, at most `room_bytes`: an edit's
    /// header with its scalars, a list's count and a list's item are each
    /// written whole or not at all. `bytes` in the answer are those this
    /// call appended; the checksum takes them here.
    ///
    /// # Errors
    /// [`RootUnbuilt`], with [`PastFrame::NotAsFixed`] where the batch is
    /// not one the content was fixed with, and `OwnNotAlone` or `Bytes`
    /// where it is no batch of this frame at all.
    pub fn append(
        mut self,
        batch: &RootBatch<'_>,
        room_bytes: u32,
    ) -> Result<RootBuild, RootUnbuilt> {
        let part = match self.part.take() {
            Some(part) if part.edits == batch.count && part.edits_bytes == batch.edits_bytes => {
                part
            }
            Some(_) => return Err(self.unbuilt(PastFrame::NotAsFixed)),
            None => match self.opened(batch) {
                Ok(part) => part,
                Err(why) => return Err(self.unbuilt(why)),
            },
        };
        let from = self.length;
        let part = match self.slice(batch, part, room_bytes) {
            Ok(part) => part,
            Err(why) => return Err(self.unbuilt(why)),
        };
        let appended = self.bytes.get(from..self.length).unwrap_or(&[]);
        // The plant starts the sum over at each slice behind the frame's first.
        let restarts =
            cfg!(inf_canary_root_build_sum_restarts) && from > ROOT_FRAME_HEADER_BYTES as usize;
        let carried = if restarts { 0 } else { self.crc };
        self.crc = crc32c_update(carried, appended);
        // A slice's bytes are inside the frame's, a `u32`.
        let bytes = u32::try_from(appended.len()).unwrap_or(u32::MAX);
        if part.edit >= part.edits {
            return self.joined(part, bytes);
        }
        // Every unit holds a byte, so a batch short of its end is short of
        // its bytes.
        if self.length >= part.end {
            return Err(self.unbuilt(PastFrame::NotAsFixed));
        }
        self.part = Some(part);
        Ok(RootBuild::More { builder: self, bytes })
    }

    /// Writes `batch` from `part`'s place on, each unit whole, while the
    /// room holds the next one, and answers the place reached.
    fn slice(
        &mut self,
        batch: &RootBatch<'_>,
        part: Part,
        room_bytes: u32,
    ) -> Result<Part, PastFrame> {
        let (mut at, mut room_bytes) = (part, room_bytes);
        let mut out = Sink::new(&mut self.bytes, self.length);
        while let Some(next) = batch.edits.get(at.edit as usize) {
            if at.unit > 0 && next.shape() != at.shape {
                return Err(PastFrame::NotAsFixed);
            }
            let reached = next.encode_from(at.unit, &mut room_bytes, &mut out);
            if next.units() != Some(reached) {
                (at.unit, at.item, at.shape) = (reached, next.items_in(reached), next.shape());
                break;
            }
            // An edit's index is below the edits' row: one past a `u32` is
            // past the row.
            at.edit = at.edit.checked_add(1).ok_or(PastFrame::Edits { count: u64::MAX })?;
            (at.unit, at.item, at.shape) = (0, 0, None);
        }
        // The batch's constructor summed these bytes inside the content's:
        // a sink that failed was handed another batch.
        self.length = out.end().ok_or(PastFrame::NotAsFixed)?;
        Ok(at)
    }

    /// A batch's first slice: the batch lies inside what the content holds
    /// behind the batches already in.
    fn opened(&self, batch: &RootBatch<'_>) -> Result<Part, PastFrame> {
        let edits = self.edits.checked_add(batch.count);
        if edits.is_none_or(|edits| edits > self.content.edits) {
            return Err(PastFrame::NotAsFixed);
        }
        if batch.own && self.content.edits > 1 {
            return Err(PastFrame::OwnNotAlone);
        }
        let end = self.length.checked_add(batch.edits_bytes as usize);
        match end {
            Some(end) if end <= self.content.frame_bytes as usize => Ok(Part {
                edits: batch.count,
                edits_bytes: batch.edits_bytes,
                end,
                edit: 0,
                unit: 0,
                item: 0,
                shape: None,
            }),
            Some(_) | None => Err(PastFrame::NotAsFixed),
        }
    }

    /// A batch's last slice: its bytes are the ones its constructor summed,
    /// and the frame is whole once the content's count and length are in.
    fn joined(mut self, part: Part, bytes: u32) -> Result<RootBuild, RootUnbuilt> {
        if self.length != part.end {
            return Err(self.unbuilt(PastFrame::NotAsFixed));
        }
        // `opened` held the sum inside the content's count.
        let Some(edits) = self.edits.checked_add(part.edits) else {
            return Err(self.unbuilt(PastFrame::Edits { count: u64::MAX }));
        };
        self.edits = edits;
        if self.edits < self.content.edits {
            return Ok(RootBuild::Joined { builder: self, bytes });
        }
        if self.length != self.content.frame_bytes as usize {
            return Err(self.unbuilt(PastFrame::NotAsFixed));
        }
        let RootFrameBuilder { bytes: buffer, at, epoch, content, length, crc, edits: _, part: _ } =
            self;
        let frame = RootFrameWhole { bytes: buffer, at, epoch, length, count: content.edits, crc };
        Ok(RootBuild::Whole { frame, bytes })
    }

    fn unbuilt(self, why: PastFrame) -> RootUnbuilt {
        RootUnbuilt { buffer: RootFrameBuffer { bytes: self.bytes }, why }
    }
}

/// A frame whose every edit is in, the one state that seals: a builder
/// short of its content has no seal, so no frame is sealed with fewer edits
/// than its header counts or with a batch cut short.
pub struct RootFrameWhole {
    bytes: Vec<u8>,
    at: u64,
    epoch: RootEpoch,
    length: usize,
    count: u32,
    crc: u32,
}

impl fmt::Debug for RootFrameWhole {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let RootFrameWhole { bytes: _, at, epoch, length, count, crc: _ } = self;
        let mut out = f.debug_struct("RootFrameWhole");
        out.field("at", at).field("epoch", epoch).field("length", length).field("count", count);
        out.finish_non_exhaustive()
    }
}

impl RootFrameWhole {
    /// Seals the frame: writes `len` and the checksum the build carried,
    /// and consumes the frame, so no write follows.
    pub fn seal(self) -> RootFrameLease {
        let RootFrameWhole { mut bytes, at, epoch, length, count, crc } = self;
        // A whole frame holds its header at least and lies inside the byte
        // row, a `u32`.
        let len = u32::try_from(length).ok().and_then(sealed_len).unwrap_or(0);
        Sink::new(&mut bytes, 4).put(&len.to_le_bytes());
        Sink::new(&mut bytes, 8).put(&crc.to_le_bytes());
        RootFrameLease { bytes, at, epoch, length, count }
    }
}

/// The `len` a frame of `length` bytes states: the bytes after `crc`.
fn sealed_len(length: u32) -> Option<u32> {
    // The plant counts `len` from `crc`, four bytes more than the format's.
    let uncounted = if cfg!(inf_canary_root_frame_len) { 8 } else { ROOT_FRAME_UNCOUNTED_BYTES };
    length.checked_sub(uncounted)
}

/// A sealed frame: the lease on the buffer from the push to the landing.
/// It has no writer and is not `Clone`, so each resend reads the same bytes
/// at the same offset, and the landing hands the fold the frame the
/// encoder took. It owns the buffer: a lease dropped while a write of it is
/// in flight frees the bytes the kernel still reads, so its holder keeps it
/// until that write's terminal completion and then releases it.
#[must_use = "a lease dropped while its write is in flight frees the bytes the kernel reads"]
pub struct RootFrameLease {
    bytes: Vec<u8>,
    at: u64,
    epoch: RootEpoch,
    length: usize,
    count: u32,
}

impl fmt::Debug for RootFrameLease {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let RootFrameLease { bytes: _, at, epoch, length, count } = self;
        let mut out = f.debug_struct("RootFrameLease");
        out.field("at", at).field("epoch", epoch).field("length", length).field("count", count);
        out.finish_non_exhaustive()
    }
}

impl RootFrameLease {
    /// The offset the frame is written at, and states durable.
    #[must_use]
    pub fn at(&self) -> u64 {
        self.at
    }

    /// The sender's epoch.
    #[must_use]
    pub fn epoch(&self) -> RootEpoch {
        self.epoch
    }

    /// The count of edits.
    #[must_use]
    pub fn count(&self) -> u32 {
        self.count
    }

    /// The frame's bytes, header in: what a push and each resend write.
    #[must_use]
    pub fn bytes(&self) -> &[u8] {
        self.bytes.get(..self.length).unwrap_or(&[])
    }

    /// The frame as the fold takes it at the landing.
    #[must_use]
    pub fn frame(&self) -> RootFrame<'_> {
        RootFrame::from_sealed(self.epoch, self.at, self.count, self.bytes())
    }

    /// Ends the lease: the buffer is free, its bytes still reserved.
    #[must_use]
    pub fn release(self) -> RootFrameBuffer {
        RootFrameBuffer { bytes: self.bytes }
    }
}
