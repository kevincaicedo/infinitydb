//! An edit's bytes: `tag u8 · body_len u32 · body`, the body's scalars in
//! the table's order, then its lists. One table ([`RootEdit::tag`],
//! `body_fixed_bytes`) owns each kind's tag and fixed part; the encoder and
//! the reader both read it.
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

use inf_foundation::KeyHashId;

use super::{LeaseClass, ObjectKind, ObjectName, ObjectRef, RootEpoch, SectionId};
use crate::limits::ROOT_LIST_ITEMS_MAX;
use crate::lsn::Lsn;
use crate::record::NsId;

/// An object item's bytes in a list: `kind u8 · name u64`.
pub(crate) const OBJECT_ITEM_BYTES: u32 = 9;
/// A section item's bytes in a list: `section u64`.
pub(super) const SECTION_ITEM_BYTES: u32 = 8;
/// A list's count: a `u32` ahead of its items.
const LIST_COUNT_BYTES: u32 = 4;

/// Why a list is no list of an edit.
#[derive(Copy, Clone, PartialEq, Eq, Debug)]
pub enum ListRefused {
    /// The item at `index` is not below the one behind it.
    Unsorted { index: usize },
    /// More items than `ROOT_LIST_ITEMS_MAX`.
    PastBound { count: usize },
}

/// Where a list's items are: a sender's slice, or a frame's bytes read in
/// place. Both were checked by the type's constructors.
#[derive(Copy, Clone, Debug)]
enum Items<'a, T> {
    Slice(&'a [T]),
    Bytes(&'a [u8]),
}

/// The objects an edit adds or drops: at most `ROOT_LIST_ITEMS_MAX`,
/// ascending strictly by kind, then name. Its only constructors are that
/// check, so an edit holds no list the reader refuses.
#[derive(Copy, Clone, Debug)]
pub struct ObjectList<'a>(Items<'a, ObjectRef>);

/// The sections a `lease` pins: at most `ROOT_LIST_ITEMS_MAX`, ascending
/// strictly.
#[derive(Copy, Clone, Debug)]
pub struct SectionList<'a>(Items<'a, SectionId>);

fn checked<T: Ord>(items: &[T]) -> Result<(), ListRefused> {
    if items.len() > ROOT_LIST_ITEMS_MAX as usize {
        return Err(ListRefused::PastBound { count: items.len() });
    }
    match items.iter().zip(items.iter().skip(1)).position(|(before, item)| before >= item) {
        Some(index) => Err(ListRefused::Unsorted { index }),
        None => Ok(()),
    }
}

fn object_at(bytes: &[u8], index: usize) -> Option<ObjectRef> {
    let begin = index.checked_mul(OBJECT_ITEM_BYTES as usize)?;
    let item = bytes.get(begin..begin.checked_add(OBJECT_ITEM_BYTES as usize)?)?;
    let (kind, name) = item.split_first()?;
    let kind = ObjectKind::from_code(*kind)?;
    Some(ObjectRef { kind, name: ObjectName::from_u64(u64::from_le_bytes(name.try_into().ok()?)) })
}

fn section_at(bytes: &[u8], index: usize) -> Option<SectionId> {
    let begin = index.checked_mul(SECTION_ITEM_BYTES as usize)?;
    let item = bytes.get(begin..begin.checked_add(SECTION_ITEM_BYTES as usize)?)?;
    Some(SectionId(u64::from_le_bytes(item.try_into().ok()?)))
}

impl<'a> ObjectList<'a> {
    /// The list with no item.
    pub const EMPTY: ObjectList<'static> = ObjectList(Items::Slice(&[]));

