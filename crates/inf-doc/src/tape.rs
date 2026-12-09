//! Tape form: the durable, canonical `idoc` byte encoding (ADR-0036 D3).
//!
//! ```text
//! value := fixint | fixstr | null | false | true | i64 | f64
//!        | str8 | str24 | obj | arr
//! obj   := 0xA7 body_len:u24LE (key value)*      key := any string form
//! arr   := 0xA8 body_len:u24LE value*
//! ```
//!
//! Two properties are load-bearing:
//! - **Skip in O(1):** every value's extent is known from its tag plus a
//!   length field; `body_len` is the subtree skip distance — the parse-free
//!   traversal behind the `JSON.GET ≤ 1.5× GET` gate.
//! - **One value, one encoding (L7):** the validator rejects every
//!   non-canonical shape (wrong-width string form, fixint-range i64 tag,
//!   non-minimal varint, non-finite f64), so replay digests and the S23
//!   equivalence comparator can compare raw bytes.
//!
//! Validation runs **once at trust boundaries** (`TapeDoc::from_bytes`);
//! traversal trusts validated bytes (debug asserts only). The fuzz target
//! `idoc_decode` drives arbitrary bytes through here (L9).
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

use std::borrow::Cow;

use inf_foundation::varint;

use crate::apply::PoppedAt;
use crate::cursor::MatchValue;
use crate::error::DocError;
use crate::header::{FLAG_INTERNED, HEADER_LEN};
use crate::limits::{CHAR_BYTES_MAX, DEPTH_MAX};
use crate::path::SearchCharge;

pub(crate) const TAG_NULL: u8 = 0xA0;
pub(crate) const TAG_FALSE: u8 = 0xA1;
pub(crate) const TAG_TRUE: u8 = 0xA2;
pub(crate) const TAG_I64: u8 = 0xA3;
pub(crate) const TAG_F64: u8 = 0xA4;
pub(crate) const TAG_STR8: u8 = 0xA5;
pub(crate) const TAG_STR24: u8 = 0xA6;
pub(crate) const TAG_OBJ: u8 = 0xA7;
pub(crate) const TAG_ARR: u8 = 0xA8;
/// Interned key reference: `0xA9 id:u16 LE`, object key position only —
/// allocated out of the ADR-0036 D3 reserved range by ADR-0038. Accepted
/// only on tapes whose header carries the interned flag (feature
/// `doc-intern-keys`); everywhere else it stays a reject.
pub(crate) const TAG_KEYREF: u8 = 0xA9;

pub(crate) const FIXSTR_BASE: u8 = 0x80;
pub(crate) const FIXSTR_MAX_LEN: usize = 31;
pub(crate) const STR8_MIN_LEN: usize = 32;
pub(crate) const STR24_MIN_LEN: usize = 256;
pub(crate) const FIXINT_MIN: i64 = -32;
pub(crate) const FIXINT_MAX: i64 = 127;
/// [`FIXINT_MIN`] as the signed tag byte a fixint is recognized by.
const FIXINT_MIN_TAG: i8 = -32;
const _: () = assert!(FIXINT_MIN_TAG as i64 == FIXINT_MIN, "the fixint tag floor is FIXINT_MIN");

#[inline]
#[allow(
    clippy::arithmetic_side_effects,
    reason = "bound: bytes[off] is indexed before either sum is evaluated, so off < \
              bytes.len() <= isize::MAX"
)]
pub(crate) fn read_u24(bytes: &[u8], off: usize) -> usize {
    debug_assert!(bytes.get(off..).is_some_and(|tail| tail.len() >= 3));
    bytes[off] as usize | (bytes[off + 1] as usize) << 8 | (bytes[off + 2] as usize) << 16
}

/// A validated string slice out of a tape or arena cell. UTF-8 was checked
/// at the trust boundary; comparisons stay memcmp (`as_bytes`), and the
/// `&str` view re-asserts the invariant instead of re-paying it per hop.
///
/// It has no `==`: a compare is a call, which the raw tier's lint sees.
#[derive(Copy, Clone, Debug)]
pub(crate) struct DocStr<'a>(&'a [u8]);

impl<'a> DocStr<'a> {
    /// Over bytes the trust boundary validated as UTF-8.
    #[inline]
    pub(crate) fn new(validated: &'a [u8]) -> DocStr<'a> {
        DocStr(validated)
    }

    #[inline]
    pub(crate) fn as_bytes(&self) -> &'a [u8] {
        self.0
    }

    /// Byte equality, the pinned key rule (ADR-0036 D5).
    #[inline]
    pub(crate) fn same_bytes(&self, other: &[u8]) -> bool {
        self.0 == other
    }

    #[inline]
    pub(crate) fn to_str(self) -> &'a str {
        str::from_utf8(self.0).expect("DocStr holds boundary-validated UTF-8 (ADR-0036 D6)")
    }
}

/// A decoded tape value. Containers borrow their exact body region, so
/// iteration needs no bounds beyond the slice itself.
#[derive(Copy, Clone, Debug)]
pub(crate) enum ValueRef<'a> {
    Null,
    Bool(bool),
    I64(i64),
    F64(f64),
    Str(DocStr<'a>),
    Obj(ObjRef<'a>),
    Arr(ArrRef<'a>),
}

/// The document's interned-key table handle (ADR-0038 D5). **Zero-sized
/// without the `doc-intern-keys` feature**: the S04 A/B measured the fat
/// pointer alone at ~4% on the depth-4 budget row, so default builds keep
/// the pre-S04 cursor layout byte-for-byte and only opt-in builds pay.
#[derive(Copy, Clone, Debug)]
pub(crate) struct Dict<'a> {
    #[cfg(feature = "doc-intern-keys")]
    table: &'a [u8],
    #[cfg(not(feature = "doc-intern-keys"))]
    _ghost: core::marker::PhantomData<&'a [u8]>,
}

impl<'a> Dict<'a> {
    /// The plain-tape dict: resolves nothing.
    #[inline]
    pub(crate) fn empty() -> Dict<'a> {
        Dict {
            #[cfg(feature = "doc-intern-keys")]
            table: &[],
            #[cfg(not(feature = "doc-intern-keys"))]
            _ghost: core::marker::PhantomData,
        }
    }

    #[cfg(feature = "doc-intern-keys")]
    #[inline]
    fn new(table: &'a [u8]) -> Dict<'a> {
        Dict { table }
    }

    /// The table a validated document holds at `table` (empty on a plain
    /// document): a step lent the document re-slices it from positions.
    #[inline]
    pub(crate) fn of_table(table: &'a [u8]) -> Dict<'a> {
        #[cfg(feature = "doc-intern-keys")]
        if !table.is_empty() {
            return Dict::new(table);
        }
        debug_assert!(table.is_empty(), "an interned table without the feature");
        Dict::empty()
    }

    #[inline]
    fn is_empty(&self) -> bool {
        #[cfg(feature = "doc-intern-keys")]
        {
            self.table.is_empty()
        }
        #[cfg(not(feature = "doc-intern-keys"))]
        true
    }

    /// The table's bytes, for a reader that holds positions in them (empty
    /// on plain tapes).
    #[inline]
    pub(crate) fn bytes(&self) -> &'a [u8] {
        #[cfg(feature = "doc-intern-keys")]
        {
            self.table
        }
        #[cfg(not(feature = "doc-intern-keys"))]
        &[]
    }

    /// A key's id, or none: what a lookup resolves once, to compare ids
    /// behind it (ADR-0038 D5). Each table entry passed is charged with its
    /// compare; a refused walk answers none, and the charge says so.
    #[inline]
    fn find(&self, key: &[u8], charge: &mut SearchCharge) -> Option<u16> {
        #[cfg(feature = "doc-intern-keys")]
        {
            crate::intern::dict_region_find(self.table, key, charge)
        }
        #[cfg(not(feature = "doc-intern-keys"))]
        {
            let _ = (key, charge);
            None
        }
    }
}

/// Where a reader of tabled keys stands in the document's key table: before
/// the entry of id `next`. An object most often holds its tabled keys in the
/// table's order, so a read walks on from here, and from the table's start
/// for an id behind it. Zero-sized without `doc-intern-keys`, as [`Dict`] is.
#[derive(Copy, Clone, Debug, Default)]
pub(crate) struct TableWalk {
    #[cfg(feature = "doc-intern-keys")]
    next: usize,
    #[cfg(feature = "doc-intern-keys")]
    off: usize,
}

impl TableWalk {
    /// The table entries a read of `id`'s key passes, its own among them.
    #[cfg(feature = "doc-intern-keys")]
    #[allow(
        clippy::arithmetic_side_effects,
        reason = "bound: an id is a u16, so its ordinal in the walk is at most 2^16; the \
                  subtraction is under its `next <= id` guard"
    )]
    fn ahead(&self, id: u16) -> u64 {
        let id = usize::from(id);
        let passed = if self.next <= id { id - self.next + 1 } else { id + 1 };
        passed as u64
    }

    /// Where `id`'s key lies in the table, `start..end`.
    #[cfg(feature = "doc-intern-keys")]
    #[allow(clippy::arithmetic_side_effects, reason = "bound: an id is a u16, so next <= 2^16")]
    fn read(&mut self, dict: Dict<'_>, id: u16) -> (usize, usize) {
        let id = usize::from(id);
        if id < self.next || self.next == 0 {
            *self = TableWalk { next: 0, off: crate::intern::TABLE_ENTRIES_AT };
        }
        loop {
            let (start, end) = crate::intern::table_entry(dict.table, self.off);
            let at = self.next;
            *self = TableWalk { next: at + 1, off: end };
            if at == id {
                return (start, end);
            }
        }
    }
}

