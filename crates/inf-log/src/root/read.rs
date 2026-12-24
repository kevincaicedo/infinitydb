//! The read of a frame's place: total, iterative, one pass, and the first
//! row that matches answers. Five answers are a failed frame, which the
//! open cuts as torn or refuses as a lost block; eleven are a whole frame
//! that does not decode, each a typed refusal of the open.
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

use inf_simd::crc32c;

use super::edit::{EditFault, parse_edit};
use super::{
    ObjectRef, ROOT_EDIT_HEADER_BYTES, ROOT_FRAME_HEADER_BYTES, ROOT_FRAME_LEN_MAX,
    ROOT_FRAME_LEN_MIN, ROOT_FRAME_MAGIC, ROOT_FRAME_UNCOUNTED_BYTES, RootEdit, RootEpoch,
    SectionId,
};
use crate::limits::ROOT_FRAME_EDITS_MAX;
use crate::lsn::Lsn;

/// What stands where a frame begins.
#[derive(Copy, Clone, PartialEq, Eq, Debug)]
pub enum FrameRead<'a> {
    /// A frame whose checksum holds and whose every edit decodes.
    Whole(RootFrame<'a>),
    /// No frame: the encoder writes none of these.
    Failed(FailedFrame),
    /// A frame whose checksum holds and which does not decode.
    Err(RootDecodeError),
}

/// A failed frame, one class of five. The open judges the class: cut at
/// the first failed frame, or refused as a lost block.
#[derive(Copy, Clone, PartialEq, Eq, Debug)]
pub enum FailedFrame {
    /// Fewer bytes than a header remain.
    ShortHeader { remaining_bytes: usize },
    /// The first four bytes are not the frame's magic.
    NoMagic { found: [u8; 4] },
    /// `len` is below a header's rest or past the frame's byte row.
    Len { len: u32 },
    /// `len` runs past the bytes that remain.
    LenPastEnd { len: u32, remaining_bytes: usize },
    /// The checksum over `len` bytes is not the one stated.
    Crc { stated: u32, computed: u32 },
}

/// The row of `limits` a count passed.
#[derive(Copy, Clone, PartialEq, Eq, Debug)]
pub enum BoundRow {
    /// `ROOT_FRAME_EDITS_MAX`.
    Edits,
    /// `ROOT_LIST_ITEMS_MAX`.
    ListItems,
}

/// Why an edit cannot stand at its place, over the facts the edits ahead of
/// it left. No writer sends one, so a frame that holds one is a writer's
/// breach or bytes at another frame's place: the fold refuses it, and never
/// reads it as an edit that changes nothing.
#[derive(Copy, Clone, PartialEq, Eq, Debug)]
pub enum OutOfPlace {
    /// A `create` at or below the mark: an id is minted once, above it.
    SectionMinted { section: SectionId, mark: SectionId },
    /// A `ckpt` or a `drop` of a section that is not live.
    SectionNotLive { section: SectionId },
    /// A `ckpt` that adds an image, a delta or a tier file already dropped:
    /// its file is a reclaimer's to delete. An extent is not judged.
    AddsDropped { object: ObjectRef },
    /// A `counted` of another epoch than the one before the owner's, of an
    /// epoch a row already closed, or of an end below the last row's.
    CountedOrder { epoch: RootEpoch, end: Lsn },
    /// A `segment` that is not above the segments already named.
    SegmentNamed { upto: Lsn, named: Lsn },
    /// A `yield` of another epoch than the owner's.
    YieldEpoch { epoch: RootEpoch },
}

/// Why a whole frame is refused: each a typed refusal of the open, with
/// nothing read past it and nothing changed. `edit` is the edit's index in
/// its frame.
#[derive(Copy, Clone, PartialEq, Eq, Debug)]
pub enum RootDecodeError {
    /// `durable` is past the frame's own offset, which no encoder writes.
    DurableAhead { at: u64, durable: u64 },
    /// `count` is 0.
    EmptyFrame,
    /// A frame's edits or a list's items pass their row.
    PastBound { row: BoundRow, count: u32 },
    /// An edit's header or body runs past `len`.
    Overrun { edit: u32 },
    /// A tag outside the closed set.
    BadTag { edit: u32, tag: u8 },
    /// A `body_len` that is not the table's for its tag and its counts.
    BodyLen { edit: u32, tag: u8, body_len: u32 },
    /// An object's kind that is no code point.
    BadKind { edit: u32, kind: u8 },
    /// A lease's class that is no code point.
    BadClass { edit: u32, class: u8 },
    /// A list that does not ascend strictly.
    Unsorted { edit: u32 },
    /// Bytes of the frame behind its `count` edits.
    Trailing { extra_bytes: u32 },
    /// An `own` in a frame of two edits or more.
    OwnNotAlone,
    /// The fold's: a frame's epoch is not its owner's, or an `own`'s is not
    /// one above it.
    FrameEpoch { found: RootEpoch, expected: RootEpoch },
    /// The fold's: an edit this build decodes and does not fold. It is
    /// never skipped.
    UnfoldedKind { edit: u32, tag: u8 },
    /// The fold's: an `own` whose format epoch this build does not read.
    FormatEpoch { found: u32 },
    /// The fold's: an edit that cannot stand at its place. It is never
    /// skipped.
    OutOfPlace { edit: u32, tag: u8, why: OutOfPlace },
}

