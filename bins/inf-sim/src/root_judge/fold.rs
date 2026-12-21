//! The judge's fold of a root's edits, the encoder of a frame's bytes, and
//! an edit's words in a trace. With the reader these are the judge's own:
//! none is the engine's fold or codec, and each is written from the
//! format's tables (ADR-0225 D2) and the contract's rules for an edit.
//!
//! The fold takes the seven kinds a first root sends: `own`, `counted`,
//! `create`, `ckpt`, `drop`, `segment` and `yield`. A frame that holds any
//! other kind is refused, as the open refuses a root whose edit its build
//! decodes and does not fold: it is never skipped.
//!
//! An edit's words are what the fold gives of it, not its bytes: the
//! section a `create`, a `ckpt` or a `drop` changed, the start it left, the
//! names a `ckpt` added to the section and took from it, the row a
//! `counted` added. An edit that changes nothing prints its kind alone, and
//! so does each edit of a frame behind a cut: no fold takes it.
//! Numbers print as the bytes hold them.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;

use super::reader::{
    EDIT_HEADER_BYTES, Edit, FORMAT_EPOCH, FRAME_HEADER_BYTES, FRAME_MAGIC, FRAME_UNCOUNTED_BYTES,
    FRAME_UNCOUNTED_U32, Frame, FrameRead, Object, ObjectKind, RootDecodeError, RootRefusal,
    RootScan, crc32c, read_frame, scan, width,
};
use crate::limits::{
    ROOT_JUDGE_FRAME_BYTES_MAX, ROOT_JUDGE_FRAME_EDITS_MAX, ROOT_JUDGE_LIST_ITEMS_MAX,
};

/// A section of the fold: live, with what its edits state, or ended.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Section {
    Live {
        /// The tail position its window starts at.
        start: u64,
        /// Its clock floor: the greatest a `ckpt` stated.
        floor: u64,
        namespace: u32,
        partition: u32,
        /// The objects its edits name.
        objects: BTreeSet<Object>,
    },
    Ended,
}

/// A `counted` row: every epoch at or below `epoch` ended at or before
/// `end`, a tail position.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CountedRow {
    pub epoch: u32,
    pub end: u64,
}

/// The fold of one root: its own state, rebuilt from its edits alone.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RootFold {
    /// The owner's epoch: 0 before a birth.
    pub epoch: u32,
    /// The last `own`'s nonce and key-hash identity.
    pub nonce: [u8; 16],
    pub key_hash: u64,
    /// Each section an edit made, by id.
    pub sections: BTreeMap<u64, Section>,
    /// The names dropped: each stays until it is seen deleted.
    pub dropped: BTreeSet<Object>,
    /// The `counted` rows the fold keeps.
    pub counted: Vec<CountedRow>,
    /// The tail position below which a `segment` edit named every segment.
    pub named: u64,
    /// The edits landed since the birth.
    pub edits_landed: u64,
}

/// A section's change, as an edit's words state it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SectionChange {
    pub section: u64,
    /// The section's start after the edit; none for a `drop`.
    pub start: Option<u64>,
    /// The names a `ckpt` added to the section, and those it took away.
    pub adds: Vec<String>,
    pub drops: Vec<String>,
}

/// An edit as a trace prints it: `kind[:field=value…]`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum EditLine {
    Own {
        epoch: u32,
    },
    Segment {
        named: u64,
    },
    /// The rows the edit added to the fold's.
    Counted {
        rows: Vec<CountedRow>,
    },
    Create {
        change: Option<SectionChange>,
    },
    Ckpt {
        change: Option<SectionChange>,
    },
    Drop {
        change: Option<SectionChange>,
    },
    /// An edit with no field in a trace: a `yield`, a kind the fold does
    /// not take, or an edit of a frame the fold refused.
    Kind(&'static str),
}

impl fmt::Display for EditLine {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        let (kind, change) = match self {
            EditLine::Own { epoch } => return write!(out, "own:e={epoch}"),
            EditLine::Segment { named } => return write!(out, "segment:named={named}"),
            EditLine::Kind(kind) => return out.write_str(kind),
            EditLine::Counted { rows } => {
                out.write_str("counted")?;
                return rows.iter().try_for_each(|r| write!(out, ":e={}:end={}", r.epoch, r.end));
            }
            EditLine::Create { change } => ("create", change),
            EditLine::Ckpt { change } => ("ckpt", change),
            EditLine::Drop { change } => ("drop", change),
        };
        out.write_str(kind)?;
        let Some(change) = change else { return Ok(()) };
        write!(out, ":s={}", change.section)?;
        if let Some(start) = change.start {
            write!(out, ":start={start}")?;
        }
        if !change.adds.is_empty() {
            write!(out, ":add={}", change.adds.join(","))?;
        }
        if !change.drops.is_empty() {
            write!(out, ":drop={}", change.drops.join(","))?;
        }
        Ok(())
    }
}

/// An object's name in a trace: `epoch.counter.kind`, the name's high and
/// low halves, and `i`, `d`, `f` or `b` for an image, a delta, a tier file
/// or an extent.
#[must_use]
pub fn object_word(object: Object) -> String {
    let letter = match object.kind {
        ObjectKind::Image => 'i',
        ObjectKind::Delta => 'd',
        ObjectKind::TierFile => 'f',
        ObjectKind::Extent => 'b',
    };
    format!("{}.{}.{letter}", object.name >> 32, object.name & u64::from(u32::MAX))
}

/// Names as an edit's words list them: in the order of their text, which
/// is the order a reader of the trace compares them in.
fn words<'a>(objects: impl Iterator<Item = &'a Object>) -> Vec<String> {
    let mut words: Vec<String> = objects.map(|object| object_word(*object)).collect();
    words.sort();
    words
}

