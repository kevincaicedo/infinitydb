//! The judge's own reader of a shard's `ROOT`: the bytes a simulated disk
//! holds, as frames and edits. It is a second implementation on purpose
//! and shares no code and no constant with the engine's codec. Every
//! offset, width and code point here is the format's table's (ADR-0225 D2),
//! so the two agree only where both follow the tables, and a difference is
//! a finding about one of them.
//!
//! A frame is `magic "IRF1" · len u32 · crc u32 · epoch u32 · durable u64 ·
//! count u32 · count × edit`, every integer little-endian. `len` counts the
//! bytes after `crc`, and `crc` is CRC32C over them. An edit is `tag u8 ·
//! body_len u32 · body`: its scalars first, then its lists, each a `count
//! u32` and its items, strictly ascending.
//!
//! [`read_frame`] reads one frame's place: a whole frame, one of the five
//! failed frames, or a named decode error. [`scan`] reads a file from its
//! first byte and applies the open's cut in memory (ADR-0225 D4): a failed
//! frame that no later frame states durable is torn, and the file ends
//! there; one that a later frame states durable is a lost block, and
//! nothing is cut. Neither writes a byte, and neither allocates by a length
//! it has not held to the bytes that carry it.
//!
//! A later frame states a failed one durable in two ways, and the scan
//! holds both, each named in its refusal ([`StatedBy`]): a frame whose
//! `crc` holds and whose `durable` is past the failed frame's offset, and a
//! frame's head whose `durable` is the offset it is read at, whole or not,
//! which a sender with one frame in flight writes only once every byte
//! below it is durable.

use crate::limits::{
    ROOT_JUDGE_BEHIND_READS_MAX, ROOT_JUDGE_FRAME_BYTES_MAX, ROOT_JUDGE_FRAME_EDITS_MAX,
    ROOT_JUDGE_LIST_ITEMS_MAX,
};

/// A frame's first four bytes.
pub const FRAME_MAGIC: [u8; 4] = *b"IRF1";
/// A snapshot's first four bytes: a root file's first, and no frame's.
pub const SNAPSHOT_MAGIC: [u8; 4] = *b"IRS1";
/// A frame's header: the magic, `len`, `crc`, `epoch`, `durable`, `count`.
pub const FRAME_HEADER_BYTES: usize = 28;
/// The header's bytes `len` does not count: the magic, `len` and `crc`.
pub const FRAME_UNCOUNTED_BYTES: usize = 12;
/// [`FRAME_UNCOUNTED_BYTES`] beside a `len`.
pub(super) const FRAME_UNCOUNTED_U32: u32 = 12;
/// The header's bytes `len` counts: `epoch`, `durable` and `count`.
pub const FRAME_COUNTED_HEADER_BYTES: u32 = 16;
/// An edit's header: its tag and `body_len`.
pub const EDIT_HEADER_BYTES: usize = 5;
/// The format epoch an `own` states.
pub const FORMAT_EPOCH: u32 = 4;
/// An object in a list: `kind u8 · name u64`.
const OBJECT_BYTES: usize = 9;
/// A section in a `lease`'s list: its id.
const SECTION_BYTES: usize = 8;
/// Where a frame's header holds `durable`.
const DURABLE_AT: usize = 16;
/// A frame of one `own`: a header and an edit of 32 bytes. A birth writes
/// one, so a file of no more bytes that holds no whole frame is a torn
/// birth, and a longer one whose first frame failed lost its head.
pub const OWN_FRAME_BYTES: usize = FRAME_HEADER_BYTES + EDIT_HEADER_BYTES + 32;

/// An object's kind, in code-point order: 1 to 4.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum ObjectKind {
    Image,
    Delta,
    TierFile,
    Extent,
}

impl ObjectKind {
    fn of(code: u8) -> Option<ObjectKind> {
        match code {
            1 => Some(ObjectKind::Image),
            2 => Some(ObjectKind::Delta),
            3 => Some(ObjectKind::TierFile),
            4 => Some(ObjectKind::Extent),
            _ => None,
        }
    }

    /// The kind's code point.
    #[must_use]
    pub fn code(self) -> u8 {
        match self {
            ObjectKind::Image => 1,
            ObjectKind::Delta => 2,
            ObjectKind::TierFile => 3,
            ObjectKind::Extent => 4,
        }
    }
}

/// An object an edit adds or drops. A list ascends by kind, then name,
/// which is this type's order.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Object {
    pub kind: ObjectKind,
    /// The name's 64 bits: the epoch high, the counter low.
    pub name: u64,
}

/// A lease's class, in code-point order: 1 to 3.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LeaseClass {
    Reader,
    Copier,
    Fork,
}

impl LeaseClass {
    fn of(code: u8) -> Option<LeaseClass> {
        match code {
            1 => Some(LeaseClass::Reader),
            2 => Some(LeaseClass::Copier),
            3 => Some(LeaseClass::Fork),
            _ => None,
        }
    }

    /// The class's code point.
    #[must_use]
    pub fn code(self) -> u8 {
        match self {
            LeaseClass::Reader => 1,
            LeaseClass::Copier => 2,
            LeaseClass::Fork => 3,
        }
    }
}

/// One edit of a root, in tag order: 1 to 16. Each variant's fields are
/// its body's, in the body's order.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Edit {
    Own { epoch: u32, nonce: [u8; 16], format: u32, key_hash: u64 },
    Counted { epoch: u32, end: u64 },
    Create { section: u64, start: u64, namespace: u32, partition: u32 },
    Ckpt { section: u64, start: u64, floor: u64, adds: Vec<Object>, drops: Vec<Object> },
    Fork { from: u64, to: u64, cut: u64, namespace: u32, partition: u32 },
    Lease { id: u64, class: LeaseClass, cut: u64, sections: Vec<u64> },
    Release { id: u64 },
    Expire { id: u64 },
    Drop { section: u64, end: u64, drops: Vec<Object> },
    Hold { id: u64, from: u64 },
    Unhold { id: u64 },
    Reserve { epoch: u32, upto: u64, at: u64, low: u64 },
    Swept { epoch: u32 },
    Segment { upto: u64 },
    Yield { epoch: u32 },
    Retire,
}

impl Edit {
    /// The edit's tag.
    #[must_use]
    pub fn tag(&self) -> u8 {
        match self {
            Edit::Own { .. } => 1,
            Edit::Counted { .. } => 2,
            Edit::Create { .. } => 3,
            Edit::Ckpt { .. } => 4,
            Edit::Fork { .. } => 5,
            Edit::Lease { .. } => 6,
            Edit::Release { .. } => 7,
            Edit::Expire { .. } => 8,
            Edit::Drop { .. } => 9,
            Edit::Hold { .. } => 10,
            Edit::Unhold { .. } => 11,
            Edit::Reserve { .. } => 12,
            Edit::Swept { .. } => 13,
            Edit::Segment { .. } => 14,
            Edit::Yield { .. } => 15,
            Edit::Retire => 16,
        }
    }

    /// The edit's kind, as the format's table and a trace name it.
    #[must_use]
    pub fn kind(&self) -> &'static str {
        match self {
            Edit::Own { .. } => "own",
            Edit::Counted { .. } => "counted",
            Edit::Create { .. } => "create",
            Edit::Ckpt { .. } => "ckpt",
            Edit::Fork { .. } => "fork",
            Edit::Lease { .. } => "lease",
            Edit::Release { .. } => "release",
            Edit::Expire { .. } => "expire",
            Edit::Drop { .. } => "drop",
            Edit::Hold { .. } => "hold",
            Edit::Unhold { .. } => "unhold",
            Edit::Reserve { .. } => "reserve",
            Edit::Swept { .. } => "swept",
            Edit::Segment { .. } => "segment",
            Edit::Yield { .. } => "yield",
            Edit::Retire => "retire",
        }
    }

    /// Whether each of the edit's lists ascends strictly.
    #[must_use]
    pub fn lists_ascend(&self) -> bool {
        match self {
            Edit::Ckpt { adds, drops, .. } => ascends(adds) && ascends(drops),
            Edit::Lease { sections, .. } => ascends(sections),
            Edit::Drop { drops, .. } => ascends(drops),
            Edit::Own { .. }
            | Edit::Counted { .. }
            | Edit::Create { .. }
            | Edit::Fork { .. }
            | Edit::Release { .. }
            | Edit::Expire { .. }
            | Edit::Hold { .. }
            | Edit::Unhold { .. }
            | Edit::Reserve { .. }
            | Edit::Swept { .. }
            | Edit::Segment { .. }
            | Edit::Yield { .. }
            | Edit::Retire => true,
        }
    }
}