    /// A sender's list.
    ///
    /// # Errors
    /// [`ListRefused`] where `items` pass the list row or do not ascend
    /// strictly.
    pub fn new(items: &'a [ObjectRef]) -> Result<ObjectList<'a>, ListRefused> {
        checked(items)?;
        Ok(ObjectList(Items::Slice(items)))
    }

    /// A frame's list, read in place. `bytes` are whole items whose kinds
    /// and order the reader has checked.
    pub(super) fn from_checked_bytes(bytes: &'a [u8]) -> ObjectList<'a> {
        ObjectList(Items::Bytes(bytes))
    }

    /// The count of items.
    #[must_use]
    pub fn len(&self) -> usize {
        match self.0 {
            Items::Slice(items) => items.len(),
            Items::Bytes(bytes) => bytes.chunks_exact(OBJECT_ITEM_BYTES as usize).len(),
        }
    }

    /// Whether the list has no item.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// The item at `index`, `None` at the count and past it.
    fn get(&self, index: usize) -> Option<ObjectRef> {
        match self.0 {
            Items::Slice(items) => items.get(index).copied(),
            Items::Bytes(bytes) => object_at(bytes, index),
        }
    }

    /// The items, ascending.
    pub fn iter(&self) -> impl Iterator<Item = ObjectRef> + 'a {
        let list = *self;
        (0..list.len()).map_while(move |index| list.get(index))
    }
}

impl<'a> SectionList<'a> {
    /// The list with no item.
    pub const EMPTY: SectionList<'static> = SectionList(Items::Slice(&[]));

    /// A sender's list.
    ///
    /// # Errors
    /// [`ListRefused`] where `items` pass the list row or do not ascend
    /// strictly.
    pub fn new(items: &'a [SectionId]) -> Result<SectionList<'a>, ListRefused> {
        checked(items)?;
        Ok(SectionList(Items::Slice(items)))
    }

    /// A frame's list, read in place; the reader has checked its order.
    pub(super) fn from_checked_bytes(bytes: &'a [u8]) -> SectionList<'a> {
        SectionList(Items::Bytes(bytes))
    }

    /// The count of items.
    #[must_use]
    pub fn len(&self) -> usize {
        match self.0 {
            Items::Slice(items) => items.len(),
            Items::Bytes(bytes) => bytes.chunks_exact(SECTION_ITEM_BYTES as usize).len(),
        }
    }

    /// Whether the list has no item.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// The item at `index`, `None` at the count and past it.
    fn get(&self, index: usize) -> Option<SectionId> {
        match self.0 {
            Items::Slice(items) => items.get(index).copied(),
            Items::Bytes(bytes) => section_at(bytes, index),
        }
    }

    /// The items, ascending.
    pub fn iter(&self) -> impl Iterator<Item = SectionId> + 'a {
        let list = *self;
        (0..list.len()).map_while(move |index| list.get(index))
    }
}

impl PartialEq for ObjectList<'_> {
    fn eq(&self, other: &Self) -> bool {
        self.len() == other.len() && self.iter().eq(other.iter())
    }
}

impl Eq for ObjectList<'_> {}

impl PartialEq for SectionList<'_> {
    fn eq(&self, other: &Self) -> bool {
        self.len() == other.len() && self.iter().eq(other.iter())
    }
}

impl Eq for SectionList<'_> {}