impl RootFold {
    /// Lands one whole frame: every edit of it, or none. The frame's epoch
    /// is the owner's at its place, and an `own`'s is one above it and the
    /// epoch its edit states; before a birth only an `own` lands.
    ///
    /// # Errors
    /// `FrameEpoch`, `FormatEpoch` or `UnfoldedKind`, with nothing folded.
    pub fn land(&mut self, frame: &Frame) -> Result<Vec<EditLine>, RootDecodeError> {
        let refused = RootDecodeError::FrameEpoch { frame: frame.epoch, owner: self.epoch };
        if let [Edit::Own { epoch, format, .. }] = frame.edits.as_slice() {
            if self.epoch.checked_add(1) != Some(frame.epoch) || *epoch != frame.epoch {
                return Err(refused);
            }
            if *format != FORMAT_EPOCH {
                return Err(RootDecodeError::FormatEpoch { found: *format });
            }
        } else if frame.epoch != self.epoch || self.epoch == 0 {
            return Err(refused);
        }
        if let Some(edit) = frame.edits.iter().find(|edit| !folded(edit)) {
            return Err(RootDecodeError::UnfoldedKind { tag: edit.tag() });
        }
        Ok(frame.edits.iter().map(|edit| self.apply(edit)).collect())
    }

    /// A frame's edits as this fold would read them, the fold unmoved: a
    /// frame the fold refuses prints each edit's kind alone.
    #[must_use]
    pub fn lines(&self, frame: &Frame) -> Vec<EditLine> {
        self.clone().land(frame).unwrap_or_else(|_| kinds(frame))
    }

    /// One edit's effect, and its words. The edit is of a kind [`folded`]
    /// names: `land` holds that before any edit of the frame is applied.
    fn apply(&mut self, edit: &Edit) -> EditLine {
        self.edits_landed = self.edits_landed.saturating_add(1);
        let line = match edit {
            Edit::Own { epoch, nonce, key_hash, .. } => {
                (self.epoch, self.nonce, self.key_hash) = (*epoch, *nonce, *key_hash);
                EditLine::Own { epoch: *epoch }
            }
            Edit::Segment { upto } => {
                self.named = *upto;
                EditLine::Segment { named: *upto }
            }
            Edit::Counted { epoch, end } => {
                let before = self.counted.clone();
                self.counted.push(CountedRow { epoch: *epoch, end: *end });
                self.forget_rows();
                let added = self.counted.iter().filter(|row| !before.contains(row));
                return EditLine::Counted { rows: added.copied().collect() };
            }
            Edit::Create { section, start, namespace, partition } => {
                let made = !self.sections.contains_key(section);
                if made {
                    let (start, floor, objects) = (*start, 0, BTreeSet::new());
                    let (namespace, partition) = (*namespace, *partition);
                    let live = Section::Live { start, floor, namespace, partition, objects };
                    self.sections.insert(*section, live);
                }
                let change =
                    |start| SectionChange { section: *section, start, ..Default::default() };
                EditLine::Create { change: made.then(|| change(Some(*start))) }
            }
            Edit::Ckpt { section, start, floor, adds, drops } => {
                EditLine::Ckpt { change: self.checkpoint(*section, (*start, *floor), adds, drops) }
            }
            Edit::Drop { section, drops, .. } => {
                EditLine::Drop { change: self.end(*section, drops) }
            }
            Edit::Yield { .. }
            | Edit::Fork { .. }
            | Edit::Lease { .. }
            | Edit::Release { .. }
            | Edit::Expire { .. }
            | Edit::Hold { .. }
            | Edit::Unhold { .. }
            | Edit::Reserve { .. }
            | Edit::Swept { .. }
            | Edit::Retire => EditLine::Kind(edit.kind()),
        };
        self.forget_rows();
        line
    }

    /// A `ckpt` on a live section: its objects less the drops and with the
    /// adds, the start the edit states, and the greater floor. What it
    /// took from the section, or dropped unnamed, joins the dropped names
    /// unless a live section still names it.
    fn checkpoint(
        &mut self,
        section: u64,
        (start, floor): (u64, u64),
        adds: &[Object],
        drops: &[Object],
    ) -> Option<SectionChange> {
        let Some(Section::Live { start: at, floor: low, objects, .. }) =
            self.sections.get_mut(&section)
        else {
            return None;
        };
        let was = (*at, *low, objects.clone());
        // A list ascends strictly: the reader held it.
        objects.retain(|object| drops.binary_search(object).is_err());
        objects.extend(adds.iter().copied());
        (*at, *low) = (start, floor.max(*low));
        let now = objects.clone();
        self.drop_unnamed(was.2.iter().chain(drops).copied().collect());
        if (start, floor.max(was.1), &now) == (was.0, was.1, &was.2) {
            return None;
        }
        let (adds, drops) = (words(now.difference(&was.2)), words(was.2.difference(&now)));
        Some(SectionChange { section, start: Some(start), adds, drops })
    }

    /// A `drop` of a live section: it is ended, and its objects and the
    /// edit's own list join the dropped names.
    fn end(&mut self, section: u64, drops: &[Object]) -> Option<SectionChange> {
        let Some(Section::Live { objects, .. }) = self.sections.get(&section) else { return None };
        let gone: BTreeSet<Object> = objects.iter().chain(drops).copied().collect();
        self.sections.insert(section, Section::Ended);
        self.drop_unnamed(gone);
        Some(SectionChange { section, ..Default::default() })
    }

    /// Adds to the dropped names each of `gone` that no live section names.
    /// A section costs the shorter of the two sets, so the pass is bounded
    /// by the names the fold holds and not by their product with `gone`.
    fn drop_unnamed(&mut self, mut gone: BTreeSet<Object>) {
        for section in self.sections.values() {
            let Section::Live { objects, .. } = section else { continue };
            if objects.len() < gone.len() {
                objects.iter().for_each(|object| {
                    gone.remove(object);
                });
            } else {
                gone.retain(|object| !objects.contains(object));
            }
        }
        self.dropped.extend(gone);
    }