fn ascends<T: Ord>(items: &[T]) -> bool {
    items.windows(2).all(|pair| pair[0] < pair[1])
}

/// One whole frame, read at its place.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Frame {
    /// The frame's offset in its file.
    pub at: u64,
    /// The sender's epoch; an `own`'s is the epoch it states.
    pub epoch: u32,
    /// The offset below which its sender held every byte durable.
    pub durable: u64,
    pub edits: Vec<Edit>,
    /// The frame's bytes, its header among them.
    pub length_bytes: u32,
    /// The `crc` field: two frames written at one offset differ by it.
    pub crc: u32,
}

impl Frame {
    /// The offset of the first byte behind the frame.
    #[must_use]
    pub fn end_bytes(&self) -> u64 {
        self.at.saturating_add(u64::from(self.length_bytes))
    }
}

/// Why a frame's place holds no frame: the five classes the cut judges.
/// The encoder writes none of them.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FailedFrame {
    /// Fewer bytes than a header.
    ShortHeader,
    /// The first four bytes are not a frame's magic.
    NoMagic,
    /// A `len` below a header's rest or past the frame's byte row.
    Len,
    /// A `len` past the file's end.
    LenPastEnd,
    /// A `crc` that fails.
    Crc,
}

/// The row of `limits` a count passed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BoundRow {
    Edits,
    ListItems,
}

/// Why a frame whose `crc` holds is refused, or why the fold refuses a
/// frame at its place. Each refuses the open, with nothing read past it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RootDecodeError {
    /// A `durable` past the frame's own offset.
    DurableAhead { at: u64, durable: u64 },
    /// `count` is 0.
    EmptyFrame,
    /// A frame's edits or a list's items past their row.
    PastBound { row: BoundRow, count: u64 },
    /// An edit's header or body runs past `len`.
    Overrun { edit: u32 },
    /// Tag 0, or 17 to 255.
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
    Trailing { extra: u32 },
    /// An `own` in a frame of two edits or more.
    OwnNotAlone,
    /// Of the fold: a frame whose epoch is not its owner's at its place,
    /// or an `own` that is not one above it.
    FrameEpoch { frame: u32, owner: u32 },
    /// Of the fold: an edit the format holds and this fold does not take.
    UnfoldedKind { tag: u8 },
    /// Of the fold: an `own` whose format epoch is not [`FORMAT_EPOCH`].
    FormatEpoch { found: u32 },
}

/// What a frame's place holds.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FrameRead {
    Whole(Frame),
    Failed(FailedFrame),
    Refused(RootDecodeError),
}

/// CRC32C's table: the Castagnoli polynomial, reflected.
const CRC32C_TABLE: [u32; 256] = {
    let mut table = [0_u32; 256];
    let mut byte: u32 = 0;
    while byte < 256 {
        let (mut crc, mut bit) = (byte, 0);
        while bit < 8 {
            crc = if crc & 1 == 1 { (crc >> 1) ^ 0x82F6_3B78 } else { crc >> 1 };
            bit += 1;
        }
        table[byte as usize] = crc;
        byte += 1;
    }
    table
};

/// CRC32C of `bytes`: the judge's own, a byte a step.
#[must_use]
pub fn crc32c(bytes: &[u8]) -> u32 {
    let mut crc = u32::MAX;
    for &byte in bytes {
        let index = usize::from(crc.to_le_bytes()[0] ^ byte);
        crc = CRC32C_TABLE[index] ^ (crc >> 8);
    }
    !crc
}

fn le_u32(bytes: &[u8], at: usize) -> Option<u32> {
    let field = bytes.get(at..at.checked_add(4)?)?;
    Some(u32::from_le_bytes(field.try_into().ok()?))
}

fn le_u64(bytes: &[u8], at: usize) -> Option<u64> {
    let field = bytes.get(at..at.checked_add(8)?)?;
    Some(u64::from_le_bytes(field.try_into().ok()?))
}

/// A `u32` the format holds, as an in-memory length.
pub(super) fn width(value: u32) -> usize {
    usize::try_from(value).unwrap_or(usize::MAX)
}

/// An in-memory position, as a file's offset.
fn offset(at: usize) -> u64 {
    u64::try_from(at).unwrap_or(u64::MAX)
}

/// Reads the frame whose place begins `rest`, the file's bytes from the
/// frame's offset `at` to the file's end. The first test that matches
/// answers: the five failed frames in the order of [`FailedFrame`], then
/// the frame's own fields, then each edit in the frame's order, then the
/// frame as a whole.
#[must_use]
pub fn read_frame(rest: &[u8], at: u64) -> FrameRead {
    let failed = |class| FrameRead::Failed(class);
    if rest.len() < FRAME_HEADER_BYTES {
        return failed(FailedFrame::ShortHeader);
    }
    if !rest.starts_with(&FRAME_MAGIC) {
        return failed(FailedFrame::NoMagic);
    }
    let header = (le_u32(rest, 4), le_u32(rest, 8), le_u32(rest, 12), le_u64(rest, DURABLE_AT));
    let (Some(len), Some(crc), Some(epoch), Some(durable)) = header else {
        return failed(FailedFrame::ShortHeader);
    };
    let Some(count) = le_u32(rest, 24) else { return failed(FailedFrame::ShortHeader) };
    // The row is a frame's bytes, the twelve `len` does not count among them.
    let row = FRAME_COUNTED_HEADER_BYTES..=ROOT_JUDGE_FRAME_BYTES_MAX - FRAME_UNCOUNTED_U32;
    if !row.contains(&len) {
        return failed(FailedFrame::Len);
    }
    // `len` is at most the row, so neither sum passes a `u32`.
    let (end, length_bytes) = (FRAME_UNCOUNTED_BYTES + width(len), len + FRAME_UNCOUNTED_U32);
    let Some(frame) = rest.get(..end) else {
        return failed(FailedFrame::LenPastEnd);
    };
    if crc32c(&frame[FRAME_UNCOUNTED_BYTES..]) != crc {
        return failed(FailedFrame::Crc);
    }
    if durable > at {
        return FrameRead::Refused(RootDecodeError::DurableAhead { at, durable });
    }
    match read_edits(frame, count) {
        Ok(edits) => FrameRead::Whole(Frame { at, epoch, durable, edits, length_bytes, crc }),
        Err(error) => FrameRead::Refused(error),
    }
}

