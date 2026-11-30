//! RFC 7386 merge-patch over validated canonical tapes (M3-S14;
//! ADR-0042 D6): the [`crate::apply::ApplyOp::Merge`] backend. Pure
//! function of (target value, patch fragment): replay re-executes it
//! from a `DocDelta` whose operand is the patch, so iteration order and
//! output bytes are part of the durable contract (L7).
//!
//! The RFC's recursive definition is realized with an explicit frame
//! stack (the L9/STYLE no-recursion rule). The stack holds at most the
//! patch's own nesting, which the validated patch bounds at `DEPTH_MAX`;
//! the merged value's nesting is the apply plan's check (ADR-0169 D3).
//! Two frame kinds:
//!
//! - `Target`: both sides are objects. The target's entries in order, kept
//!   verbatim, replaced, entered, or deleted by a `null` patch member. Each
//!   key is looked up in the patch object's key index, and a patch entry it
//!   finds is marked. The frame ends as a `Patch` frame over its marks.
//! - `Patch`: the patch's entries in order (insertion-order rule, ADR-0036).
//!   A marked one is a key the target held, kept in its place or deleted
//!   there. With no marks an object patch lands on a non-object target:
//!   `MergePatch({}, patch)`, null-valued members dropped, recursively
//!   through object chains only; arrays and scalars copy verbatim (the RFC's
//!   rule: nulls *inside* arrays survive).
//!
//! So a frame costs its entries, a binary search a target key and its bytes
//! (ADR-0217 D10), each charged to the command's meter; canonical key
//! uniqueness is preserved by construction.
//!
//! A non-object patch is always a literal replacement at the selected
//! value. Member deletion occurs only while merging a null-valued member
//! from an object patch, exactly where the RFC defines it.

use std::collections::BTreeMap;

use crate::apply::ApplyError;
use crate::cursor::{EntryRange, KeyIndex, MatchObj, MatchObjIter, MatchValue, TapeRange};
use crate::emit::CONTAINER_OPEN_LEN;
use crate::limits::DEPTH_MAX;
use crate::path::{EntryMeter, append_charge, blocks_of};
use crate::tape::{Dict, TAG_NULL, TAG_OBJ, read_value, skip_value};

/// Bits a word of marks holds.
const MARKS_PER_WORD: usize = u64::BITS as usize;

/// `MergePatch` against an **absent** target (ADR-0042 D6): object
/// patches merge into `{}` (nulls stripped through object chains);
/// everything else is literal. Appends canonical body bytes to `out`.
#[allow(clippy::disallowed_methods, reason = "raw: the request's own operand, once a command")]
pub(crate) fn merge_absent(patch: &[u8], out: &mut Vec<u8>) {
    struct Open {
        off: usize,
        end: usize,
        header_at: usize,
    }
    if patch[0] != TAG_OBJ {
        out.extend_from_slice(patch);
        return;
    }
    let header_at = out.len();
    out.extend_from_slice(&OBJECT_OPEN);
    let mut stack = vec![Open { off: CONTAINER_OPEN_LEN, end: skip_value(patch, 0), header_at }];
    while let Some(top) = stack.last_mut() {
        debug_assert!(top.off <= top.end);
        if top.off == top.end {
            close_object(out, top.header_at);
            stack.pop();
            continue;
        }
        let entry_at = top.off;
        let value_at = skip_value(patch, entry_at);
        let value_end = skip_value(patch, value_at);
        top.off = value_end;
        match patch[value_at] {
            TAG_NULL => {}
            TAG_OBJ => {
                out.extend_from_slice(&patch[entry_at..value_at]);
                let header_at = out.len();
                out.extend_from_slice(&OBJECT_OPEN);
                let off = value_at + CONTAINER_OPEN_LEN;
                stack.push(Open { off, end: value_end, header_at });
                debug_assert!(stack.len() <= DEPTH_MAX, "the validated patch bounds the stack");
            }
            _ => out.extend_from_slice(&patch[entry_at..value_end]),
        }
    }
}

/// What a site's merge comes to.
pub(crate) enum Merged<'a> {
    /// The site's own bytes: no edit (ADR-0041 D8).
    Unchanged,
    /// A patch that is no object, as it is.
    Literal(&'a [u8]),
    /// At its own length: a plan holds a site's merge until it writes the
    /// output.
    Object(Box<[u8]>),
}