/// Every tabled key's place in the table, taken by one pass of it: what a
/// serializer of a whole value reads each key through. Zero-sized without
/// `doc-intern-keys`, as [`Dict`] is.
#[derive(Debug, Default)]
pub(crate) struct KeyTable {
    /// Where each entry begins, by id.
    #[cfg(feature = "doc-intern-keys")]
    begins: Vec<u32>,
    /// The table the places are of: its address and its length, which tell
    /// apart the tables of values a writer borrows at once.
    #[cfg(feature = "doc-intern-keys")]
    of: (usize, usize),
    #[cfg(feature = "doc-intern-keys")]
    passed: u64,
}

/// The heap bytes a vector keeps: its capacity by its element's size. An
/// allocation's size fits `isize`, so neither the product nor the widening
/// saturates; the spelling only keeps the expression total.
pub(crate) fn capacity_bytes<T>(vector: &Vec<T>) -> u64 {
    let bytes = vector.capacity().saturating_mul(core::mem::size_of::<T>());
    u64::try_from(bytes).unwrap_or(u64::MAX)
}

impl KeyTable {
    /// The heap bytes the table keeps: its places' capacity. Every field is
    /// named, so a new one does not compile here until it is counted or
    /// shown to own nothing (ADR-0229 D9, a stream's own bytes).
    pub(crate) fn owned_bytes(&self) -> u64 {
        #[cfg(feature = "doc-intern-keys")]
        {
            let KeyTable { begins, of: _, passed: _ } = self;
            capacity_bytes(begins)
        }
        #[cfg(not(feature = "doc-intern-keys"))]
        {
            let KeyTable {} = self;
            0
        }
    }

    /// Reads `dict`'s places, unless they are the ones held.
    #[inline(always)]
    pub(crate) fn open(&mut self, dict: Dict<'_>) {
        #[cfg(feature = "doc-intern-keys")]
        if !dict.is_empty() {
            self.read(dict);
        }
        #[cfg(not(feature = "doc-intern-keys"))]
        let _ = dict;
    }

    #[cfg(feature = "doc-intern-keys")]
    #[allow(
        clippy::arithmetic_side_effects,
        reason = "bound: each value opened adds at most a table's entries, a u16 count"
    )]
    #[allow(
        clippy::cast_possible_truncation,
        reason = "bound: a table lies in one document, whose body is under 2^24 bytes"
    )]
    fn read(&mut self, dict: Dict<'_>) {
        let of = (dict.table.as_ptr().addr(), dict.table.len());
        if self.of == of {
            return;
        }
        self.of = of;
        self.begins.clear();
        let mut off = crate::intern::TABLE_ENTRIES_AT;
        while off < dict.table.len() {
            self.begins.push(off as u32);
            off = crate::intern::table_entry(dict.table, off).1;
        }
        self.passed += self.begins.len() as u64;
    }

    /// The table entries read since the last take: the pass's charge.
    #[inline(always)]
    pub(crate) fn take_passed(&mut self) -> u64 {
        #[cfg(feature = "doc-intern-keys")]
        {
            core::mem::take(&mut self.passed)
        }
        #[cfg(not(feature = "doc-intern-keys"))]
        0
    }

    /// Where `id`'s key lies in `dict`, the table opened, `start..end`.
    #[inline]
    pub(crate) fn span(&self, dict: Dict<'_>, id: u16) -> (usize, usize) {
        #[cfg(feature = "doc-intern-keys")]
        {
            let begin = self.begins[usize::from(id)] as usize;
            crate::intern::table_entry(dict.table, begin)
        }
        #[cfg(not(feature = "doc-intern-keys"))]
        {
            let _ = (dict, id);
            unreachable!("a tabled key is read under `doc-intern-keys` alone")
        }
    }
}

/// Object view: `entries` is the exact `(key value)*` region; `dict` is
/// the document's interned-key table (empty on plain tapes — ADR-0038 D5).
#[derive(Copy, Clone, Debug)]
pub(crate) struct ObjRef<'a> {
    entries: &'a [u8],
    dict: Dict<'a>,
}

/// Array view: `body` is the exact `value*` region; `dict` propagates to
/// nested objects.
#[derive(Copy, Clone, Debug)]
pub(crate) struct ArrRef<'a> {
    body: &'a [u8],
    dict: Dict<'a>,
}

/// A validated document: header checked, body walked once (D6). Traversal
/// on this type trusts the bytes.
#[derive(Copy, Clone, Debug)]
pub struct TapeDoc<'a> {
    body: &'a [u8],
    /// Interned-key table (`count:u16 LE, count × (len:u16 LE, bytes)`).
    dict: Dict<'a>,
}

impl<'a> TapeDoc<'a> {
    /// Validate `bytes` as a complete v1 document (header + body walk).
    /// This is the trust boundary: replay, checkpoint load, and record
    /// admission call it; the read path never re-validates.
    pub fn from_bytes(bytes: &'a [u8]) -> Result<TapeDoc<'a>, DocError> {
        let header = crate::header::decode(bytes)?;
        let tail = &bytes[crate::header::HEADER_LEN..];
        if header.flags & crate::header::FLAG_INTERNED != 0 {
            #[cfg(feature = "doc-intern-keys")]
            {
                let (dict, body) = crate::intern::split_dict(tail)?;
                validate_body(body, dict)?;
                return Ok(TapeDoc { body, dict: Dict::new(dict) });
            }
            #[cfg(not(feature = "doc-intern-keys"))]
            unreachable!("header::decode rejects the interned flag without the feature");
        }
        validate_body(tail, &[])?;
        Ok(TapeDoc { body: tail, dict: Dict::empty() })
    }

    /// Wrap bytes that already crossed the trust boundary (store-owned
    /// record values, validated at ingest — ADR-0036 D6's model at the
    /// record layer, ADR-0037). Debug builds re-validate; release trusts.
    pub fn from_validated_bytes(bytes: &'a [u8]) -> TapeDoc<'a> {
        debug_assert!(
            TapeDoc::from_bytes(bytes).is_ok(),
            "from_validated_bytes requires boundary-validated bytes"
        );
        let flags = bytes[3];
        let tail = &bytes[crate::header::HEADER_LEN..];
        if flags & crate::header::FLAG_INTERNED != 0 {
            #[cfg(feature = "doc-intern-keys")]
            {
                let (dict, body) = crate::intern::split_dict(tail).expect("validated dict splits");
                return TapeDoc { body, dict: Dict::new(dict) };
            }
            #[cfg(not(feature = "doc-intern-keys"))]
            unreachable!("interned tapes cannot exist without the feature");
        }
        TapeDoc { body: tail, dict: Dict::empty() }
    }

    /// The root value's bytes (no header, no dict), for the crate's one-pass
    /// uses over a plain tape.
    #[inline]
    pub(crate) fn body(&self) -> &'a [u8] {
        self.body
    }

    /// Whether the document is the plain form: no interned-key table.
    #[inline]
    pub fn is_plain(&self) -> bool {
        self.dict.is_empty()
    }

    /// The length of the interned-key table: 0 on plain tapes.
    #[cfg(feature = "doc-intern-keys")]
    #[inline]
    pub fn dict_len(&self) -> usize {
        self.dict.bytes().len()
    }

    /// The interned-key table (empty on plain tapes).
    #[inline]
    pub(crate) fn dict(&self) -> Dict<'a> {
        self.dict
    }

    /// The root value, as a command reads it.
    #[inline]
    pub fn root(&self) -> MatchValue<'a> {
        MatchValue::of_tape(self.root_ref())
    }

    /// The raw root, for the crate's one-pass uses.
    #[inline]
    pub(crate) fn root_ref(&self) -> ValueRef<'a> {
        let (value, next) = read_value(self.body, self.dict, 0);
        debug_assert_eq!(next, self.body.len(), "validated root spans the body exactly");
        value
    }

    /// A popped element of this document (ADR-0042 D4). It takes the offset
    /// type only a planned pop makes, so no loop over integers reads values
    /// free (ADR-0217 D8); one against another document is a programmer
    /// error.
    pub fn value_at(&self, at: PoppedAt) -> MatchValue<'a> {
        let offset = at.byte_offset();
        debug_assert!(offset < self.body.len(), "offsets come from this document's own plan");
        MatchValue::of_tape(read_value(self.body, self.dict, offset).0)
    }
}

/// A document a store may hold (ADR-0169 D4): plain canonical v1 bytes,
/// header and body, never interned, nesting at most [`DEPTH_MAX`], with a
/// body of at most [`DOC_BYTES_MAX`](crate::limits::DOC_BYTES_MAX). Every
/// store sink takes one. Its one field is private, so outside this crate a
/// receipt comes only from [`CanonicalDoc::validate`] (a check), from the
/// parser (a check under its limits), or from `apply` and
/// `merge_absent_document`, which mint it from a canonical pre-image and
/// canonical operands — trusted inputs, held by review, the agreement
/// property and their debug postconditions.
///
/// ```compile_fail,E0451
/// let _ = inf_doc::CanonicalDoc { bytes: std::borrow::Cow::Borrowed(&[0u8][..]) };
/// ```
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CanonicalDoc<'a> {
    bytes: Cow<'a, [u8]>,
}