/// A whole frame's edits: `frame` is its bytes, its `crc` held.
fn read_edits(frame: &[u8], count: u32) -> Result<Vec<Edit>, RootDecodeError> {
    if count == 0 {
        return Err(RootDecodeError::EmptyFrame);
    }
    if count > ROOT_JUDGE_FRAME_EDITS_MAX {
        return Err(RootDecodeError::PastBound { row: BoundRow::Edits, count: u64::from(count) });
    }
    // An edit is five bytes at least, so the frame's bytes bound the
    // capacity whatever `count` states.
    let room = frame.len().saturating_sub(FRAME_HEADER_BYTES) / EDIT_HEADER_BYTES;
    let mut edits = Vec::with_capacity(width(count).min(room));
    let mut at = FRAME_HEADER_BYTES;
    for edit in 0..count {
        let overrun = RootDecodeError::Overrun { edit };
        // `at` is inside the frame, a row of bytes: no sum here overflows.
        let (Some(&tag), Some(body_len)) = (frame.get(at), le_u32(frame, at + 1)) else {
            return Err(overrun);
        };
        let body_at = at + EDIT_HEADER_BYTES;
        let body_end = body_at.checked_add(width(body_len)).ok_or(overrun)?;
        let body = frame.get(body_at..body_end).ok_or(overrun)?;
        edits.push(read_edit(tag, body, edit)?);
        at = body_end;
    }
    if at != frame.len() {
        let extra = u32::try_from(frame.len() - at).unwrap_or(u32::MAX);
        return Err(RootDecodeError::Trailing { extra });
    }
    if edits.len() > 1 && edits.iter().any(|edit| matches!(edit, Edit::Own { .. })) {
        return Err(RootDecodeError::OwnNotAlone);
    }
    Ok(edits)
}

/// What a tag's body holds: its scalars' bytes, and each of its lists'
/// item bytes in the body's order. `None` for a tag that is no edit's.
fn shape(tag: u8) -> Option<(usize, &'static [usize])> {
    Some(match tag {
        1 | 5 => (32, &[]),
        2 => (12, &[]),
        3 => (24, &[]),
        4 => (24, &[OBJECT_BYTES, OBJECT_BYTES]),
        6 => (17, &[SECTION_BYTES]),
        7 | 8 | 11 | 14 => (8, &[]),
        9 => (16, &[OBJECT_BYTES]),
        10 => (16, &[]),
        12 => (28, &[]),
        13 | 15 => (4, &[]),
        16 => (0, &[]),
        _ => return None,
    })
}

/// One edit from its body. The tests run in this order: the tag; a
/// `body_len` below the tag's fixed part, before any count is read; each
/// list's count against its row, then against the body; a `body_len` that
/// is not the table's; a kind or a class that is no code point; a list
/// that does not ascend.
fn read_edit(tag: u8, body: &[u8], edit: u32) -> Result<Edit, RootDecodeError> {
    let Some((scalars, lists)) = shape(tag) else {
        return Err(RootDecodeError::BadTag { edit, tag });
    };
    let body_len = u32::try_from(body.len()).unwrap_or(u32::MAX);
    let short = RootDecodeError::BodyLen { edit, tag, body_len };
    if body.len() < scalars + 4 * lists.len() {
        return Err(short);
    }
    let mut at = scalars;
    for item_bytes in lists {
        let count = le_u32(body, at).ok_or(short)?;
        if count > ROOT_JUDGE_LIST_ITEMS_MAX {
            let count = u64::from(count);
            return Err(RootDecodeError::PastBound { row: BoundRow::ListItems, count });
        }
        // At most the row's items of nine bytes each: no overflow.
        at += 4 + width(count) * item_bytes;
        if at > body.len() {
            return Err(short);
        }
    }
    if at != body.len() {
        return Err(short);
    }
    let found = typed(tag, &mut Body { bytes: body, at: 0, edit, short })?;
    if !found.lists_ascend() {
        return Err(RootDecodeError::Unsorted { edit });
    }
    Ok(found)
}

/// A body under its reader: every read is inside the bytes, since the
/// body's length was held to its tag's table first.
struct Body<'a> {
    bytes: &'a [u8],
    at: usize,
    edit: u32,
    /// What a read past the body answers; the table's check precedes it.
    short: RootDecodeError,
}

impl Body<'_> {
    fn u8(&mut self) -> Result<u8, RootDecodeError> {
        let value = self.bytes.get(self.at).copied().ok_or(self.short)?;
        self.at += 1;
        Ok(value)
    }

    fn u32(&mut self) -> Result<u32, RootDecodeError> {
        let value = le_u32(self.bytes, self.at).ok_or(self.short)?;
        self.at += 4;
        Ok(value)
    }

    fn u64(&mut self) -> Result<u64, RootDecodeError> {
        let value = le_u64(self.bytes, self.at).ok_or(self.short)?;
        self.at += 8;
        Ok(value)
    }

    fn nonce(&mut self) -> Result<[u8; 16], RootDecodeError> {
        let field = self.bytes.get(self.at..self.at + 16).ok_or(self.short)?;
        self.at += 16;
        field.try_into().map_err(|_| self.short)
    }

    /// A list of objects. Its count was held to the body's bytes, so the
    /// capacity is at most the body's length over an object's.
    fn objects(&mut self) -> Result<Vec<Object>, RootDecodeError> {
        let count = self.u32()?;
        let mut objects = Vec::with_capacity(width(count).min(self.bytes.len() / OBJECT_BYTES));
        for _ in 0..count {
            let (code, name) = (self.u8()?, self.u64()?);
            let bad = RootDecodeError::BadKind { edit: self.edit, kind: code };
            objects.push(Object { kind: ObjectKind::of(code).ok_or(bad)?, name });
        }
        Ok(objects)
    }

    fn sections(&mut self) -> Result<Vec<u64>, RootDecodeError> {
        let count = self.u32()?;
        let mut sections = Vec::with_capacity(width(count).min(self.bytes.len() / SECTION_BYTES));
        for _ in 0..count {
            sections.push(self.u64()?);
        }
        Ok(sections)
    }
}

/// A body's fields, in the table's order for its tag.
fn typed(tag: u8, body: &mut Body<'_>) -> Result<Edit, RootDecodeError> {
    Ok(match tag {
        1 => Edit::Own {
            epoch: body.u32()?,
            nonce: body.nonce()?,
            format: body.u32()?,
            key_hash: body.u64()?,
        },
        2 => Edit::Counted { epoch: body.u32()?, end: body.u64()? },
        3 => Edit::Create {
            section: body.u64()?,
            start: body.u64()?,
            namespace: body.u32()?,
            partition: body.u32()?,
        },
        4 => Edit::Ckpt {
            section: body.u64()?,
            start: body.u64()?,
            floor: body.u64()?,
            adds: body.objects()?,
            drops: body.objects()?,
        },
        5 => Edit::Fork {
            from: body.u64()?,
            to: body.u64()?,
            cut: body.u64()?,
            namespace: body.u32()?,
            partition: body.u32()?,
        },
        6 => {
            let (id, code, cut) = (body.u64()?, body.u8()?, body.u64()?);
            let bad = RootDecodeError::BadClass { edit: body.edit, class: code };
            let class = LeaseClass::of(code).ok_or(bad)?;
            Edit::Lease { id, class, cut, sections: body.sections()? }
        }
        7 => Edit::Release { id: body.u64()? },
        8 => Edit::Expire { id: body.u64()? },
        9 => Edit::Drop { section: body.u64()?, end: body.u64()?, drops: body.objects()? },
        10 => Edit::Hold { id: body.u64()?, from: body.u64()? },
        11 => Edit::Unhold { id: body.u64()? },
        12 => Edit::Reserve {
            epoch: body.u32()?,
            upto: body.u64()?,
            at: body.u64()?,
            low: body.u64()?,
        },
        13 => Edit::Swept { epoch: body.u32()? },
        14 => Edit::Segment { upto: body.u64()? },
        15 => Edit::Yield { epoch: body.u32()? },
        16 => Edit::Retire,
        _ => return Err(RootDecodeError::BadTag { edit: body.edit, tag }),
    })
}

/// How a later frame states a failed one durable.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StatedBy {
    /// A frame's head behind the failed one whose `durable` is the offset
    /// it is read at, whole or not: with one frame in flight its sender
    /// began it only once every byte below was durable.
    Begun,
    /// A frame behind the failed one whose `crc` holds and whose `durable`
    /// is past the failed frame's offset, whether or not its edits decode:
    /// the statement is its sender's.
    Whole,
}