/// A command's patch: what its sites share. Each of its objects is indexed
/// once, when a frame first reaches it.
pub(crate) struct MergePatch<'a> {
    fragment: &'a [u8],
    root: MatchValue<'a>,
    indexes: Vec<KeyIndex<'a>>,
    /// The index of the object whose entries begin at a patch offset.
    index_at: BTreeMap<u32, usize>,
    stack: Vec<Frame<'a>>,
    /// The open `Target` frames' marks, one bit a patch entry, innermost last.
    marks: Vec<u64>,
    /// The one buffer its sites' merges are written in.
    buffer: Vec<u8>,
}

/// A bit a patch entry, at a frame's base: whether the target held its key.
#[derive(Copy, Clone)]
struct Marks {
    base: usize,
}

impl Marks {
    fn set(self, words: &mut [u64], ordinal: u32) {
        words[self.base + ordinal as usize / MARKS_PER_WORD] |= self.bit(ordinal);
    }

    fn holds(self, words: &[u64], ordinal: u32) -> bool {
        words[self.base + ordinal as usize / MARKS_PER_WORD] & self.bit(ordinal) != 0
    }

    fn bit(self, ordinal: u32) -> u64 {
        1 << (ordinal as usize % MARKS_PER_WORD)
    }
}

/// One object being written; its header, at `header_at` in the output, is
/// patched when the object closes.
enum Frame<'a> {
    Target(TargetFrame<'a>),
    Patch(PatchFrame<'a>),
}

struct TargetFrame<'a> {
    target: MatchObj<'a>,
    entries: MatchObjIter<'a>,
    patch: MatchObj<'a>,
    /// Where the patch object's entries begin in the patch.
    patch_at: u32,
    index: usize,
    marks: Marks,
    header_at: usize,
    run: Run,
}

struct PatchFrame<'a> {
    patch: MatchObj<'a>,
    entries: MatchObjIter<'a>,
    ordinal: u32,
    marks: Option<Marks>,
    header_at: usize,
    run: Run,
}

/// The entries a frame keeps verbatim, uncopied so far: they adjoin, so one
/// copy takes them all.
#[derive(Copy, Clone, Default)]
struct Run {
    kept: Option<TapeRange>,
}

impl Run {
    fn join(&mut self, next: TapeRange) {
        let begin = self.kept.map_or(next.begin, |kept| kept.begin);
        debug_assert!(self.kept.is_none_or(|kept| kept.end == next.begin), "a run adjoins");
        self.kept = Some(TapeRange { begin, end: next.end });
    }

    /// Copies what is kept of `object`: an entry that is not kept ends a run.
    fn flush(
        &mut self,
        object: MatchObj<'_>,
        out: &mut MergeOut,
        meter: &mut EntryMeter,
    ) -> Result<(), ApplyError> {
        match self.kept.take() {
            Some(range) => out.copy(object, range, meter),
            None => Ok(()),
        }
    }
}

/// What a frame's step leaves to the stack.
enum Step<'a> {
    Next,
    /// An object of the patch meets a target value, or none.
    Enter {
        target: Option<MatchObj<'a>>,
        patch: MatchObj<'a>,
        patch_at: u32,
    },
    /// The target's entries are passed: the patch's follow.
    Append(PatchFrame<'a>),
    Close,
}

/// A merge's output, bounded before a byte is written.
struct MergeOut {
    bytes: Vec<u8>,
    bytes_max: usize,
}

impl MergeOut {
    fn admit(&self, added: usize) -> Result<(), ApplyError> {
        if added > self.bytes_max - self.bytes.len() {
            return Err(ApplyError::TooLarge);
        }
        Ok(())
    }

    /// An object header with a placeholder length, patched at its close.
    fn open_object(&mut self, meter: &mut EntryMeter) -> Result<usize, ApplyError> {
        self.admit(OBJECT_OPEN.len())?;
        meter.charge(append_charge(self.bytes.len(), OBJECT_OPEN.len()))?;
        let header_at = self.bytes.len();
        self.bytes.extend_from_slice(&OBJECT_OPEN);
        Ok(header_at)
    }

