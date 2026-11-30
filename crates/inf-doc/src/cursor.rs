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
use crate::path::{EntryMeter, EvalError, blocks_of, compare_charge};
use crate::tape::{self, DocStr, ValueRef};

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
            ObjCursor::Tape(o) => {
                let mut passed: u64 = 0;
                let mut entries = o.iter();
                while passed <= entries_max && entries.next().is_some() {
                    passed += 1;
                }
                passed
            }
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
    pub fn get(
        &self,
        key: &[u8],
        meter: &mut EntryMeter,
    ) -> Result<Option<MatchValue<'a>>, EvalError> {
        Ok(self.find(key, meter)?.map(|(_, value)| value))
    }

    /// [`MatchObj::get`], with the entry's ordinal: the walk's step.
    pub(crate) fn find(
        &self,
        key: &[u8],
        meter: &mut EntryMeter,
    ) -> Result<Option<(u32, MatchValue<'a>)>, EvalError> {
        let compared = compare_charge(key.len());
        for (ordinal, (name, value)) in (0u32..).zip(self.raw.iter()) {
            // Equal lengths are compared first: a key of another length
            // reads no byte of this one.
            let same_length = name.as_bytes().len() == key.len();
            meter.charge(if same_length { compared } else { 1 })?;
            if name.same_bytes(key) {
                return Ok(Some((ordinal, MatchValue::of(value))));
            }
        }
        Ok(None)
    }

    /// Its entries in document order, each charged as it is yielded.
    pub fn entries(&self) -> MatchObjIter<'a> {
        MatchObjIter { raw: self.raw.iter() }
    }
}

/// Not an `Iterator`: an adapter (`count`, `nth`, `find`) would step it free.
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
        let Some((key, value)) = self.raw.next() else { return Ok(None) };
        meter.charge(1)?;
        Ok(Some((MatchStr { raw: key }, MatchValue::of(value))))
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