/// One edit of the root: a fact of the group itself. The set is closed at
/// sixteen kinds, each encoded and decoded; which of them a build folds is
/// the fold's.
///
/// `section`, `from` and `to` are section ids; `start`, `end`, `cut`, a
/// hold's `from`, `at` and a `segment`'s `upto` are tail positions; a
/// `reserve`'s `upto` and `low` are names.
#[derive(Copy, Clone, PartialEq, Eq, Debug)]
pub enum RootEdit<'a> {
    /// Tag 1: the epoch and whose it is. A frame alone.
    Own { epoch: RootEpoch, nonce: [u8; 16], format: u32, key_hash: KeyHashId },
    /// Tag 2: every epoch at or below `epoch` ended at or before `end`.
    Counted { epoch: RootEpoch, end: Lsn },
    /// Tag 3: the group takes a section of (`namespace`, `partition`),
    /// which takes writes from `start`.
    Create { section: SectionId, start: Lsn, namespace: NsId, partition: u32 },
    /// Tag 4: a section's objects, its start and its clock floor.
    Ckpt {
        section: SectionId,
        start: Lsn,
        floor_unix_ms: u64,
        adds: ObjectList<'a>,
        drops: ObjectList<'a>,
    },
    /// Tag 5: `to` takes what `from` has at this place, cut at `cut`.
    Fork { from: SectionId, to: SectionId, cut: Lsn, namespace: NsId, partition: u32 },
    /// Tag 6: a pin a section, cut at `cut`.
    Lease { id: u64, class: LeaseClass, cut: Lsn, sections: SectionList<'a> },
    /// Tag 7: a lease ends by its holder.
    Release { id: u64 },
    /// Tag 8: a lease ends by the writer.
    Expire { id: u64 },
    /// Tag 9: a section ends; `drops` are its sealed objects no edit named.
    Drop { section: SectionId, end: Lsn, drops: ObjectList<'a> },
    /// Tag 10: the tail is kept from `from` on.
    Hold { id: u64, from: Lsn },
    /// Tag 11: a hold ends.
    Unhold { id: u64 },
    /// Tag 12: names below `upto` are reserved; a mark at `at`, `low`.
    Reserve { epoch: RootEpoch, upto: ObjectName, at: Lsn, low: ObjectName },
    /// Tag 13: a closed epoch's reservations end.
    Swept { epoch: RootEpoch },
    /// Tag 14: the tail's segments are named below `upto`.
    Segment { upto: Lsn },
    /// Tag 15: the owner leaves.
    Yield { epoch: RootEpoch },
    /// Tag 16: the root's last edit.
    Retire,
}

/// A body's fixed part by tag: its length with every list empty. `None` for
/// a tag outside the closed set.
pub(crate) const fn body_fixed_bytes(tag: u8) -> Option<u32> {
    Some(match tag {
        1 | 5 => 32,
        2 => 12,
        3 => 24,
        4 => 24 + 2 * LIST_COUNT_BYTES,
        6 => 17 + LIST_COUNT_BYTES,
        7 | 8 | 11 | 14 => 8,
        9 => 16 + LIST_COUNT_BYTES,
        10 => 16,
        12 => 28,
        13 | 15 => 4,
        16 => 0,
        _ => return None,
    })
}

impl RootEdit<'_> {
    /// The edit's tag.
    #[must_use]
    pub const fn tag(&self) -> u8 {
        match self {
            RootEdit::Own { .. } => 1,
            RootEdit::Counted { .. } => 2,
            RootEdit::Create { .. } => 3,
            RootEdit::Ckpt { .. } => 4,
            RootEdit::Fork { .. } => 5,
            RootEdit::Lease { .. } => 6,
            RootEdit::Release { .. } => 7,
            RootEdit::Expire { .. } => 8,
            RootEdit::Drop { .. } => 9,
            RootEdit::Hold { .. } => 10,
            RootEdit::Unhold { .. } => 11,
            RootEdit::Reserve { .. } => 12,
            RootEdit::Swept { .. } => 13,
            RootEdit::Segment { .. } => 14,
            RootEdit::Yield { .. } => 15,
            RootEdit::Retire => 16,
        }
    }

    /// The bytes of the edit's lists' items.
    fn items_bytes(&self) -> Option<u64> {
        let (objects, sections) = match self {
            RootEdit::Ckpt { adds, drops, .. } => (adds.len().checked_add(drops.len())?, 0),
            RootEdit::Drop { drops, .. } => (drops.len(), 0),
            RootEdit::Lease { sections, .. } => (0, sections.len()),
            RootEdit::Own { .. }
            | RootEdit::Counted { .. }
            | RootEdit::Create { .. }
            | RootEdit::Fork { .. }
            | RootEdit::Release { .. }
            | RootEdit::Expire { .. }
            | RootEdit::Hold { .. }
            | RootEdit::Unhold { .. }
            | RootEdit::Reserve { .. }
            | RootEdit::Swept { .. }
            | RootEdit::Segment { .. }
            | RootEdit::Yield { .. }
            | RootEdit::Retire => (0, 0),
        };
        let objects = u64::try_from(objects).ok()?.checked_mul(u64::from(OBJECT_ITEM_BYTES))?;
        let sections = u64::try_from(sections).ok()?.checked_mul(u64::from(SECTION_ITEM_BYTES))?;
        objects.checked_add(sections)
    }

    /// The body's length, the `body_len` the edit states. `None` only past
    /// a `u32`, which no list of the type reaches.
    pub(super) fn body_bytes(&self) -> Option<u32> {
        let fixed = u64::from(body_fixed_bytes(self.tag())?);
        u32::try_from(fixed.checked_add(self.items_bytes()?)?).ok()
    }

    /// The edit's encoded length: its header and its body.
    pub(super) fn encoded_bytes(&self) -> Option<u64> {
        u64::from(self.body_bytes()?).checked_add(u64::from(super::ROOT_EDIT_HEADER_BYTES))
    }

    /// The edit's head in bytes: its header and its scalars, which is the
    /// table's fixed part less a count a list.
    fn head_bytes(&self) -> Option<u32> {
        let counts = self
            .lists()
            .iter()
            .flatten()
            .try_fold(0u32, |counts, _| counts.checked_add(LIST_COUNT_BYTES))?;
        let fixed = body_fixed_bytes(self.tag())?.checked_sub(counts)?;
        fixed.checked_add(super::ROOT_EDIT_HEADER_BYTES)
    }

    /// Writes the edit's head: its tag, its `body_len` and its scalars.
    fn encode_head(&self, out: &mut Sink<'_>) {
        out.put(&[self.tag()]);
        // A sender's list is bounded by its type, so the length fits; a
        // body past a `u32` would be written as none and fail the sink.
        match self.body_bytes() {
            Some(body) => out.put(&body.to_le_bytes()),
            None => out.fail(),
        }
        self.encode_scalars(out);
    }

    /// The edit's units: one its head, then one a list's count and one a
    /// list's item, in body order. A build writes a unit whole or not at
    /// all, and resumes an edit at the unit it reached.
    pub(super) fn units(&self) -> Option<u32> {
        self.lists().iter().flatten().try_fold(1u32, |units, list| {
            units.checked_add(1)?.checked_add(u32::try_from(list.len()).ok()?)
        })
    }

    /// The list items among the edit's first `unit` units.
    pub(super) fn items_in(&self, unit: u32) -> u32 {
        let mut counted = 1u32;
        let items = self.lists().iter().flatten().try_fold(0u32, |items, list| {
            let first = counted.checked_add(1)?;
            let end = first.checked_add(u32::try_from(list.len()).ok()?)?;
            counted = end;
            // A unit ahead of the list's first item holds none of its items.
            match unit.min(end).checked_sub(first) {
                Some(inside) => items.checked_add(inside),
                None => Some(items),
            }
        });
        items.unwrap_or(u32::MAX)
    }

    /// What fixes the edit's length and its units. `None` for a count past
    /// a `u32`, which no list of the type reaches.
    pub(super) fn shape(&self) -> Option<EditShape> {
        let mut lists = [0u32; 2];
        for (count, list) in lists.iter_mut().zip(self.lists().iter().flatten()) {
            *count = u32::try_from(list.len()).ok()?;
        }
        Some(EditShape { tag: self.tag(), lists })
    }

    /// Writes the edit's units from `unit` on, each whole, while
    /// `room_bytes` holds the next one, and takes each from the room.
    /// Answers the unit reached: `units()` once the edit is whole.
    pub(super) fn encode_from(&self, unit: u32, room_bytes: &mut u32, out: &mut Sink<'_>) -> u32 {
        // A count past a `u32` is no list of the type: the sink fails.
        self.units_from(unit, room_bytes, out).unwrap_or_else(|| {
            out.fail();
            unit
        })
    }

    fn units_from(&self, from: u32, room_bytes: &mut u32, out: &mut Sink<'_>) -> Option<u32> {
        let mut unit = from;
        if unit == 0 {
            if !spend(room_bytes, self.head_bytes()?) {
                return Some(unit);
            }
            self.encode_head(out);
            unit = 1;
        }
        // The unit of a list's count; its items are the units behind it.
        let mut counted = 1u32;
        for list in self.lists().into_iter().flatten() {
            let count = u32::try_from(list.len()).ok()?;
            let first = counted.checked_add(1)?;
            let end = first.checked_add(count)?;
            if unit == counted {
                if !spend(room_bytes, LIST_COUNT_BYTES) {
                    return Some(unit);
                }
                out.put(&count.to_le_bytes());
                unit = first;
            }
            while unit < end {
                if !spend(room_bytes, list.item_bytes()) {
                    return Some(unit);
                }
                list.put(usize::try_from(unit.checked_sub(first)?).ok()?, out);
                unit = unit.checked_add(1)?;
            }
            counted = end;
        }
        Some(unit)
    }

    /// The body's scalars, in the table's order: its lists follow them.
    fn encode_scalars(&self, out: &mut Sink<'_>) {
        match *self {
            RootEdit::Own { epoch, nonce, format, key_hash } => {
                out.put(&epoch.0.to_le_bytes());
                out.put(&nonce);
                out.put(&format.to_le_bytes());
                out.put(&key_hash.to_u64().to_le_bytes());
            }
            RootEdit::Counted { epoch, end } => {
                out.put(&epoch.0.to_le_bytes());
                out.put(&end.to_u64().to_le_bytes());
            }
            RootEdit::Create { section, start, namespace, partition } => {
                out.put(&section.0.to_le_bytes());
                out.put(&start.to_u64().to_le_bytes());
                out.put(&namespace.0.to_le_bytes());
                out.put(&partition.to_le_bytes());
            }
            RootEdit::Ckpt { section, start, floor_unix_ms, adds: _, drops: _ } => {
                out.put(&section.0.to_le_bytes());
                out.put(&start.to_u64().to_le_bytes());
                out.put(&floor_unix_ms.to_le_bytes());
            }
            RootEdit::Fork { from, to, cut, namespace, partition } => {
                out.put(&from.0.to_le_bytes());
                out.put(&to.0.to_le_bytes());
                out.put(&cut.to_u64().to_le_bytes());
                out.put(&namespace.0.to_le_bytes());
                out.put(&partition.to_le_bytes());
            }
            RootEdit::Lease { id, class, cut, sections: _ } => {
                out.put(&id.to_le_bytes());
                out.put(&[class.code()]);
                out.put(&cut.to_u64().to_le_bytes());
            }
            RootEdit::Drop { section, end, drops: _ } => {
                out.put(&section.0.to_le_bytes());
                out.put(&end.to_u64().to_le_bytes());
            }
            RootEdit::Hold { id, from } => {
                out.put(&id.to_le_bytes());
                out.put(&from.to_u64().to_le_bytes());
            }
            RootEdit::Reserve { epoch, upto, at, low } => {
                out.put(&epoch.0.to_le_bytes());
                out.put(&upto.to_u64().to_le_bytes());
                out.put(&at.to_u64().to_le_bytes());
                out.put(&low.to_u64().to_le_bytes());
            }
            RootEdit::Release { id } | RootEdit::Expire { id } | RootEdit::Unhold { id } => {
                out.put(&id.to_le_bytes());
            }
            RootEdit::Swept { epoch } | RootEdit::Yield { epoch } => {
                out.put(&epoch.0.to_le_bytes());
            }
            RootEdit::Segment { upto } => out.put(&upto.to_u64().to_le_bytes()),
            RootEdit::Retire => {}
        }
    }
}