/// A file's read with the cut applied in memory.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RootScan {
    /// Whole frames from the file's first byte to the kept end.
    pub frames: u64,
    /// The kept end: a torn frame's offset, else the file's length.
    pub end_bytes: u64,
    /// The failed frame the file is cut at.
    pub cut: Option<FailedFrame>,
    /// Whole frames behind the cut, in file order: none states the failed
    /// frame durable, so the cut drops them with it.
    pub beyond: Vec<Frame>,
}

/// Why a file's read is refused. Nothing is cut and nothing past it read.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RootRefusal {
    /// A frame at `at` whose `crc` holds is refused, by its bytes or by
    /// the fold.
    Decode { at: u64, error: RootDecodeError },
    /// The failed frame at `at` is rot: the frame at `stated_at` states
    /// its bytes durable.
    LostBlock { at: u64, failed: FailedFrame, stated_at: u64, by: StatedBy },
    /// The file's first frame failed, nothing behind states it durable,
    /// and the file is longer than a birth's one frame: no crash leaves
    /// that file, so its head is lost and it is no torn birth. A snapshot
    /// whose magic rotted reads so.
    HeadLost { failed: FailedFrame, length_bytes: u64 },
    /// More places behind the failed frame at `at` read as a frame's than
    /// [`ROOT_JUDGE_BEHIND_READS_MAX`]: no verdict, and never a cut.
    BehindPastBound { at: u64 },
    /// The file begins with a snapshot, whose parts this reader does not
    /// read: no caller writes one yet.
    SnapshotUnread,
}

/// Reads a root file from its first byte, a frame at a time, and applies
/// the cut in memory. `kept` takes each whole frame ahead of the first
/// failed one, in order, and its refusal ends the read: so every whole
/// frame ahead of a failed one is folded before the cut is judged.
///
/// # Errors
/// [`RootRefusal`]: a frame's or the fold's named error, a lost block, a
/// lost head, or a snapshot.
pub fn scan(
    bytes: &[u8],
    mut kept: impl FnMut(&Frame) -> Result<(), RootDecodeError>,
) -> Result<RootScan, RootRefusal> {
    if bytes.starts_with(&SNAPSHOT_MAGIC) {
        return Err(RootRefusal::SnapshotUnread);
    }
    let (mut at, mut frames) = (0_usize, 0_u64);
    // Each turn passes a whole frame of at least a header's bytes, or ends.
    while let Some(rest) = bytes.get(at..).filter(|rest| !rest.is_empty()) {
        let place = offset(at);
        match read_frame(rest, place) {
            FrameRead::Whole(frame) => {
                kept(&frame).map_err(|error| RootRefusal::Decode { at: place, error })?;
                // The frame lies inside `bytes`: its end is a `usize`.
                at += width(frame.length_bytes);
                frames += 1;
            }
            FrameRead::Refused(error) => return Err(RootRefusal::Decode { at: place, error }),
            FrameRead::Failed(failed) => {
                let beyond = behind(bytes, at, failed)?;
                if at == 0 && bytes.len() > OWN_FRAME_BYTES {
                    let length_bytes = offset(bytes.len());
                    return Err(RootRefusal::HeadLost { failed, length_bytes });
                }
                return Ok(RootScan { frames, end_bytes: place, cut: Some(failed), beyond });
            }
        }
    }
    Ok(RootScan { frames, end_bytes: offset(bytes.len()), cut: None, beyond: Vec::new() })
}

/// Judges the failed frame at `failed_at` by what lies behind it. A failed
/// frame's `len` is not trusted, so every later byte is a place a frame may
/// begin. At a frame's magic the header's `durable` is read ahead of the
/// frame's own tests: equal to the place, the frame was begun there, a lost
/// block. Else the place is read as a frame: one whose `crc` holds and
/// whose `durable` is past the failed frame is a lost block; a whole frame
/// that states no more is kept apart, for the cut drops it.
fn behind(bytes: &[u8], failed_at: usize, failed: FailedFrame) -> Result<Vec<Frame>, RootRefusal> {
    let hole = offset(failed_at);
    let lost = |stated_at, by| RootRefusal::LostBlock { at: hole, failed, stated_at, by };
    let (mut beyond, mut reads) = (Vec::new(), 0_u32);
    let mut at = failed_at.saturating_add(1);
    // Each turn moves `at` up by one byte at least, to the file's end.
    while let Some(rest) = bytes.get(at..).filter(|rest| rest.len() >= FRAME_MAGIC.len()) {
        let place = offset(at);
        let Some(stated) = le_u64(rest, DURABLE_AT).filter(|_| rest.starts_with(&FRAME_MAGIC))
        else {
            at += 1;
            continue;
        };
        if stated == place {
            return Err(lost(place, StatedBy::Begun));
        }
        if reads == ROOT_JUDGE_BEHIND_READS_MAX {
            return Err(RootRefusal::BehindPastBound { at: hole });
        }
        reads += 1;
        match read_frame(rest, place) {
            FrameRead::Whole(frame) if frame.durable <= hole => {
                at += width(frame.length_bytes);
                beyond.push(frame);
            }
            FrameRead::Whole(_) => return Err(lost(place, StatedBy::Whole)),
            FrameRead::Refused(_) if stated > hole => return Err(lost(place, StatedBy::Whole)),
            FrameRead::Refused(_) | FrameRead::Failed(_) => at += 1,
        }
    }
    Ok(beyond)
}

#[cfg(test)]
mod tests {
    use super::*;

    const FRAME_BYTES_MAX: usize = ROOT_JUDGE_FRAME_BYTES_MAX as usize;

    fn bytes_u32(value: usize) -> [u8; 4] {
        u32::try_from(value).expect("a test's length").to_le_bytes()
    }

    /// An edit's bytes as given: any tag, any body.
    fn raw_edit(tag: u8, body: &[u8]) -> Vec<u8> {
        [&[tag][..], &bytes_u32(body.len()), body].concat()
    }

    /// A frame's bytes written field by field, whatever the fields say:
    /// `len` and `crc` are those of the bytes that follow them.
    fn raw_frame(epoch: u32, durable: u64, count: u32, edits: &[u8]) -> Vec<u8> {
        let counted =
            [&epoch.to_le_bytes()[..], &durable.to_le_bytes(), &count.to_le_bytes(), edits]
                .concat();
        [&b"IRF1"[..], &bytes_u32(counted.len()), &crc32c(&counted).to_le_bytes(), &counted]
            .concat()
    }

    /// One frame of one edit, at offset 0 under epoch 1.
    fn one(tag: u8, body: &[u8]) -> Vec<u8> {
        raw_frame(1, 0, 1, &raw_edit(tag, body))
    }

    fn refused(frame: &[u8], at: u64) -> RootDecodeError {
        match read_frame(frame, at) {
            FrameRead::Refused(error) => error,
            other => panic!("not refused: {other:?}"),
        }
    }

    fn failed(frame: &[u8]) -> FailedFrame {
        match read_frame(frame, 0) {
            FrameRead::Failed(class) => class,
            other => panic!("not failed: {other:?}"),
        }
    }

    fn whole(frame: &[u8], at: u64) -> Frame {
        match read_frame(frame, at) {
            FrameRead::Whole(frame) => frame,
            other => panic!("not whole: {other:?}"),
        }
    }

    /// A list of `count` objects, ascending: its count, then its items.
    fn objects(count: u32) -> Vec<u8> {
        let mut list = count.to_le_bytes().to_vec();
        for name in 0..u64::from(count) {
            list.push(1);
            list.extend_from_slice(&name.to_le_bytes());
        }
        list
    }

    /// A `drop`'s body with `count` objects.
    fn drop_body(count: u32) -> Vec<u8> {
        [&[0; 16][..], &objects(count)].concat()
    }

