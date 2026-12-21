//! The root: a log group's append-only log of edits, `shard-k/ROOT`
//! (ADR-0225 D2). This module is its codec and its fold, and nothing here
//! opens a file: a caller hands [`read_frame`] the bytes at a frame's place
//! and [`RootFold::apply`] each whole frame in order.
//!
//! A frame, every integer fixed-width little-endian:
//!
//! | Offset | Field | Bytes | Value |
//! |---|---|---|---|
//! | 0 | magic | 4 | `IRF1` |
//! | 4 | `len` | 4 | the bytes after `crc`: 16 and the edits |
//! | 8 | `crc` | 4 | CRC32C over those `len` bytes |
//! | 12 | `epoch` | 4 | the sender's; for `own`, the epoch it states |
//! | 16 | `durable` | 8 | the frame's own offset in the file |
//! | 24 | `count` | 4 | the edits, 1 to [`ROOT_FRAME_EDITS_MAX`] |
//! | 28 | the edits | 5 + `body_len` each | `tag u8 · body_len u32 · body` |
//!
//! A body holds its scalars first, then its lists, and a list's items
//! ascend strictly, so a batch has one encoding and a frame decodes to the
//! batch that made it. The sixteen kinds are [`RootEdit`]'s variants; the
//! tag set is closed, and a later story adds a kind's sender and its fold,
//! never a format.
//!
//! One `const` owns each bound and the encoder and the reader both import
//! it ([`crate::limits`]): a [`RootBatch`] is built only by a constructor
//! that sums its bytes, so the encoder cannot write a frame the reader
//! fails or refuses.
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

mod edit;
mod fold;
mod open;
mod read;
mod write;

pub use edit::{ListRefused, ObjectList, RootEdit, SectionList};
pub(crate) use edit::{OBJECT_ITEM_BYTES, body_fixed_bytes};
pub use fold::{CountedRow, RootFold, RootOwner, RootSection};
pub use open::{
    OpenRefused, RootFileRead, RootKeptFrame, RootOpenRead, RootReadStep, RootWants, RootWindow,
    Stated,
};
pub use read::{
    BoundRow, FailedFrame, FrameRead, OutOfPlace, RootDecodeError, RootEdits, RootFrame, read_frame,
};
pub use write::{
    PastFrame, RootBatch, RootBufferRefused, RootBuild, RootContent, RootCursor, RootFrameBuffer,
    RootFrameBuilder, RootFrameLease, RootFrameWhole, RootUnbuilt,
};

use crate::limits::ROOT_FRAME_BYTES_MAX;

/// A frame's first four bytes.
pub const ROOT_FRAME_MAGIC: [u8; 4] = *b"IRF1";

/// A frame's header: magic, `len`, `crc`, `epoch`, `durable`, `count`.
pub const ROOT_FRAME_HEADER_BYTES: u32 = 28;

/// The header bytes `len` does not count: magic, `len` and `crc`.
pub const ROOT_FRAME_UNCOUNTED_BYTES: u32 = 12;

/// The least `len`: the header's rest, `epoch`, `durable` and `count`.
pub const ROOT_FRAME_LEN_MIN: u32 = ROOT_FRAME_HEADER_BYTES - ROOT_FRAME_UNCOUNTED_BYTES;

/// The greatest `len`: a frame of the byte row, less the bytes `len` does
/// not count. The reader's test; the encoder is held below it by the byte
/// row its batches are summed against.
pub const ROOT_FRAME_LEN_MAX: u32 = ROOT_FRAME_BYTES_MAX - ROOT_FRAME_UNCOUNTED_BYTES;

/// An edit's header: `tag u8 · body_len u32`.
pub const ROOT_EDIT_HEADER_BYTES: u32 = 5;

/// The format epoch an `own` states, the next after the MANIFEST's 3. A
/// root whose `own` states another is refused, typed, naming the epoch
/// found.
pub const ROOT_FORMAT_EPOCH: u32 = 4;

/// The root's epoch: the one `own` states and a frame's header repeats.
/// It has no conversion to or from a tail frame's epoch, so no rule reads
/// the two together. Width: a `u32`; an opener at the last epoch refuses to
/// start, which is the open's row.
#[derive(Copy, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Debug)]
pub struct RootEpoch(pub u32);

/// A section's id: opaque, minted once above the mark the fold keeps, so a
/// namespace created again after its `drop` is a new section. Width: a
/// `u64`, never reused; its last value is unreachable at one edit a mint.
#[derive(Copy, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Debug)]
pub struct SectionId(pub u64);

/// An object's name: (epoch, counter) in 64 bits, the epoch high, so names
/// ascend across lives. One type holds a name at every site.
#[derive(Copy, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Debug)]
pub struct ObjectName(u64);

impl ObjectName {
    /// The name `counter` under `epoch`.
    #[must_use]
    pub fn new(epoch: RootEpoch, counter: u32) -> ObjectName {
        ObjectName((u64::from(epoch.0) << 32) | u64::from(counter))
    }

    /// The name an edit's eight bytes state.
    #[must_use]
    pub const fn from_u64(raw: u64) -> ObjectName {
        ObjectName(raw)
    }

    /// The eight bytes an edit states for this name.
    #[must_use]
    pub const fn to_u64(self) -> u64 {
        self.0
    }
}

/// An object's kind, by its code point. 0 and every other value is a decode
/// error (`BadKind`).
#[derive(Copy, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Debug)]
#[repr(u8)]
pub enum ObjectKind {
    Image = 1,
    Delta = 2,
    TierFile = 3,
    Extent = 4,
}

impl ObjectKind {
    /// The kind a code point names.
    #[must_use]
    pub const fn from_code(code: u8) -> Option<ObjectKind> {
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
    pub const fn code(self) -> u8 {
        self as u8
    }
}

/// A lease's class, by its code point. 0 and every other value is a decode
/// error (`BadClass`).
#[derive(Copy, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Debug)]
#[repr(u8)]
pub enum LeaseClass {
    Reader = 1,
    Copier = 2,
    Fork = 3,
}

impl LeaseClass {
    /// The class a code point names.
    #[must_use]
    pub const fn from_code(code: u8) -> Option<LeaseClass> {
        match code {
            1 => Some(LeaseClass::Reader),
            2 => Some(LeaseClass::Copier),
            3 => Some(LeaseClass::Fork),
            _ => None,
        }
    }

    /// The class's code point.
    #[must_use]
    pub const fn code(self) -> u8 {
        self as u8
    }
}

/// An object as an add or a drop names it: `kind u8 · name u64`. Ordered by
/// kind, then name, which is a list's order.
#[derive(Copy, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Debug)]
pub struct ObjectRef {
    pub kind: ObjectKind,
    pub name: ObjectName,
}