    #[allow(clippy::disallowed_methods, reason = "raw: each byte copied is charged")]
    fn copy(
        &mut self,
        object: MatchObj<'_>,
        range: TapeRange,
        meter: &mut EntryMeter,
    ) -> Result<(), ApplyError> {
        self.admit((range.end - range.begin) as usize)?;
        Ok(object.copy_range_into(range, &mut self.bytes, meter)?)
    }
}

const OBJECT_OPEN: [u8; CONTAINER_OPEN_LEN] = [TAG_OBJ, 0, 0, 0];

fn close_object(out: &mut [u8], header_at: usize) {
    let body_len = out.len() - header_at - CONTAINER_OPEN_LEN;
    debug_assert!(body_len < 1 << 24, "the document byte cap bounds every u24");
    let bytes = (body_len as u32).to_le_bytes();
    out[header_at + 1..header_at + CONTAINER_OPEN_LEN].copy_from_slice(&bytes[..3]);
}

/// Where an entry lies, of a read that answers it on the tape alone.
pub(crate) fn on_tape<T>(located: Option<T>) -> T {
    located.expect("a plan reads the plain tape, where every entry it finds lies somewhere")
}

fn whole(entry: EntryRange) -> TapeRange {
    TapeRange { begin: entry.key.begin, end: entry.value.end }
}

/// The patch's root, from the fragment the command carries.
#[allow(clippy::disallowed_methods, reason = "raw: the request's own operand, once a command")]
fn patch_root(fragment: &[u8]) -> MatchValue<'_> {
    MatchValue::of_tape(read_value(fragment, Dict::empty(), 0).0)
}

impl<'a> MergePatch<'a> {
    /// Over a whole canonical fragment: plain form, never interned.
    pub(crate) fn new(fragment: &'a [u8]) -> MergePatch<'a> {
        MergePatch {
            fragment,
            root: patch_root(fragment),
            indexes: Vec::new(),
            index_at: BTreeMap::new(),
            stack: Vec::new(),
            marks: Vec::new(),
            buffer: Vec::new(),
        }
    }

    /// `MergePatch(site, patch)` as canonical body bytes. `site_bytes` is the
    /// site's own length and `bytes_max` the replacement bytes its command may
    /// still plan: a merge longer than both is neither the site's bytes nor
    /// admitted, so it is refused as it passes them, and one that changed the
    /// site and is longer than `bytes_max` once it is whole. `last` is a site whose
    /// edit leaves the command no merge behind it.
    pub(crate) fn merge(
        &mut self,
        site: MatchValue<'a>,
        site_bytes: usize,
        bytes_max: usize,
        last: bool,
        meter: &mut EntryMeter,
    ) -> Result<Merged<'a>, ApplyError> {
        let MatchValue::Obj(patch) = self.root else {
            meter.charge(blocks_of(self.fragment.len()))?;
            if unchanged(site, self.fragment) {
                return Ok(Merged::Unchanged);
            }
            return Ok(Merged::Literal(self.fragment));
        };
        let target = object_of(site);
        // Each of the site's bytes and each of the patch's is written at most
        // once, the header of two objects once for both.
        let whole = match target {
            Some(_) => site_bytes.saturating_add(self.fragment.len() - CONTAINER_OPEN_LEN),
            None => self.fragment.len(),
        };
        let mut out = self.open_buffer(whole, bytes_max.max(site_bytes));
        self.stack.clear();
        self.marks.clear();
        self.enter(target, patch, CONTAINER_OPEN_LEN as u32, &mut out, meter)?;
        self.run(&mut out, meter)?;
        let merged = if unchanged(site, &out.bytes) {
            Merged::Unchanged
        } else if out.bytes.len() > bytes_max {
            // Within the site's own length, past what the plan may hold:
            // refused before its copy (ADR-0217 D9).
            return Err(ApplyError::TooLarge);
        } else if last {
            // Nothing is written behind it: the one site most commands have
            // is not copied.
            return Ok(Merged::Object(out.bytes.into_boxed_slice()));
        } else {
            // Copied out: a patch can strip to far less than it is, and what
            // a site reserves is the next one's too.
            Merged::Object(out.bytes.as_slice().into())
        };
        self.buffer = out.bytes;
        Ok(merged)
    }

