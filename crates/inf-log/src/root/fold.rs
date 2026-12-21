//! The fold: the root's own state, rebuilt from the root alone. It is the
//! only reader of edits and the only source of what is needed; each fact
//! has one writer, an edit's landing.
//!
//! | Edit | Effect |
//! |---|---|
//! | `own` | the epoch and whose it is |
//! | `counted` | a row: every epoch at or below it ended at or before its end |
//! | `create` | a section above the mark, with no object; the mark rises |
//! | `ckpt` | a live section's drops leave and its adds join; its start; its floor, never lowered |
//! | `drop` | a live section ends |
//! | `segment` | the tail's segments are named below `upto` |
//! | `yield` | none |
//!
//! A name is held dropped only once no live section names it, and stays
//! until its file is seen deleted. An edit that names a section that is not
//! live, and a `create` at or below the mark, change no fact: an id at or
//! below the mark with no live section is ended. A kind this build does not
//! fold refuses the frame, typed; it is never skipped.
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

use std::collections::{BTreeMap, BTreeSet};

use inf_foundation::KeyHashId;

use super::{
    ObjectList, ObjectRef, ROOT_FORMAT_EPOCH, RootDecodeError, RootEdit, RootEpoch, RootFrame,
    SectionId,
};
use crate::lsn::Lsn;
use crate::record::NsId;

/// The epoch and whose it is: what the last `own` stated.
#[derive(Copy, Clone, PartialEq, Eq, Debug)]
pub struct RootOwner {
    pub epoch: RootEpoch,
    pub nonce: [u8; 16],
    pub format: u32,
    pub key_hash: KeyHashId,
}

/// A `counted` row: every epoch at or below `epoch` ended at or before
/// `end`.
#[derive(Copy, Clone, PartialEq, Eq, Debug)]
pub struct CountedRow {
    pub epoch: RootEpoch,
    pub end: Lsn,
}

/// A live section: one (namespace, partition)'s objects in the group.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct RootSection {
    namespace: NsId,
    partition: u32,
    start: Lsn,
    floor_unix_ms: u64,
    objects: BTreeSet<ObjectRef>,
}

impl RootSection {
    /// The catalog's namespace id.
    #[must_use]
    pub fn namespace(&self) -> NsId {
        self.namespace
    }

    /// The partition.
    #[must_use]
    pub fn partition(&self) -> u32 {
        self.partition
    }

    /// The first tail position the section's objects do not hold.
    #[must_use]
    pub fn start(&self) -> Lsn {
        self.start
    }

    /// The clock floor: the section is read at no clock below it.
    #[must_use]
    pub fn floor_unix_ms(&self) -> u64 {
        self.floor_unix_ms
    }

    /// The objects the section names, ascending.
    pub fn objects(&self) -> impl Iterator<Item = ObjectRef> + '_ {
        self.objects.iter().copied()
    }

    /// Whether the section names `object`.
    #[must_use]
    pub fn names(&self, object: ObjectRef) -> bool {
        self.objects.contains(&object)
    }
}

/// The root's fold. Its memory is what the frames it applied state: a
/// section a `create`, an object an add, a row a `counted` whose end no
/// later row repeats. The catalog's refusal of a section past a frame's
/// edits bounds the sections; nothing here allocates ahead of an edit.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct RootFold {
    owner: Option<RootOwner>,
    /// The edits landed since birth, a count. Width: an edit is at least
    /// five bytes of a file, so a `u64` of edits is past any file's length;
    /// the count saturates there.
    edits_landed: u64,
    /// The highest section id a `create` made.
    mark: Option<SectionId>,
    sections: BTreeMap<SectionId, RootSection>,
    /// Each (object, live section that names it): derived from `sections`
    /// in the arms that change it, so "no live section names it" is one
    /// lookup at a landing, at a second entry an object named.
    namers: BTreeSet<(ObjectRef, SectionId)>,
    /// Each (start, live section at it): derived the same way, so the
    /// lowest live start is one lookup.
    starts: BTreeSet<(Lsn, SectionId)>,
    dropped: BTreeSet<ObjectRef>,
    counted: Vec<CountedRow>,
    segments_upto: Lsn,
}

impl Default for RootFold {
    fn default() -> RootFold {
        RootFold::new()
    }
}