/// A whole frame: its header's fields and its edits, read in place. Its
/// constructors are the reader's checks and the encoder's seal, so the fold
/// takes it without checking it again.
#[derive(Copy, Clone, PartialEq, Eq, Debug)]
pub struct RootFrame<'a> {
    epoch: RootEpoch,
    durable: u64,
    count: u32,
    length_bytes: u32,
    edits: &'a [u8],
}

impl<'a> RootFrame<'a> {
    /// The frame `bytes` hold whole, header first. The caller is the
    /// reader, past its last row, or the encoder at its seal.
    pub(super) fn from_whole(bytes: &'a [u8]) -> Option<RootFrame<'a>> {
        Some(RootFrame {
            epoch: RootEpoch(u32_at(bytes, 12)?),
            durable: u64_at(bytes, 16)?,
            count: u32_at(bytes, 24)?,
            length_bytes: u32::try_from(bytes.len()).ok()?,
            edits: bytes.get(ROOT_FRAME_HEADER_BYTES as usize..)?,
        })
    }

    /// The frame the encoder sealed in `bytes`, header first: `count` edits
    /// of checked batches, at the offset it states durable.
    pub(super) fn from_sealed(
        epoch: RootEpoch,
        durable: u64,
        count: u32,
        bytes: &'a [u8],
    ) -> RootFrame<'a> {
        RootFrame {
            epoch,
            durable,
            count,
            // A sealed frame is at most the byte row, a `u32`.
            length_bytes: u32::try_from(bytes.len()).unwrap_or(u32::MAX),
            edits: bytes.get(ROOT_FRAME_HEADER_BYTES as usize..).unwrap_or(&[]),
        }
    }

    /// The sender's epoch.
    #[must_use]
    pub fn epoch(&self) -> RootEpoch {
        self.epoch
    }

    /// The offset below which the sender held every byte durable: at most
    /// the frame's own.
    #[must_use]
    pub fn durable(&self) -> u64 {
        self.durable
    }

    /// The count of edits, at least 1.
    #[must_use]
    pub fn count(&self) -> u32 {
        self.count
    }

    /// The frame's bytes in the file, header in: the next frame's place is
    /// this far behind this one's.
    #[must_use]
    pub fn length_bytes(&self) -> u32 {
        self.length_bytes
    }

    /// The edits, in the frame's order.
    #[must_use]
    pub fn edits(&self) -> RootEdits<'a> {
        RootEdits { rest: self.edits, left: self.count }
    }
}

/// The walk over a whole frame's edits.
#[derive(Clone, Debug)]
pub struct RootEdits<'a> {
    rest: &'a [u8],
    left: u32,
}

impl<'a> Iterator for RootEdits<'a> {
    type Item = RootEdit<'a>;

    fn next(&mut self) -> Option<RootEdit<'a>> {
        self.left = self.left.checked_sub(1)?;
        let (tag, body, rest) = split_edit(self.rest)?;
        self.rest = rest;
        // A whole frame's edits parsed once already: no fault is left. The
        // fold refuses a walk that ends ahead of the frame's count.
        parse_edit(tag, body).ok()
    }
}

fn u32_at(bytes: &[u8], offset: usize) -> Option<u32> {
    let field = bytes.get(offset..offset.checked_add(4)?)?;
    Some(u32::from_le_bytes(field.try_into().ok()?))
}

pub(super) fn u64_at(bytes: &[u8], offset: usize) -> Option<u64> {
    let field = bytes.get(offset..offset.checked_add(8)?)?;
    Some(u64::from_le_bytes(field.try_into().ok()?))
}

/// An edit's tag, its body and the bytes behind it; `None` where its header
/// or its body runs past `bytes`.
fn split_edit(bytes: &[u8]) -> Option<(u8, &[u8], &[u8])> {
    let tag = *bytes.first()?;
    let body_len = usize::try_from(u32_at(bytes, 1)?).ok()?;
    let body_end = (ROOT_EDIT_HEADER_BYTES as usize).checked_add(body_len)?;
    Some((tag, bytes.get(ROOT_EDIT_HEADER_BYTES as usize..body_end)?, bytes.get(body_end..)?))
}

/// Reads the frame at a place. `bytes` are the file's bytes from that place
/// to its end, and `at` is the place's offset in the file. A caller that
/// reads the file by windows hands `ROOT_FRAME_BYTES_MAX` bytes or all that
/// remain, whichever is fewer: a shorter window reads `LenPastEnd` over a
/// whole frame, and the open would cut it as torn.
#[must_use]
pub fn read_frame(bytes: &[u8], at: u64) -> FrameRead<'_> {
    let frame = match framed(bytes) {
        Ok(frame) => frame,
        Err(failed) => return FrameRead::Failed(failed),
    };
    match decoded(&frame, at) {
        Ok(frame) => FrameRead::Whole(frame),
        Err(error) => FrameRead::Err(error),
    }
}