    /// The buffer, with `whole` bytes of it reserved up to the bound. It grows
    /// by doubling, so that sites each longer than the last do not reserve a
    /// buffer each.
    fn open_buffer(&mut self, whole: usize, bytes_max: usize) -> MergeOut {
        let reserved = whole.min(bytes_max);
        let mut bytes = core::mem::take(&mut self.buffer);
        bytes.clear();
        if bytes.capacity() < reserved {
            let doubled = bytes.capacity().saturating_mul(2).min(bytes_max);
            // The outgrown buffer is freed first: one is held at a time.
            bytes = Vec::new();
            bytes.reserve_exact(reserved.max(doubled));
        }
        MergeOut { bytes, bytes_max }
    }

    fn run(&mut self, out: &mut MergeOut, meter: &mut EntryMeter) -> Result<(), ApplyError> {
        while let Some(frame) = self.stack.last_mut() {
            let step = match frame {
                Frame::Target(frame) => {
                    target_step(frame, &self.indexes, &mut self.marks, out, meter)?
                }
                Frame::Patch(frame) => patch_step(frame, &self.marks, out, meter)?,
            };
            match step {
                Step::Next => {}
                Step::Enter { target, patch, patch_at } => {
                    self.enter(target, patch, patch_at, out, meter)?;
                }
                Step::Append(next) => *frame = Frame::Patch(next),
                Step::Close => {
                    if let Some(Frame::Patch(closed)) = self.stack.pop() {
                        close_object(&mut out.bytes, closed.header_at);
                        // Its children closed first: its marks are the last.
                        if let Some(marks) = closed.marks {
                            self.marks.truncate(marks.base);
                        }
                    }
                }
            }
        }
        debug_assert!(self.marks.is_empty(), "each frame returns its marks");
        Ok(())
    }

    /// Opens an object of the output: `patch` over a target object, or over
    /// none.
    fn enter(
        &mut self,
        target: Option<MatchObj<'a>>,
        patch: MatchObj<'a>,
        patch_at: u32,
        out: &mut MergeOut,
        meter: &mut EntryMeter,
    ) -> Result<(), ApplyError> {
        debug_assert!(self.stack.len() < DEPTH_MAX, "the validated patch bounds the frame stack");
        let header_at = out.open_object(meter)?;
        let frame = match target {
            None => Frame::Patch(PatchFrame {
                patch,
                entries: patch.entries(),
                ordinal: 0,
                marks: None,
                header_at,
                run: Run::default(),
            }),
            Some(target) => {
                let index = self.index_of(patch, patch_at, meter)?;
                let marks = Marks { base: self.marks.len() };
                #[allow(clippy::disallowed_methods, reason = "raw: O(1), an index's own length")]
                let words = self.indexes[index].count().div_ceil(MARKS_PER_WORD);
                self.marks.resize(marks.base + words, 0);
                Frame::Target(TargetFrame {
                    target,
                    entries: target.entries(),
                    patch,
                    patch_at,
                    index,
                    marks,
                    header_at,
                    run: Run::default(),
                })
            }
        };
        self.stack.push(frame);
        Ok(())
    }

    fn index_of(
        &mut self,
        patch: MatchObj<'a>,
        patch_at: u32,
        meter: &mut EntryMeter,
    ) -> Result<usize, ApplyError> {
        if let Some(&index) = self.index_at.get(&patch_at) {
            return Ok(index);
        }
        #[allow(clippy::disallowed_methods, reason = "raw: the index charges its keys' compares")]
        let index = patch.key_index(meter)?;
        self.indexes.push(on_tape(index));
        let slot = self.indexes.len() - 1;
        self.index_at.insert(patch_at, slot);
        Ok(slot)
    }
}

/// Whether a merge came to its site's own bytes.
#[allow(clippy::disallowed_methods, reason = "raw: a compare of the bytes the merge charged")]
fn unchanged(site: MatchValue<'_>, merged: &[u8]) -> bool {
    site.is_written_as(merged)
}