    /// A frame of exactly `frame_bytes`: one `drop` and up to eight
    /// `retire`s, which make up what nine bytes an object leave over.
    fn frame_of(frame_bytes: usize) -> Vec<u8> {
        let edits = frame_bytes - FRAME_HEADER_BYTES - 25;
        let retires =
            (0..9).find(|retires| (edits - 5 * retires).is_multiple_of(9)).expect("a remainder");
        let listed = u32::try_from((edits - 5 * retires) / 9).expect("a list's count");
        let mut body = raw_edit(9, &drop_body(listed));
        (0..retires).for_each(|_| body.extend_from_slice(&raw_edit(16, &[])));
        let frame = raw_frame(1, 0, u32::try_from(retires + 1).expect("a count"), &body);
        assert_eq!(frame.len(), frame_bytes);
        frame
    }

    /// The published check value of CRC32C, and the empty input.
    #[test]
    fn the_crc_is_castagnolis() {
        assert_eq!(crc32c(b"123456789"), 0xE306_9283);
        assert_eq!(crc32c(b""), 0);
    }

    /// `len`: below a header's rest, a header's rest, short of an edit,
    /// the least frame, the row less one, the row, past the row, the
    /// integer's maximum, and one byte past the file's end.
    #[test]
    fn a_len_is_held_to_its_row_and_to_the_file() {
        let mut header = raw_frame(1, 0, 1, &raw_edit(16, &[]));
        for len in [0, 15, ROOT_JUDGE_FRAME_BYTES_MAX - 11, u32::MAX] {
            header[4..8].copy_from_slice(&len.to_le_bytes());
            assert_eq!(failed(&header), FailedFrame::Len, "len {len}");
        }
        assert_eq!(refused(&raw_frame(1, 0, 0, &[]), 0), RootDecodeError::EmptyFrame, "len 16");
        let short = RootDecodeError::Overrun { edit: 0 };
        assert_eq!(refused(&raw_frame(1, 0, 1, &[16, 0, 0, 0]), 0), short, "len 20");
        assert_eq!(whole(&raw_frame(1, 0, 1, &raw_edit(16, &[])), 0).length_bytes, 33, "len 21");
        for frame_bytes in [FRAME_BYTES_MAX - 1, FRAME_BYTES_MAX] {
            let frame = frame_of(frame_bytes);
            assert_eq!(width(whole(&frame, 0).length_bytes), frame_bytes);
            assert_eq!(failed(&frame[..frame_bytes - 1]), FailedFrame::LenPastEnd);
        }
    }

    /// A place of 27 bytes, a snapshot's magic, and one bit of each header
    /// field and of the body turned: each a failed frame of its class.
    #[test]
    fn a_place_that_holds_no_frame_fails_by_its_class() {
        let frame = one(2, &[7; 12]);
        assert_eq!(failed(&frame[..27]), FailedFrame::ShortHeader);
        assert_eq!(failed(&[]), FailedFrame::ShortHeader);
        assert_eq!(failed(&[0xAB; 27]), FailedFrame::ShortHeader, "short, ahead of no magic");
        assert_eq!(failed(&[0xAB; 28]), FailedFrame::NoMagic);
        let snapshot = [&b"IRS1"[..], &frame[4..]].concat();
        assert_eq!(failed(&snapshot), FailedFrame::NoMagic);
        let fields = [
            (0, FailedFrame::NoMagic),
            (4, FailedFrame::Crc),
            (5, FailedFrame::LenPastEnd),
            (8, FailedFrame::Crc),
            (12, FailedFrame::Crc),
            (16, FailedFrame::Crc),
            (24, FailedFrame::Crc),
            (frame.len() - 1, FailedFrame::Crc),
        ];
        for (byte, class) in fields {
            let mut turned = frame.clone();
            turned[byte] ^= 1;
            assert_eq!(failed(&turned), class, "a bit of byte {byte}");
        }
    }

    /// `durable`: one below the frame's offset, at it, one past it and
    /// the integer's maximum.
    #[test]
    fn a_durable_past_the_frames_offset_is_refused() {
        let at = 4_096;
        for durable in [at - 1, at] {
            assert_eq!(whole(&raw_frame(1, durable, 1, &raw_edit(16, &[])), at).durable, durable);
        }
        for durable in [at + 1, u64::MAX] {
            let frame = raw_frame(1, durable, 1, &raw_edit(16, &[]));
            assert_eq!(refused(&frame, at), RootDecodeError::DurableAhead { at, durable });
        }
    }

    /// `count`: 0, 1, the row less one, the row, past it, the maximum.
    #[test]
    fn a_count_is_held_to_its_row() {
        let retires = |count: u32| raw_edit(16, &[]).repeat(width(count));
        let row = ROOT_JUDGE_FRAME_EDITS_MAX;
        assert_eq!(refused(&raw_frame(1, 0, 0, &retires(1)), 0), RootDecodeError::EmptyFrame);
        for count in [1, row - 1, row] {
            assert_eq!(
                whole(&raw_frame(1, 0, count, &retires(count)), 0).edits.len(),
                width(count)
            );
        }
        for count in [row + 1, u32::MAX] {
            let past = RootDecodeError::PastBound { row: BoundRow::Edits, count: u64::from(count) };
            assert_eq!(refused(&raw_frame(1, 0, count, &retires(row + 1)), 0), past);
        }
    }

    /// An edit's header cut, a body cut, and one edit fewer than `count`.
    #[test]
    fn an_edit_past_len_is_an_overrun() {
        let overrun = |edit| RootDecodeError::Overrun { edit };
        assert_eq!(refused(&raw_frame(1, 0, 1, &[16, 0, 0]), 0), overrun(0));
        assert_eq!(refused(&raw_frame(1, 0, 1, &[2, 12, 0, 0, 0, 9]), 0), overrun(0));
        assert_eq!(refused(&raw_frame(1, 0, 2, &raw_edit(16, &[])), 0), overrun(1));
        let huge = [&[2][..], &u32::MAX.to_le_bytes()].concat();
        assert_eq!(refused(&raw_frame(1, 0, 1, &huge), 0), overrun(0));
    }

    /// The table's body for each tag, lists empty: the tag's, one byte
    /// under and one over. Tags 0, 17 and 255 are no edit's.
    #[test]
    fn a_tag_and_its_body_len_are_the_tables() {
        let fixed = [32, 12, 24, 32, 32, 21, 8, 8, 20, 16, 8, 28, 4, 8, 4, 0];
        for (tag, body_len) in (1_u8..).zip(fixed) {
            let mut body = vec![0; body_len];
            if tag == 6 {
                body[8] = 1;
            }
            assert_eq!(whole(&one(tag, &body), 0).edits[0].tag(), tag);
            for other in [body_len.checked_sub(1), Some(body_len + 1)].into_iter().flatten() {
                body.resize(other, 0);
                let body_len = u32::try_from(other).expect("a body");
                let wrong = RootDecodeError::BodyLen { edit: 0, tag, body_len };
                assert_eq!(refused(&one(tag, &body), 0), wrong, "tag {tag} with {other} bytes");
            }
        }
        for tag in [0, 17, 255] {
            assert_eq!(refused(&one(tag, &[]), 0), RootDecodeError::BadTag { edit: 0, tag });
        }
    }