impl<'a> CanonicalDoc<'a> {
    /// The trust boundary for bytes from anywhere but this crate's writers:
    /// a `DocFull`, a checkpoint image, a COPY source. The
    /// [`TapeDoc::from_bytes`] walk, plus a refusal of the interned form —
    /// stores hold plain bytes and intern only inside the sink (ADR-0038
    /// D3).
    pub fn validate(bytes: &'a [u8]) -> Result<CanonicalDoc<'a>, DocError> {
        TapeDoc::from_bytes(bytes)?;
        if bytes[3] & FLAG_INTERNED != 0 {
            return Err(DocError::NonCanonical("interned form"));
        }
        Ok(CanonicalDoc { bytes: Cow::Borrowed(bytes) })
    }

    /// The parser's accepted output: its limits are the check.
    pub(crate) fn parsed(bytes: &'a [u8]) -> CanonicalDoc<'a> {
        debug_assert!(
            CanonicalDoc::validate(bytes).is_ok(),
            "the parser emits canonical documents"
        );
        CanonicalDoc { bytes: Cow::Borrowed(bytes) }
    }

    /// Header and body.
    #[inline]
    pub fn as_bytes(&self) -> &[u8] {
        &self.bytes
    }

    /// The root value's bytes: the header stripped.
    #[inline]
    pub fn body(&self) -> &[u8] {
        &self.bytes[HEADER_LEN..]
    }

    /// The document as a validated tape.
    #[inline]
    pub fn tape(&self) -> TapeDoc<'_> {
        TapeDoc::from_validated_bytes(&self.bytes)
    }
}

impl CanonicalDoc<'static> {
    /// A document this crate's mutation engine emitted from a canonical
    /// pre-image and canonical operands (ADR-0169 D4's trusted inputs).
    pub(crate) fn emitted(bytes: Vec<u8>) -> CanonicalDoc<'static> {
        CanonicalDoc { bytes: Cow::Owned(bytes) }
    }
}

/// Containers on the deepest path of one validated value — 0 for a
/// scalar — saturating at `DEPTH_MAX + 1`: the composed-depth check's
/// operand walk (ADR-0169 D3). Iterative over a fixed stack of container
/// ends, so it allocates nothing; O(value bytes).
#[allow(
    clippy::arithmetic_side_effects,
    reason = "bound: `open` indexes a DEPTH_MAX array — checked below it before each push and \
              above 0 before each pop; `off + 4` is under a container tag indexed at \
              `off < value.len() <= isize::MAX`; `DEPTH_MAX + 1` is a const"
)]
pub(crate) fn nesting_depth(value: &[u8]) -> usize {
    let mut ends = [0usize; DEPTH_MAX];
    let mut open = 0usize;
    let mut deepest = 0usize;
    let mut off = 0usize;
    while off < value.len() {
        // A child's extent never crosses its parent's: scopes close exactly here.
        while open > 0 && ends[open - 1] == off {
            open -= 1;
        }
        if !matches!(value[off], TAG_OBJ | TAG_ARR) {
            off = skip_value(value, off);
            continue;
        }
        if open == DEPTH_MAX {
            return DEPTH_MAX + 1;
        }
        ends[open] = skip_value(value, off);
        open += 1;
        deepest = deepest.max(open);
        off += 4;
    }
    deepest
}

/// One open container scope during validation.
#[derive(Debug)]
struct Scope {
    /// Absolute body offset where this container's region ends.
    end: usize,
    /// Objects track key/value alternation; arrays don't.
    is_obj: bool,
    /// In an object: the next element must be a key.
    expects_key: bool,
}

/// Canonicality bookkeeping for interned tapes (ADR-0038 D3's validator
/// scope): every table entry referenced ≥ 2 times, ids in bounds, tabled
/// keys never plain-encoded. Inert (zero work) when `dict` is empty.
struct DictCheck<'a> {
    dict: &'a [u8],
    /// Table key slices sorted for the plain-key exclusion probe.
    sorted: Vec<&'a [u8]>,
    used: Vec<u32>,
}

impl<'a> DictCheck<'a> {
    fn new(dict: &'a [u8]) -> DictCheck<'a> {
        #[cfg(not(feature = "doc-intern-keys"))]
        {
            debug_assert!(dict.is_empty(), "non-empty dicts cannot exist without the feature");
            DictCheck { dict, used: Vec::new(), sorted: Vec::new() }
        }
        #[cfg(feature = "doc-intern-keys")]
        {
            let count =
                if dict.len() >= 2 { u16::from_le_bytes([dict[0], dict[1]]) as usize } else { 0 };
            let mut sorted = Vec::with_capacity(count);
            for id in 0..count {
                sorted.push(
                    crate::intern::dict_region_get(dict, id)
                        .expect("split_dict validated the table"),
                );
            }
            sorted.sort_unstable();
            DictCheck { dict, used: vec![0; count], sorted }
        }
    }

    #[inline]
    fn active(&self) -> bool {
        !self.dict.is_empty()
    }

    fn use_ref(&mut self, id: usize) -> Result<(), DocError> {
        let Some(slot) = self.used.get_mut(id) else {
            return Err(DocError::BadKey); // id out of table bounds
        };
        // Read only as `< 2` (`finish`), so saturation cannot change the verdict.
        *slot = slot.saturating_add(1);
        Ok(())
    }

    fn check_plain_key(&self, key: &[u8]) -> Result<(), DocError> {
        if self.active() && self.sorted.binary_search(&key).is_ok() {
            return Err(DocError::NonCanonical("plain encoding of an interned key"));
        }
        Ok(())
    }

    fn finish(self) -> Result<(), DocError> {
        if self.used.iter().any(|&n| n < 2) {
            return Err(DocError::NonCanonical("intern entry referenced fewer than twice"));
        }
        Ok(())
    }
}

/// Walk a body as exactly one canonical root value. Iterative, explicit
/// stack, depth-capped (the L9 decoder rule). O(n) single pass (plus the
/// dict bookkeeping on interned tapes): [`CheckWalk`] run to its end.
pub(crate) fn validate_body(body: &[u8], dict: &[u8]) -> Result<(), DocError> {
    let mut dict_check = DictCheck::new(dict);
    let mut walk = CheckWalk::new();
    let end = walk.run::<false>(body, &mut dict_check, CheckBudget::NONE)?;
    debug_assert_eq!(end, CheckEnd::Done, "an unbounded check runs to its end");
    dict_check.finish()
}

/// How one run of a [`CheckWalk`] ended.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub(crate) enum CheckEnd {
    /// A budget is spent and the body is not: the next run resumes.
    Yield,
    /// The body is exactly one canonical root value.
    Done,
}

/// What one bounded run of a [`CheckWalk`] may examine: `tokens_max`
/// tokens (a tag with its length or varint, at most 11 B), and
/// `bytes_max` bytes of string payload, passed by at most
/// [`CHECK_OVERSHOOT_BYTES_MAX`](crate::limits::CHECK_OVERSHOOT_BYTES_MAX)
/// (the tail of one character). Crossing: [`CheckEnd::Yield`]. An
/// unbounded run reads neither.
#[derive(Copy, Clone, Debug)]
pub(crate) struct CheckBudget {
    pub(crate) bytes_max: usize,
    pub(crate) tokens_max: usize,
}

impl CheckBudget {
    const NONE: CheckBudget = CheckBudget { bytes_max: usize::MAX, tokens_max: usize::MAX };
}

/// A string whose UTF-8 check is in flight: the bytes before `at` are
/// checked, and `at` is a character boundary.
#[derive(Copy, Clone, Debug)]
struct StrCheck {
    data_at: usize,
    at: usize,
    end: usize,
    is_key: bool,
}

/// What one run examined, for the harnesses that hold a step to its
/// budget: read from the walk, never from the caller's own arithmetic.
#[cfg(any(test, fuzzing))]
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq)]
pub struct CheckTally {
    pub tokens: usize,
    pub string_bytes: usize,
}

/// The canonical check as a resumable walk (ADR-0169 D4's predicate): the
/// scope stack, the next offset, and a string's next unchecked byte. The
/// state is positions into a body the caller presents again, unchanged, at
/// every run; nothing here borrows it. [`validate_body`] runs it once to
/// the end; a stepped caller runs it under a [`CheckBudget`], so a
/// document's check is O(document) across runs and bounded in each.
#[derive(Debug)]
pub(crate) struct CheckWalk {
    stack: Vec<Scope>,
    off: usize,
    root_seen: bool,
    string: Option<StrCheck>,
    #[cfg(any(test, fuzzing))]
    tally: CheckTally,
}

impl CheckWalk {
    pub(crate) fn new() -> CheckWalk {
        CheckWalk {
            stack: Vec::new(),
            off: 0,
            root_seen: false,
            string: None,
            #[cfg(any(test, fuzzing))]
            tally: CheckTally::default(),
        }
    }

    /// What the last bounded run examined.
    #[cfg(any(test, fuzzing))]
    pub(crate) fn tally(&self) -> CheckTally {
        self.tally
    }

    /// One bounded run over `body`, the plain tape this walk has seen at
    /// every earlier run. It examines at least one token or one string
    /// byte, so a walk that yields has advanced.
    pub(crate) fn step(&mut self, body: &[u8], budget: CheckBudget) -> Result<CheckEnd, DocError> {
        debug_assert!(budget.bytes_max > 0 && budget.tokens_max > 0, "a step has a budget");
        // Planted: the check ignores its budgets and runs to its end.
        let budget = if cfg!(inf_canary_ser_check_whole) { CheckBudget::NONE } else { budget };
        // A stepped document is plain: its dictionary check has nothing to do.
        let mut dict_check = DictCheck::new(&[]);
        let end = self.run::<true>(body, &mut dict_check, budget)?;
        if end == CheckEnd::Done {
            dict_check.finish()?;
        }
        Ok(end)
    }