fn object_of(value: MatchValue<'_>) -> Option<MatchObj<'_>> {
    match value {
        MatchValue::Obj(object) => Some(object),
        MatchValue::Null
        | MatchValue::Bool(_)
        | MatchValue::I64(_)
        | MatchValue::F64(_)
        | MatchValue::Str(_)
        | MatchValue::Arr(_) => None,
    }
}

/// One target entry: kept, replaced, entered or deleted as the patch says.
fn target_step<'a>(
    frame: &mut TargetFrame<'a>,
    indexes: &[KeyIndex<'a>],
    marks: &mut [u64],
    out: &mut MergeOut,
    meter: &mut EntryMeter,
) -> Result<Step<'a>, ApplyError> {
    #[allow(clippy::disallowed_methods, reason = "raw: each entry is charged")]
    let entry = frame.entries.next_located(meter)?;
    let Some((key, value, at)) = entry else {
        frame.run.flush(frame.target, out, meter)?;
        return Ok(Step::Append(PatchFrame {
            patch: frame.patch,
            entries: frame.patch.entries(),
            ordinal: 0,
            marks: Some(frame.marks),
            header_at: frame.header_at,
            run: Run::default(),
        }));
    };
    let at = on_tape(at);
    #[allow(clippy::disallowed_methods, reason = "raw: each probe is charged")]
    let found = indexes[frame.index].find(key, meter)?;
    let Some((ordinal, patched, patched_at)) = found else {
        frame.run.join(whole(at));
        return Ok(Step::Next);
    };
    frame.marks.set(marks, ordinal);
    match patched {
        // A null patch member deletes the target member.
        MatchValue::Null => {
            frame.run.flush(frame.target, out, meter)?;
            Ok(Step::Next)
        }
        MatchValue::Obj(patch) => {
            frame.run.join(at.key);
            frame.run.flush(frame.target, out, meter)?;
            let patch_at = frame.patch_at + patched_at.begin + CONTAINER_OPEN_LEN as u32;
            Ok(Step::Enter { target: object_of(value), patch, patch_at })
        }
        MatchValue::Bool(_)
        | MatchValue::I64(_)
        | MatchValue::F64(_)
        | MatchValue::Str(_)
        | MatchValue::Arr(_) => {
            frame.run.join(at.key);
            frame.run.flush(frame.target, out, meter)?;
            out.copy(frame.patch, patched_at, meter)?;
            Ok(Step::Next)
        }
    }
}

/// One patch entry no target key found: appended, entered, or a null dropped.
fn patch_step<'a>(
    frame: &mut PatchFrame<'a>,
    marks: &[u64],
    out: &mut MergeOut,
    meter: &mut EntryMeter,
) -> Result<Step<'a>, ApplyError> {
    #[allow(clippy::disallowed_methods, reason = "raw: each entry is charged")]
    let entry = frame.entries.next_located(meter)?;
    let Some((_, value, at)) = entry else {
        frame.run.flush(frame.patch, out, meter)?;
        return Ok(Step::Close);
    };
    let at = on_tape(at);
    let ordinal = frame.ordinal;
    frame.ordinal += 1;
    if frame.marks.is_some_and(|held| held.holds(marks, ordinal)) {
        frame.run.flush(frame.patch, out, meter)?;
        return Ok(Step::Next);
    }
    match value {
        // A null introduces nothing on an absent key.
        MatchValue::Null => {
            frame.run.flush(frame.patch, out, meter)?;
            Ok(Step::Next)
        }
        MatchValue::Obj(patch) => {
            frame.run.join(at.key);
            frame.run.flush(frame.patch, out, meter)?;
            // It meets no target, so it is never indexed.
            Ok(Step::Enter { target: None, patch, patch_at: 0 })
        }
        MatchValue::Bool(_)
        | MatchValue::I64(_)
        | MatchValue::F64(_)
        | MatchValue::Str(_)
        | MatchValue::Arr(_) => {
            frame.run.join(whole(at));
            Ok(Step::Next)
        }
    }
}

#[cfg(test)]
#[allow(clippy::disallowed_methods, reason = "test-only: each merge starts its own entry meter")]
mod tests {
    use std::cell::Cell;