    /// The fold's own step at each landing: of the `counted` rows it keeps
    /// the last whose end is below every live section's start and those
    /// after it, and of two rows of one end the later.
    fn forget_rows(&mut self) {
        if self.counted.len() < 2 {
            return;
        }
        let starts = self.sections.values().filter_map(|section| match section {
            Section::Live { start, .. } => Some(*start),
            Section::Ended => None,
        });
        let low = starts.min();
        let below = |row: &CountedRow| low.is_none_or(|low| row.end < low);
        let first = self.counted.iter().rposition(below).unwrap_or(0);
        self.counted.drain(..first);
        let ends: Vec<u64> = self.counted.iter().map(|row| row.end).collect();
        let mut index = 0;
        self.counted.retain(|_| {
            index += 1;
            ends.get(index) != ends.get(index - 1) || index == ends.len()
        });
    }
}

/// Whether the fold takes the edit's kind: the seven a first root sends.
fn folded(edit: &Edit) -> bool {
    match edit {
        Edit::Own { .. }
        | Edit::Counted { .. }
        | Edit::Create { .. }
        | Edit::Ckpt { .. }
        | Edit::Drop { .. }
        | Edit::Segment { .. }
        | Edit::Yield { .. } => true,
        Edit::Fork { .. }
        | Edit::Lease { .. }
        | Edit::Release { .. }
        | Edit::Expire { .. }
        | Edit::Hold { .. }
        | Edit::Unhold { .. }
        | Edit::Reserve { .. }
        | Edit::Swept { .. }
        | Edit::Retire => false,
    }
}

/// The words of a frame no fold takes: each edit's kind alone.
fn kinds(frame: &Frame) -> Vec<EditLine> {
    frame.edits.iter().map(|edit| EditLine::Kind(edit.kind())).collect()
}

/// A whole frame with its edits' words.
pub type FrameLines = (Frame, Vec<EditLine>);

/// A root file as a boot finds it: the fold of the frames the cut keeps,
/// each kept frame with its edits' words, each frame behind the cut with
/// its edits' kinds alone, and the read's verdict. A refused read keeps
/// what folded ahead of it.
#[derive(Clone, Debug)]
pub struct RootRead {
    pub fold: RootFold,
    pub kept: Vec<FrameLines>,
    pub beyond: Vec<FrameLines>,
    pub verdict: Result<RootScan, RootRefusal>,
}

/// Reads a root file's bytes: the cut in memory, and the fold of what it
/// keeps. It opens nothing and writes nothing.
#[must_use]
pub fn read_root(bytes: &[u8]) -> RootRead {
    let (mut fold, mut kept) = (RootFold::default(), Vec::new());
    let verdict = scan(bytes, |frame| {
        let lines = fold.land(frame)?;
        kept.push((frame.clone(), lines));
        Ok(())
    });
    let behind = verdict.as_ref().map_or(&[][..], |scan| scan.beyond.as_slice());
    // Bytes no reader folds: the model's edit past a hole changes no fact.
    let beyond = behind.iter().map(|frame| (frame.clone(), kinds(frame))).collect();
    RootRead { fold, kept, beyond, verdict }
}

/// The whole frame at `at` in a root file's bytes, with its edits' words
/// as the fold of the whole frames ahead of it reads them. `None` where
/// that place holds no whole frame.
#[must_use]
pub fn frame_at(bytes: &[u8], at: u64) -> Option<FrameLines> {
    let (mut fold, mut ahead) = (RootFold::default(), 0_u64);
    // Each turn passes one whole frame below `at`, or ends.
    while ahead < at {
        let rest = bytes.get(usize::try_from(ahead).ok()?..)?;
        let FrameRead::Whole(frame) = read_frame(rest, ahead) else { break };
        if fold.land(&frame).is_err() {
            break;
        }
        ahead = frame.end_bytes();
    }
    let rest = bytes.get(usize::try_from(at).ok()?..)?;
    let FrameRead::Whole(frame) = read_frame(rest, at) else { return None };
    let lines = fold.lines(&frame);
    Some((frame, lines))
}

/// Why the encoder builds no frame: it writes nothing the reader refuses
/// or fails.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EncodeRefusal {
    /// No edit, or more than a frame's row.
    Edits { count: usize },
    /// A list of edit `edit` past its row.
    ListItems { edit: usize, count: usize },
    /// A list of edit `edit` that does not ascend strictly.
    Unsorted { edit: usize },
    /// An `own` among two edits or more.
    OwnNotAlone,
    /// The frame's bytes past their row.
    FrameBytes { bytes: u64 },
}

/// An edit's lists' item counts and their bytes in its body.
fn list_bytes(edit: &Edit) -> (usize, u64) {
    let (longest, bytes) = match edit {
        Edit::Ckpt { adds, drops, .. } => {
            (adds.len().max(drops.len()), 9 * (adds.len() + drops.len()))
        }
        Edit::Lease { sections, .. } => (sections.len(), 8 * sections.len()),
        Edit::Drop { drops, .. } => (drops.len(), 9 * drops.len()),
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
        | Edit::Retire => (0, 0),
    };
    (longest, count_u64(bytes))
}

