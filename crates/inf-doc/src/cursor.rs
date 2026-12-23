//! Form-agnostic reads (ADR-0036 D1): one value/object/array over both
//! physical forms, so no reader knows which form a document is in. Enum
//! dispatch, not `dyn` — two inlined arms, no hot-path vtables
//! (INFINITY_STYLE §Performance).
//!
//! Two tiers (ADR-0217 D8). The raw cursors (`DocValue`, `ObjCursor`,
//! `ArrCursor`) read uncharged: they are the crate's own, for uses that are
//! one pass over one body a command, and each of their functions is a lint
//! outside those uses (`scripts/check-raw-tier.sh`). A command reads through
//! the views ([`MatchValue`], [`MatchObj`], [`MatchArr`], [`MatchStr`]):
//! every read of theirs that loops takes the command's [`EntryMeter`] and
//! charges it, and what they give free is O(1) on both forms.

use core::cmp::Ordering;

use crate::arena;
use crate::path::{EntryMeter, EvalError, append_charge, blocks_of, compare_charge, table_charge};
use crate::tape::{self, Dict, DocStr, ValueRef, read_value};

/// A document value behind either physical form.
#[derive(Copy, Clone, Debug)]
pub(crate) enum DocValue<'a> {
    Null,
    Bool(bool),
    I64(i64),
    F64(f64),
    Str(DocStr<'a>),
    Obj(ObjCursor<'a>),
    Arr(ArrCursor<'a>),
}

impl<'a> DocValue<'a> {
    #[inline]
    pub(crate) fn of_tape(v: ValueRef<'a>) -> DocValue<'a> {
        match v {
            ValueRef::Null => DocValue::Null,
            ValueRef::Bool(b) => DocValue::Bool(b),
            ValueRef::I64(i) => DocValue::I64(i),
            ValueRef::F64(f) => DocValue::F64(f),
            ValueRef::Str(s) => DocValue::Str(s),
            ValueRef::Obj(o) => DocValue::Obj(ObjCursor::Tape(o)),
            ValueRef::Arr(a) => DocValue::Arr(ArrCursor::Tape(a)),
        }
    }
}

#[derive(Copy, Clone, Debug)]
pub(crate) enum ObjCursor<'a> {
    Tape(tape::ObjRef<'a>),
    Arena(arena::ObjRef<'a>),
}

impl<'a> ObjCursor<'a> {
    pub(crate) fn is_empty(&self) -> bool {
        match self {
            ObjCursor::Tape(o) => o.is_empty(),
            ObjCursor::Arena(o) => o.is_empty(),
        }
    }

    /// Entry count, the tape's walk stopped one entry past `entries_max`.
    pub(crate) fn count_within(&self, entries_max: u64) -> u64 {
        match self {
            ObjCursor::Tape(o) => o.count_within(entries_max),
            ObjCursor::Arena(o) => o.len() as u64,
        }
    }

    pub(crate) fn iter(&self) -> ObjEntries<'a> {
        match self {
            ObjCursor::Tape(o) => ObjEntries::Tape(o.iter()),
            ObjCursor::Arena(o) => ObjEntries::Arena(o.iter()),
        }
    }
}

#[derive(Clone, Debug)]
pub(crate) enum ObjEntries<'a> {
    Tape(tape::ObjIter<'a>),
    Arena(arena::ObjIter<'a>),
}

impl<'a> Iterator for ObjEntries<'a> {
    type Item = (DocStr<'a>, DocValue<'a>);

    fn next(&mut self) -> Option<Self::Item> {
        match self {
            ObjEntries::Tape(it) => it.next().map(|(k, v)| (k, DocValue::of_tape(v))),
            ObjEntries::Arena(it) => it.next(),
        }
    }
}

impl<'a> ObjEntries<'a> {
    /// The next entry's value, its key unread.
    #[inline]
    pub(crate) fn next_value(&mut self) -> Option<DocValue<'a>> {
        match self {
            ObjEntries::Tape(it) => it.next_value().map(DocValue::of_tape),
            ObjEntries::Arena(it) => it.next_value(),
        }
    }

    /// The table entries the next key's read passes: none but on an interned
    /// tape.
    #[inline]
    pub(crate) fn table_ahead(&self) -> u64 {
        match self {
            ObjEntries::Tape(it) => it.table_ahead(),
            ObjEntries::Arena(_) => 0,
        }
    }

    /// The next entry, with where it lies on the tape.
    #[inline(always)]
    pub(crate) fn next_located(
        &mut self,
    ) -> Option<(DocStr<'a>, DocValue<'a>, Option<EntryRange>)> {
        match self {
            ObjEntries::Tape(it) => {
                it.next_located().map(|(key, value, [begin, value_at, end])| {
                    let at = EntryRange {
                        key: TapeRange::of(begin, value_at),
                        value: TapeRange::of(value_at, end),
                    };
                    (key, DocValue::of_tape(value), Some(at))
                })
            }
            ObjEntries::Arena(it) => it.next().map(|(key, value)| (key, value, None)),
        }
    }
}

#[derive(Copy, Clone, Debug)]
pub(crate) enum ArrCursor<'a> {
    Tape(tape::ArrRef<'a>),
    Arena(arena::ArrRef<'a>),
}

impl<'a> ArrCursor<'a> {
    pub(crate) fn is_empty(&self) -> bool {
        match self {
            ArrCursor::Tape(a) => a.is_empty(),
            ArrCursor::Arena(a) => a.is_empty(),
        }
    }

    /// The element at `ordinal`, and the entries a walk from the start passes
    /// to it, or the whole array's when it has none. The tape's walk stops
    /// one entry past `entries_max`; the arena reports what that walk passes.
    pub(crate) fn index_within(
        &self,
        ordinal: u64,
        entries_max: u64,
    ) -> (Option<DocValue<'a>>, u64) {
        match self {
            ArrCursor::Tape(a) => {
                let (value, passed) = a.index_within(ordinal, entries_max);
                (value.map(DocValue::of_tape), passed)
            }
            ArrCursor::Arena(a) => a.index_within(ordinal),
        }
    }

    /// [`Self::index_within`], with where the element lies on the tape.
    pub(crate) fn locate_within(
        &self,
        ordinal: u64,
        entries_max: u64,
    ) -> (Option<(DocValue<'a>, Option<TapeRange>)>, u64) {
        match self {
            ArrCursor::Tape(a) => {
                let (found, passed) = a.locate_within(ordinal, entries_max);
                let located = found.map(|(value, [begin, end])| {
                    (DocValue::of_tape(value), Some(TapeRange::of(begin, end)))
                });
                (located, passed)
            }
            ArrCursor::Arena(a) => {
                let (found, passed) = a.index_within(ordinal);
                (found.map(|value| (value, None)), passed)
            }
        }
    }

    pub(crate) fn iter(&self) -> ArrEntries<'a> {
        match self {
            ArrCursor::Tape(a) => ArrEntries::Tape(a.iter()),
            ArrCursor::Arena(a) => ArrEntries::Arena(a.iter()),
        }
    }
}

#[derive(Clone, Debug)]
pub(crate) enum ArrEntries<'a> {
    Tape(tape::ArrIter<'a>),
    Arena(arena::ArrIter<'a>),
}

impl<'a> Iterator for ArrEntries<'a> {
    type Item = DocValue<'a>;

    fn next(&mut self) -> Option<Self::Item> {
        match self {
            ArrEntries::Tape(it) => it.next().map(DocValue::of_tape),
            ArrEntries::Arena(it) => it.next(),
        }
    }
}

// ---- where a value lies: a plan's and a merge's (ADR-0217 D8) --------------------

/// Where bytes of a tape container lie: offsets from its first entry,
/// half-open. Two integers that index nothing: the container they came from
/// alone copies them, charged.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub(crate) struct TapeRange {
    pub(crate) begin: u32,
    pub(crate) end: u32,
}

impl TapeRange {
    /// A container's extent is a u24 length, so both offsets fit.
    fn of(begin: usize, end: usize) -> TapeRange {
        debug_assert!(begin <= end);
        TapeRange { begin: begin as u32, end: end as u32 }
    }
}

/// Where an object's entry lies: its key, and its value right behind it.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub(crate) struct EntryRange {
    pub(crate) key: TapeRange,
    pub(crate) value: TapeRange,
}

/// Appends a range of a container's own extent to `out`, the blocks `out`
/// grows by charged.
fn copy_extent(
    extent: &[u8],
    range: TapeRange,
    out: &mut Vec<u8>,
    meter: &mut EntryMeter,
) -> Result<(), EvalError> {
    let bytes = &extent[range.begin as usize..range.end as usize];
    meter.charge(append_charge(out.len(), bytes.len()))?;
    out.extend_from_slice(bytes);
    Ok(())
}

// ---- the read layer: views that charge the command's meter (ADR-0217 D8) ---------

/// A document value as a command reads it.
///
/// A copy is a borrow's: it reads no entry and starts no meter. It has no
/// `==` and no hash, each of which would read a whole value free, and the raw
/// value behind it is not to be named.
///
/// ```compile_fail,E0369
/// fn same(a: inf_doc::MatchValue<'_>, b: inf_doc::MatchValue<'_>) -> bool {
///     a == b
/// }
/// ```
/// ```compile_fail,E0277
/// fn hashed<T: core::hash::Hash>() {}
/// hashed::<inf_doc::MatchValue<'static>>();
/// ```
/// ```compile_fail,E0603
/// use inf_doc::cursor::DocValue;
/// ```
/// ```compile_fail,E0432
/// use inf_doc::DocValue;
/// ```
#[derive(Copy, Clone)]
pub enum MatchValue<'a> {
    Null,
    Bool(bool),
    I64(i64),
    F64(f64),
    Str(MatchStr<'a>),
    Obj(MatchObj<'a>),
    Arr(MatchArr<'a>),
}

/// An evaluation keeps one a match, for the whole command.
const MATCH_VALUE_BYTES_MAX: usize = 48;
const _: () =
    assert!(size_of::<MatchValue<'_>>() <= MATCH_VALUE_BYTES_MAX, "a kept value fits its entry");

impl<'a> MatchValue<'a> {
    /// A raw value's view.
    #[inline]
    pub(crate) fn of(value: DocValue<'a>) -> MatchValue<'a> {
        match value {
            DocValue::Null => MatchValue::Null,
            DocValue::Bool(b) => MatchValue::Bool(b),
            DocValue::I64(i) => MatchValue::I64(i),
            DocValue::F64(f) => MatchValue::F64(f),
            DocValue::Str(s) => MatchValue::Str(MatchStr { raw: s }),
            DocValue::Obj(o) => MatchValue::Obj(MatchObj { raw: o }),
            DocValue::Arr(a) => MatchValue::Arr(MatchArr { raw: a }),
        }
    }

    #[inline]
    pub(crate) fn of_tape(value: ValueRef<'a>) -> MatchValue<'a> {
        MatchValue::of(DocValue::of_tape(value))
    }

    /// The raw value behind the view, for the bounded serializer, which
    /// charges the bytes it writes.
    #[inline]
    pub(crate) fn raw(self) -> DocValue<'a> {
        match self {
            MatchValue::Null => DocValue::Null,
            MatchValue::Bool(b) => DocValue::Bool(b),
            MatchValue::I64(i) => DocValue::I64(i),
            MatchValue::F64(f) => DocValue::F64(f),
            MatchValue::Str(s) => DocValue::Str(s.raw),
            MatchValue::Obj(o) => DocValue::Obj(o.raw),
            MatchValue::Arr(a) => DocValue::Arr(a.raw),
        }
    }
}

impl MatchValue<'_> {
    /// Whether `written`, one value's canonical bytes, encodes this value. The
    /// caller charged those bytes as it wrote them, and the compare reads no
    /// more; one value has one encoding (ADR-0036), so equal values are equal
    /// bytes. A value on the arena form has none.
    pub(crate) fn is_written_as(&self, written: &[u8]) -> bool {
        use ValueRef as Written;
        let written = read_value(written, Dict::empty(), 0).0;
        match self {
            MatchValue::Null => matches!(written, Written::Null),
            MatchValue::Bool(b) => matches!(written, Written::Bool(w) if w == *b),
            MatchValue::I64(i) => matches!(written, Written::I64(w) if w == *i),
            MatchValue::F64(f) => {
                matches!(written, Written::F64(w) if w.to_bits() == f.to_bits())
            }
            MatchValue::Str(s) => {
                matches!(written, Written::Str(w) if s.raw.same_bytes(w.as_bytes()))
            }
            MatchValue::Obj(MatchObj { raw: ObjCursor::Tape(o) }) => {
                matches!(written, Written::Obj(w) if o.extent() == w.extent())
            }
            MatchValue::Arr(MatchArr { raw: ArrCursor::Tape(a) }) => {
                matches!(written, Written::Arr(w) if a.extent() == w.extent())
            }
            MatchValue::Obj(MatchObj { raw: ObjCursor::Arena(_) })
            | MatchValue::Arr(MatchArr { raw: ArrCursor::Arena(_) }) => false,
        }
    }
}

/// O(1): a variant, a scalar and a string's length, never a container's
/// entries or a string's text. A reply and a read derive `Debug` over it.
impl core::fmt::Debug for MatchValue<'_> {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            MatchValue::Null => write!(f, "Null"),
            MatchValue::Bool(b) => write!(f, "Bool({b})"),
            MatchValue::I64(i) => write!(f, "I64({i})"),
            MatchValue::F64(v) => write!(f, "F64({v:e})"),
            MatchValue::Str(s) => write!(f, "{s:?}"),
            MatchValue::Obj(o) => write!(f, "{o:?}"),
            MatchValue::Arr(a) => write!(f, "{a:?}"),
        }
    }
}

/// Where a value lives: what a debug re-run and the read-against-located
/// check compare, as values have no `==` (ADR-0217 D5).
#[cfg(any(debug_assertions, test))]
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub(crate) enum ValueIdent {
    Null,
    Bool(bool),
    I64(i64),
    /// The bits: a NaN is itself, and the two zeros differ.
    F64(u64),
    /// A string's first byte and its length.
    Str(usize, usize),
    /// A tape container's first entry and its extent.
    Tape(usize, usize),
    Node(inf_alloc::ArenaAddr),
}

impl MatchValue<'_> {
    /// O(1) and reading no entry.
    #[cfg(any(debug_assertions, test))]
    pub(crate) fn ident(&self) -> ValueIdent {
        match self {
            MatchValue::Null => ValueIdent::Null,
            MatchValue::Bool(b) => ValueIdent::Bool(*b),
            MatchValue::I64(i) => ValueIdent::I64(*i),
            MatchValue::F64(v) => ValueIdent::F64(v.to_bits()),
            MatchValue::Str(s) => {
                let bytes = s.raw.as_bytes();
                ValueIdent::Str(bytes.as_ptr().addr(), bytes.len())
            }
            MatchValue::Obj(MatchObj { raw: ObjCursor::Tape(o) }) => {
                let entries = o.extent();
                ValueIdent::Tape(entries.as_ptr().addr(), entries.len())
            }
            MatchValue::Arr(MatchArr { raw: ArrCursor::Tape(a) }) => {
                let elements = a.extent();
                ValueIdent::Tape(elements.as_ptr().addr(), elements.len())
            }
            MatchValue::Obj(MatchObj { raw: ObjCursor::Arena(o) }) => ValueIdent::Node(o.addr()),
            MatchValue::Arr(MatchArr { raw: ArrCursor::Arena(a) }) => ValueIdent::Node(a.addr()),
        }
    }
}

/// A string: its byte length is free, its bytes a charged compare's, copy's
/// or sink's. It lends no slice.
///
/// ```compile_fail,E0599
/// fn bytes(text: inf_doc::MatchStr<'_>) -> usize {
///     text.as_bytes().len()
/// }
/// ```
/// ```compile_fail,E0369
/// fn same(a: inf_doc::MatchStr<'_>, b: inf_doc::MatchStr<'_>) -> bool {
///     a == b
/// }
/// ```
/// ```compile_fail,E0277
/// fn hashed<T: core::hash::Hash>() {}
/// hashed::<inf_doc::MatchStr<'static>>();
/// ```
#[derive(Copy, Clone)]
pub struct MatchStr<'a> {
    raw: DocStr<'a>,
}

impl core::fmt::Debug for MatchStr<'_> {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(f, "Str({} bytes)", self.len())
    }
}