    /// The walk's one loop. `BOUNDED = false` compiles every budget read
    /// out: the state is locals of a walk that never yields, and a string
    /// is checked whole.
    #[inline(always)]
    #[allow(
        clippy::arithmetic_side_effects,
        reason = "bound: a token is at least one byte of the body, so the count of tokens one \
                  run examines is at most `body.len() <= isize::MAX`"
    )]
    fn run<const BOUNDED: bool>(
        &mut self,
        body: &[u8],
        dict_check: &mut DictCheck<'_>,
        budget: CheckBudget,
    ) -> Result<CheckEnd, DocError> {
        let mut off = self.off;
        let mut root_seen = self.root_seen;
        let mut spent = Spent::default();
        // A string in flight: the last run's, or the token just read.
        let mut string = if BOUNDED { self.string.take() } else { None };
        loop {
            if BOUNDED && let Some(checking) = string.take() {
                let window = budget.bytes_max;
                match check_str_window(body, checking, window, &mut spent.string_bytes)? {
                    Some(rest) => return Ok(self.suspend(off, root_seen, Some(rest), spent)),
                    None => {
                        dict_check_key(body, checking, dict_check)?;
                        off = checking.end;
                    }
                }
            }
            close_scopes(&mut self.stack, off)?;
            if off == body.len() {
                break;
            }
            if BOUNDED
                && (spent.tokens >= budget.tokens_max || spent.string_bytes >= budget.bytes_max)
            {
                return Ok(self.suspend(off, root_seen, None, spent));
            }
            if self.stack.is_empty() {
                if root_seen {
                    return Err(DocError::BadLength); // trailing bytes after root
                }
                root_seen = true;
            }
            let limit = self.stack.last().map_or(body.len(), |s| s.end);
            let key_position = self.stack.last().is_some_and(|s| s.is_obj && s.expects_key);
            let stack = &mut self.stack;
            off = validate_one::<BOUNDED>(
                body,
                off,
                limit,
                key_position,
                stack,
                dict_check,
                &mut string,
            )?;
            spent.tokens += 1;
        }
        if !root_seen {
            return Err(DocError::Truncated); // empty body: a document has a root
        }
        debug_assert!(self.stack.is_empty());
        if BOUNDED {
            self.suspend(off, root_seen, None, spent);
        }
        Ok(CheckEnd::Done)
    }

    /// Writes a bounded run's locals back, the one place they are stored,
    /// and names the end of a run that stops short.
    #[inline]
    fn suspend(
        &mut self,
        off: usize,
        root_seen: bool,
        string: Option<StrCheck>,
        spent: Spent,
    ) -> CheckEnd {
        self.off = off;
        self.root_seen = root_seen;
        self.string = string;
        #[cfg(any(test, fuzzing))]
        {
            self.tally = CheckTally { tokens: spent.tokens, string_bytes: spent.string_bytes };
        }
        let _ = spent;
        CheckEnd::Yield
    }
}

/// Closes every scope that ends exactly at `off`. A scope can only close on
/// its recorded end, because child extents never cross it.
#[inline(always)]
fn close_scopes(stack: &mut Vec<Scope>, off: usize) -> Result<(), DocError> {
    while let Some(top) = stack.last() {
        debug_assert!(off <= top.end);
        if off != top.end {
            break;
        }
        if top.is_obj && !top.expects_key {
            return Err(DocError::BadKey); // closed mid-pair
        }
        stack.pop();
    }
    Ok(())
}

/// What one run has spent of its [`CheckBudget`].
#[derive(Copy, Clone, Default)]
struct Spent {
    tokens: usize,
    string_bytes: usize,
}

/// A checked key's own rule: a tabled key is never plain-encoded.
#[inline]
fn dict_check_key(
    body: &[u8],
    string: StrCheck,
    dict_check: &DictCheck<'_>,
) -> Result<(), DocError> {
    if string.is_key {
        dict_check.check_plain_key(&body[string.data_at..string.end])?;
    }
    Ok(())
}

/// Checks `string`'s UTF-8 from its next byte over one window: the bytes
/// the budget has left, and never fewer than one whole character (4 B), so
/// a window that ends inside a character still passes the characters
/// before it. `Ok(None)`: the string is checked. `Ok(Some(rest))`: the
/// budget is spent, and `rest` resumes at a character boundary — the last
/// one the window proved, never the window's end.
#[allow(
    clippy::arithmetic_side_effects,
    reason = "bound: `at <= end <= body.len() <= isize::MAX`; the window is at most \
              `end - at`, and `valid_up_to()` is at most the window; `spent` counts bytes of \
              one body"
)]
fn check_str_window(
    body: &[u8],
    string: StrCheck,
    bytes_max: usize,
    spent: &mut usize,
) -> Result<Option<StrCheck>, DocError> {
    let mut at = string.at;
    while at < string.end {
        if *spent >= bytes_max {
            return Ok(Some(StrCheck { at, ..string }));
        }
        let window = (bytes_max - *spent).max(CHAR_BYTES_MAX).min(string.end - at);
        *spent += window;
        match str::from_utf8(&body[at..at + window]) {
            Ok(_) => at += window,
            Err(error) => {
                // A sequence that is wrong, or one the string itself cuts short.
                if error.error_len().is_some() || at + window == string.end {
                    return Err(DocError::BadUtf8);
                }
                debug_assert!(error.valid_up_to() > 0, "a 4-byte window holds a character");
                at += if cfg!(inf_canary_ser_check_window_end) {
                    window // planted: resume inside the character
                } else {
                    error.valid_up_to()
                };
            }
        }
    }
    Ok(None)
}

/// Validate one plain canonical headerless idoc value and return its root.
/// This is the trust boundary for `DocDelta` operands (ADR-0043 D4).
pub(crate) fn canonical_fragment(bytes: &[u8]) -> Result<ValueRef<'_>, DocError> {
    validate_body(bytes, &[])?;
    let (value, end) = read_value(bytes, Dict::empty(), 0);
    debug_assert_eq!(end, bytes.len());
    Ok(value)
}

/// Validate a single value (or object key) starting at `off`, bounded by
/// `limit`. Pushes a scope for containers; returns the next offset.
#[allow(
    clippy::arithmetic_side_effects,
    reason = "bound: body[off] is indexed first, so off < body.len() <= isize::MAX; every \
              addend is a const <= 9, a u8 or u24 length, or a varint length (<= 10), so each \
              sum fits the 64-bit usize inf-foundation const-asserts"
)]
#[inline(always)]
fn validate_one<const BOUNDED: bool>(
    body: &[u8],
    off: usize,
    limit: usize,
    key_position: bool,
    stack: &mut Vec<Scope>,
    dict_check: &mut DictCheck<'_>,
    string: &mut Option<StrCheck>,
) -> Result<usize, DocError> {
    debug_assert!(off < limit);
    debug_assert!(limit <= body.len());
    let tag = body[off];
    // Key positions accept only string forms; everything else is a value.
    let is_string = matches!(tag, TAG_STR8 | TAG_STR24) || (FIXSTR_BASE..=0x9F).contains(&tag);
    if key_position {
        if tag == TAG_KEYREF && dict_check.active() {
            if off + 3 > limit {
                return Err(DocError::Truncated);
            }
            let id = u16::from_le_bytes([body[off + 1], body[off + 2]]) as usize;
            dict_check.use_ref(id)?;
            let top = stack.last_mut().expect("key position implies an open object");
            top.expects_key = false;
            return Ok(off + 3);
        }
        if !is_string {
            return Err(DocError::BadKey);
        }
        if BOUNDED {
            let top = stack.last_mut().expect("key position implies an open object");
            top.expects_key = false;
            return str_token(body, off, limit, true, string);
        }
        let (data_at, next) = validate_str(body, off, limit)?;
        dict_check.check_plain_key(&body[data_at..next])?;
        let top = stack.last_mut().expect("key position implies an open object");
        top.expects_key = false;
        return Ok(next);
    }
    // A completed value in an object flips it back to expecting a key.
    // Containers count as the value at push time (matches the builder).
    if let Some(top) = stack.last_mut()
        && top.is_obj
    {
        debug_assert!(!top.expects_key);
        top.expects_key = true;
    }
    if is_string {
        if BOUNDED {
            return str_token(body, off, limit, false, string);
        }
        return validate_str(body, off, limit).map(|(_, next)| next);
    }
    if tag.cast_signed() >= FIXINT_MIN_TAG {
        return Ok(off + 1); // fixint: 0x00..=0x7F and 0xE0..=0xFF
    }
    match tag {
        TAG_NULL | TAG_FALSE | TAG_TRUE => Ok(off + 1),
        TAG_I64 => {
            // Truncation and non-minimal encodings are indistinguishable
            // to the varint decoder; both refuse.
            let (raw, used) = varint::decode_u64(&body[off + 1..limit])
                .ok_or(DocError::NonCanonical("i64 varint"))?;
            let v = varint::unzigzag(raw);
            if (FIXINT_MIN..=FIXINT_MAX).contains(&v) {
                return Err(DocError::NonCanonical("fixint-range i64 tag"));
            }
            Ok(off + 1 + used)
        }
        TAG_F64 => {
            let end = off + 9;
            if end > limit {
                return Err(DocError::Truncated);
            }
            let bits = u64::from_le_bytes(body[off + 1..end].try_into().expect("9-byte extent"));
            if !f64::from_bits(bits).is_finite() {
                return Err(DocError::NonCanonical("non-finite f64"));
            }
            Ok(end)
        }
        TAG_OBJ | TAG_ARR => {
            if off + 4 > limit {
                return Err(DocError::Truncated);
            }
            if stack.len() == DEPTH_MAX {
                return Err(DocError::DepthExceeded);
            }
            let len = read_u24(body, off + 1);
            let end = off + 4 + len;
            if end > limit {
                return Err(DocError::BadLength);
            }
            stack.push(Scope { end, is_obj: tag == TAG_OBJ, expects_key: tag == TAG_OBJ });
            Ok(off + 4)
        }
        _ => Err(DocError::BadTag(tag)),
    }
}