/// An edit's `body_len` with every list empty: the table's fixed part.
fn fixed_bytes(edit: &Edit) -> u64 {
    match edit {
        Edit::Own { .. } | Edit::Ckpt { .. } | Edit::Fork { .. } => 32,
        Edit::Counted { .. } => 12,
        Edit::Create { .. } => 24,
        Edit::Lease { .. } => 21,
        Edit::Release { .. } | Edit::Expire { .. } | Edit::Unhold { .. } | Edit::Segment { .. } => {
            8
        }
        Edit::Drop { .. } => 20,
        Edit::Hold { .. } => 16,
        Edit::Reserve { .. } => 28,
        Edit::Swept { .. } | Edit::Yield { .. } => 4,
        Edit::Retire => 0,
    }
}

/// An in-memory count, beside the format's.
fn count_u64(count: usize) -> u64 {
    u64::try_from(count).unwrap_or(u64::MAX)
}

/// The bytes of one frame under `epoch` that states `durable`: the frame's
/// own offset, as a sender with one frame in flight states it, or a lower
/// one for a frame sent while another was in flight.
///
/// # Errors
/// [`EncodeRefusal`]: a frame the reader would refuse or fail.
pub fn encode_frame(durable: u64, epoch: u32, edits: &[Edit]) -> Result<Vec<u8>, EncodeRefusal> {
    let row = 1..=ROOT_JUDGE_FRAME_EDITS_MAX;
    let Some(count) = u32::try_from(edits.len()).ok().filter(|count| row.contains(count)) else {
        return Err(EncodeRefusal::Edits { count: edits.len() });
    };
    if count > 1 && edits.iter().any(|edit| matches!(edit, Edit::Own { .. })) {
        return Err(EncodeRefusal::OwnNotAlone);
    }
    let mut bytes = count_u64(FRAME_HEADER_BYTES);
    for (edit, found) in edits.iter().enumerate() {
        let (longest, lists) = list_bytes(found);
        if count_u64(longest) > u64::from(ROOT_JUDGE_LIST_ITEMS_MAX) {
            return Err(EncodeRefusal::ListItems { edit, count: longest });
        }
        if !found.lists_ascend() {
            return Err(EncodeRefusal::Unsorted { edit });
        }
        // A frame's row of edits, each of two rows of items at most: far below a `u64`.
        bytes += count_u64(EDIT_HEADER_BYTES) + fixed_bytes(found) + lists;
    }
    let held = u32::try_from(bytes).ok().filter(|&bytes| bytes <= ROOT_JUDGE_FRAME_BYTES_MAX);
    let Some(frame_bytes) = held else { return Err(EncodeRefusal::FrameBytes { bytes }) };
    let mut frame = Vec::with_capacity(width(frame_bytes));
    frame.extend_from_slice(&FRAME_MAGIC);
    // A frame holds a header, so its bytes are past the twelve `len` does not count.
    frame.extend_from_slice(&(frame_bytes - FRAME_UNCOUNTED_U32).to_le_bytes());
    frame.extend_from_slice(&[0; 4]);
    frame.extend_from_slice(&epoch.to_le_bytes());
    frame.extend_from_slice(&durable.to_le_bytes());
    frame.extend_from_slice(&count.to_le_bytes());
    for edit in edits {
        frame.push(edit.tag());
        let body_len = fixed_bytes(edit) + list_bytes(edit).1;
        frame.extend_from_slice(&u32::try_from(body_len).unwrap_or(u32::MAX).to_le_bytes());
        write_body(&mut frame, edit);
    }
    debug_assert_eq!(count_u64(frame.len()), bytes, "the sum is the frame's bytes");
    let crc = crc32c(&frame[FRAME_UNCOUNTED_BYTES..]);
    frame[8..FRAME_UNCOUNTED_BYTES].copy_from_slice(&crc.to_le_bytes());
    Ok(frame)
}

fn write_u32s(out: &mut Vec<u8>, values: &[u32]) {
    values.iter().for_each(|value| out.extend_from_slice(&value.to_le_bytes()));
}

fn write_u64s(out: &mut Vec<u8>, values: &[u64]) {
    values.iter().for_each(|value| out.extend_from_slice(&value.to_le_bytes()));
}

fn write_objects(out: &mut Vec<u8>, objects: &[Object]) {
    out.extend_from_slice(&u32::try_from(objects.len()).unwrap_or(u32::MAX).to_le_bytes());
    for object in objects {
        out.push(object.kind.code());
        out.extend_from_slice(&object.name.to_le_bytes());
    }
}

/// An edit's body: its scalars in the table's order, then its lists.
fn write_body(out: &mut Vec<u8>, edit: &Edit) {
    match edit {
        Edit::Own { epoch, nonce, format, key_hash } => {
            out.extend_from_slice(&epoch.to_le_bytes());
            out.extend_from_slice(nonce);
            out.extend_from_slice(&format.to_le_bytes());
            out.extend_from_slice(&key_hash.to_le_bytes());
        }
        Edit::Counted { epoch, end } => {
            out.extend_from_slice(&epoch.to_le_bytes());
            out.extend_from_slice(&end.to_le_bytes());
        }
        Edit::Create { section, start, namespace, partition } => {
            write_u64s(out, &[*section, *start]);
            write_u32s(out, &[*namespace, *partition]);
        }
        Edit::Ckpt { section, start, floor, adds, drops } => {
            write_u64s(out, &[*section, *start, *floor]);
            write_objects(out, adds);
            write_objects(out, drops);
        }
        Edit::Fork { from, to, cut, namespace, partition } => {
            write_u64s(out, &[*from, *to, *cut]);
            write_u32s(out, &[*namespace, *partition]);
        }
        Edit::Lease { id, class, cut, sections } => {
            write_u64s(out, &[*id]);
            out.push(class.code());
            write_u64s(out, &[*cut]);
            out.extend_from_slice(&u32::try_from(sections.len()).unwrap_or(u32::MAX).to_le_bytes());
            write_u64s(out, sections);
        }
        Edit::Release { id } | Edit::Expire { id } | Edit::Unhold { id } => write_u64s(out, &[*id]),
        Edit::Drop { section, end, drops } => {
            write_u64s(out, &[*section, *end]);
            write_objects(out, drops);
        }
        Edit::Hold { id, from } => write_u64s(out, &[*id, *from]),
        Edit::Reserve { epoch, upto, at, low } => {
            write_u32s(out, &[*epoch]);
            write_u64s(out, &[*upto, *at, *low]);
        }
        Edit::Swept { epoch } | Edit::Yield { epoch } => write_u32s(out, &[*epoch]),
        Edit::Segment { upto } => write_u64s(out, &[*upto]),
        Edit::Retire => {}
    }
}

