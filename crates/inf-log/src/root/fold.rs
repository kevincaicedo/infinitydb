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
//! | `segment` | the tail's segments are named below `upto`, which ascends |
//! | `yield` | none |
//!
//! A name is held dropped only once no live section names it, and stays
//! until its file is seen deleted. An id at or below the mark with no live
//! section is ended. An edit that cannot stand at its place ([`OutOfPlace`])
//! and a kind this build does not fold each refuse the frame, typed, ahead
//! of any edit of it: neither is ever skipped.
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
    ObjectKind, ObjectList, ObjectName, ObjectRef, OutOfPlace, ROOT_FORMAT_EPOCH, RootDecodeError,
    RootEdit, RootEpoch, RootFrame, SectionId,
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

/// The one image a cell's open restores: the name the fold's live sections
/// hold, or none. Its one constructor is [`RootFold::cell_image`], so a
/// restore that takes it reads no second image.
#[derive(Copy, Clone, PartialEq, Eq, Debug)]
pub struct CellImage(Option<ObjectName>);

impl CellImage {
    /// The image's name; `None` where no live section names one, and each
    /// is its tail from its start.
    #[must_use]
    pub fn name(self) -> Option<ObjectName> {
        self.0
    }
}

/// A fold whose live sections name more than one image: the least and the
/// greatest of the names. A commit moves every section its walk held to one
/// image in one frame, so no crash leaves this fold, and the open refuses
/// it ahead of any restore.
#[derive(Copy, Clone, PartialEq, Eq, Debug)]
pub struct TwoImages {
    pub low: ObjectName,
    pub high: ObjectName,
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