/// The stepped check's string token: its extent now, its bytes by the
/// caller's windows. Returns the data offset, where the windows begin.
#[inline(always)]
fn str_token(
    body: &[u8],
    off: usize,
    limit: usize,
    is_key: bool,
    string: &mut Option<StrCheck>,
) -> Result<usize, DocError> {
    let (data_at, end) = str_extent(body, off, limit)?;
    *string = Some(StrCheck { data_at, at: data_at, end, is_key });
    Ok(data_at)
}

/// Validate one string form (canonical width + UTF-8); returns the data
/// offset and the next offset.
#[inline]
fn validate_str(body: &[u8], off: usize, limit: usize) -> Result<(usize, usize), DocError> {
    let (data_at, end) = str_extent(body, off, limit)?;
    if str::from_utf8(&body[data_at..end]).is_err() {
        return Err(DocError::BadUtf8);
    }
    Ok((data_at, end))
}

/// One string form's extent, its canonical width checked and its bytes
/// not yet read: the data offset and the next offset, inside `limit`.
#[inline(always)]
#[allow(
    clippy::arithmetic_side_effects,
    reason = "bound: body[off] is indexed first, so off < body.len() <= isize::MAX; every \
              addend is a const <= 9, a u8 or u24 length, or a varint length (<= 10), so each \
              sum fits the 64-bit usize inf-foundation const-asserts; \
              `t - FIXSTR_BASE` is under its `FIXSTR_BASE..=0x9F` guard"
)]
fn str_extent(body: &[u8], off: usize, limit: usize) -> Result<(usize, usize), DocError> {
    let (data_at, len) = match body[off] {
        t if (FIXSTR_BASE..=0x9F).contains(&t) => (off + 1, (t - FIXSTR_BASE) as usize),
        TAG_STR8 => {
            if off + 2 > limit {
                return Err(DocError::Truncated);
            }
            let len = body[off + 1] as usize;
            if len < STR8_MIN_LEN {
                return Err(DocError::NonCanonical("str8 under 32 bytes"));
            }
            (off + 2, len)
        }
        TAG_STR24 => {
            if off + 4 > limit {
                return Err(DocError::Truncated);
            }
            let len = read_u24(body, off + 1);
            if len < STR24_MIN_LEN {
                return Err(DocError::NonCanonical("str24 under 256 bytes"));
            }
            (off + 4, len)
        }
        _ => unreachable!("caller matched a string tag"),
    };
    let end = data_at + len;
    if end > limit {
        return Err(DocError::Truncated);
    }
    Ok((data_at, end))
}

#[cfg(test)]
std::thread_local! {
    /// The values this thread has skipped: a walk with no meter to count it.
    pub(crate) static VALUES_SKIPPED: core::cell::Cell<u64> = const { core::cell::Cell::new(0) };
}

/// Skip one validated value; O(1) for containers via the u24 length.
#[inline]
#[allow(
    clippy::arithmetic_side_effects,
    reason = "bound: body[off] is indexed first, so off < body.len() <= isize::MAX; every \
              addend is a const <= 9, a u8 or u24 length, or a varint length (<= 10), so each \
              sum fits the 64-bit usize inf-foundation const-asserts; \
              `tag - FIXSTR_BASE` is under its `FIXSTR_BASE..=0x9F` guard"
)]
pub(crate) fn skip_value(body: &[u8], off: usize) -> usize {
    debug_assert!(off < body.len());
    #[cfg(test)]
    VALUES_SKIPPED.with(|skipped| skipped.set(skipped.get() + 1));
    let tag = body[off];
    if tag.cast_signed() >= FIXINT_MIN_TAG {
        return off + 1;
    }
    if (FIXSTR_BASE..=0x9F).contains(&tag) {
        return off + 1 + (tag - FIXSTR_BASE) as usize;
    }
    match tag {
        TAG_NULL | TAG_FALSE | TAG_TRUE => off + 1,
        TAG_I64 => {
            let (_, used) = varint::decode_u64(&body[off + 1..]).expect("validated varint decodes");
            off + 1 + used
        }
        TAG_F64 => off + 9,
        TAG_STR8 => off + 2 + body[off + 1] as usize,
        TAG_STR24 => off + 4 + read_u24(body, off + 1),
        TAG_OBJ | TAG_ARR => off + 4 + read_u24(body, off + 1),
        TAG_KEYREF => off + 3,
        _ => unreachable!("validated tape has no unknown tags"),
    }
}

/// Decode one validated value at `off`; returns it plus the next offset:
/// [`value_at`]'s positions as borrowed views. The token is decoded there,
/// once.
#[inline]
pub(crate) fn read_value<'a>(body: &'a [u8], dict: Dict<'a>, off: usize) -> (ValueRef<'a>, usize) {
    let (value, next) = value_at(body, off);
    let view = match value {
        ValueAt::Null => ValueRef::Null,
        ValueAt::Bool(b) => ValueRef::Bool(b),
        ValueAt::I64(i) => ValueRef::I64(i),
        ValueAt::F64(f) => ValueRef::F64(f),
        ValueAt::Str { start } => ValueRef::Str(DocStr::new(&body[start..next])),
        ValueAt::Obj { start } => ValueRef::Obj(ObjRef { entries: &body[start..next], dict }),
        ValueAt::Arr { start } => ValueRef::Arr(ArrRef { body: &body[start..next], dict }),
    };
    (view, next)
}

/// One validated value as positions in its body: a string's payload or a
/// container's body begins at `start` and ends where the token does.
#[derive(Copy, Clone, Debug)]
pub(crate) enum ValueAt {
    Null,
    Bool(bool),
    I64(i64),
    F64(f64),
    Str { start: usize },
    Obj { start: usize },
    Arr { start: usize },
}

/// One validated value at `off` as positions, and the next offset: the one
/// decode of a value token. A walker that holds no borrow across a
/// suspension keeps the positions; [`read_value`] hands them out as views.
#[inline(always)]
#[allow(
    clippy::arithmetic_side_effects,
    reason = "bound: body[off] is indexed first, so off < body.len() <= isize::MAX; every \
              addend is a const <= 9, a u8 or u24 length, or a varint length (<= 10), so each \
              sum fits the 64-bit usize inf-foundation const-asserts; \
              `tag - FIXSTR_BASE` is under its `FIXSTR_BASE..=0x9F` guard"
)]
pub(crate) fn value_at(body: &[u8], off: usize) -> (ValueAt, usize) {
    debug_assert!(off < body.len());
    let tag = body[off];
    if tag.cast_signed() >= FIXINT_MIN_TAG {
        return (ValueAt::I64(i64::from(tag.cast_signed())), off + 1);
    }
    if (FIXSTR_BASE..=0x9F).contains(&tag) {
        return (ValueAt::Str { start: off + 1 }, off + 1 + (tag - FIXSTR_BASE) as usize);
    }
    match tag {
        TAG_NULL => (ValueAt::Null, off + 1),
        TAG_FALSE => (ValueAt::Bool(false), off + 1),
        TAG_TRUE => (ValueAt::Bool(true), off + 1),
        TAG_I64 => {
            let (raw, used) =
                varint::decode_u64(&body[off + 1..]).expect("validated varint decodes");
            (ValueAt::I64(varint::unzigzag(raw)), off + 1 + used)
        }
        TAG_F64 => {
            let bits =
                u64::from_le_bytes(body[off + 1..off + 9].try_into().expect("validated extent"));
            (ValueAt::F64(f64::from_bits(bits)), off + 9)
        }
        TAG_STR8 => (ValueAt::Str { start: off + 2 }, off + 2 + body[off + 1] as usize),
        TAG_STR24 => (ValueAt::Str { start: off + 4 }, off + 4 + read_u24(body, off + 1)),
        TAG_OBJ => (ValueAt::Obj { start: off + 4 }, off + 4 + read_u24(body, off + 1)),
        TAG_ARR => (ValueAt::Arr { start: off + 4 }, off + 4 + read_u24(body, off + 1)),
        _ => unreachable!("validated tape has no unknown tags"),
    }
}

/// Read one validated object key: a string form, or an interned-key ref
/// resolved by `table`'s walk of the dict. [`key_token`]'s positions as a
/// borrowed view.
#[inline]
fn read_key<'a>(
    body: &'a [u8],
    dict: Dict<'a>,
    off: usize,
    table: &mut TableWalk,
) -> (DocStr<'a>, usize) {
    match key_token(body, off) {
        (KeyToken::Body { start, end }, next) => (DocStr::new(&body[start..end]), next),
        (KeyToken::Tabled { id }, next) => (tabled_key(dict, id, table), next),
    }
}

/// A tabled key's text, by `table`'s walk.
#[cold]
fn tabled_key<'a>(dict: Dict<'a>, id: u16, table: &mut TableWalk) -> DocStr<'a> {
    #[cfg(feature = "doc-intern-keys")]
    {
        let (start, end) = table.read(dict, id);
        DocStr::new(&dict.table[start..end])
    }
    #[cfg(not(feature = "doc-intern-keys"))]
    {
        let _ = (dict, id, table);
        unreachable!("a tabled key is read under `doc-intern-keys` alone")
    }
}

/// One object key: its payload's bytes in the body, `start..end`, or its id
/// in the dictionary.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub(crate) enum KeyToken {
    Body { start: usize, end: usize },
    Tabled { id: u16 },
}