#[cfg(test)]
mod tests {
    use super::super::reader::{FailedFrame, LeaseClass, StatedBy};
    use super::*;

    /// One `own` frame, written by hand from the format's tables: a birth
    /// at offset 0. Its `crc` is CRC32C of the 53 bytes behind it, worked
    /// outside this crate with no table: a shift and a conditional xor of
    /// the reflected polynomial 0x82F63B78 a bit, from all ones, inverted
    /// at the end.
    #[rustfmt::skip]
    const OWN_FRAME: [u8; 65] = [
        b'I', b'R', b'F', b'1',                          // magic
        0x35, 0x00, 0x00, 0x00,                          // len: 16 and one edit of 37
        0x7E, 0x17, 0xBB, 0x7D,                          // crc
        0x01, 0x00, 0x00, 0x00,                          // epoch: the one `own` states
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,  // durable: the frame's offset
        0x01, 0x00, 0x00, 0x00,                          // count
        0x01,                                            // tag: own
        0x20, 0x00, 0x00, 0x00,                          // body_len: 32
        0x01, 0x00, 0x00, 0x00,                          // own's epoch
        0x00, 0x01, 0x02, 0x03, 0x04, 0x05, 0x06, 0x07,  // nonce
        0x08, 0x09, 0x0A, 0x0B, 0x0C, 0x0D, 0x0E, 0x0F,
        0x04, 0x00, 0x00, 0x00,                          // format epoch
        0x88, 0x77, 0x66, 0x55, 0x44, 0x33, 0x22, 0x11,  // key_hash
    ];

    fn own(epoch: u32) -> Edit {
        let nonce = [0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15];
        Edit::Own { epoch, nonce, format: FORMAT_EPOCH, key_hash: 0x1122_3344_5566_7788 }
    }

    fn image(epoch: u64, counter: u64) -> Object {
        Object { kind: ObjectKind::Image, name: epoch << 32 | counter }
    }

    /// The encoder writes the hand-written frame byte for byte, and the
    /// reader reads it back: the two are held from outside each other.
    #[test]
    fn the_hand_written_own_frame_is_the_encoders_and_the_readers() {
        assert_eq!(encode_frame(0, 1, &[own(1)]).expect("an own"), OWN_FRAME);
        let frame = Frame {
            at: 0,
            epoch: 1,
            durable: 0,
            edits: vec![own(1)],
            length_bytes: 65,
            crc: 0x7DBB_177E,
        };
        assert_eq!(read_frame(&OWN_FRAME, 0), FrameRead::Whole(frame));
    }

    /// The fuzz target's seeds were written by a third encoder, outside
    /// this crate, from the format's tables. Each reads as what it was
    /// written to be: a birth; two lives; a frame of the fifteen kinds that
    /// may share one; a torn tail; a lost block; a snapshot's magic.
    #[test]
    fn the_seeds_a_third_encoder_wrote_read_as_they_were_written() {
        let birth = include_bytes!("../../fuzz/seeds/root_judge_reader/birth");
        assert_eq!(birth, &OWN_FRAME);
        let lives = read_root(include_bytes!("../../fuzz/seeds/root_judge_reader/two-lives"));
        let kept: Vec<String> = lives.kept.iter().map(|(_, lines)| words(lines)).collect();
        let batch = "counted:e=0:end=0 create:s=0:start=1 segment:named=4294967296";
        assert_eq!(kept, ["own:e=1", batch, "own:e=2"]);
        assert_eq!(lives.verdict.map(|scan| (scan.frames, scan.cut)), Ok((3, None)));
        let kinds = include_bytes!("../../fuzz/seeds/root_judge_reader/fifteen-kinds");
        let FrameRead::Whole(frame) = read_frame(kinds, 0) else { panic!("fifteen kinds") };
        let tags: Vec<u8> = frame.edits.iter().map(Edit::tag).collect();
        assert_eq!((frame.epoch, tags), (7, (2..=16).collect()));
        let torn = read_root(include_bytes!("../../fuzz/seeds/root_judge_reader/torn-tail"));
        let cut = torn.verdict.expect("a cut");
        assert_eq!((cut.frames, cut.end_bytes, cut.cut), (1, 65, Some(FailedFrame::LenPastEnd)));
        let lost = read_root(include_bytes!("../../fuzz/seeds/root_judge_reader/lost-block"));
        let refusal = RootRefusal::LostBlock {
            at: 65,
            failed: FailedFrame::NoMagic,
            stated_at: 152,
            by: StatedBy::Begun,
        };
        assert_eq!((lost.kept.len(), lost.verdict), (1, Err(refusal)));
        let snapshot =
            read_root(include_bytes!("../../fuzz/seeds/root_judge_reader/snapshot-magic"));
        assert_eq!(snapshot.verdict, Err(RootRefusal::SnapshotUnread));
    }