impl MatchStr<'_> {
    /// Its byte length, a slice's: free.
    #[inline]
    pub fn len(&self) -> usize {
        self.raw.as_bytes().len()
    }

    #[inline]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Byte equality. Two lengths that differ are told apart by their
    /// lengths alone, so the compare is charged only when they are equal.
    pub fn eq(&self, other: &[u8], meter: &mut EntryMeter) -> Result<bool, EvalError> {
        let compared = if self.len() == other.len() { other.len() } else { 0 };
        meter.charge(compare_charge(compared))?;
        Ok(self.raw.same_bytes(other))
    }

    /// Byte order (memcmp, then the length), charged the shorter of the two.
    pub fn cmp(&self, other: &[u8], meter: &mut EntryMeter) -> Result<Ordering, EvalError> {
        meter.charge(compare_charge(self.len().min(other.len())))?;
        Ok(self.raw.as_bytes().cmp(other))
    }

    /// Charged the prefix, when the string is long enough to hold it.
    pub fn starts_with(&self, prefix: &[u8], meter: &mut EntryMeter) -> Result<bool, EvalError> {
        let compared = if self.len() >= prefix.len() { prefix.len() } else { 0 };
        meter.charge(compare_charge(compared))?;
        Ok(self.raw.as_bytes().starts_with(prefix))
    }

    /// Appends the string's bytes, each block of them charged.
    pub fn copy_into(&self, out: &mut Vec<u8>, meter: &mut EntryMeter) -> Result<(), EvalError> {
        meter.charge(blocks_of(self.len()))?;
        out.extend_from_slice(self.raw.as_bytes());
        Ok(())
    }

    /// Lends the text to `sink` once, each block of it charged, whatever the
    /// sink keeps.
    pub fn text_into<S: StrSink>(
        &self,
        sink: &mut S,
        meter: &mut EntryMeter,
    ) -> Result<S::Out, EvalError> {
        meter.charge(blocks_of(self.len()))?;
        Ok(sink.take(self.raw.to_str()))
    }
}