    /// The image an open restores: the one name among the images of the
    /// live sections that `tombstoned` does not answer for. A tombstoned
    /// section is restored by no open and owes its `drop`, so the image it
    /// still names is not read (ADR-0230 D10).
    ///
    /// # Errors
    /// [`TwoImages`] where those sections name more than one image.
    pub fn cell_image(
        &self,
        tombstoned: impl Fn(SectionId) -> bool,
    ) -> Result<CellImage, TwoImages> {
        let image = |name| ObjectRef { kind: ObjectKind::Image, name: ObjectName::from_u64(name) };
        let images = image(u64::MIN)..=image(u64::MAX);
        let mut named: Option<(ObjectName, ObjectName)> = None;
        for (_, section) in self.sections.iter().filter(|(id, _)| !tombstoned(**id)) {
            for object in section.objects.range(images.clone()) {
                let (low, high) = named.unwrap_or((object.name, object.name));
                named = Some((low.min(object.name), high.max(object.name)));
            }
        }
        match named {
            // The plant restores the newest of two images.
            Some((low, high)) if low != high && !cfg!(inf_canary_open_takes_newest_image) => {
                Err(TwoImages { low, high })
            }
            Some((_, high)) => Ok(CellImage(Some(high))),
            None => Ok(CellImage(None)),
        }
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
    /// [`RootFold::judge`]'s, with nothing changed.
    pub fn apply(&mut self, frame: &RootFrame<'_>) -> Result<(), RootDecodeError> {
        self.judge(frame)?;
        for edit in frame.edits() {
            self.land(&edit);
        }
        Ok(())
    }

    /// Whether the fold takes `frame`, read over the whole frame ahead of any
    /// edit's landing. A sender asks it of its sealed frame before the push:
    /// one frame is in flight, so this fold is the one the frame lands on,
    /// and a frame an open would refuse is never written.
    ///
    /// # Errors
    /// `FrameEpoch`, then edit by edit `FormatEpoch`, `UnfoldedKind` or
    /// `OutOfPlace`. `Overrun` where the frame's edits end ahead of its
    /// count, which no whole frame's do.
    pub fn judge(&self, frame: &RootFrame<'_>) -> Result<(), RootDecodeError> {
        self.judge_epoch(frame)?;
        let mut ahead = Ahead::of(self, frame);
        let mut edits = frame.edits();
        for edit in 0..frame.count() {
            let kind = edits.next().ok_or(RootDecodeError::Overrun { edit })?;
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
            // The plant has no place test: an edit out of its place lands,
            // or changes nothing.
            if cfg!(inf_canary_root_fold_lands_out_of_place) {
                continue;
            }
            let tag = kind.tag();
            ahead.place(edit, &kind).map_err(|why| RootDecodeError::OutOfPlace {
                edit,
                tag,
                why,
            })?;
        }
        Ok(())
    }

    /// A frame's epoch is the owner's at the frame's place, and an `own`'s is
    /// one above it, 0 before a birth. Ahead of a birth nobody owns a frame's
    /// edits, so only an `own` stands there: any other frame is refused by
    /// its epoch, a header of 0 too (ADR-0225 D2). An `own` is a frame
    /// alone, so it is the first edit or none.
    fn judge_epoch(&self, frame: &RootFrame<'_>) -> Result<(), RootDecodeError> {
        let owner = self.epoch();
        let own = frame.edits().next().and_then(|edit| {
            if let RootEdit::Own { epoch, .. } = edit { Some(epoch) } else { None }
        });
        // The plant takes a frame of epoch 0 while the fold has no owner.
        let ownerless = self.owner.is_none() && !cfg!(inf_canary_root_fold_ownerless);
        let expected = match (own, owner.0.checked_add(1)) {
            (None, _) if ownerless => {
                return Err(RootDecodeError::FrameEpoch { found: frame.epoch(), expected: owner });
            }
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
        match own.filter(|stated| *stated != expected) {
            Some(found) => Err(RootDecodeError::FrameEpoch { found, expected }),
            None => Ok(()),
        }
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

    /// `judge` held the id above the mark.
    fn create(&mut self, id: SectionId, section: RootSection) {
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
        // `judge` held the section live here and in `end_section`.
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
            // The plant drops by the edit's own section alone.
            if cfg!(inf_canary_root_fold_drops_by_section) || !self.names(object) {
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

/// A frame's edits read one behind another over the fold they would land on:
/// what the earlier ones change is held here, so the fold is not touched
/// until the whole frame has passed. Bounded by the frame's own rows.
struct Ahead<'f> {
    fold: &'f RootFold,
    mark: Option<SectionId>,
    counted: Option<CountedRow>,
    upto: Lsn,
    /// Whether each section an edit of the frame made or ended is live.
    live: BTreeMap<SectionId, bool>,
    /// The names the frame's earlier edits drop, kept only while a later
    /// edit adds one.
    dropped: BTreeSet<ObjectRef>,
    /// The last edit that adds an object, `None` where none does.
    last_add: Option<u32>,
}

impl<'f> Ahead<'f> {
    fn of(fold: &'f RootFold, frame: &RootFrame<'_>) -> Ahead<'f> {
        let adds =
            |edit: &RootEdit<'_>| matches!(edit, RootEdit::Ckpt { adds, .. } if !adds.is_empty());
        let last_add = (0u32..).zip(frame.edits()).filter(|(_, edit)| adds(edit)).last();
        Ahead {
            fold,
            mark: fold.mark,
            counted: fold.counted.last().copied(),
            upto: fold.segments_upto,
            live: BTreeMap::new(),
            dropped: BTreeSet::new(),
            last_add: last_add.map(|(edit, _)| edit),
        }
    }

    /// A section live at this place, or the refusal.
    fn section(&self, section: SectionId) -> Result<(), OutOfPlace> {
        let landed = || self.fold.sections.contains_key(&section);
        if self.live.get(&section).copied().unwrap_or_else(landed) {
            return Ok(());
        }
        Err(OutOfPlace::SectionNotLive { section })
    }

    fn drops(&mut self, edit: u32, objects: impl Iterator<Item = ObjectRef>) {
        if self.last_add.is_some_and(|last| edit < last) {
            self.dropped.extend(objects);
        }
    }

    /// Whether an add of `object` brings a dropped name back. An extent's
    /// name may be dropped by one section and added by another that still
    /// reads it from the tail.
    fn is_gone(&self, object: &ObjectRef) -> bool {
        object.kind != ObjectKind::Extent
            && (self.fold.dropped.contains(object) || self.dropped.contains(object))
    }

    fn place(&mut self, edit: u32, kind: &RootEdit<'_>) -> Result<(), OutOfPlace> {
        if let RootEdit::Own { .. } = kind {
            return Ok(());
        }
        // The frame's epoch test let no edit but an `own` stand ahead of a
        // birth, so the fold has its owner here.
        let owner = self.fold.epoch();
        match *kind {
            RootEdit::Counted { epoch, end } => self.count(owner, CountedRow { epoch, end }),
            RootEdit::Create { section, .. } => {
                // The mark is 0 while no id is minted: no section has id 0.
                let mark = self.mark.unwrap_or(SectionId(0));
                if section <= mark {
                    return Err(OutOfPlace::SectionMinted { section, mark });
                }
                self.mark = Some(section);
                self.live.insert(section, true);
                Ok(())
            }
            RootEdit::Ckpt { section, adds, drops, .. } => {
                self.section(section)?;
                if let Some(object) = adds.iter().find(|object| self.is_gone(object)) {
                    return Err(OutOfPlace::AddsDropped { object });
                }
                self.drops(edit, drops.iter());
                Ok(())
            }
            RootEdit::Drop { section, drops, .. } => {
                self.section(section)?;
                self.live.insert(section, false);
                self.drops(edit, drops.iter());
                if let Some(landed) = self.fold.section(section) {
                    self.drops(edit, landed.objects());
                }
                Ok(())
            }
            RootEdit::Segment { upto } => {
                if upto <= self.upto {
                    return Err(OutOfPlace::SegmentNamed { upto, named: self.upto });
                }
                self.upto = upto;
                Ok(())
            }
            RootEdit::Yield { epoch } if epoch != owner => Err(OutOfPlace::YieldEpoch { epoch }),
            // The rest `judge` refused by their kind, ahead of their place.
            RootEdit::Own { .. }
            | RootEdit::Yield { .. }
            | RootEdit::Fork { .. }
            | RootEdit::Lease { .. }
            | RootEdit::Release { .. }
            | RootEdit::Expire { .. }
            | RootEdit::Hold { .. }
            | RootEdit::Unhold { .. }
            | RootEdit::Reserve { .. }
            | RootEdit::Swept { .. }
            | RootEdit::Retire => Ok(()),
        }
    }

    /// An owner's one `counted` closes the epoch before its own, at an end no
    /// lower than the last row's: what a row states durable is never cut.
    fn count(&mut self, owner: RootEpoch, row: CountedRow) -> Result<(), OutOfPlace> {
        let behind = |last: CountedRow| row.epoch <= last.epoch || row.end < last.end;
        if row.epoch.0.checked_add(1) != Some(owner.0) || self.counted.is_some_and(behind) {
            return Err(OutOfPlace::CountedOrder { epoch: row.epoch, end: row.end });
        }
        self.counted = Some(row);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::super::{FrameRead, RootBatch, RootBuild, RootContent, RootFrameBuffer, read_frame};
    use super::*;
    use crate::limits::ROOT_FRAME_BYTES_MAX;

    /// No epoch is one above the last, so no `own` stands behind it: not one
    /// that wraps to 0, and not one that states the last again.
    #[test]
    fn no_own_stands_behind_the_last_epoch() {
        let mut fold = RootFold::new();
        let (nonce, key_hash) = ([7; 16], KeyHashId::from_u64(1));
        let last = RootEpoch(u32::MAX);
        fold.owner = Some(RootOwner { epoch: last, nonce, format: ROOT_FORMAT_EPOCH, key_hash });
        let mut buffer = RootFrameBuffer::reserve().unwrap();
        for epoch in [RootEpoch(0), last] {
            let own = [RootEdit::Own { epoch, nonce, format: ROOT_FORMAT_EPOCH, key_hash }];
            let batch = RootBatch::new(&own).unwrap();
            let builder = buffer.begin(0, epoch, &RootContent::of(&batch));
            let Ok(RootBuild::Whole { frame, .. }) = builder.append(&batch, ROOT_FRAME_BYTES_MAX)
            else {
                panic!("an own is its frame")
            };
            let lease = frame.seal();
            let FrameRead::Whole(frame) = read_frame(lease.bytes(), 0) else { panic!("whole") };
            let refusal = RootDecodeError::FrameEpoch { found: epoch, expected: last };
            assert_eq!(fold.apply(&frame), Err(refusal));
            assert_eq!(fold.epoch(), last);
            buffer = lease.release();
        }
    }
}