    /// A list's count against the body and against its row: a `drop` of no
    /// byte, of 19, and of 20 under a count of 1; a `ckpt` of 32 bytes
    /// whose adds count the row; the row's items whole, and one past it.
    #[test]
    fn a_lists_count_is_held_to_the_body_before_an_item_is_read() {
        let body_len = |tag, body_len| RootDecodeError::BodyLen { edit: 0, tag, body_len };
        assert_eq!(refused(&one(9, &[]), 0), body_len(9, 0));
        assert_eq!(refused(&one(9, &[0; 19]), 0), body_len(9, 19));
        assert_eq!(refused(&one(9, &[&[0; 16][..], &[1, 0, 0, 0]].concat()), 0), body_len(9, 20));
        let row = ROOT_JUDGE_LIST_ITEMS_MAX;
        let ckpt = [&[0; 24][..], &row.to_le_bytes(), &[0; 4]].concat();
        assert_eq!(refused(&one(4, &ckpt), 0), body_len(4, 32));
        let Edit::Drop { drops, .. } = &whole(&one(9, &drop_body(row)), 0).edits[0] else {
            panic!("a drop");
        };
        assert_eq!(drops.len(), width(row));
        let past = [&[0; 16][..], &(row + 1).to_le_bytes()].concat();
        let bound =
            RootDecodeError::PastBound { row: BoundRow::ListItems, count: u64::from(row) + 1 };
        assert_eq!(refused(&one(9, &past), 0), bound);
    }

    /// A kind of 0, the last code point and one past it; a class alike.
    #[test]
    fn a_kind_and_a_class_are_code_points() {
        let drop_of = |kind: u8| [&[0; 16][..], &[1, 0, 0, 0, kind], &[0; 8]].concat();
        let lease_of = |class: u8| [&[0; 8][..], &[class], &[0; 12]].concat();
        for kind in [0, 5, 255] {
            let bad = RootDecodeError::BadKind { edit: 0, kind };
            assert_eq!(refused(&one(9, &drop_of(kind)), 0), bad);
        }
        for class in [0, 4, 255] {
            let bad = RootDecodeError::BadClass { edit: 0, class };
            assert_eq!(refused(&one(6, &lease_of(class)), 0), bad);
        }
        whole(&one(9, &drop_of(4)), 0);
        for (code, wanted) in
            [(1, LeaseClass::Reader), (2, LeaseClass::Copier), (3, LeaseClass::Fork)]
        {
            let read = &whole(&one(6, &lease_of(code)), 0).edits[0];
            let Edit::Lease { class, .. } = read else { panic!("a lease: {read:?}") };
            assert_eq!((*class, class.code()), (wanted, code));
        }
    }

    /// Equal items and descending ones, of objects by kind and then by
    /// name and of sections; a kind that is no code point is found first.
    #[test]
    fn a_list_ascends_strictly() {
        let pair = |first: (u8, u64), second: (u8, u64)| {
            let item = |(kind, name): (u8, u64)| [&[kind][..], &name.to_le_bytes()].concat();
            [&[0; 16][..], &[2, 0, 0, 0], &item(first), &item(second)].concat()
        };
        let unsorted = RootDecodeError::Unsorted { edit: 0 };
        for (first, second) in [((1, 5), (1, 5)), ((1, 6), (1, 5)), ((2, 0), (1, 9))] {
            assert_eq!(refused(&one(9, &pair(first, second)), 0), unsorted);
        }
        whole(&one(9, &pair((1, 9), (2, 0))), 0);
        let bad = RootDecodeError::BadKind { edit: 0, kind: 0 };
        assert_eq!(refused(&one(9, &pair((3, 1), (0, 0))), 0), bad);
        let sections = |first: u64, second: u64| {
            let ids = [first.to_le_bytes(), second.to_le_bytes()].concat();
            [&[0; 8][..], &[1], &[0; 8], &[2, 0, 0, 0], &ids].concat()
        };
        assert_eq!(refused(&one(6, &sections(4, 4)), 0), unsorted);
        assert_eq!(refused(&one(6, &sections(5, 4)), 0), unsorted);
        whole(&one(6, &sections(4, 5)), 0);
        // A `ckpt`'s two lists, each held: the adds, then the drops.
        let list = |names: [u8; 2]| {
            let item = |name: u8| [1, name, 0, 0, 0, 0, 0, 0, 0];
            [&[2, 0, 0, 0][..], &item(names[0]), &item(names[1])].concat()
        };
        let ckpt = |adds, drops| [&[0; 24][..], &list(adds), &list(drops)].concat();
        assert_eq!(refused(&one(4, &ckpt([6, 5], [5, 6])), 0), unsorted, "the adds");
        assert_eq!(refused(&one(4, &ckpt([5, 6], [6, 6])), 0), unsorted, "the drops");
        whole(&one(4, &ckpt([5, 6], [5, 6])), 0);
    }

    /// Bytes behind the last edit, and an `own` with a second edit.
    #[test]
    fn a_frame_holds_its_count_of_edits_and_an_own_alone() {
        let two = raw_edit(16, &[]).repeat(2);
        assert_eq!(refused(&raw_frame(1, 0, 1, &two), 0), RootDecodeError::Trailing { extra: 5 });
        let own = [raw_edit(1, &[0; 32]), raw_edit(16, &[])].concat();
        assert_eq!(refused(&raw_frame(1, 0, 2, &own), 0), RootDecodeError::OwnNotAlone);
        let own = [raw_edit(16, &[]), raw_edit(1, &[0; 32])].concat();
        assert_eq!(refused(&raw_frame(1, 0, 2, &own), 0), RootDecodeError::OwnNotAlone);
    }

    /// The order of the tests: a failed `crc` ahead of a `durable` past
    /// the offset; an edit at a time, so the first edit's unsorted list
    /// ahead of the second's tag; an edit's tests ahead of the frame's.
    #[test]
    fn the_first_test_that_matches_answers() {
        let mut ahead = raw_frame(1, 9, 1, &raw_edit(16, &[]));
        assert_eq!(refused(&ahead, 0), RootDecodeError::DurableAhead { at: 0, durable: 9 });
        ahead[30] ^= 1;
        assert_eq!(failed(&ahead), FailedFrame::Crc);
        let lease = [&[0; 8][..], &[1], &[0; 8], &[2, 0, 0, 0], &[9; 16]].concat();
        let edits = [raw_edit(6, &lease), raw_edit(0, &[])].concat();
        assert_eq!(refused(&raw_frame(1, 0, 2, &edits), 0), RootDecodeError::Unsorted { edit: 0 });
        let edits = [raw_edit(1, &[0; 32]), raw_edit(17, &[]), raw_edit(16, &[])].concat();
        let tag = RootDecodeError::BadTag { edit: 1, tag: 17 };
        assert_eq!(refused(&raw_frame(1, 0, 2, &edits), 0), tag);
        let edits = [raw_edit(1, &[0; 32]), raw_edit(16, &[]).repeat(2)].concat();
        let behind = RootDecodeError::Trailing { extra: 5 };
        assert_eq!(refused(&raw_frame(1, 0, 2, &edits), 0), behind, "ahead of an own's company");
    }

    /// A frame at its own offset: `durable` is the offset.
    fn at_offset(file: &[u8]) -> Vec<u8> {
        raw_frame(1, offset(file.len()), 1, &raw_edit(16, &[]))
    }

    /// A file of `count` whole frames, each begun at its own offset.
    fn chain(count: usize) -> Vec<u8> {
        let mut file = Vec::new();
        (0..count).for_each(|_| file.extend_from_slice(&at_offset(&file)));
        file
    }

    fn scanned(bytes: &[u8]) -> Result<RootScan, RootRefusal> {
        scan(bytes, |_| Ok(()))
    }