    use proptest::prelude::*;
    use proptest::test_runner::TestRunner;

    use super::{MergePatch, Merged, merge_absent};
    use crate::apply::ApplyError;
    use crate::limits::{DOC_BYTES_MAX, PATH_WALK_ENTRIES_MAX};
    use crate::merge_frozen;
    use crate::model::{self, Value};
    use crate::path::{EntryMeter, EvalError};
    use crate::tape::TapeDoc;

    /// What a merge is charged, from the rule's rows alone: recursion over the
    /// model, a depth of at most `DEPTH_MAX`.
    #[derive(Default)]
    struct Rule {
        charged: u64,
        /// Frames by kind, for the engagement check: an object over an object,
        /// over anything else, and an index used again.
        merged: u64,
        stripped: u64,
        reused: u64,
        indexed: Vec<*const Value>,
    }

    fn blocks(key: &str) -> u64 {
        (key.len() as u64).div_ceil(64).max(1)
    }

    fn probes(entries: usize) -> u64 {
        (entries as f64 + 1.0).log2().ceil() as u64
    }

    impl Rule {
        /// One site's merge that wrote `written` bytes.
        fn site(&mut self, target: &Value, patch: &Value, written: usize) {
            if let Value::Obj(_) = patch {
                self.frame(target, patch);
            }
            self.charged += (written as u64).div_ceil(64);
        }

        fn frame(&mut self, target: &Value, patch: &Value) {
            let Value::Obj(entries) = patch else { return };
            let Value::Obj(members) = target else { return self.strip(patch) };
            self.merged += 1;
            let probes = probes(entries.len());
            if self.indexed.contains(&std::ptr::from_ref(patch)) {
                self.reused += 1;
            } else {
                self.indexed.push(patch);
                self.charged += entries.iter().map(|(key, _)| probes * blocks(key)).sum::<u64>();
            }
            for (key, value) in members {
                self.charged += 1 + probes * blocks(key);
                if let Some((_, patched)) = entries.iter().find(|(name, _)| name == key) {
                    self.frame(value, patched);
                }
            }
            for (key, value) in entries {
                self.charged += 1;
                if members.iter().all(|(name, _)| name != key) {
                    self.strip(value);
                }
            }
        }

        fn strip(&mut self, value: &Value) {
            let Value::Obj(entries) = value else { return };
            self.stripped += 1;
            self.charged += entries.len() as u64;
            for (_, value) in entries {
                self.strip(value);
            }
        }
    }

    fn fragment(value: &Value) -> Vec<u8> {
        model::encode_fragment(value).expect("the model encodes")
    }