/// Where a string's text goes without a copy: lent once, its blocks charged
/// (ADR-0217 D8). `scripts/check-raw-tier.sh` holds its impls to the index-key
/// encoder's and one test's; that the encoder keeps no text but a key is
/// review's.
pub trait StrSink {
    type Out;

    fn take(&mut self, text: &str) -> Self::Out;
}

/// An object, entered through the meter.
#[derive(Copy, Clone)]
pub struct MatchObj<'a> {
    raw: ObjCursor<'a>,
}

impl core::fmt::Debug for MatchObj<'_> {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(f, "Obj")
    }
}

impl<'a> MatchObj<'a> {
    /// Free: both forms know an empty container in O(1).
    #[inline]
    pub fn is_empty(&self) -> bool {
        self.raw.is_empty()
    }

    /// Its entry count, each entry charged: both forms as the tape walks it.
    #[allow(clippy::len_without_is_empty, reason = "is_empty is free, so it takes no meter")]
    pub fn len(&self, meter: &mut EntryMeter) -> Result<u64, EvalError> {
        let passed = self.raw.count_within(meter.reach());
        meter.charge(passed)?;
        Ok(passed)
    }

    /// The first entry of `key` (memcmp), each entry the search passes
    /// charged with its compare.
    #[inline]
    pub fn get(
        &self,
        key: &[u8],
        meter: &mut EntryMeter,
    ) -> Result<Option<MatchValue<'a>>, EvalError> {
        Ok(self.find(key, meter)?.map(|(_, value)| value))
    }

    /// [`MatchObj::get`], with the entry's ordinal: the walk's step.
    #[inline]
    pub(crate) fn find(
        &self,
        key: &[u8],
        meter: &mut EntryMeter,
    ) -> Result<Option<(u32, MatchValue<'a>)>, EvalError> {
        let mut charge = meter.search(key.len());
        let found = match self.raw {
            ObjCursor::Tape(o) => {
                let found = o.find(key, &mut charge);
                found.map(|(ordinal, value, _)| (ordinal, MatchValue::of_tape(value)))
            }
            ObjCursor::Arena(o) => {
                let found = o.find(key, &mut charge);
                found.map(|(ordinal, value)| (ordinal, MatchValue::of(value)))
            }
        };
        meter.spend(charge)?;
        Ok(found)
    }

    /// [`MatchObj::get`], with where the value lies: none on the arena form.
    pub(crate) fn get_located(
        &self,
        key: &[u8],
        meter: &mut EntryMeter,
    ) -> Result<Option<(MatchValue<'a>, Option<TapeRange>)>, EvalError> {
        let mut charge = meter.search(key.len());
        let found = match self.raw {
            ObjCursor::Tape(o) => o.find(key, &mut charge).map(|(_, value, [begin, end])| {
                (MatchValue::of_tape(value), Some(TapeRange::of(begin, end)))
            }),
            ObjCursor::Arena(o) => {
                let found = o.find(key, &mut charge);
                found.map(|(_, value)| (MatchValue::of(value), None))
            }
        };
        meter.spend(charge)?;
        Ok(found)
    }

    /// Appends the bytes of a range of this object's own entries to `out`,
    /// the blocks `out` grows by charged: ⌈b/64⌉ for b bytes in all, however
    /// many copies write them.
    pub(crate) fn copy_range_into(
        &self,
        range: TapeRange,
        out: &mut Vec<u8>,
        meter: &mut EntryMeter,
    ) -> Result<(), EvalError> {
        let extent = match self.raw {
            ObjCursor::Tape(o) => o.extent(),
            ObjCursor::Arena(_) => &[],
        };
        copy_extent(extent, range, out, meter)
    }

    /// Its entries by key, charged a binary search a key: none on the arena
    /// form.
    pub(crate) fn key_index(
        &self,
        meter: &mut EntryMeter,
    ) -> Result<Option<KeyIndex<'a>>, EvalError> {
        match self.raw {
            ObjCursor::Tape(object) => KeyIndex::build(object, meter).map(Some),
            ObjCursor::Arena(_) => Ok(None),
        }
    }

    /// Its entries in document order, each charged as it is yielded.
    pub fn entries(&self) -> MatchObjIter<'a> {
        MatchObjIter { raw: self.raw.iter() }
    }
}