impl<'a> RootEdit<'a> {
    /// The edit's lists, in body order.
    fn lists(&self) -> [Option<EditList<'a>>; 2] {
        match *self {
            RootEdit::Ckpt { adds, drops, .. } => {
                [Some(EditList::Objects(adds)), Some(EditList::Objects(drops))]
            }
            RootEdit::Drop { drops, .. } => [Some(EditList::Objects(drops)), None],
            RootEdit::Lease { sections, .. } => [Some(EditList::Sections(sections)), None],
            RootEdit::Own { .. }
            | RootEdit::Counted { .. }
            | RootEdit::Create { .. }
            | RootEdit::Fork { .. }
            | RootEdit::Release { .. }
            | RootEdit::Expire { .. }
            | RootEdit::Hold { .. }
            | RootEdit::Unhold { .. }
            | RootEdit::Reserve { .. }
            | RootEdit::Swept { .. }
            | RootEdit::Segment { .. }
            | RootEdit::Yield { .. }
            | RootEdit::Retire => [None, None],
        }
    }
}

/// An edit's tag and its lists' counts: what its `body_len` and each list's
/// count state. A build that resumes an edit holds it to the shape its head
/// was written with, so no frame seals with a body another length than its
/// header's.
#[derive(Copy, Clone, PartialEq, Eq, Debug)]
pub(super) struct EditShape {
    tag: u8,
    lists: [u32; 2],
}

