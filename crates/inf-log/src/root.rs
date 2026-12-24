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
pub use fold::{CellImage, CountedRow, RootFold, RootOwner, RootSection, TwoImages};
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

/// An object a `ckpt` adds, made behind the receipt of what it names: an
/// image whose name its directory's barrier covers and whose end the tail is
/// durable through, a tier file sealed and named (ADR-0225 D5, ADR-0226 D1).
/// This crate names neither receipt, so the constructor is a lint's
/// (`clippy.toml`): each site that calls it is a function of a receipt.
#[derive(Copy, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Debug)]
pub struct RootAdd(ObjectRef);

impl RootAdd {
    /// The add of the object `name` of `kind`.
    #[must_use]
    pub const fn new(kind: ObjectKind, name: ObjectName) -> RootAdd {
        RootAdd(ObjectRef { kind, name })
    }

    /// The object, as a `ckpt`'s list holds it.
    #[must_use]
    pub const fn object(self) -> ObjectRef {
        self.0
    }
}

/// An epoch's names are spent: its owner mints no object more. A restart
/// mints under a new epoch.
#[derive(Copy, Clone, PartialEq, Eq, Debug)]
pub struct NamesExhausted {
    pub epoch: RootEpoch,
}

/// A group's one counter of object names, under its owner's epoch: an
/// image, a tier file and a checkpoint attempt each take the next name
/// (ADR-0225 D2). It is 0 at each open and reads no name, named or dropped,
/// so no cursor has an origin there. [`mint`](Self::mint) is its only
/// writer: a name given is spent, and none is given twice.
///
/// Width: 2³² names an epoch. Past the last, `mint` refuses, typed, and its
/// caller makes no object.
#[derive(Debug)]
pub struct NameCounter {
    epoch: RootEpoch,
    /// The next name's counter; `None` once the last is given.
    next: Option<u32>,
}

impl NameCounter {
    /// The counter of the life `owner` began, with no name given.
    #[must_use]
    pub fn under(owner: &RootOwner) -> NameCounter {
        NameCounter { epoch: owner.epoch, next: Some(0) }
    }

    /// The next name: above every name this counter gave, and above every
    /// name of an earlier epoch.
    ///
    /// # Errors
    /// [`NamesExhausted`] once the epoch's 2³² names are given.
    pub fn mint(&mut self) -> Result<ObjectName, NamesExhausted> {
        let counter = self.next.ok_or(NamesExhausted { epoch: self.epoch })?;
        self.next = counter.checked_add(1);
        Ok(ObjectName::new(self.epoch, counter))
    }
}

#[cfg(test)]
mod tests {
    use inf_foundation::KeyHashId;

    use super::*;

    fn owner(epoch: u32) -> RootOwner {
        RootOwner {
            epoch: RootEpoch(epoch),
            nonce: [3; 16],
            format: ROOT_FORMAT_EPOCH,
            key_hash: KeyHashId::from_u64(1),
        }
    }

    /// Each name is above the one before it, a life's first is above every
    /// name of the life before, and the name behind an epoch's last is a
    /// refusal that stands.
    #[test]
    fn a_name_is_given_once_and_none_behind_the_last() {
        let mut names = NameCounter::under(&owner(7));
        let first = names.mint().unwrap();
        assert_eq!(first, ObjectName::new(RootEpoch(7), 0));
        assert!(names.mint().unwrap() > first, "A NAME WAS GIVEN TWICE");
        let mut before = NameCounter { epoch: RootEpoch(6), next: Some(u32::MAX) };
        let last = before.mint().unwrap();
        assert_eq!(last, ObjectName::new(RootEpoch(6), u32::MAX));
        assert!(last < first, "a life's first name is above the life before's last");
        for _ in 0..2 {
            assert_eq!(before.mint(), Err(NamesExhausted { epoch: RootEpoch(6) }));
        }
    }
}