/// One validated object key at `off`, and the offset of its value: the one
/// decode of a key token. A key is a string form or a table reference; its
/// extent is read from its tag inline, and no table is.
#[inline(always)]
#[allow(
    clippy::arithmetic_side_effects,
    reason = "bound: body[off] is indexed first, so off < body.len() <= isize::MAX; every \
              addend is a const <= 4 or a u8 or u24 length, so each sum fits the 64-bit usize \
              inf-foundation const-asserts; `tag - FIXSTR_BASE` is under its \
              `FIXSTR_BASE..=0x9F` guard"
)]
pub(crate) fn key_token(body: &[u8], off: usize) -> (KeyToken, usize) {
    let tag = body[off];
    if tag == TAG_KEYREF {
        return tabled_token(body, off);
    }
    // Keys are string forms; fixstr (≤ 31 bytes) dominates.
    let (start, len) = if (FIXSTR_BASE..=0x9F).contains(&tag) {
        (off + 1, (tag - FIXSTR_BASE) as usize)
    } else if tag == TAG_STR8 {
        (off + 2, body[off + 1] as usize)
    } else if tag == TAG_STR24 {
        (off + 4, read_u24(body, off + 1))
    } else {
        unreachable!("validated object key positions hold strings")
    };
    let end = start + len;
    (KeyToken::Body { start, end }, end)
}

/// A tabled key's token: its id.
#[cold]
#[allow(
    clippy::arithmetic_side_effects,
    reason = "bound: body[off] is a key reference's tag, so its 3 bytes lie in the body and \
              off + 3 <= body.len() <= isize::MAX"
)]
fn tabled_token(body: &[u8], off: usize) -> (KeyToken, usize) {
    let id = u16::from_le_bytes([body[off + 1], body[off + 2]]);
    (KeyToken::Tabled { id }, off + 3)
}

/// One validated object entry at `off` of an entry region: its key, its value,
/// and the offsets of its value and of the entry behind it.
#[inline]
fn read_entry<'a>(
    entries: &'a [u8],
    dict: Dict<'a>,
    off: usize,
    table: &mut TableWalk,
) -> (DocStr<'a>, ValueRef<'a>, usize, usize) {
    let (key, value_at) = read_key(entries, dict, off, table);
    let (value, next) = read_value(entries, dict, value_at);
    (key, value, value_at, next)
}

/// Past the key of the validated entry at `off`: where its value begins.
#[inline(always)]
fn skip_key(entries: &[u8], off: usize) -> usize {
    key_token(entries, off).1
}

impl<'a> ObjRef<'a> {
    /// The entry region: where the object lives (ADR-0217 D5).
    #[inline]
    pub(crate) fn extent(&self) -> &'a [u8] {
        self.entries
    }

    /// The document's key table, for a walker of [`Self::extent`].
    #[inline]
    pub(crate) fn dict(&self) -> Dict<'a> {
        self.dict
    }

    #[inline]
    pub(crate) fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    #[inline]
    pub(crate) fn iter(&self) -> ObjIter<'a> {
        self.iter_from(0)
    }

    /// The key of the entry an iterator of this object passed at `off`.
    #[inline]
    pub(crate) fn key_from(&self, off: usize) -> DocStr<'a> {
        read_key(self.entries, self.dict, off, &mut TableWalk::default()).0
    }

    /// The entries from `off`, where an iterator of this object passed one.
    #[inline]
    pub(crate) fn iter_from(&self, off: usize) -> ObjIter<'a> {
        ObjIter { entries: self.entries, dict: self.dict, off, table: TableWalk::default() }
    }

    /// The entries, counted to one past `entries_max`: keys and values are
    /// skipped, none decoded.
    #[allow(
        clippy::arithmetic_side_effects,
        reason = "bound: each entry passed is at least two bytes of `entries`, so \
                  passed <= entries.len() <= isize::MAX, which a u64 holds"
    )]
    pub(crate) fn count_within(&self, entries_max: u64) -> u64 {
        let mut off = 0;
        let mut passed: u64 = 0;
        while off < self.entries.len() {
            passed += 1;
            if passed > entries_max {
                break;
            }
            off = skip_value(self.entries, skip_key(self.entries, off));
        }
        passed
    }

    /// The first entry of `key` (memcmp; the pinned rule, ADR-0036 D5): its
    /// ordinal, its value, and the offsets of the value's start and end in
    /// [`Self::extent`]. Each entry passed is charged with its compare; one
    /// refused is not compared, and answers none.
    ///
    /// It is the hot half of a depth-N fetch, so an entry passed is never
    /// built: its key's extent is read from the tag, the lengths compared
    /// before a byte is, and its value skipped. A tabled key compares two id
    /// bytes against the needle's id, resolved once (ADR-0038 D5); a plain
    /// tape pays one predicted branch for it. Inlined, as `skip_value` and
    /// `read_value` are: out of line, each level of a path copies the value
    /// through the stack.
    #[inline]
    #[allow(
        clippy::arithmetic_side_effects,
        reason = "bound: the ordinal counts entries of at least two bytes in a region under \
                  2^24 bytes; `end - start` is a token's extent, start <= end"
    )]
    pub(crate) fn find(
        &self,
        key: &[u8],
        charge: &mut SearchCharge,
    ) -> Option<(u32, ValueRef<'a>, [usize; 2])> {
        let needle = if self.dict.is_empty() { None } else { self.dict.find(key, charge) };
        if charge.is_refused() {
            return None;
        }
        let entries = self.entries;
        let (mut off, mut ordinal) = (0, 0u32);
        while off < entries.len() {
            let (token, value_at) = key_token(entries, off);
            let found = match token {
                KeyToken::Body { start, end } => {
                    let same_length = end - start == key.len();
                    charge.pass(same_length)?;
                    same_length && entries[start..end] == *key
                }
                KeyToken::Tabled { id } => {
                    charge.pass(false)?;
                    needle == Some(id)
                }
            };
            if found {
                let (value, next) = read_value(entries, self.dict, value_at);
                return Some((ordinal, value, [value_at, next]));
            }
            ordinal += 1;
            off = skip_value(entries, value_at);
        }
        None
    }
}

#[derive(Clone, Debug)]
pub(crate) struct ObjIter<'a> {
    entries: &'a [u8],
    dict: Dict<'a>,
    off: usize,
    table: TableWalk,
}

impl<'a> Iterator for ObjIter<'a> {
    type Item = (DocStr<'a>, ValueRef<'a>);

    fn next(&mut self) -> Option<Self::Item> {
        if self.off == self.entries.len() {
            return None;
        }
        let (key, value, _, next) = read_entry(self.entries, self.dict, self.off, &mut self.table);
        self.off = next;
        Some((key, value))
    }
}

impl<'a> ObjIter<'a> {
    /// The next entry, with the offsets of its key, of its value and of its
    /// end in [`ObjRef::extent`].
    #[inline]
    pub(crate) fn next_located(&mut self) -> Option<(DocStr<'a>, ValueRef<'a>, [usize; 3])> {
        if self.off == self.entries.len() {
            return None;
        }
        let (key, value, value_at, next) =
            read_entry(self.entries, self.dict, self.off, &mut self.table);
        let at = [self.off, value_at, next];
        self.off = next;
        Some((key, value, at))
    }

    /// The next entry's value, its key skipped.
    #[inline]
    pub(crate) fn next_value(&mut self) -> Option<ValueRef<'a>> {
        if self.off == self.entries.len() {
            return None;
        }
        let value_at = skip_key(self.entries, self.off);
        let (value, next) = read_value(self.entries, self.dict, value_at);
        self.off = next;
        Some(value)
    }

    /// The table entries the next key's read passes: none for a key in the
    /// body, and so none on a plain tape.
    #[inline]
    pub(crate) fn table_ahead(&self) -> u64 {
        #[cfg(feature = "doc-intern-keys")]
        if self.off < self.entries.len()
            && let (KeyToken::Tabled { id }, _) = key_token(self.entries, self.off)
        {
            return self.table.ahead(id);
        }
        0
    }
}

impl<'a> ArrRef<'a> {
    /// The element region: where the array lives (ADR-0217 D5).
    #[inline]
    pub(crate) fn extent(&self) -> &'a [u8] {
        self.body
    }

    /// The document's key table, for a walker of [`Self::extent`].
    #[inline]
    pub(crate) fn dict(&self) -> Dict<'a> {
        self.dict
    }

    #[inline]
    pub(crate) fn is_empty(&self) -> bool {
        self.body.is_empty()
    }

    #[inline]
    pub(crate) fn iter(&self) -> ArrIter<'a> {
        ArrIter { body: self.body, dict: self.dict, off: 0 }
    }

    /// The element at `ordinal`, with the offsets of its start and its end in
    /// [`Self::extent`], and the entries passed to it, or the array's entries
    /// when it has none. The walk stops one entry past `entries_max`, with no
    /// element.
    #[allow(
        clippy::arithmetic_side_effects,
        reason = "bound: each entry passed is at least one byte of `body`, so \
                  passed <= body.len() <= isize::MAX, which a u64 holds"
    )]
    #[inline]
    pub(crate) fn locate_within(
        &self,
        ordinal: u64,
        entries_max: u64,
    ) -> (Option<(ValueRef<'a>, [usize; 2])>, u64) {
        let mut off = 0;
        let mut passed: u64 = 0;
        while off < self.body.len() {
            passed += 1;
            if passed > entries_max {
                return (None, passed);
            }
            if passed > ordinal {
                let (value, next) = read_value(self.body, self.dict, off);
                return (Some((value, [off, next])), passed);
            }
            off = skip_value(self.body, off);
        }
        (None, passed)
    }

    /// [`Self::locate_within`]'s element alone.
    pub(crate) fn index_within(
        &self,
        ordinal: u64,
        entries_max: u64,
    ) -> (Option<ValueRef<'a>>, u64) {
        let (found, passed) = self.locate_within(ordinal, entries_max);
        (found.map(|(value, _)| value), passed)
    }
}