    /// One edit of each of the sixteen kinds, its lists filled.
    fn sixteen() -> Vec<Edit> {
        let (adds, drops) = (vec![image(1, 0), image(1, 1)], vec![image(1, 2)]);
        vec![
            own(7),
            Edit::Counted { epoch: 6, end: 1 << 40 },
            Edit::Create { section: 2, start: 3, namespace: 4, partition: 5 },
            Edit::Ckpt { section: 2, start: 9, floor: 10, adds, drops: drops.clone() },
            Edit::Fork { from: 2, to: 3, cut: 4, namespace: 5, partition: 6 },
            Edit::Lease { id: 1, class: LeaseClass::Copier, cut: 2, sections: vec![2, 3] },
            Edit::Release { id: 1 },
            Edit::Expire { id: 2 },
            Edit::Drop { section: 2, end: 11, drops },
            Edit::Hold { id: 3, from: 12 },
            Edit::Unhold { id: 3 },
            Edit::Reserve { epoch: 7, upto: 13, at: 14, low: 15 },
            Edit::Swept { epoch: 6 },
            Edit::Segment { upto: 1 << 32 },
            Edit::Yield { epoch: 7 },
            Edit::Retire,
        ]
    }

    /// Each kind through the encoder and the reader, a frame of one edit
    /// and of the most a frame holds; the bytes read encode to themselves.
    #[test]
    fn each_of_the_sixteen_kinds_makes_the_round_trip() {
        let kinds = sixteen();
        let tags: Vec<u8> = kinds.iter().map(Edit::tag).collect();
        assert_eq!(tags, (1..=16).collect::<Vec<u8>>());
        for edit in &kinds {
            let most = if edit.tag() == 1 { 1 } else { ROOT_JUDGE_FRAME_EDITS_MAX as usize };
            for count in [1, most] {
                let edits = vec![edit.clone(); count];
                let bytes = encode_frame(96, 7, &edits).expect("a frame");
                let FrameRead::Whole(frame) = read_frame(&bytes, 96) else {
                    panic!("{} x {count} does not read whole", edit.kind());
                };
                assert_eq!((frame.epoch, frame.durable, &frame.edits), (7, 96, &edits));
                assert_eq!(usize::try_from(frame.length_bytes), Ok(bytes.len()));
                assert_eq!(encode_frame(96, 7, &frame.edits), Ok(bytes));
            }
        }
    }

    /// What the encoder refuses: no edit; one past the row; an `own` with
    /// company; a list past its row, and one that does not ascend; a frame
    /// of the row's bytes whole, and of ten more refused.
    #[test]
    fn the_encoder_builds_no_frame_the_reader_refuses() {
        let retires = |count: usize| vec![Edit::Retire; count];
        let row = ROOT_JUDGE_FRAME_EDITS_MAX as usize;
        assert_eq!(encode_frame(0, 1, &[]), Err(EncodeRefusal::Edits { count: 0 }));
        assert_eq!(
            encode_frame(0, 1, &retires(row + 1)),
            Err(EncodeRefusal::Edits { count: row + 1 })
        );
        assert_eq!(encode_frame(0, 1, &[own(1), Edit::Retire]), Err(EncodeRefusal::OwnNotAlone));
        let listed = |count: u64| (0..count).map(|name| image(0, name)).collect::<Vec<_>>();
        let drop_of = |drops| Edit::Drop { section: 0, end: 0, drops };
        let items = u64::from(ROOT_JUDGE_LIST_ITEMS_MAX);
        let past =
            EncodeRefusal::ListItems { edit: 0, count: ROOT_JUDGE_LIST_ITEMS_MAX as usize + 1 };
        assert_eq!(encode_frame(0, 1, &[drop_of(listed(items + 1))]), Err(past));
        let unsorted = drop_of(vec![image(0, 1), image(0, 1)]);
        assert_eq!(encode_frame(0, 1, &[unsorted]), Err(EncodeRefusal::Unsorted { edit: 0 }));
        let full = [vec![drop_of(listed(items - 3))], retires(7)].concat();
        let bytes = encode_frame(0, 1, &full).expect("the row's bytes");
        assert_eq!(bytes.len(), ROOT_JUDGE_FRAME_BYTES_MAX as usize);
        assert!(matches!(read_frame(&bytes, 0), FrameRead::Whole(_)));
        let over = [vec![drop_of(listed(items))], retires(2)].concat();
        let bytes = u64::from(ROOT_JUDGE_FRAME_BYTES_MAX) + 2;
        assert_eq!(encode_frame(0, 1, &over), Err(EncodeRefusal::FrameBytes { bytes }));
    }

    fn frame(epoch: u32, edits: Vec<Edit>) -> Frame {
        Frame { at: 0, epoch, durable: 0, edits, length_bytes: 0, crc: 0 }
    }

    fn words(lines: &[EditLine]) -> String {
        lines.iter().map(EditLine::to_string).collect::<Vec<_>>().join(" ")
    }

    /// A frame's epoch is its owner's, and an `own`'s one above it and the
    /// one its edit states; a format epoch is the build's; a kind the fold
    /// does not take refuses its frame. Each leaves the fold as it was.
    #[test]
    fn the_fold_refuses_a_frame_by_its_epoch_its_format_and_its_kinds() {
        let mut fold = RootFold::default();
        let epoch = |frame, owner| Err(RootDecodeError::FrameEpoch { frame, owner });
        assert_eq!(fold.land(&frame(0, vec![Edit::Retire])), epoch(0, 0), "no owner yet");
        assert_eq!(fold.land(&frame(2, vec![own(2)])), epoch(2, 0), "a birth is epoch 1");
        assert_eq!(fold.land(&frame(1, vec![own(2)])), epoch(1, 0), "the edit states another");
        let old = Edit::Own { epoch: 1, nonce: [0; 16], format: 3, key_hash: 0 };
        let found = Err(RootDecodeError::FormatEpoch { found: 3 });
        assert_eq!(fold.land(&frame(1, vec![old])), found);
        assert_eq!(fold, RootFold::default());
        assert_eq!(words(&fold.land(&frame(1, vec![own(1)])).expect("a birth")), "own:e=1");
        let born = fold.clone();
        assert_eq!(fold.land(&frame(2, vec![Edit::Yield { epoch: 1 }])), epoch(2, 1));
        assert_eq!(fold.land(&frame(1, vec![own(1)])), epoch(1, 1), "an own of the same epoch");
        assert_eq!(fold.land(&frame(3, vec![own(3)])), epoch(3, 1), "an own two above");
        let unfolded: Vec<Edit> = sixteen().into_iter().filter(|edit| !folded(edit)).collect();
        assert_eq!(unfolded.len(), 9);
        for edit in unfolded {
            let refused = Err(RootDecodeError::UnfoldedKind { tag: edit.tag() });
            let segment = Edit::Segment { upto: 5 };
            assert_eq!(fold.land(&frame(1, vec![segment, edit])), refused);
        }
        assert_eq!(fold, born, "a refused frame folds no edit of its batch");
    }