/// One list of an edit, as the encoder walks it.
#[derive(Copy, Clone)]
enum EditList<'a> {
    Objects(ObjectList<'a>),
    Sections(SectionList<'a>),
}

impl EditList<'_> {
    fn len(&self) -> usize {
        match self {
            EditList::Objects(list) => list.len(),
            EditList::Sections(list) => list.len(),
        }
    }

    fn item_bytes(&self) -> u32 {
        match self {
            EditList::Objects(_) => OBJECT_ITEM_BYTES,
            EditList::Sections(_) => SECTION_ITEM_BYTES,
        }
    }

    /// Writes the item at `index`; a list that holds none there fails the
    /// sink.
    fn put(&self, index: usize, out: &mut Sink<'_>) {
        match self {
            EditList::Objects(list) => match list.get(index) {
                Some(object) => {
                    out.put(&[object.kind.code()]);
                    out.put(&object.name.to_u64().to_le_bytes());
                }
                None => out.fail(),
            },
            EditList::Sections(list) => match list.get(index) {
                Some(section) => out.put(&section.0.to_le_bytes()),
                None => out.fail(),
            },
        }
    }
}

/// Takes `bytes` from the room, or answers that the room does not hold
/// them and takes none.
fn spend(room_bytes: &mut u32, bytes: u32) -> bool {
    match room_bytes.checked_sub(bytes) {
        Some(left) => {
            *room_bytes = left;
            true
        }
        None => false,
    }
}

