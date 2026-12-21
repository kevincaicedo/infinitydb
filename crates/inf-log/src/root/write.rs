//! The encoder: a batch whose bytes its constructor summed, and the one
//! buffer a frame is built in. The buffer is a phase machine by value:
//! `RootFrameBuffer` (free) → `RootFrameBuilder` (open) → `RootFrameLease`
//! (sealed) → free again. A sealed frame has no writer, so a resend's bytes
//! and offset are the first send's.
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

use inf_simd::crc32c;

use super::edit::Sink;
use super::{
    ROOT_FRAME_HEADER_BYTES, ROOT_FRAME_MAGIC, ROOT_FRAME_UNCOUNTED_BYTES, RootEdit, RootEpoch,
    RootFrame,
};
use crate::limits::{ROOT_FRAME_BYTES_MAX, ROOT_FRAME_EDITS_MAX};

/// Why edits are no batch, or a batch joins no frame: the frame would be
/// one the reader fails or refuses.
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
}

/// Edits that land together: every edit of a batch lands, or none. Its
/// constructor is the only way to one, and it sums the batch's bytes
/// against both rows, so the encoder cannot write a frame past either.
#[derive(Copy, Clone, Debug)]
pub struct RootBatch<'a> {
    edits: &'a [RootEdit<'a>],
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
        let count = edits.len() as u64;
        if edits.is_empty() {
            return Err(PastFrame::Empty);
        }
        if count > u64::from(ROOT_FRAME_EDITS_MAX) {
            return Err(PastFrame::Edits { count });
        }
        let own = edits.iter().any(|edit| matches!(edit, RootEdit::Own { .. }));
        if own && edits.len() > 1 {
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
                Ok(RootBatch { edits, edits_bytes, frame_bytes, own })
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

/// The buffer could not be reserved: a cell that cannot hold one frame does
/// not start.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct RootBufferRefused(pub TryReserveError);

/// The byte a fresh buffer is written with. It is not zero, so the write
/// touches every page and a zeroed allocation cannot stand in for it.
const RESIDENT_FILL: u8 = 0xA5;

/// The one buffer a cell builds its frames in, free: `ROOT_FRAME_BYTES_MAX`
/// bytes reserved and written once, so no page of it is first touched by a
/// frame. A boxed slice never reallocates, so a lease's bytes keep their
/// address from the seal to the release.
pub struct RootFrameBuffer {
    bytes: Box<[u8]>,
}

// The three states print what they are and never the buffer's bytes.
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
        Ok(RootFrameBuffer { bytes: bytes.into_boxed_slice() })
    }

    /// Opens a frame at `at`, the root's end: the header's magic and
    /// `epoch`, and `durable = at`. One argument states the offset the
    /// frame is written at and the offset it states durable.
    #[must_use]
    pub fn begin(self, at: u64, epoch: RootEpoch) -> RootFrameBuilder {
        let mut bytes = self.bytes;
        let mut header = Sink::new(&mut bytes, 0);
        header.put(&ROOT_FRAME_MAGIC);
        // `len` and `crc` are the seal's.
        header.put(&[0; 8]);
        header.put(&epoch.0.to_le_bytes());
        header.put(&at.to_le_bytes());
        // `count` is the seal's.
        header.put(&[0; 4]);
        debug_assert_eq!(header.end(), Some(ROOT_FRAME_HEADER_BYTES as usize));
        RootFrameBuilder {
            bytes,
            at,
            epoch,
            length: ROOT_FRAME_HEADER_BYTES as usize,
            count: 0,
            own: false,
        }
    }
}

/// A frame being built: its content is fixed batch by batch, and nothing
/// reads it until its seal.
pub struct RootFrameBuilder {
    bytes: Box<[u8]>,
    at: u64,
    epoch: RootEpoch,
    length: usize,
    count: u32,
    own: bool,
}

impl fmt::Debug for RootFrameBuilder {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let RootFrameBuilder { bytes: _, at, epoch, length, count, own: _ } = self;
        let mut out = f.debug_struct("RootFrameBuilder");
        out.field("at", at).field("epoch", epoch).field("length", length).field("count", count);
        out.finish_non_exhaustive()
    }
}

impl RootFrameBuilder {
    /// Appends `batch` whole behind the batches the frame holds.
    ///
    /// # Errors
    /// [`PastFrame`] where the frame with the batch would pass a row or
    /// hold an `own` beside another edit. Nothing was appended: the batch
    /// goes in a frame of its own.
    pub fn append(&mut self, batch: &RootBatch<'_>) -> Result<(), PastFrame> {
        // Both counts are at most the edits' row, so their sum is a `u64`.
        let edits = u64::from(self.count).checked_add(batch.edits.len() as u64);
        let count = match edits.map(u32::try_from) {
            Some(Ok(count)) if count <= ROOT_FRAME_EDITS_MAX => count,
            Some(Ok(_) | Err(_)) | None => {
                return Err(PastFrame::Edits { count: edits.unwrap_or(u64::MAX) });
            }
        };
        if self.count > 0 && (self.own || batch.own) {
            return Err(PastFrame::OwnNotAlone);
        }
        // Each term is at most the byte row, so their sum is a `u64`.
        let end = (self.length as u64).checked_add(u64::from(batch.edits_bytes));
        let past = PastFrame::Bytes { bytes: end.unwrap_or(u64::MAX) };
        if end.is_none_or(|end| end > u64::from(ROOT_FRAME_BYTES_MAX)) {
            return Err(past);
        }
        let mut out = Sink::new(&mut self.bytes, self.length);
        for edit in batch.edits {
            edit.encode(&mut out);
        }
        // The sum above is the sink's own end; a sink that failed or ended
        // elsewhere appended nothing the frame keeps.
        let written = out.end().filter(|&written| Some(written as u64) == end).ok_or(past)?;
        self.length = written;
        self.count = count;
        self.own |= batch.own;
        Ok(())
    }

    /// Seals the frame: writes `count`, `len` and `crc`, and consumes the
    /// builder, so no write follows.
    ///
    /// # Errors
    /// The buffer, free again, where no batch was appended: a frame holds
    /// one edit at least.
    pub fn seal(self) -> Result<RootFrameLease, RootFrameBuffer> {
        let RootFrameBuilder { mut bytes, at, epoch, length, count, own: _ } = self;
        let len = match u32::try_from(length).ok().and_then(sealed_len) {
            Some(len) if count > 0 => len,
            Some(_) | None => return Err(RootFrameBuffer { bytes }),
        };
        Sink::new(&mut bytes, 4).put(&len.to_le_bytes());
        Sink::new(&mut bytes, 24).put(&count.to_le_bytes());
        let crc = crc32c(bytes.get(ROOT_FRAME_UNCOUNTED_BYTES as usize..length).unwrap_or(&[]));
        Sink::new(&mut bytes, 8).put(&crc.to_le_bytes());
        Ok(RootFrameLease { bytes, at, epoch, length, count })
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
    bytes: Box<[u8]>,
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