    /// The words of each kind the fold takes, over one section's life: a
    /// create, a second create of its id, an image, the image that takes
    /// its place, a `ckpt` and a `drop` of a section that is not live.
    #[test]
    fn an_edits_words_are_what_the_fold_gives_of_it() {
        let mut fold = RootFold::default();
        fold.land(&frame(1, vec![own(1)])).expect("a birth");
        let create = |start| Edit::Create { section: 0, start, namespace: 16, partition: 0 };
        let ckpt =
            |section, start, adds, drops| Edit::Ckpt { section, start, floor: 0, adds, drops };
        let batch = vec![
            Edit::Counted { epoch: 0, end: 0 },
            create(1),
            create(5),
            Edit::Segment { upto: 4 },
            ckpt(0, 2, vec![image(1, 0)], vec![]),
            ckpt(0, 3, vec![image(1, 1)], vec![image(1, 0), image(1, 9)]),
            ckpt(0, 3, vec![image(1, 1)], vec![]),
            ckpt(7, 3, vec![image(1, 2)], vec![]),
            Edit::Yield { epoch: 1 },
            Edit::Drop { section: 0, end: 3, drops: vec![] },
            Edit::Drop { section: 0, end: 3, drops: vec![] },
        ];
        let lines = fold.land(&frame(1, batch)).expect("a batch");
        let wanted = "counted:e=0:end=0 create:s=0:start=1 create segment:named=4 \
                      ckpt:s=0:start=2:add=1.0.i ckpt:s=0:start=3:add=1.1.i:drop=1.0.i ckpt ckpt \
                      yield drop:s=0 drop";
        assert_eq!(words(&lines), wanted);
        assert_eq!(fold.sections.get(&0), Some(&Section::Ended));
        let dropped: Vec<String> = fold.dropped.iter().map(|object| object_word(*object)).collect();
        assert_eq!(dropped, ["1.0.i", "1.1.i", "1.9.i"]);
        assert_eq!((fold.epoch, fold.named, fold.edits_landed), (1, 4, 12));
    }

    /// A name two live sections hold: a `drop` of one section, and a `ckpt`
    /// that takes it from one, leave it named, so it is not dropped; it is
    /// dropped once the last section that names it ends.
    #[test]
    fn a_name_a_live_section_still_holds_is_not_dropped() {
        let mut fold = RootFold::default();
        fold.land(&frame(1, vec![own(1)])).expect("a birth");
        let create = |section| Edit::Create { section, start: 1, namespace: 16, partition: 0 };
        let ckpt = |section, adds, drops| Edit::Ckpt { section, start: 1, floor: 0, adds, drops };
        let (shared, other) = (image(1, 0), image(1, 1));
        let held = vec![
            create(0),
            create(1),
            create(2),
            ckpt(0, vec![shared], vec![]),
            ckpt(1, vec![shared, other], vec![]),
            ckpt(2, vec![shared], vec![]),
            Edit::Drop { section: 0, end: 1, drops: vec![] },
            ckpt(2, vec![], vec![shared]),
        ];
        fold.land(&frame(1, held)).expect("a batch");
        assert!(fold.dropped.is_empty(), "section 1 names it still: {:?}", fold.dropped);
        fold.land(&frame(1, vec![Edit::Drop { section: 1, end: 1, drops: vec![] }]))
            .expect("a drop");
        let dropped: Vec<String> = fold.dropped.iter().map(|object| object_word(*object)).collect();
        assert_eq!(dropped, ["1.0.i", "1.1.i"]);
    }

    /// What the fold keeps of an edit and no word prints: an `own`'s nonce
    /// and key hash; a section's namespace, partition and floor, which no
    /// `ckpt` lowers and which alone is a change; a name one `ckpt` drops
    /// and adds, which stays; the names a `drop` lists that no edit added.
    #[test]
    fn the_fold_keeps_each_field_an_edit_states() {
        let mut fold = RootFold::default();
        fold.land(&frame(1, vec![own(1)])).expect("a birth");
        assert_eq!((fold.nonce[15], fold.key_hash), (15, 0x1122_3344_5566_7788));
        let ckpt = |floor, adds, drops| Edit::Ckpt { section: 2, start: 3, floor, adds, drops };
        let (kept, listed) = (image(1, 0), image(1, 1));
        let batch = vec![
            Edit::Create { section: 2, start: 3, namespace: 16, partition: 5 },
            ckpt(9, vec![kept], vec![]),
            ckpt(12, vec![], vec![]),
            ckpt(7, vec![kept], vec![kept]),
        ];
        let lines = fold.land(&frame(1, batch)).expect("a batch");
        assert_eq!(words(&lines[2..]), "ckpt:s=2:start=3 ckpt", "a floor raised, then a lower one");
        let objects = BTreeSet::from([kept]);
        let live = Section::Live { start: 3, floor: 12, namespace: 16, partition: 5, objects };
        assert_eq!(fold.sections.get(&2), Some(&live));
        assert!(fold.dropped.is_empty(), "a section names it still");
        let drop = Edit::Drop { section: 2, end: 4, drops: vec![listed] };
        fold.land(&frame(1, vec![drop])).expect("a drop");
        assert_eq!(fold.dropped, BTreeSet::from([kept, listed]));
    }