    /// One site's merge, with sites behind it, and what it spent: its bytes,
    /// the site's own when it came to them.
    fn merged<'a>(
        patch: &mut MergePatch<'a>,
        target: &'a [u8],
        bytes_max: usize,
    ) -> (Result<Vec<u8>, ApplyError>, u64) {
        let site = &target[crate::HEADER_LEN..];
        let root = TapeDoc::from_bytes(target).expect("a valid document").root();
        let mut meter = EntryMeter::new();
        let merged = patch.merge(root, site.len(), bytes_max, false, &mut meter);
        let bytes = merged.map(|merged| match merged {
            Merged::Unchanged => site.to_vec(),
            Merged::Literal(bytes) => bytes.to_vec(),
            Merged::Object(bytes) => {
                assert_ne!(&bytes[..], site, "an unchanged merge is told apart");
                bytes.into_vec()
            }
        });
        (bytes, PATH_WALK_ENTRIES_MAX - meter.left())
    }

    /// The oracle's bytes.
    fn searched(target: &[u8], patch: &[u8]) -> Vec<u8> {
        let mut out = Vec::new();
        merge_frozen::merge_value(&target[crate::HEADER_LEN..], 0, patch, &mut out);
        out
    }

    /// No seed is written into the tree by a planted red.
    fn cases(cases: u32) -> ProptestConfig {
        ProptestConfig { cases, failure_persistence: None, ..ProptestConfig::default() }
    }

    fn arb_key() -> impl Strategy<Value = String> {
        prop_oneof![
            4 => prop::sample::select(vec!["a", "b", "c", "d", ""]).prop_map(String::from),
            // Keys past a block, alike but for their last byte.
            1 => prop::sample::select(vec!["x", "y"]).prop_map(|last| "k".repeat(70) + last),
        ]
    }

    fn arb_value() -> impl Strategy<Value = Value> {
        let leaf = prop_oneof![
            2 => Just(Value::Null),
            1 => (0i64..2).prop_map(Value::I64),
            1 => Just(Value::F64(0.5)),
            1 => Just(Value::Bool(true)),
            1 => Just(Value::Str("s".repeat(90))),
        ];
        // An object's entries in an order of the generator's, not the map's.
        fn object(
            key: impl Strategy<Value = String>,
            value: impl Strategy<Value = Value>,
            len: core::ops::Range<usize>,
        ) -> impl Strategy<Value = Value> {
            let entries = prop::collection::btree_map(key, value, len);
            (entries, any::<u16>()).prop_map(|(entries, turn)| {
                let mut entries: Vec<_> = entries.into_iter().collect();
                let turn = turn as usize % entries.len().max(1);
                entries.rotate_left(turn);
                Value::Obj(entries)
            })
        }
        // A wide object's entries fill words of marks.
        let wide = object((0..150u32).prop_map(|n| format!("w{n}")), leaf.clone(), 70..150);
        let leaf = prop_oneof![9 => leaf, 1 => wide];
        leaf.prop_recursive(4, 64, 8, |inner| {
            prop_oneof![
                6 => object(arb_key(), inner.clone(), 0..8),
                1 => prop::collection::vec(inner, 0..4).prop_map(Value::Arr),
            ]
        })
    }

    /// Over generated targets and patches the linear merge writes the searched
    /// one's bytes and spends what the rule comes to, a patch's second site
    /// with its indexes built.
    #[test]
    fn a_linear_merge_writes_the_searched_merges_bytes() {
        let frames = Cell::new([0u64; 3]);
        let mut runner = TestRunner::new(cases(1024));
        let values = (arb_value(), arb_value(), arb_value());
        let checked = runner.run(&values, |(first, second, patch)| {
            let fragment = fragment(&patch);
            let targets = [&first, &second, &first]
                .map(|target| (target, model::encode(target).expect("the model encodes")));
            let mut rule = Rule::default();
            let mut merge = MergePatch::new(&fragment);
            for (target, bytes) in &targets {
                let want = searched(bytes, &fragment);
                let before = rule.charged;
                rule.site(target, &patch, want.len());
                let (wrote, spent) = merged(&mut merge, bytes, DOC_BYTES_MAX);
                prop_assert_eq!(wrote.expect("a small merge fits"), want, "the merge's bytes");
                prop_assert_eq!(spent, rule.charged - before, "the merge's entries charged");
            }
            let [merged, stripped, reused] = frames.get();
            frames.set([merged + rule.merged, stripped + rule.stripped, reused + rule.reused]);
            Ok(())
        });
        checked.unwrap_or_else(|failure| panic!("{failure}\n{runner}"));
        for (kind, count) in ["merged", "stripped", "reused"].iter().zip(frames.get()) {
            assert!(count > 0, "VACUOUS: no generated merge had a {kind} frame");
        }
    }

    /// The merge of a patch into nothing is the searched one's, charged none.
    #[test]
    fn a_merge_into_nothing_writes_the_searched_merges_bytes() {
        let mut runner = TestRunner::new(cases(1024));
        let checked = runner.run(&arb_value(), |patch| {
            let fragment = fragment(&patch);
            let (mut wrote, mut want) = (vec![7], vec![7]);
            merge_absent(&fragment, &mut wrote);
            merge_frozen::merge_absent(&fragment, &mut want);
            prop_assert_eq!(wrote, want);
            Ok(())
        });
        checked.unwrap_or_else(|failure| panic!("{failure}\n{runner}"));
    }

    /// `count` members of 12 tape bytes.
    fn members(prefix: char, count: usize, value: i64) -> Value {
        let entry = |n| (format!("{prefix}{n:09}"), Value::I64(value));
        Value::Obj((0..count).map(entry).collect())
    }

    /// 20,000 keys a side. Disjoint: 15 probes a key of each side, an entry a
    /// key of each, and 480,004 bytes. Equal: the patch's values in the
    /// target's places, 240,004 bytes.
    #[test]
    fn a_merge_of_many_keys_is_charged_its_entries_probes_and_bytes() {
        const KEYS: usize = 20_000;
        let patch = fragment(&members('p', KEYS, 1));
        for (prefix, entries, charged) in [('t', 2 * KEYS, 647_501), ('p', KEYS, 643_751)] {
            let target = model::encode(&members(prefix, KEYS, 0)).expect("the model encodes");
            let (wrote, spent) = merged(&mut MergePatch::new(&patch), &target, DOC_BYTES_MAX);
            assert_eq!(wrote.expect("the merge fits").len(), 4 + 12 * entries);
            assert_eq!(spent, charged, "entries charged");
        }
    }

    /// A merge is bounded as it is written: one byte short of its output is
    /// refused, and one that comes to its site's bytes is admitted whatever is
    /// left, as it plans no edit.
    #[test]
    fn a_merge_past_the_bytes_left_is_refused_unless_it_changes_nothing() {
        let target = model::encode(&members('t', 8, 0)).expect("the model encodes");
        let site = target.len() - crate::HEADER_LEN;
        let patch = fragment(&members('p', 8, 1));
        let whole = 2 * site - 4;
        let at = |bytes_max| merged(&mut MergePatch::new(&patch), &target, bytes_max).0;
        assert_eq!(at(whole).expect("it fits").len(), whole);
        assert_eq!(at(whole - 1), Err(ApplyError::TooLarge));
        assert_eq!(at(0), Err(ApplyError::TooLarge));
        let empty = fragment(&Value::Obj(Vec::new()));
        let (unchanged, _) = merged(&mut MergePatch::new(&empty), &target, 0);
        assert_eq!(unchanged.expect("no edit"), target[crate::HEADER_LEN..]);
    }

    /// A merge whose last write is an object's header is refused at each
    /// length short of it, the header's own bytes as a copy's.
    #[test]
    fn a_merge_is_refused_at_every_length_short_of_its_own() {
        let patched = |members: Vec<(&str, Value)>| {
            Value::Obj(members.into_iter().map(|(key, value)| (key.into(), value)).collect())
        };
        let empty = || Value::Obj(Vec::new());
        let one = || patched(vec![("z", Value::I64(1))]);
        for (target, patch) in [
            (empty(), patched(vec![("o", empty())])),
            (patched(vec![("o", one())]), patched(vec![("o", patched(vec![("z", Value::Null)]))])),
            (one(), patched(vec![("o", patched(vec![("i", empty())]))])),
        ] {
            let (target, patch) =
                (model::encode(&target).expect("the model encodes"), fragment(&patch));
            let whole = searched(&target, &patch);
            let at = |bytes_max| merged(&mut MergePatch::new(&patch), &target, bytes_max).0;
            assert_eq!(at(whole.len()).as_ref(), Ok(&whole));
            for short in 0..whole.len() {
                // One within the site's own length is written whole, then refused.
                let want = Err(ApplyError::TooLarge);
                assert_eq!(at(short), want, "{short} bytes left of {}", whole.len());
            }
        }
    }

    /// A spent meter stops a merge at whichever charge it meets.
    #[test]
    fn a_merge_is_refused_at_the_charge_that_spends_the_meter() {
        let target = model::encode(&members('t', 8, 0)).expect("the model encodes");
        let patch = fragment(&members('p', 8, 1));
        let root = TapeDoc::from_bytes(&target).expect("a valid document").root();
        let (_, total) = merged(&mut MergePatch::new(&patch), &target, DOC_BYTES_MAX);
        assert_eq!(total, 4 * 8 + 8 * (1 + 4) + 8 + 4, "entries charged");
        for limit in 0..=total {
            let mut meter = EntryMeter::with_limit(limit);
            let merged =
                MergePatch::new(&patch).merge(root, target.len(), DOC_BYTES_MAX, true, &mut meter);
            let refused = matches!(merged, Err(ApplyError::Eval(EvalError::TooManyEntries)));
            assert_eq!(refused, limit < total, "a limit of {limit}");
        }
    }
}