    /// Every frame whole, an empty file, and a tail of each failed class:
    /// the file ends at the failed frame, and nothing lies behind it.
    #[test]
    fn a_failed_frame_no_later_frame_states_durable_is_cut() {
        let file = chain(3);
        let end_bytes = offset(file.len());
        let all = RootScan { frames: 3, end_bytes, cut: None, beyond: Vec::new() };
        assert_eq!(scanned(&file), Ok(all));
        assert_eq!(
            scanned(&[]).map(|scan| (scan.frames, scan.end_bytes, scan.cut)),
            Ok((0, 0, None))
        );
        let next = at_offset(&file);
        let mut bad_len = next.clone();
        bad_len[4..8].copy_from_slice(&7_u32.to_le_bytes());
        let mut bad_crc = next.clone();
        bad_crc[9] ^= 1;
        let tails: [(&[u8], FailedFrame); 5] = [
            (&next[..27], FailedFrame::ShortHeader),
            (&[0xAB; 40], FailedFrame::NoMagic),
            (&bad_len, FailedFrame::Len),
            (&next[..next.len() - 1], FailedFrame::LenPastEnd),
            (&bad_crc, FailedFrame::Crc),
        ];
        for (tail, class) in tails {
            let torn = [&file[..], tail].concat();
            let cut = RootScan { frames: 3, end_bytes, cut: Some(class), beyond: Vec::new() };
            assert_eq!(scanned(&torn), Ok(cut), "{class:?}");
        }
    }

    /// A failed frame in the middle. Behind it: a begun frame one byte on,
    /// whole and torn with its head whole; a head with no `durable`; a
    /// head whose `durable` is one off its offset; a whole frame that
    /// states one past the failed one, and one that states no more.
    #[test]
    fn a_failed_frame_a_later_frame_states_durable_is_a_lost_block() {
        let file = chain(2);
        let at = offset(file.len());
        let lost =
            |failed, stated_at, by| Err(RootRefusal::LostBlock { at, failed, stated_at, by });
        let cut =
            |class, beyond| Ok(RootScan { frames: 2, end_bytes: at, cut: Some(class), beyond });
        let (no_magic, short) = (FailedFrame::NoMagic, FailedFrame::ShortHeader);
        let hole = [&file[..], &[0xAB]].concat();
        let begun = at_offset(&hole);
        let one_on = [&hole[..], &begun].concat();
        assert_eq!(scanned(&one_on), lost(no_magic, at + 1, StatedBy::Begun));
        let head = [&hole[..], &begun[..24]].concat();
        assert_eq!(scanned(&head), lost(short, at + 1, StatedBy::Begun), "a torn frame's head");
        assert_eq!(scanned(&[&hole[..], &begun[..23]].concat()), cut(short, Vec::new()));
        let mut off = begun.clone();
        off[DURABLE_AT] ^= 1;
        assert_eq!(scanned(&[&hole[..], &off].concat()), cut(no_magic, Vec::new()), "one off");
        let stating = |durable| raw_frame(1, durable, 1, &raw_edit(16, &[]));
        let two_on = [&hole[..], &[0xAB], &stating(at + 1)].concat();
        assert_eq!(scanned(&two_on), lost(no_magic, at + 2, StatedBy::Whole), "one past the hole");
        let mut spans = [&b"IRF1"[..], &[60, 0, 0, 0], &[0; 20]].concat();
        spans.extend_from_slice(&at_offset(&[&hole[..], &spans].concat()));
        let inside = [&hole[..], &spans, &[0; 11]].concat();
        let begun_at = at + 1 + offset(FRAME_HEADER_BYTES);
        let trusted = "a head's `len` over a begun frame is not trusted";
        assert_eq!(scanned(&inside), lost(no_magic, begun_at, StatedBy::Begun), "{trusted}");
        let below = [&hole[..], &stating(at)].concat();
        assert_eq!(scanned(&below), cut(no_magic, vec![whole(&stating(at), at + 1)]));
    }

    /// Behind a failed frame, a frame whose `crc` holds and whose edits do
    /// not decode: it states the failed one durable as a whole frame does,
    /// and one that states no more is neither a lost block nor kept. So
    /// does a frame whose `durable` is ahead of its own offset.
    #[test]
    fn a_frame_whose_crc_holds_states_what_its_header_says() {
        let file = chain(2);
        let at = offset(file.len());
        let hole = [&file[..], &[0xAB; 2]].concat();
        let empty = |durable| raw_frame(1, durable, 0, &[]);
        let lost = Err(RootRefusal::LostBlock {
            at,
            failed: FailedFrame::NoMagic,
            stated_at: at + 2,
            by: StatedBy::Whole,
        });
        assert_eq!(scanned(&[&hole[..], &empty(at + 1)].concat()), lost);
        let ahead = raw_frame(1, at + 3, 1, &raw_edit(16, &[]));
        assert_eq!(
            refused(&ahead, at + 2),
            RootDecodeError::DurableAhead { at: at + 2, durable: at + 3 }
        );
        assert_eq!(scanned(&[&hole[..], &ahead].concat()), lost);
        let cut =
            RootScan { frames: 2, end_bytes: at, cut: Some(FailedFrame::NoMagic), beyond: vec![] };
        assert_eq!(scanned(&[&hole[..], &empty(at)].concat()), Ok(cut));
    }

    /// The file's first frame failed: 0, 64 and 65 bytes are a torn birth,
    /// cut at 0; 66 bytes, and a snapshot whose magic lost a bit, are a
    /// lost head; with a begun frame behind, a lost block. A whole `own`
    /// and then garbage is cut behind the `own`.
    #[test]
    fn a_failed_first_frame_is_a_torn_birth_or_a_lost_head() {
        let birth = |cut| RootScan { frames: 0, end_bytes: 0, cut, beyond: Vec::new() };
        let (short, no_magic) = (FailedFrame::ShortHeader, FailedFrame::NoMagic);
        let lengths = [
            (0, None),
            (1, Some(short)),
            (FRAME_HEADER_BYTES, Some(no_magic)),
            (OWN_FRAME_BYTES - 1, Some(no_magic)),
            (OWN_FRAME_BYTES, Some(no_magic)),
        ];
        for (length, cut) in lengths {
            assert_eq!(scanned(&vec![0xAB; length]), Ok(birth(cut)), "{length} bytes");
        }
        let head = |failed, length_bytes| Err(RootRefusal::HeadLost { failed, length_bytes });
        assert_eq!(scanned(&[0xAB; OWN_FRAME_BYTES + 1]), head(FailedFrame::NoMagic, 66));
        let own = raw_frame(1, 0, 1, &raw_edit(1, &[0; 32]));
        assert_eq!(own.len(), OWN_FRAME_BYTES);
        let torn = scanned(&own[..OWN_FRAME_BYTES - 1]).expect("a torn birth");
        assert_eq!((torn.end_bytes, torn.cut), (0, Some(FailedFrame::LenPastEnd)));
        let rotted = [&b"IRS0"[..], &[0; 96]].concat();
        assert_eq!(scanned(&rotted), head(FailedFrame::NoMagic, 100));
        let behind = [&rotted[..], &at_offset(&rotted)].concat();
        let lost = RootRefusal::LostBlock {
            at: 0,
            failed: FailedFrame::NoMagic,
            stated_at: 100,
            by: StatedBy::Begun,
        };
        assert_eq!(scanned(&behind), Err(lost));
        let garbage = scanned(&[&own[..], &[0xAB; 80]].concat()).expect("a cut behind the own");
        assert_eq!((garbage.frames, garbage.end_bytes), (1, 65));
    }

    /// The fold's refusal and a frame's own end the read at that frame; a
    /// snapshot's magic at the file's head is not read, and where a later
    /// frame begins it is a failed frame.
    #[test]
    fn a_refusal_ends_the_read_and_cuts_nothing() {
        let file = chain(2);
        let at = offset(at_offset(&[]).len());
        let error = RootDecodeError::UnfoldedKind { tag: 16 };
        let second = |frame: &Frame| if frame.at == 0 { Ok(()) } else { Err(error) };
        assert_eq!(scan(&file, second), Err(RootRefusal::Decode { at, error }));
        let empty = [&file[..33], &raw_frame(1, 0, 0, &[])].concat();
        let error = RootDecodeError::EmptyFrame;
        assert_eq!(scanned(&empty), Err(RootRefusal::Decode { at, error }));
        assert_eq!(scanned(b"IRS1 and its parts"), Err(RootRefusal::SnapshotUnread));
        let later = [&file[..], b"IRS1 where a later frame begins"].concat();
        let cut = scanned(&later).expect("a cut");
        assert_eq!((cut.frames, cut.cut), (2, Some(FailedFrame::NoMagic)));
    }