/// Not an `Iterator`: an adapter (`count`, `nth`, `find`) would step it free.
/// A key is read as its entry is yielded, so a tabled one's walk of the
/// document's key table is charged there (ADR-0038 D5).
pub struct MatchObjIter<'a> {
    raw: ObjEntries<'a>,
}

impl core::fmt::Debug for MatchObjIter<'_> {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(f, "ObjIter")
    }
}

impl<'a> MatchObjIter<'a> {
    #[inline]
    pub fn next(
        &mut self,
        meter: &mut EntryMeter,
    ) -> Result<Option<(MatchStr<'a>, MatchValue<'a>)>, EvalError> {
        meter.charge(table_charge(self.raw.table_ahead()))?;
        let Some((key, value)) = self.raw.next() else { return Ok(None) };
        meter.charge(1)?;
        Ok(Some((MatchStr { raw: key }, MatchValue::of(value))))
    }
}

impl<'a> MatchObjIter<'a> {
    /// [`MatchObjIter::next`]'s value, its key unread.
    #[inline]
    pub(crate) fn next_value(
        &mut self,
        meter: &mut EntryMeter,
    ) -> Result<Option<MatchValue<'a>>, EvalError> {
        let Some(value) = self.raw.next_value() else { return Ok(None) };
        meter.charge(1)?;
        Ok(Some(MatchValue::of(value)))
    }

    /// [`MatchObjIter::next`], with where the entry lies: none on the arena
    /// form.
    #[inline(always)]
    #[allow(clippy::type_complexity, reason = "the twin's item, and where it lies")]
    pub(crate) fn next_located(
        &mut self,
        meter: &mut EntryMeter,
    ) -> Result<Option<(MatchStr<'a>, MatchValue<'a>, Option<EntryRange>)>, EvalError> {
        meter.charge(table_charge(self.raw.table_ahead()))?;
        let Some((key, value, at)) = self.raw.next_located() else { return Ok(None) };
        meter.charge(1)?;
        Ok(Some((MatchStr { raw: key }, MatchValue::of(value), at)))
    }
}