/// The encoder's place in a frame's buffer. A write that would pass the
/// buffer's end writes nothing and marks the sink failed: the batch's
/// constructor summed the bytes, so the mark is never set, and the builder
/// reads it instead of trusting the sum twice.
pub(super) struct Sink<'b> {
    bytes: &'b mut [u8],
    at: usize,
    failed: bool,
}

impl<'b> Sink<'b> {
    pub(super) fn new(bytes: &'b mut [u8], at: usize) -> Sink<'b> {
        Sink { bytes, at, failed: false }
    }

    /// The position behind the last byte written, or `None` once a write
    /// did not fit.
    pub(super) fn end(&self) -> Option<usize> {
        (!self.failed).then_some(self.at)
    }

    fn fail(&mut self) {
        self.failed = true;
    }

    pub(super) fn put(&mut self, source: &[u8]) {
        let target = self.at.checked_add(source.len()).and_then(|end| {
            let span = self.bytes.get_mut(self.at..end)?;
            Some((span, end))
        });
        match target {
            Some((span, end)) if !self.failed => {
                span.copy_from_slice(source);
                self.at = end;
            }
            Some(_) | None => self.failed = true,
        }
    }
}

/// Why an edit's bytes are no edit, in the order the reader tests them.
#[derive(Copy, Clone, PartialEq, Eq, Debug)]
pub(super) enum EditFault {
    BadTag,
    BodyLen,
    ListItems { count: u32 },
    BadKind { kind: u8 },
    BadClass { class: u8 },
    Unsorted,
}

/// A reader over a body: each take is bounded by what is left.
struct Body<'a>(&'a [u8]);