    /// Places behind a failed frame that read as a frame's and are none:
    /// at the bound the file is cut, and one past it the read is refused.
    #[test]
    fn the_places_read_behind_a_failed_frame_are_bounded() {
        let file = chain(1);
        let at = offset(file.len());
        let mut head = raw_frame(1, 0, 1, &raw_edit(16, &[]));
        head[8] ^= 1;
        let behind = |count: u32| [&file[..], &[0xAB], &head.repeat(width(count))].concat();
        let cut = scanned(&behind(ROOT_JUDGE_BEHIND_READS_MAX)).expect("at the bound");
        assert_eq!((cut.frames, cut.end_bytes, cut.beyond.len()), (1, at, 0));
        // A begun frame past the bound's reads is met: its head is no read.
        let full = behind(ROOT_JUDGE_BEHIND_READS_MAX);
        let stated_at = offset(full.len());
        let failed = FailedFrame::NoMagic;
        let lost = RootRefusal::LostBlock { at, failed, stated_at, by: StatedBy::Begun };
        assert_eq!(scanned(&[&full[..], &at_offset(&full)].concat()), Err(lost));
        let past = scanned(&behind(ROOT_JUDGE_BEHIND_READS_MAX + 1));
        assert_eq!(past, Err(RootRefusal::BehindPastBound { at }));
    }

    /// Eight bytes that count up from `tens`: a field no other shares.
    fn field(tens: u8) -> [u8; 8] {
        [1, 2, 3, 4, 5, 6, 7, 8].map(|unit| tens + unit)
    }

    /// Each kind's body written from the format's table, a field at a
    /// time, every field its own bytes: the reader gives each field the
    /// value its bytes hold, the low byte first, at the table's place.
    #[test]
    fn each_kinds_fields_are_read_at_the_tables_places() {
        let (a, b, c) = (0x1817_1615_1413_1211, 0x2827_2625_2423_2221, 0x3837_3635_3433_3231_u64);
        let (d, e) = (0x4847_4645_4443_4241_u64, 0x5857_5655_5453_5251_u64);
        let (p, q) = (0x7473_7271_u32, 0x8483_8281_u32);
        let (fa, fb, fc, fd, fe) =
            (field(0x10), field(0x20), field(0x30), field(0x40), field(0x50));
        let (fp, fq) = ([0x71, 0x72, 0x73, 0x74], [0x81, 0x82, 0x83, 0x84]);
        let nonce = [0xA0, 0xA1, 0xA2, 0xA3, 0xA4, 0xA5, 0xA6, 0xA7, 8, 9, 10, 11, 12, 13, 14, 15];
        let object = |kind, name| Object { kind, name };
        let two = [2, 0, 0, 0];
        let one_item = [1, 0, 0, 0];
        let rows: Vec<(u8, Vec<u8>, Edit)> = vec![
            // own: epoch u32 · nonce 16 B · format u32 · key_hash u64
            (
                1,
                [&fp[..], &nonce, &fq, &fa].concat(),
                Edit::Own { epoch: p, nonce, format: q, key_hash: a },
            ),
            // counted: epoch u32 · end u64
            (2, [&fp[..], &fa].concat(), Edit::Counted { epoch: p, end: a }),
            // create: section u64 · start u64 · namespace u32 · partition u32
            (
                3,
                [&fa[..], &fb, &fp, &fq].concat(),
                Edit::Create { section: a, start: b, namespace: p, partition: q },
            ),
            // ckpt: section u64 · start u64 · floor u64 · adds · drops; an
            // item is kind u8 · name u64
            (
                4,
                [&fa[..], &fb, &fc, &two, &[1], &fd, &[3], &fe, &one_item, &[2], &fa].concat(),
                Edit::Ckpt {
                    section: a,
                    start: b,
                    floor: c,
                    adds: vec![object(ObjectKind::Image, d), object(ObjectKind::TierFile, e)],
                    drops: vec![object(ObjectKind::Delta, a)],
                },
            ),
            // fork: from u64 · to u64 · cut u64 · namespace u32 · partition u32
            (
                5,
                [&fa[..], &fb, &fc, &fp, &fq].concat(),
                Edit::Fork { from: a, to: b, cut: c, namespace: p, partition: q },
            ),
            // lease: id u64 · class u8 · cut u64 · sections
            (
                6,
                [&fa[..], &[2], &fb, &two, &fd, &fe].concat(),
                Edit::Lease { id: a, class: LeaseClass::Copier, cut: b, sections: vec![d, e] },
            ),
            // release, expire: id u64
            (7, fa.to_vec(), Edit::Release { id: a }),
            (8, fb.to_vec(), Edit::Expire { id: b }),
            // drop: section u64 · end u64 · drops
            (
                9,
                [&fa[..], &fb, &one_item, &[4], &fc].concat(),
                Edit::Drop { section: a, end: b, drops: vec![object(ObjectKind::Extent, c)] },
            ),
            // hold: id u64 · from u64; unhold: id u64
            (10, [fa, fb].concat(), Edit::Hold { id: a, from: b }),
            (11, fc.to_vec(), Edit::Unhold { id: c }),
            // reserve: epoch u32 · upto u64 · at u64 · low u64
            (
                12,
                [&fp[..], &fa, &fb, &fc].concat(),
                Edit::Reserve { epoch: p, upto: a, at: b, low: c },
            ),
            // swept: epoch u32; segment: upto u64; yield: epoch u32; retire: none
            (13, fp.to_vec(), Edit::Swept { epoch: p }),
            (14, fd.to_vec(), Edit::Segment { upto: d }),
            (15, fq.to_vec(), Edit::Yield { epoch: q }),
            (16, Vec::new(), Edit::Retire),
        ];
        let lengths = [32, 12, 24, 59, 32, 37, 8, 8, 29, 16, 8, 28, 4, 8, 4, 0];
        assert_eq!(rows.iter().map(|row| row.1.len()).collect::<Vec<_>>(), lengths);
        for ((tag, body, edit), wanted) in rows.into_iter().zip(1_u8..) {
            assert_eq!((tag, edit.tag()), (wanted, wanted), "the table's order");
            assert_eq!(whole(&one(tag, &body), 0).edits, [edit], "tag {tag}");
        }
    }

    /// A frame's header written by hand, a field at a time: the reader
    /// gives each field the value its bytes hold, and the frame's length
    /// is `len` and the twelve bytes it does not count.
    #[test]
    fn a_frames_header_is_read_at_the_tables_places() {
        let counted = [&[0x71, 0x72, 0x73, 0x74][..], &[0x40, 0, 0, 0, 0, 0, 0, 0], &[2, 0, 0, 0]];
        let edits = [raw_edit(16, &[]), raw_edit(15, &[9, 0, 0, 0])].concat();
        let counted = [&counted.concat()[..], &edits].concat();
        assert_eq!(counted.len(), 30);
        let crc = crc32c(&counted);
        let frame = [&b"IRF1"[..], &[30, 0, 0, 0], &crc.to_le_bytes(), &counted].concat();
        let wanted = Frame {
            at: 0x41,
            epoch: 0x7473_7271,
            durable: 0x40,
            edits: vec![Edit::Retire, Edit::Yield { epoch: 9 }],
            length_bytes: 42,
            crc,
        };
        assert_eq!(read_frame(&frame, 0x41), FrameRead::Whole(wanted));
        assert_eq!(whole(&frame, 0x41).end_bytes(), 0x41 + 42);
    }
}