/// An object's entries sorted by their keys (memcmp), so that a lookup costs a
/// binary search and not a walk (ADR-0217 D10). A canonical object holds each
/// key once.
pub(crate) struct KeyIndex<'a> {
    object: tape::ObjRef<'a>,
    by_key: Vec<KeyedEntry>,
}

#[derive(Copy, Clone)]
struct KeyedEntry {
    /// Its offset in the object's extent.
    at: u32,
    ordinal: u32,
}

impl<'a> KeyIndex<'a> {
    fn build(object: tape::ObjRef<'a>, meter: &mut EntryMeter) -> Result<KeyIndex<'a>, EvalError> {
        let mut by_key = Vec::with_capacity(object.iter().count());
        let mut blocks: u64 = 0;
        let mut entries = object.iter();
        while let Some((key, _, [begin, ..])) = entries.next_located() {
            blocks += compare_charge(key.as_bytes().len());
            by_key.push(KeyedEntry { at: begin as u32, ordinal: by_key.len() as u32 });
        }
        let mut index = KeyIndex { object, by_key };
        meter.charge(index.probes() * blocks)?;
        let key_of = |entry: &KeyedEntry| object.key_from(entry.at as usize).as_bytes();
        index.by_key.sort_unstable_by(|a, b| key_of(a).cmp(key_of(b)));
        Ok(index)
    }

    /// ⌈log₂(p + 1)⌉: the keys a binary search of p compares at most.
    fn probes(&self) -> u64 {
        u64::from(usize::BITS - self.by_key.len().leading_zeros())
    }

    /// How many entries the object holds.
    pub(crate) fn count(&self) -> usize {
        self.by_key.len()
    }

    /// The entry of `key`: its ordinal, its value and where that lies, each
    /// probe charged the key's blocks, whatever the probe reads.
    #[allow(clippy::type_complexity, reason = "a search's item, and where it lies")]
    pub(crate) fn find(
        &self,
        key: MatchStr<'_>,
        meter: &mut EntryMeter,
    ) -> Result<Option<(u32, MatchValue<'a>, TapeRange)>, EvalError> {
        let needle = key.raw.as_bytes();
        meter.charge(self.probes() * compare_charge(needle.len()))?;
        let (mut begin, mut end) = (0, self.by_key.len());
        while begin < end {
            let middle = begin + (end - begin) / 2;
            let entry = self.by_key[middle];
            match self.object.key_from(entry.at as usize).as_bytes().cmp(needle) {
                Ordering::Less => begin = middle + 1,
                Ordering::Greater => end = middle,
                Ordering::Equal => return Ok(self.entry(entry)),
            }
        }
        Ok(None)
    }

    fn entry(&self, entry: KeyedEntry) -> Option<(u32, MatchValue<'a>, TapeRange)> {
        let (_, value, [_, begin, end]) =
            self.object.iter_from(entry.at as usize).next_located()?;
        Some((entry.ordinal, MatchValue::of_tape(value), TapeRange::of(begin, end)))
    }
}

/// An array, entered through the meter.
#[derive(Copy, Clone)]
pub struct MatchArr<'a> {
    raw: ArrCursor<'a>,
}