#[derive(Clone, Debug)]
pub(crate) struct ArrIter<'a> {
    body: &'a [u8],
    dict: Dict<'a>,
    off: usize,
}

impl<'a> Iterator for ArrIter<'a> {
    type Item = ValueRef<'a>;

    fn next(&mut self) -> Option<Self::Item> {
        if self.off == self.body.len() {
            return None;
        }
        let (value, next) = read_value(self.body, self.dict, self.off);
        self.off = next;
        Some(value)
    }
}

/// The canonical check as it stood before it became a resumable walk, kept
/// whole for the tests: the loop, the token check and the string check. The
/// stepped check's verdict is held equal to this copy's on every input. It
/// shares the dictionary bookkeeping, which a stepped document never
/// engages: a stepped document is plain.
#[cfg(test)]
pub(crate) mod frozen {
    use inf_foundation::varint;

    use super::{
        DictCheck, FIXINT_MAX, FIXINT_MIN, FIXINT_MIN_TAG, FIXSTR_BASE, STR8_MIN_LEN,
        STR24_MIN_LEN, TAG_ARR, TAG_F64, TAG_FALSE, TAG_I64, TAG_KEYREF, TAG_NULL, TAG_OBJ,
        TAG_STR8, TAG_STR24, TAG_TRUE, read_u24,
    };
    use crate::error::DocError;
    use crate::limits::DEPTH_MAX;

    /// One open container scope during validation.
    struct Scope {
        /// Absolute body offset where this container's region ends.
        end: usize,
        /// Objects track key/value alternation; arrays don't.
        is_obj: bool,
        /// In an object: the next element must be a key.
        expects_key: bool,
    }

    /// Walk a body as exactly one canonical root value. Iterative, explicit
    /// stack, depth-capped (the L9 decoder rule). O(n) single pass (plus the
    /// dict bookkeeping on interned tapes).
    pub(crate) fn validate_body(body: &[u8], dict: &[u8]) -> Result<(), DocError> {
        let mut stack: Vec<Scope> = Vec::new();
        let mut dict_check = DictCheck::new(dict);
        let mut off = 0usize;
        let mut root_seen = false;
        loop {
            // Close every scope that ends exactly here; a scope can only close
            // on its recorded end because child extents never cross it.
            while let Some(top) = stack.last() {
                debug_assert!(off <= top.end);
                if off != top.end {
                    break;
                }
                if top.is_obj && !top.expects_key {
                    return Err(DocError::BadKey); // closed mid-pair
                }
                stack.pop();
            }
            if off == body.len() {
                break;
            }
            if stack.is_empty() {
                if root_seen {
                    return Err(DocError::BadLength); // trailing bytes after root
                }
                root_seen = true;
            }
            let limit = stack.last().map_or(body.len(), |s| s.end);
            let key_position = stack.last().is_some_and(|s| s.is_obj && s.expects_key);
            off = validate_one(body, off, limit, key_position, &mut stack, &mut dict_check)?;
        }
        if !root_seen {
            return Err(DocError::Truncated); // empty body: a document has a root
        }
        debug_assert!(stack.is_empty());
        dict_check.finish()
    }