    /// The rows the fold keeps: the last whose end is below every live
    /// section's start and those after it, one row an end. A row whose end
    /// is a start is not below it.
    #[test]
    fn the_fold_keeps_the_counted_rows_a_window_still_needs() {
        let mut fold = RootFold::default();
        fold.land(&frame(1, vec![own(1)])).expect("a birth");
        let create = Edit::Create { section: 0, start: 5, namespace: 16, partition: 0 };
        let counted = |epoch, end| Edit::Counted { epoch, end };
        let rows = [counted(0, 2), counted(1, 4), counted(2, 5), counted(3, 7), counted(4, 7)];
        let lines = fold.land(&frame(1, [&[create][..], &rows].concat())).expect("a batch");
        let wanted = "create:s=0:start=5 counted:e=0:end=2 counted:e=1:end=4 counted:e=2:end=5 \
                      counted:e=3:end=7 counted:e=4:end=7";
        assert_eq!(words(&lines), wanted);
        let rows: Vec<(u32, u64)> = fold.counted.iter().map(|row| (row.epoch, row.end)).collect();
        assert_eq!(rows, [(1, 4), (2, 5), (4, 7)]);
        // The start moves: the row it passed is forgotten at that landing.
        let ckpt = Edit::Ckpt { section: 0, start: 8, floor: 0, adds: vec![], drops: vec![] };
        fold.land(&frame(1, vec![ckpt])).expect("a ckpt");
        assert_eq!(fold.counted, [CountedRow { epoch: 4, end: 7 }]);
    }

    /// Two whole frames past a hole that neither states durable: the cut
    /// drops them, no fold takes them, and each edit prints its kind alone.
    #[test]
    fn a_frame_behind_the_cut_prints_its_kinds_alone() {
        let mut file = encode_frame(0, 1, &[own(1)]).expect("a birth");
        let hole = file.len() as u64;
        file.extend([0xAB; 40]);
        let create = Edit::Create { section: 0, start: 1, namespace: 16, partition: 0 };
        file.extend(encode_frame(hole, 1, &[create, Edit::Yield { epoch: 1 }]).expect("a frame"));
        file.extend(encode_frame(hole, 1, &[Edit::Segment { upto: 5 }]).expect("a frame"));
        let read = read_root(&file);
        assert_eq!(read.verdict.map(|scan| (scan.end_bytes, scan.beyond.len())), Ok((hole, 2)));
        let beyond: Vec<String> = read.beyond.iter().map(|(_, lines)| words(lines)).collect();
        assert_eq!(beyond, ["create yield", "segment"]);
        assert!(read.fold.sections.is_empty(), "the fold is the kept frames'");
    }

    /// A file of two lives, read whole; cut at a torn frame; and the frame
    /// at an offset with the words the frames ahead of it give.
    #[test]
    fn a_root_file_reads_to_its_fold_and_each_frames_words() {
        let create = Edit::Create { section: 0, start: 1, namespace: 16, partition: 0 };
        let mut file = encode_frame(0, 1, &[own(1)]).expect("a birth");
        let batch_at = file.len() as u64;
        let batch = [Edit::Counted { epoch: 0, end: 0 }, create];
        file.extend(encode_frame(batch_at, 1, &batch).expect("the open's batch"));
        let own_at = file.len() as u64;
        file.extend(encode_frame(own_at, 2, &[own(2)]).expect("a second life"));
        let read = read_root(&file);
        let offsets: Vec<u64> = read.kept.iter().map(|(frame, _)| frame.at).collect();
        assert_eq!(offsets, [0, batch_at, own_at]);
        assert_eq!(words(&read.kept[1].1), "counted:e=0:end=0 create:s=0:start=1");
        assert_eq!((read.fold.epoch, read.fold.edits_landed), (2, 4));
        assert_eq!(read.verdict.map(|scan| scan.end_bytes), Ok(file.len() as u64));
        let torn = read_root(&file[..file.len() - 1]);
        assert_eq!((torn.kept.len(), torn.fold.epoch), (2, 1));
        assert_eq!(torn.verdict.map(|scan| scan.end_bytes), Ok(own_at));
        let (found, lines) = frame_at(&file, batch_at).expect("the batch");
        assert_eq!((found.at, words(&lines).as_str()), (batch_at, words(&read.kept[1].1).as_str()));
        assert_eq!(frame_at(&file, batch_at + 1), None);
        // Behind a frame the fold refuses, the words are the fold's ahead of it.
        let hold = encode_frame(batch_at, 1, &[Edit::Hold { id: 1, from: 2 }]).expect("a hold");
        let refused = [&file[..OWN_FRAME.len()], &hold, &file[OWN_FRAME.len()..own_at as usize]];
        let next = batch_at + hold.len() as u64;
        let ckpt = Edit::Ckpt { section: 0, start: 2, floor: 0, adds: vec![], drops: vec![] };
        let ckpt = encode_frame(next, 1, &[ckpt]).expect("a ckpt");
        let refused = [&refused.concat()[..], &ckpt].concat();
        let last = (refused.len() - ckpt.len()) as u64;
        assert_eq!(words(&frame_at(&refused, last).expect("the ckpt").1), "ckpt");
        assert_eq!(frame_at(&file, u64::MAX), None);
    }
}