impl<'a> Body<'a> {
    fn take(&mut self, length_bytes: usize) -> Result<&'a [u8], EditFault> {
        let head = self.0.get(..length_bytes).ok_or(EditFault::BodyLen)?;
        self.0 = self.0.get(length_bytes..).ok_or(EditFault::BodyLen)?;
        Ok(head)
    }

    fn array<const N: usize>(&mut self) -> Result<[u8; N], EditFault> {
        self.take(N)?.try_into().map_err(|_| EditFault::BodyLen)
    }

    fn u32(&mut self) -> Result<u32, EditFault> {
        Ok(u32::from_le_bytes(self.array()?))
    }

    fn u64(&mut self) -> Result<u64, EditFault> {
        Ok(u64::from_le_bytes(self.array()?))
    }

    fn lsn(&mut self) -> Result<Lsn, EditFault> {
        Ok(Lsn::from_u64(self.u64()?))
    }

    fn epoch(&mut self) -> Result<RootEpoch, EditFault> {
        Ok(RootEpoch(self.u32()?))
    }

    /// A list's items, bounded first by the list row and then by the bytes
    /// that hold them: no allocation follows the count.
    fn list(&mut self, item_bytes: u32) -> Result<&'a [u8], EditFault> {
        let count = self.u32()?;
        if count > ROOT_LIST_ITEMS_MAX {
            return Err(EditFault::ListItems { count });
        }
        let bytes = u64::from(count).checked_mul(u64::from(item_bytes));
        self.take(bytes.and_then(|bytes| usize::try_from(bytes).ok()).ok_or(EditFault::BodyLen)?)
    }

    fn end(&self) -> Result<(), EditFault> {
        if self.0.is_empty() { Ok(()) } else { Err(EditFault::BodyLen) }
    }
}

/// A list's kinds are code points, then its items ascend strictly.
fn objects(bytes: &[u8]) -> Result<(), EditFault> {
    let item = OBJECT_ITEM_BYTES as usize;
    if let Some(bad) = bytes.chunks_exact(item).find(|item| object_kind(item).is_none()) {
        return Err(EditFault::BadKind { kind: bad.first().copied().unwrap_or(0) });
    }
    Ok(())
}

fn object_kind(item: &[u8]) -> Option<ObjectKind> {
    ObjectKind::from_code(*item.first()?)
}

fn ascends<T: Ord>(mut items: impl Iterator<Item = T>) -> Result<(), EditFault> {
    // The plant reads a list in any order, as a reader with no order rule
    // would: the round trip then meets a frame its encoder cannot write.
    if cfg!(inf_canary_root_list_descending) {
        return Ok(());
    }
    let Some(mut before) = items.next() else { return Ok(()) };
    for item in items {
        if before >= item {
            return Err(EditFault::Unsorted);
        }
        before = item;
    }
    Ok(())
}