    /// Validate a single value (or object key) starting at `off`, bounded by
    /// `limit`. Pushes a scope for containers; returns the next offset.
    #[allow(
        clippy::arithmetic_side_effects,
        reason = "bound: body[off] is indexed first, so off < body.len() <= isize::MAX; every \
                  addend is a const <= 9, a u8 or u24 length, or a varint length (<= 10), so each \
                  sum fits the 64-bit usize inf-foundation const-asserts"
    )]
    fn validate_one(
        body: &[u8],
        off: usize,
        limit: usize,
        key_position: bool,
        stack: &mut Vec<Scope>,
        dict_check: &mut DictCheck<'_>,
    ) -> Result<usize, DocError> {
        debug_assert!(off < limit);
        debug_assert!(limit <= body.len());
        let tag = body[off];
        // Key positions accept only string forms; everything else is a value.
        let is_string = matches!(tag, TAG_STR8 | TAG_STR24) || (FIXSTR_BASE..=0x9F).contains(&tag);
        if key_position {
            if tag == TAG_KEYREF && dict_check.active() {
                if off + 3 > limit {
                    return Err(DocError::Truncated);
                }
                let id = u16::from_le_bytes([body[off + 1], body[off + 2]]) as usize;
                dict_check.use_ref(id)?;
                let top = stack.last_mut().expect("key position implies an open object");
                top.expects_key = false;
                return Ok(off + 3);
            }
            if !is_string {
                return Err(DocError::BadKey);
            }
            let (data_at, next) = validate_str(body, off, limit)?;
            dict_check.check_plain_key(&body[data_at..next])?;
            let top = stack.last_mut().expect("key position implies an open object");
            top.expects_key = false;
            return Ok(next);
        }
        // A completed value in an object flips it back to expecting a key.
        // Containers count as the value at push time (matches the builder).
        if let Some(top) = stack.last_mut()
            && top.is_obj
        {
            debug_assert!(!top.expects_key);
            top.expects_key = true;
        }
        if is_string {
            return validate_str(body, off, limit).map(|(_, next)| next);
        }
        if tag.cast_signed() >= FIXINT_MIN_TAG {
            return Ok(off + 1); // fixint: 0x00..=0x7F and 0xE0..=0xFF
        }
        match tag {
            TAG_NULL | TAG_FALSE | TAG_TRUE => Ok(off + 1),
            TAG_I64 => {
                // Truncation and non-minimal encodings are indistinguishable
                // to the varint decoder; both refuse.
                let (raw, used) = varint::decode_u64(&body[off + 1..limit])
                    .ok_or(DocError::NonCanonical("i64 varint"))?;
                let v = varint::unzigzag(raw);
                if (FIXINT_MIN..=FIXINT_MAX).contains(&v) {
                    return Err(DocError::NonCanonical("fixint-range i64 tag"));
                }
                Ok(off + 1 + used)
            }
            TAG_F64 => {
                let end = off + 9;
                if end > limit {
                    return Err(DocError::Truncated);
                }
                let bits =
                    u64::from_le_bytes(body[off + 1..end].try_into().expect("9-byte extent"));
                if !f64::from_bits(bits).is_finite() {
                    return Err(DocError::NonCanonical("non-finite f64"));
                }
                Ok(end)
            }
            TAG_OBJ | TAG_ARR => {
                if off + 4 > limit {
                    return Err(DocError::Truncated);
                }
                if stack.len() == DEPTH_MAX {
                    return Err(DocError::DepthExceeded);
                }
                let len = read_u24(body, off + 1);
                let end = off + 4 + len;
                if end > limit {
                    return Err(DocError::BadLength);
                }
                stack.push(Scope { end, is_obj: tag == TAG_OBJ, expects_key: tag == TAG_OBJ });
                Ok(off + 4)
            }
            _ => Err(DocError::BadTag(tag)),
        }
    }

    /// Validate one string form (canonical width + UTF-8); returns the data
    /// offset and the next offset.
    #[allow(
        clippy::arithmetic_side_effects,
        reason = "bound: body[off] is indexed first, so off < body.len() <= isize::MAX; every \
                  addend is a const <= 9, a u8 or u24 length, or a varint length (<= 10), so each \
                  sum fits the 64-bit usize inf-foundation const-asserts; \
                  `t - FIXSTR_BASE` is under its `FIXSTR_BASE..=0x9F` guard"
    )]
    fn validate_str(body: &[u8], off: usize, limit: usize) -> Result<(usize, usize), DocError> {
        let (data_at, len) = match body[off] {
            t if (FIXSTR_BASE..=0x9F).contains(&t) => (off + 1, (t - FIXSTR_BASE) as usize),
            TAG_STR8 => {
                if off + 2 > limit {
                    return Err(DocError::Truncated);
                }
                let len = body[off + 1] as usize;
                if len < STR8_MIN_LEN {
                    return Err(DocError::NonCanonical("str8 under 32 bytes"));
                }
                (off + 2, len)
            }
            TAG_STR24 => {
                if off + 4 > limit {
                    return Err(DocError::Truncated);
                }
                let len = read_u24(body, off + 1);
                if len < STR24_MIN_LEN {
                    return Err(DocError::NonCanonical("str24 under 256 bytes"));
                }
                (off + 4, len)
            }
            _ => unreachable!("caller matched a string tag"),
        };
        let end = data_at + len;
        if end > limit {
            return Err(DocError::Truncated);
        }
        if str::from_utf8(&body[data_at..end]).is_err() {
            return Err(DocError::BadUtf8);
        }
        Ok((data_at, end))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{self, Value};
    use crate::path::EntryMeter;

    #[test]
    fn u24_reader_checks_the_last_full_word() {
        let bytes = [0xEE, 0x56, 0x34, 0x12];
        assert_eq!(read_u24(&bytes, bytes.len() - 3), 0x12_3456);
        assert!(std::panic::catch_unwind(|| read_u24(&bytes, bytes.len() - 2)).is_err());
    }

    #[test]
    fn value_extents_accept_equality_and_refuse_one_byte_short() {
        let mut body = vec![0xEE, TAG_F64];
        body.extend_from_slice(&1.25f64.to_bits().to_le_bytes());
        for (limit, expected) in [(9, Err(DocError::Truncated)), (10, Ok(10))] {
            assert_eq!(
                validate_one::<false>(
                    &body,
                    1,
                    limit,
                    false,
                    &mut Vec::new(),
                    &mut DictCheck::new(&[]),
                    &mut None
                ),
                expected
            );
        }
        assert_eq!(validate_body(&[TAG_ARR, 1, 0, 0, TAG_NULL], &[]), Ok(()));
        assert_eq!(validate_body(&[TAG_ARR, 2, 0, 0, TAG_NULL], &[]), Err(DocError::BadLength));
    }

    /// The fixint tag band is 0x00..=0x7F and 0xE0..=0xFF (-32..=127).
    #[test]
    fn fixint_tag_band_edges() {
        for (tag, v) in [(0x00u8, 0i64), (0x7F, 127), (0xE0, -32), (0xFF, -1)] {
            assert_eq!(validate_body(&[tag], &[]), Ok(()), "tag {tag:#x}");
            let body = [tag];
            let (value, next) = read_value(&body, Dict::empty(), 0);
            assert!(matches!(value, ValueRef::I64(got) if got == v), "tag {tag:#x}");
            assert_eq!(next, 1);
            assert_eq!(skip_value(&[tag], 0), 1);
        }
        assert_eq!(validate_body(&[0xDF], &[]), Err(DocError::BadTag(0xDF)));
    }

    /// String extents at their width floors: exact fit validates and
    /// reads back; one byte short is `Truncated`.
    #[test]
    fn string_extent_edges() {
        for (header, len) in [(vec![TAG_STR8, 32], 32usize), (vec![TAG_STR24, 0, 1, 0], 256)] {
            let mut exact = header.clone();
            exact.extend(core::iter::repeat_n(b'a', len));
            assert_eq!(validate_body(&exact, &[]), Ok(()));
            assert_eq!(skip_value(&exact, 0), exact.len());
            let (value, next) = read_value(&exact, Dict::empty(), 0);
            assert_eq!(next, exact.len());
            let ValueRef::Str(text) = value else { panic!("a string form reads as a string") };
            assert_eq!(text.as_bytes(), &exact[header.len()..]);
            let short = &exact[..exact.len() - 1];
            assert_eq!(validate_body(short, &[]), Err(DocError::Truncated));
        }
        // A header cut inside its length field.
        assert_eq!(validate_body(&[TAG_STR8], &[]), Err(DocError::Truncated));
        assert_eq!(validate_body(&[TAG_STR24, 0, 1], &[]), Err(DocError::Truncated));
        assert_eq!(validate_body(&[TAG_OBJ, 0, 0], &[]), Err(DocError::Truncated));
        // The largest u24 length over an empty region.
        assert_eq!(validate_body(&[TAG_ARR, 0xFF, 0xFF, 0xFF], &[]), Err(DocError::BadLength));
        assert_eq!(validate_body(&[TAG_STR24, 0xFF, 0xFF, 0xFF], &[]), Err(DocError::Truncated));
    }

    #[test]
    fn canonicality_rejections() {
        // 0xA3 carrying a fixint-range value.
        let mut b = vec![TAG_I64];
        varint::encode_u64(varint::zigzag(5), &mut b);
        assert_eq!(validate_body(&b, &[]), Err(DocError::NonCanonical("fixint-range i64 tag")));
        // str8 under 32 bytes.
        assert_eq!(
            validate_body(&[TAG_STR8, 1, b'x'], &[]),
            Err(DocError::NonCanonical("str8 under 32 bytes"))
        );
        // Non-finite f64.
        let mut nan = vec![TAG_F64];
        nan.extend_from_slice(&f64::NAN.to_bits().to_le_bytes());
        assert_eq!(validate_body(&nan, &[]), Err(DocError::NonCanonical("non-finite f64")));
        // Reserved tag.
        assert_eq!(validate_body(&[0xA9], &[]), Err(DocError::BadTag(0xA9)));
        // Trailing bytes after the root value.
        assert_eq!(validate_body(&[TAG_NULL, TAG_NULL], &[]), Err(DocError::BadLength));
        // Empty body: no root.
        assert_eq!(validate_body(&[], &[]), Err(DocError::Truncated));
    }

    #[test]
    fn container_length_must_cover_exactly() {
        // arr claiming 2 bytes of body but holding one 1-byte value ⇒ the
        // second byte is read as a value and overruns... a truncated child.
        let bad = [TAG_ARR, 2, 0, 0, TAG_NULL, TAG_F64];
        assert!(validate_body(&bad, &[]).is_err());
        // arr whose len overruns the enclosing document.
        assert_eq!(validate_body(&[TAG_ARR, 9, 0, 0, TAG_NULL], &[]), Err(DocError::BadLength));
    }

    #[test]
    fn object_pairing_is_enforced() {
        // Key position must hold a string.
        assert_eq!(validate_body(&[TAG_OBJ, 1, 0, 0, TAG_NULL], &[]), Err(DocError::BadKey));
        // Object closing mid-pair (key without value).
        assert_eq!(validate_body(&[TAG_OBJ, 2, 0, 0, 0x81, b'k'], &[]), Err(DocError::BadKey));
    }

    /// Raw bytes: `depth` arrays around a null. The builder refuses depth
    /// 129 itself (typed — tested in build.rs), so the validator's cap
    /// needs hand-rolled nesting.
    fn raw_nested(depth: usize) -> Vec<u8> {
        let mut body = vec![TAG_NULL];
        for _ in 0..depth {
            let len = body.len();
            let mut outer =
                vec![TAG_ARR, (len & 0xFF) as u8, ((len >> 8) & 0xFF) as u8, (len >> 16) as u8];
            outer.append(&mut body);
            body = outer;
        }
        body
    }

    #[test]
    fn depth_cap_binds_at_129() {
        assert!(validate_body(&raw_nested(DEPTH_MAX), &[]).is_ok());
        assert_eq!(validate_body(&raw_nested(DEPTH_MAX + 1), &[]), Err(DocError::DepthExceeded));
    }

    /// ADR-0169 D3's operand walk: the deepest path, siblings and objects
    /// included, saturating one past the bound.
    #[test]
    fn nesting_depth_counts_the_deepest_container_path() {
        let fragment = |v: &Value| model::encode_fragment(v).expect("fragment");
        assert_eq!(nesting_depth(&fragment(&Value::I64(0))), 0);
        assert_eq!(nesting_depth(&fragment(&Value::Arr(vec![]))), 1);
        let siblings = Value::Arr(vec![
            Value::Arr(vec![Value::I64(1)]),
            Value::Arr(vec![Value::Arr(vec![Value::I64(2)])]),
            Value::I64(3),
        ]);
        assert_eq!(nesting_depth(&fragment(&siblings)), 3);
        let objects = Value::Obj(vec![
            ("a".into(), Value::Obj(vec![("b".into(), Value::Arr(vec![]))])),
            ("c".into(), Value::Str("x".repeat(300))),
        ]);
        assert_eq!(nesting_depth(&fragment(&objects)), 3);
        assert_eq!(nesting_depth(&raw_nested(DEPTH_MAX)), DEPTH_MAX);
        assert_eq!(nesting_depth(&raw_nested(DEPTH_MAX + 1)), DEPTH_MAX + 1);
        assert_eq!(nesting_depth(&raw_nested(DEPTH_MAX + 5)), DEPTH_MAX + 1);
    }

    /// ADR-0169 D4: the receipt's checked constructor accepts what the
    /// parser emits and refuses a 129th container and the interned form.
    #[test]
    fn canonical_doc_validates_what_a_store_may_hold() {
        let parsed = crate::JsonParser::new().parse(br#"{"a":[1,2]}"#).expect("parses");
        let doc = CanonicalDoc::validate(&parsed).expect("parser output is canonical");
        assert_eq!(doc.as_bytes(), &parsed[..]);
        assert_eq!(doc.body(), &parsed[HEADER_LEN..]);
        let mut deep = parsed[..HEADER_LEN].to_vec();
        let body = raw_nested(DEPTH_MAX + 1);
        deep[4..8].copy_from_slice(&u32::try_from(body.len()).expect("small").to_le_bytes());
        deep.extend_from_slice(&body);
        assert_eq!(CanonicalDoc::validate(&deep), Err(DocError::DepthExceeded));
        #[cfg(feature = "doc-intern-keys")]
        {
            let entry = |n: u8| format!(r#"{{"a-repeated-long-key":{n}}}"#);
            let repeated = format!("[{}]", (0..8).map(entry).collect::<Vec<_>>().join(","));
            let plain = crate::JsonParser::new().parse(repeated.as_bytes()).expect("parses");
            let interned = crate::intern::intern(&plain).expect("repeated keys intern");
            assert!(TapeDoc::from_bytes(&interned).is_ok(), "an interned tape validates");
            assert_eq!(
                CanonicalDoc::validate(&interned),
                Err(DocError::NonCanonical("interned form"))
            );
        }
    }

    #[test]
    fn traversal_reads_back_what_was_built() {
        let v = Value::Obj(vec![
            ("name".into(), Value::Str("Lens".into())),
            ("price".into(), Value::I64(4999)),
            ("tags".into(), Value::Arr(vec![Value::Str("optics".into())])),
        ]);
        let bytes = model::encode(&v).expect("encodes");
        let doc = TapeDoc::from_bytes(&bytes).expect("validates");
        let meter = &mut EntryMeter::new();
        let MatchValue::Obj(obj) = doc.root() else { panic!("root is an object") };
        assert_eq!(obj.len(meter), Ok(3));
        assert!(matches!(obj.get(b"price", meter), Ok(Some(MatchValue::I64(4999)))));
        let Ok(Some(MatchValue::Arr(tags))) = obj.get(b"tags", meter) else {
            panic!("tags is an array")
        };
        assert_eq!(tags.len(meter), Ok(1));
        let Ok(Some(MatchValue::Str(tag))) = tags.index(0, meter) else {
            panic!("a string element")
        };
        assert_eq!(tag.eq(b"optics", meter), Ok(true));
        assert!(matches!(tags.index(1, meter), Ok(None)));
        assert!(matches!(obj.get(b"missing", meter), Ok(None)));
    }
}