impl core::fmt::Debug for MatchArr<'_> {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(f, "Arr")
    }
}

impl<'a> MatchArr<'a> {
    /// Free: both forms know an empty container in O(1).
    #[inline]
    pub fn is_empty(&self) -> bool {
        self.raw.is_empty()
    }

    /// Its element count, each element charged: both forms as the tape
    /// walks it.
    #[allow(clippy::len_without_is_empty, reason = "is_empty is free, so it takes no meter")]
    pub fn len(&self, meter: &mut EntryMeter) -> Result<u64, EvalError> {
        let (_, passed) = self.raw.index_within(u64::MAX, meter.reach());
        meter.charge(passed)?;
        Ok(passed)
    }

    /// The element at `ordinal`, the entries up to it charged, or the whole
    /// array's when it has none. The walk stops one entry past what is left,
    /// so a refused one is bounded by the meter before the charge is.
    pub fn index(
        &self,
        ordinal: u64,
        meter: &mut EntryMeter,
    ) -> Result<Option<MatchValue<'a>>, EvalError> {
        let (value, passed) = self.raw.index_within(ordinal, meter.reach());
        meter.charge(passed)?;
        Ok(value.map(MatchValue::of))
    }

    /// [`MatchArr::index`], with where the element lies: none on the arena
    /// form.
    pub(crate) fn index_located(
        &self,
        ordinal: u64,
        meter: &mut EntryMeter,
    ) -> Result<Option<(MatchValue<'a>, Option<TapeRange>)>, EvalError> {
        let (found, passed) = self.raw.locate_within(ordinal, meter.reach());
        meter.charge(passed)?;
        Ok(found.map(|(value, at)| (MatchValue::of(value), at)))
    }

    /// Appends the bytes of a range of this array's own elements to `out`,
    /// the blocks `out` grows by charged.
    pub(crate) fn copy_range_into(
        &self,
        range: TapeRange,
        out: &mut Vec<u8>,
        meter: &mut EntryMeter,
    ) -> Result<(), EvalError> {
        let extent = match self.raw {
            ArrCursor::Tape(a) => a.extent(),
            ArrCursor::Arena(_) => &[],
        };
        copy_extent(extent, range, out, meter)
    }

    /// Its elements in order, each charged as it is yielded.
    pub fn elements(&self) -> MatchArrIter<'a> {
        MatchArrIter { raw: self.raw.iter() }
    }
}

/// Not an `Iterator`: an adapter (`count`, `nth`, `find`) would step it free.
///
/// ```compile_fail,E0599
/// fn elements(array: inf_doc::MatchArr<'_>) -> usize {
///     array.elements().count()
/// }
/// ```
pub struct MatchArrIter<'a> {
    raw: ArrEntries<'a>,
}

impl core::fmt::Debug for MatchArrIter<'_> {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(f, "ArrIter")
    }
}

impl<'a> MatchArrIter<'a> {
    #[inline]
    pub fn next(&mut self, meter: &mut EntryMeter) -> Result<Option<MatchValue<'a>>, EvalError> {
        let Some(value) = self.raw.next() else { return Ok(None) };
        meter.charge(1)?;
        Ok(Some(MatchValue::of(value)))
    }
}