impl RootFold {
    /// The fold of an absent root: no owner, no section, no edit.
    #[must_use]
    pub fn new() -> RootFold {
        RootFold {
            owner: None,
            edits_landed: 0,
            mark: None,
            sections: BTreeMap::new(),
            namers: BTreeSet::new(),
            starts: BTreeSet::new(),
            dropped: BTreeSet::new(),
            counted: Vec::new(),
            segments_upto: Lsn::from_u64(0),
        }
    }

    /// The owner, `None` before a birth.
    #[must_use]
    pub fn owner(&self) -> Option<&RootOwner> {
        self.owner.as_ref()
    }

    /// The owner's epoch, 0 before a birth.
    #[must_use]
    pub fn epoch(&self) -> RootEpoch {
        self.owner.map_or(RootEpoch(0), |owner| owner.epoch)
    }

    /// The edits landed since birth.
    #[must_use]
    pub fn edits_landed(&self) -> u64 {
        self.edits_landed
    }

    /// The highest section id minted; the next id is above it.
    #[must_use]
    pub fn mark(&self) -> Option<SectionId> {
        self.mark
    }

    /// A live section.
    #[must_use]
    pub fn section(&self, id: SectionId) -> Option<&RootSection> {
        self.sections.get(&id)
    }

    /// The live sections, ascending by id.
    pub fn sections(&self) -> impl Iterator<Item = (SectionId, &RootSection)> + '_ {
        self.sections.iter().map(|(id, section)| (*id, section))
    }

    /// The lowest start among the live sections: no tail position at or
    /// above it is truncated.
    #[must_use]
    pub fn lowest_start(&self) -> Option<Lsn> {
        self.starts.first().map(|(start, _)| *start)
    }

    /// Whether a live section names `object`.
    #[must_use]
    pub fn names(&self, object: ObjectRef) -> bool {
        let sections = (object, SectionId(u64::MIN))..=(object, SectionId(u64::MAX));
        self.namers.range(sections).next().is_some()
    }

    /// The dropped names, ascending: each stays until seen deleted.
    pub fn dropped(&self) -> impl Iterator<Item = ObjectRef> + '_ {
        self.dropped.iter().copied()
    }

    /// A dropped name's file was seen deleted: the fold forgets the name.
    /// Answers whether the fold held it.
    pub fn seen_deleted(&mut self, object: ObjectRef) -> bool {
        self.dropped.remove(&object)
    }

    /// The `counted` rows the fold keeps, in landing order.
    #[must_use]
    pub fn counted(&self) -> &[CountedRow] {
        &self.counted
    }

    /// The position below which the tail's segments are named.
    #[must_use]
    pub fn segments_upto(&self) -> Lsn {
        self.segments_upto
    }

    /// Applies one whole frame: every edit of it, or none.
    ///
    /// # Errors
    /// `FrameEpoch`, `FormatEpoch` or `UnfoldedKind`, with nothing changed.
    pub fn apply(&mut self, frame: &RootFrame<'_>) -> Result<(), RootDecodeError> {
        self.judge(frame)?;
        for edit in frame.edits() {
            self.land(&edit);
        }
        Ok(())
    }

    /// The fold's three refusals, read over the whole frame before any
    /// edit of it lands. A frame's epoch is the owner's at the frame's
    /// place, and an `own`'s is one above it, 0 before a birth.
    fn judge(&self, frame: &RootFrame<'_>) -> Result<(), RootDecodeError> {
        let owner = self.epoch();
        let own = frame.edits().find_map(|edit| {
            if let RootEdit::Own { epoch, .. } = edit { Some(epoch) } else { None }
        });
        let expected = match (own, owner.0.checked_add(1)) {
            (None, _) => owner,
            (Some(_), Some(next)) => RootEpoch(next),
            // No epoch is one above the last: an `own` there is refused.
            (Some(_), None) => {
                return Err(RootDecodeError::FrameEpoch { found: frame.epoch(), expected: owner });
            }
        };
        if frame.epoch() != expected {
            return Err(RootDecodeError::FrameEpoch { found: frame.epoch(), expected });
        }
        if let Some(found) = own.filter(|stated| *stated != expected) {
            return Err(RootDecodeError::FrameEpoch { found, expected });
        }
        for (edit, kind) in (0u32..).zip(frame.edits()) {
            match kind {
                RootEdit::Own { format, .. } if format != ROOT_FORMAT_EPOCH => {
                    return Err(RootDecodeError::FormatEpoch { found: format });
                }
                RootEdit::Own { .. }
                | RootEdit::Counted { .. }
                | RootEdit::Create { .. }
                | RootEdit::Ckpt { .. }
                | RootEdit::Drop { .. }
                | RootEdit::Segment { .. }
                | RootEdit::Yield { .. } => {}
                RootEdit::Fork { .. }
                | RootEdit::Lease { .. }
                | RootEdit::Release { .. }
                | RootEdit::Expire { .. }
                | RootEdit::Hold { .. }
                | RootEdit::Unhold { .. }
                | RootEdit::Reserve { .. }
                | RootEdit::Swept { .. }
                | RootEdit::Retire => {
                    return Err(RootDecodeError::UnfoldedKind { edit, tag: kind.tag() });
                }
            }
        }
        Ok(())
    }

    /// One edit durable at the root's end; then the fold's own step.
    fn land(&mut self, edit: &RootEdit<'_>) {
        match *edit {
            RootEdit::Own { epoch, nonce, format, key_hash } => {
                self.owner = Some(RootOwner { epoch, nonce, format, key_hash });
            }
            RootEdit::Counted { epoch, end } => self.counted.push(CountedRow { epoch, end }),
            RootEdit::Create { section, start, namespace, partition } => {
                self.create(
                    section,
                    RootSection {
                        namespace,
                        partition,
                        start,
                        floor_unix_ms: 0,
                        objects: BTreeSet::new(),
                    },
                );
            }
            RootEdit::Ckpt { section, start, floor_unix_ms, adds, drops } => {
                self.ckpt(section, start, floor_unix_ms, &adds, &drops);
            }
            RootEdit::Drop { section, end: _, drops } => self.end_section(section, &drops),
            RootEdit::Segment { upto } => self.segments_upto = upto,
            RootEdit::Yield { .. } => {}
            // `judge` refused the frame that holds one of these.
            RootEdit::Fork { .. }
            | RootEdit::Lease { .. }
            | RootEdit::Release { .. }
            | RootEdit::Expire { .. }
            | RootEdit::Hold { .. }
            | RootEdit::Unhold { .. }
            | RootEdit::Reserve { .. }
            | RootEdit::Swept { .. }
            | RootEdit::Retire => {}
        }
        self.edits_landed = self.edits_landed.saturating_add(1);
        self.forget_spent_rows();
    }

    /// An id is minted once, above the mark.
    fn create(&mut self, id: SectionId, section: RootSection) {
        if self.mark.is_some_and(|mark| id <= mark) {
            return;
        }
        self.mark = Some(id);
        self.starts.insert((section.start, id));
        self.sections.insert(id, section);
    }

    fn ckpt(
        &mut self,
        id: SectionId,
        start: Lsn,
        floor_unix_ms: u64,
        adds: &ObjectList<'_>,
        drops: &ObjectList<'_>,
    ) {
        let Some(section) = self.sections.get_mut(&id) else { return };
        for object in drops.iter() {
            if section.objects.remove(&object) {
                self.namers.remove(&(object, id));
            }
        }
        for object in adds.iter() {
            if section.objects.insert(object) {
                self.namers.insert((object, id));
            }
        }
        self.starts.remove(&(section.start, id));
        self.starts.insert((start, id));
        section.start = start;
        section.floor_unix_ms = section.floor_unix_ms.max(floor_unix_ms);
        // An object the section left is in its drops: the adds only join.
        self.hold_dropped(drops.iter());
    }

    fn end_section(&mut self, id: SectionId, drops: &ObjectList<'_>) {
        let Some(section) = self.sections.remove(&id) else { return };
        self.starts.remove(&(section.start, id));
        for object in &section.objects {
            self.namers.remove(&(*object, id));
        }
        self.hold_dropped(section.objects.iter().copied().chain(drops.iter()));
    }

    /// A name is held dropped only once no live section names it.
    fn hold_dropped(&mut self, left: impl Iterator<Item = ObjectRef>) {
        for object in left {
            if !self.names(object) {
                self.dropped.insert(object);
            }
        }
    }

    /// The fold's own step at each landing: of the `counted` rows it keeps
    /// the last whose end is below every live section's start, and those
    /// after it, one row an end. No edit states it.
    fn forget_spent_rows(&mut self) {
        if self.counted.len() < 2 {
            return;
        }
        let low = self.lowest_start();
        let spent = self.counted.iter().rposition(|row| low.is_none_or(|low| row.end < low));
        self.counted.drain(..spent.unwrap_or(0));
        // Of two rows in a row at one end, the later says all the earlier did.
        self.counted.dedup_by(|later, earlier| {
            let same = later.end == earlier.end;
            if same {
                *earlier = *later;
            }
            same
        });
    }
}