/// A frame's bytes by its `len`, header in, and the checksum its header
/// states over them.
pub(super) struct Spanned<'a> {
    frame: &'a [u8],
    stated: u32,
}

/// The first four of the five failed frames, in order: what is left to
/// read of a frame they pass is its checksum, a sum over its `len` bytes.
pub(super) fn spanned(bytes: &[u8]) -> Result<Spanned<'_>, FailedFrame> {
    let short = FailedFrame::ShortHeader { remaining_bytes: bytes.len() };
    let header = bytes.get(..ROOT_FRAME_HEADER_BYTES as usize).ok_or(short)?;
    let magic: [u8; 4] = header.get(..4).and_then(|magic| magic.try_into().ok()).ok_or(short)?;
    if magic != ROOT_FRAME_MAGIC {
        return Err(FailedFrame::NoMagic { found: magic });
    }
    let (len, stated) = u32_at(header, 4).zip(u32_at(header, 8)).ok_or(short)?;
    if !(ROOT_FRAME_LEN_MIN..=ROOT_FRAME_LEN_MAX).contains(&len) {
        return Err(FailedFrame::Len { len });
    }
    let past = FailedFrame::LenPastEnd { len, remaining_bytes: bytes.len() };
    let end = (ROOT_FRAME_UNCOUNTED_BYTES as usize).checked_add(len as usize).ok_or(past)?;
    let frame = bytes.get(..end).ok_or(past)?;
    Ok(Spanned { frame, stated })
}

/// The five failed frames, in order. Answers the frame its bytes hold,
/// its edits not yet read.
fn framed(bytes: &[u8]) -> Result<RootFrame<'_>, FailedFrame> {
    let short = FailedFrame::ShortHeader { remaining_bytes: bytes.len() };
    let Spanned { frame, stated } = spanned(bytes)?;
    let covered = frame.get(ROOT_FRAME_UNCOUNTED_BYTES as usize..).ok_or(short)?;
    let computed = crc32c(covered);
    if computed != stated {
        return Err(FailedFrame::Crc { stated, computed });
    }
    RootFrame::from_whole(frame).ok_or(short)
}

/// The eleven refusals of a frame whose checksum holds, in order.
fn decoded<'a>(frame: &RootFrame<'a>, at: u64) -> Result<RootFrame<'a>, RootDecodeError> {
    if frame.durable > at {
        return Err(RootDecodeError::DurableAhead { at, durable: frame.durable });
    }
    if frame.count == 0 {
        return Err(RootDecodeError::EmptyFrame);
    }
    if frame.count > ROOT_FRAME_EDITS_MAX {
        return Err(RootDecodeError::PastBound { row: BoundRow::Edits, count: frame.count });
    }
    // The plant takes the first row over every edit ahead of the next row
    // over any: a later edit's fault answers for an earlier one's.
    if cfg!(inf_canary_root_read_row_first) {
        let mut rest = frame.edits;
        for edit in 0..frame.count {
            let (_, _, behind) = split_edit(rest).ok_or(RootDecodeError::Overrun { edit })?;
            rest = behind;
        }
    }
    let mut rest = frame.edits;
    let mut own = false;
    for edit in 0..frame.count {
        let (tag, body, behind) = split_edit(rest).ok_or(RootDecodeError::Overrun { edit })?;
        let parsed = parse_edit(tag, body).map_err(|fault| refusal(fault, edit, tag, body))?;
        own |= matches!(parsed, RootEdit::Own { .. });
        rest = behind;
    }
    if let Ok(extra_bytes @ 1..) = u32::try_from(rest.len()) {
        return Err(RootDecodeError::Trailing { extra_bytes });
    }
    if own && frame.count > 1 {
        return Err(RootDecodeError::OwnNotAlone);
    }
    Ok(*frame)
}

fn refusal(fault: EditFault, edit: u32, tag: u8, body: &[u8]) -> RootDecodeError {
    match fault {
        EditFault::BadTag => RootDecodeError::BadTag { edit, tag },
        // A body lies inside `len`, a `u32`.
        EditFault::BodyLen => RootDecodeError::BodyLen {
            edit,
            tag,
            body_len: u32::try_from(body.len()).unwrap_or(u32::MAX),
        },
        EditFault::ListItems { count } => {
            RootDecodeError::PastBound { row: BoundRow::ListItems, count }
        }
        EditFault::BadKind { kind } => RootDecodeError::BadKind { edit, kind },
        EditFault::BadClass { class } => RootDecodeError::BadClass { edit, class },
        EditFault::Unsorted => RootDecodeError::Unsorted { edit },
    }
}