/// Reads one edit from its tag and its body, whole: the body's length is
/// the table's for its tag and its counts, each kind and class is a code
/// point, and each list ascends strictly. The reader and the walk over a
/// checked frame are this one function.
pub(super) fn parse_edit(tag: u8, body: &[u8]) -> Result<RootEdit<'_>, EditFault> {
    let fixed = body_fixed_bytes(tag).ok_or(EditFault::BadTag)?;
    if body.len() < fixed as usize {
        return Err(EditFault::BodyLen);
    }
    let mut body = Body(body);
    match tag {
        4 | 6 | 9 => parse_listed(tag, body),
        _ => {
            let edit = parse_fixed(tag, &mut body)?;
            body.end()?;
            Ok(edit)
        }
    }
}

fn parse_fixed<'a>(tag: u8, body: &mut Body<'_>) -> Result<RootEdit<'a>, EditFault> {
    Ok(match tag {
        1 => RootEdit::Own {
            epoch: body.epoch()?,
            nonce: body.array()?,
            format: body.u32()?,
            key_hash: KeyHashId::from_u64(body.u64()?),
        },
        2 => RootEdit::Counted { epoch: body.epoch()?, end: body.lsn()? },
        3 => RootEdit::Create {
            section: SectionId(body.u64()?),
            start: body.lsn()?,
            namespace: NsId(body.u32()?),
            partition: body.u32()?,
        },
        5 => RootEdit::Fork {
            from: SectionId(body.u64()?),
            to: SectionId(body.u64()?),
            cut: body.lsn()?,
            namespace: NsId(body.u32()?),
            partition: body.u32()?,
        },
        7 => RootEdit::Release { id: body.u64()? },
        8 => RootEdit::Expire { id: body.u64()? },
        10 => RootEdit::Hold { id: body.u64()?, from: body.lsn()? },
        11 => RootEdit::Unhold { id: body.u64()? },
        12 => RootEdit::Reserve {
            epoch: body.epoch()?,
            upto: ObjectName::from_u64(body.u64()?),
            at: body.lsn()?,
            low: ObjectName::from_u64(body.u64()?),
        },
        13 => RootEdit::Swept { epoch: body.epoch()? },
        14 => RootEdit::Segment { upto: body.lsn()? },
        15 => RootEdit::Yield { epoch: body.epoch()? },
        16 => RootEdit::Retire,
        _ => return Err(EditFault::BadTag),
    })
}

/// The three kinds that hold a list. Their tests keep the reader's order:
/// every list's bound and bytes, then each code point, then each order.
fn parse_listed(tag: u8, mut body: Body<'_>) -> Result<RootEdit<'_>, EditFault> {
    match tag {
        4 => {
            let (section, start, floor_unix_ms) = (body.u64()?, body.lsn()?, body.u64()?);
            let adds = body.list(OBJECT_ITEM_BYTES)?;
            let drops = body.list(OBJECT_ITEM_BYTES)?;
            body.end()?;
            objects(adds)?;
            objects(drops)?;
            let (adds, drops) =
                (ObjectList::from_checked_bytes(adds), ObjectList::from_checked_bytes(drops));
            ascends(adds.iter())?;
            ascends(drops.iter())?;
            Ok(RootEdit::Ckpt { section: SectionId(section), start, floor_unix_ms, adds, drops })
        }
        6 => {
            let (id, class, cut) = (body.u64()?, body.array::<1>()?[0], body.lsn()?);
            let sections = SectionList::from_checked_bytes(body.list(SECTION_ITEM_BYTES)?);
            body.end()?;
            let class = LeaseClass::from_code(class).ok_or(EditFault::BadClass { class })?;
            ascends(sections.iter())?;
            Ok(RootEdit::Lease { id, class, cut, sections })
        }
        9 => {
            let (section, end) = (body.u64()?, body.lsn()?);
            let drops = body.list(OBJECT_ITEM_BYTES)?;
            body.end()?;
            objects(drops)?;
            let drops = ObjectList::from_checked_bytes(drops);
            ascends(drops.iter())?;
            Ok(RootEdit::Drop { section: SectionId(section), end, drops })
        }
        _ => Err(EditFault::BadTag),
    }
}
