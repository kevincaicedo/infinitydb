//! Path-mutation engine v1 (M3-S11/S12; ADR-0169 D1): two-phase
//! plan/apply per milestone §3.4 R4/R5, over plain canonical tape bytes.
//!
//! **Plan** resolves the full match set against the pre-mutation state
//! (canonical order — document order, deduplicated, ADR-0217 D4) and
//! plans the sites in that order: each one's operation is validated (type
//! checks, i64 range, non-finite results, index bounds), its edit's exact
//! byte range computed and its replacement counted. A site that takes the
//! replacements past the body cap is `TooLarge` there, ahead of a later
//! site's own error. The kept edits' composed depth follows, then the
//! post-edit body bound (ADR-0169 D1/D3). **Apply** then streams one new tape in a
//! single pass. Any validation failure returns before a byte of output
//! exists — there is no rollback path because nothing partial ever starts
//! (R4). A site inside an earlier planned edit's range is superseded by it
//! (the reverse-document-order apply semantics of R5, realized as
//! containment — byte-equivalent for every op except `Merge`, where the
//! containment reading IS the pinned contract: ADR-0042 D6): it is planned
//! no edit, while its result still reports against the pre-mutation state.
//!
//! A plan is bounded as it is built (ADR-0217 D9): its replacements' bytes
//! are summed against the body cap before they exist, an operand is
//! borrowed, and every read of a site charges the command's meter.
//!
//! **Backend v1 is a splice-rebuild** — O(document bytes) per command:
//! correct first. The L6 fast path (in-place tape/arena writes, slack
//! growth, node surgery, demand-morph) is M3-S16's story with its own
//! §4.1 budget row; this module's public shape is what S16 optimizes
//! under, and what S17's `DocDelta` replay reuses (the ops below map
//! 1:1 onto delta opcodes; operand fragments are canonical idoc, §3.4
//! R6).
//!
//! Purity fence (ADR-0217 D5): `apply` is a pure function of
//! (tape bytes, program, op) — positional iteration only, `BTreeMap` for
//! the patch set (deterministic order), no clocks, no randomness, no
//! hash-map iteration. Replay depends on it (L7).

use std::collections::BTreeMap;

use crate::cursor::{MatchArr, MatchObj, MatchValue, TapeRange};
use crate::emit::CONTAINER_OPEN_LEN;
use crate::header::HEADER_LEN;
use crate::limits::{DEPTH_MAX, DOC_BYTES_MAX, DocLimits};
use crate::merge::{MergePatch, Merged, on_tape};
use crate::path::{
    EntryMeter, EvalError, EvalLimits, FilterPath, FilteredError, Located, Matches, NodeFilter,
    PathProgram, SimpleStep, eval_located, eval_located_filtered,
};
use crate::tape::{
    CanonicalDoc, Dict, TAG_ARR, TAG_FALSE, TAG_OBJ, TAG_TRUE, TapeDoc, ValueRef, nesting_depth,
    read_u24, read_value, skip_value,
};
use crate::{emit, header, merge};

mod repl;

use repl::{Repl, ReplBudget};

/// A computed JSON number: the i64/f64 split is part of the durable
/// contract (integers preserved exactly — ADR-0036 D4).
#[derive(Copy, Clone, Debug, PartialEq)]
pub enum Number {
    I64(i64),
    F64(f64),
}

/// One path mutation. Operand fragments are canonical idoc **body**
/// bytes (header-less, plain form — §3.4 R6); S17 stores them verbatim
/// in `DocDelta` payloads.
#[derive(Copy, Clone, Debug)]
pub enum ApplyOp<'a> {
    /// `JSON.SET` on an existing-path shape: replace every match with
    /// `fragment`. The program is the full path.
    SetReplace {
        fragment: &'a [u8],
    },
    /// `JSON.SET` whose final segment is a child name: the program is
    /// the **parent** path; each matched object replaces the member if
    /// `key` exists or appends it (insertion order — ADR-0036 D5).
    /// Non-object parents are skipped (the oracle-pinned rule).
    SetMember {
        key: &'a [u8],
        fragment: &'a [u8],
    },
    /// `JSON.DEL` on a non-root path: remove every match (object
    /// members drop key + value; array elements shift left).
    Del,
    NumIncrBy(Number),
    NumMultBy(Number),
    /// Decoded UTF-8 payload of the JSON-string operand.
    StrAppend(&'a [u8]),
    Toggle,
    Clear,
    /// `JSON.ARRAPPEND` (M3-S13): the operand is one canonical **array**
    /// fragment whose elements are the argv values in order (ADR-0042
    /// D2 — one operand per future `DocDelta`); its element bytes splice
    /// onto the end of every matched array.
    ArrAppend {
        elements: &'a [u8],
    },
    /// `JSON.ARRINSERT`: `ArrAppend` at `index`. Negatives resolve
    /// against the length; the legal resolved range is `0..=len` — out
    /// of range aborts the whole command (§3.4 R4, ADR-0042 D3).
    ArrInsert {
        index: i64,
        elements: &'a [u8],
    },
    /// `JSON.ARRPOP`: negatives resolve, then clamp to `[0, len-1]`
    /// (out of range rounds to the nearest end); an empty array is the
    /// non-mutating `PoppedEmpty` arm (ADR-0042 D3).
    ArrPop {
        index: i64,
    },
    /// `JSON.ARRTRIM`: keep the inclusive `[start, stop]` window after
    /// negative resolution + clamping; never a range error (ADR-0042
    /// D3).
    ArrTrim {
        start: i64,
        stop: i64,
    },
    /// `JSON.MERGE` (M3-S14): RFC 7386 at the matched value; only null
    /// members inside an object patch delete members (ADR-0042 D6). The
    /// operand is the patch as a canonical fragment (§3.4 R6).
    Merge {
        patch: &'a [u8],
    },
}

/// What an op writes below the containers that enclose its edit: the
/// input of the composed-depth check (ADR-0169 D3).
#[derive(Copy, Clone, Debug)]
pub enum Written<'a> {
    /// One value at every edit: `SetReplace`'s and `SetMember`'s fragment,
    /// `Merge`'s patch. A merged value nests at least the patch and at most
    /// the patch or the surviving target, which is already within bound.
    Value(&'a [u8]),
    /// An array operand's elements: its wrapper is not written.
    Elements(&'a [u8]),
    /// Scalars, removals, an empty container or a sub-range of the
    /// pre-image: never deeper than the input.
    WithinPreImage,
}

impl<'a> ApplyOp<'a> {
    /// The op's row of ADR-0169 D3's table. Exhaustive, with no wildcard:
    /// a new op does not compile until it declares what it writes.
    pub fn written(&self) -> Written<'a> {
        match *self {
            ApplyOp::SetReplace { fragment } | ApplyOp::SetMember { fragment, .. } => {
                Written::Value(fragment)
            }
            ApplyOp::Merge { patch } => Written::Value(patch),
            ApplyOp::ArrAppend { elements } | ApplyOp::ArrInsert { elements, .. } => {
                Written::Elements(elements)
            }
            ApplyOp::Del
            | ApplyOp::NumIncrBy(_)
            | ApplyOp::NumMultBy(_)
            | ApplyOp::StrAppend(_)
            | ApplyOp::Toggle
            | ApplyOp::Clear
            | ApplyOp::ArrPop { .. }
            | ApplyOp::ArrTrim { .. } => Written::WithinPreImage,
        }
    }
}

/// Per-match outcome, in **raw (program) order** — replies echo raw
/// order (ADR-0217 D4) even though edits apply in document order.
#[derive(Copy, Clone, Debug, PartialEq)]
pub enum MatchResult {
    /// Type mismatch for the op (or a no-op `CLEAR`): untouched,
    /// reported as the oracle's `null`/uncounted arm.
    Skipped,
    /// New numeric value (`NUMINCRBY`/`NUMMULTBY`).
    Num(Number),
    /// New string length in bytes (`STRAPPEND` — S21 pins the oracle's
    /// unit).
    Len(u64),
    /// New boolean (`TOGGLE`).
    Toggled(bool),
    Cleared,
    Removed,
    Set,
    /// Where `JSON.ARRPOP`'s element lies in the **pre-mutation** body: the
    /// caller reads it from the frozen pre-image via [`TapeDoc::value_at`]
    /// (ADR-0042 D4).
    Popped(PoppedAt),
    /// `JSON.ARRPOP` on an empty array: a real array match that pops
    /// nothing — no edit, no version bump, `null` reply element.
    PoppedEmpty,
}

/// A popped element's byte offset into the body its plan ran on. A plan
/// makes one and nothing else does: an integer a caller chooses cannot become
/// a place to read (ADR-0217 D8).
///
/// ```compile_fail,E0423
/// let _ = inf_doc::PoppedAt(0u32);
/// ```
/// ```compile_fail,E0277
/// let _ = inf_doc::PoppedAt::from(0u32);
/// ```
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct PoppedAt(u32);

impl PoppedAt {
    #[cfg(any(test, fuzzing, feature = "test-support"))]
    pub fn offset(self) -> u32 {
        self.0
    }

    pub(crate) fn byte_offset(self) -> usize {
        self.0 as usize
    }
}

/// The apply verdict. `document` is the complete new document, the
/// receipt a store sink takes (ADR-0169 D4) — `None` when every match was
/// skipped: nothing changed, the caller must not rewrite the record or
/// bump the version (ADR-0041 D8).
#[derive(Clone, Debug)]
pub struct ApplyOutcome {
    pub document: Option<CanonicalDoc<'static>>,
    pub results: Vec<MatchResult>,
    /// Count of non-skipped matches (the `JSON.DEL`/`JSON.CLEAR` reply).
    pub applied: u32,
}

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum ApplyError {
    /// i64 arithmetic left the representable range (plan phase — nothing
    /// mutated; the R4 contract).
    Overflow,
    /// An f64 result was NaN/±Inf (idoc numbers are finite).
    NotANumber,
    /// The post-edit document would exceed the configured byte cap.
    TooLarge,
    /// A kept edit's enclosing containers plus the nesting it writes would
    /// pass the depth cap (plan phase — nothing mutated; ADR-0169 D3).
    DepthExceeded,
    /// An `ARRINSERT` index fell outside `0..=len` after negative
    /// resolution (plan phase — nothing mutated; the R4 contract).
    OutOfBounds,
    /// Root deletion is key lifecycle and must use the kernel `Delete`
    /// effect; it is never a document delta (ADR-0043 D5).
    RootDelete,
    Eval(EvalError),
}

/// Result of the ADR-0043 same-width scalar probe. `Unsupported` means
/// the canonical two-phase engine must run; every other arm is a complete
/// command verdict and the probe has either committed exactly once or
/// left the document untouched.
///
/// Neither `Copy` nor `Clone`: `Unsupported` carries the one [`Unapplied`]
/// proof its probe made (ADR-0099 A1).
#[derive(Debug, PartialEq)]
pub enum ScalarPatch {
    Unsupported(Unapplied),
    Missing,
    Skipped,
    Number(Number),
    Toggled(bool),
}

/// Proof that an in-place scalar probe changed no byte (ADR-0043 D1's
/// fall-through). Only this crate's two in-place patch functions make one,
/// and only on the arms that return before a byte changes. It is neither
/// `Copy` nor `Clone`, so one proof reopens one reply reservation that was
/// taken before the probe ran (ADR-0099 A1).
#[derive(Debug, PartialEq)]
pub struct Unapplied {
    _probe_wrote_nothing: (),
}

impl Unapplied {
    pub(crate) fn new() -> Unapplied {
        Unapplied { _probe_wrote_nothing: () }
    }

    /// A probe its store did not run: a body a reader holds is never
    /// patched in place, so its edit takes the general path (ADR-0212 D9).
    #[must_use]
    pub fn held() -> Unapplied {
        Unapplied::new()
    }

    /// A probe its caller never ran: a filter path holds no plain program
    /// for the in-place lane, so its edit takes the general apply and logs
    /// its full image (ADR-0246 D1).
    #[must_use]
    pub fn not_probed() -> Unapplied {
        Unapplied::new()
    }
}

/// The caller's answer when an in-place probe has decided it will patch:
/// the probe asks once, after it located a same-width edit and before it
/// writes. A store whose index admission declines the patch answers
/// `Declined`, and the probe falls through `Unsupported` with no byte
/// changed (ADR-0099 A1), so the general engine decides exactly (ADR-0223
/// D5).
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum ScalarLane {
    Open,
    Declined,
}

/// Allocation-free same-width scalar patch over a plain stored tape.
/// Only simple Child/Index paths enter; all other shapes fall through
/// before a byte changes (ADR-0043 D1), and so does an edit `admit`
/// declines, asked once the probe has decided it would write.
#[allow(clippy::disallowed_methods, reason = "raw: the scalar probe, one simple path a command")]
pub fn patch_scalar_in_place(
    idoc: &mut [u8],
    program: &PathProgram,
    op: &ApplyOp<'_>,
    admit: impl FnOnce() -> ScalarLane,
) -> Result<ScalarPatch, ApplyError> {
    if idoc.get(3).copied().unwrap_or(0) != 0 {
        return Ok(ScalarPatch::Unsupported(Unapplied::new()));
    }
    let Some(steps) = program.simple_steps() else {
        return Ok(ScalarPatch::Unsupported(Unapplied::new()));
    };
    let body = &idoc[HEADER_LEN..];
    let Some(at) = locate_simple(body, steps) else {
        return Ok(ScalarPatch::Missing);
    };
    match *op {
        ApplyOp::NumIncrBy(operand) | ApplyOp::NumMultBy(operand) => {
            let (value, end) = read_value(body, Dict::empty(), at);
            let current = match value {
                ValueRef::I64(v) => Number::I64(v),
                ValueRef::F64(v) => Number::F64(v),
                ValueRef::Null
                | ValueRef::Bool(_)
                | ValueRef::Str(_)
                | ValueRef::Obj(_)
                | ValueRef::Arr(_) => return Ok(ScalarPatch::Skipped),
            };
            let result = number_op(current, operand, matches!(op, ApplyOp::NumMultBy(_)))?;
            let mut encoded = [0u8; emit::I64_MAX_LEN];
            let len = encode_number(result, &mut encoded);
            if len != end - at || admit() == ScalarLane::Declined {
                return Ok(ScalarPatch::Unsupported(Unapplied::new()));
            }
            idoc[HEADER_LEN + at..HEADER_LEN + end].copy_from_slice(&encoded[..len]);
            Ok(ScalarPatch::Number(result))
        }
        ApplyOp::Toggle => {
            let (toggled, tag) = match body[at] {
                TAG_FALSE => (true, TAG_TRUE),
                TAG_TRUE => (false, TAG_FALSE),
                _ => return Ok(ScalarPatch::Skipped),
            };
            if admit() == ScalarLane::Declined {
                return Ok(ScalarPatch::Unsupported(Unapplied::new()));
            }
            idoc[HEADER_LEN + at] = tag;
            Ok(ScalarPatch::Toggled(toggled))
        }
        ApplyOp::SetReplace { .. }
        | ApplyOp::SetMember { .. }
        | ApplyOp::Del
        | ApplyOp::StrAppend(_)
        | ApplyOp::Clear
        | ApplyOp::ArrAppend { .. }
        | ApplyOp::ArrInsert { .. }
        | ApplyOp::ArrPop { .. }
        | ApplyOp::ArrTrim { .. }
        | ApplyOp::Merge { .. } => Ok(ScalarPatch::Unsupported(Unapplied::new())),
    }
}

fn locate_simple<'a>(body: &[u8], steps: impl Iterator<Item = SimpleStep<'a>>) -> Option<usize> {
    let mut at = 0usize;
    for step in steps {
        at = match step {
            SimpleStep::Child(key) => locate_child(body, at, key)?,
            SimpleStep::Index(index) => locate_index(body, at, index)?,
        };
    }
    Some(at)
}

#[allow(clippy::disallowed_methods, reason = "raw: the scalar probe, one simple path a command")]
fn locate_child(body: &[u8], at: usize, key: &[u8]) -> Option<usize> {
    if body[at] != TAG_OBJ {
        return None;
    }
    let end = skip_value(body, at);
    let mut off = at + 4;
    while off < end {
        let (ValueRef::Str(candidate), value_at) = read_value(body, Dict::empty(), off) else {
            unreachable!("validated object keys are strings")
        };
        if candidate.as_bytes() == key {
            return Some(value_at);
        }
        off = skip_value(body, value_at);
    }
    None
}

fn locate_index(body: &[u8], at: usize, index: i64) -> Option<usize> {
    if body[at] != TAG_ARR {
        return None;
    }
    let len = arr_len(body, at);
    let ordinal = u64::try_from(resolve_index(index, len)).ok().filter(|&n| n < len)?;
    Some(arr_nth_offset(body, at, ordinal))
}

/// Element count of the array value at `at` (tape arrays store no count —
/// ADR-0036 D3).
#[allow(
    clippy::disallowed_methods,
    reason = "raw: the scalar probe's array and the request's operand, each once a command"
)]
fn arr_len(body: &[u8], at: usize) -> u64 {
    debug_assert_eq!(body[at], TAG_ARR);
    let end = skip_value(body, at);
    let mut off = at + CONTAINER_OPEN_LEN;
    let mut count = 0;
    while off < end {
        off = skip_value(body, off);
        count += 1;
    }
    count
}

/// Byte offset of element `n` of the array at `at`.
#[allow(clippy::disallowed_methods, reason = "raw: the scalar probe, one simple path a command")]
fn arr_nth_offset(body: &[u8], at: usize, n: u64) -> usize {
    let mut off = at + CONTAINER_OPEN_LEN;
    for _ in 0..n {
        off = skip_value(body, off);
    }
    off
}

fn encode_number(number: Number, out: &mut [u8; emit::I64_MAX_LEN]) -> usize {
    match number {
        Number::F64(value) => {
            let encoded: &mut [u8; emit::F64_LEN] =
                (&mut out[..emit::F64_LEN]).try_into().expect("i64 scratch fits f64 encoding");
            emit::f64_into(encoded, value);
            emit::F64_LEN
        }
        Number::I64(value) => emit::i64_into(out, value),
    }
}

impl core::fmt::Display for ApplyError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            ApplyError::Overflow => write!(f, "arithmetic overflows a 64-bit integer"),
            ApplyError::NotANumber => write!(f, "result is not a number"),
            ApplyError::TooLarge => write!(f, "document too large"),
            ApplyError::DepthExceeded => write!(f, "document nesting too deep"),
            ApplyError::OutOfBounds => write!(f, "index out of bounds"),
            ApplyError::RootDelete => write!(f, "document root deletion requires a key delete"),
            ApplyError::Eval(e) => write!(f, "{e}"),
        }
    }
}

impl core::error::Error for ApplyError {}

impl From<EvalError> for ApplyError {
    fn from(e: EvalError) -> ApplyError {
        ApplyError::Eval(e)
    }
}

/// Apply `op` at every location `program` matches in `doc`.
///
/// `doc` must be the **plain** canonical form (never interned — the
/// store's freeze path guarantees it; ADR-0038 D3 keeps interning
/// storage-local). `doc_limits` bounds the output: the kept edits'
/// composed depth, then its body bytes (ADR-0169 D1/D3). The plan holds its
/// replacements to the body bytes first, site by site (ADR-0217 D9), so a
/// write whose replacements pass them is `TooLarge` whatever a later site or
/// the depth would answer. The walk and the plan are charged to the command's
/// `meter` (ADR-0217 D6); a spent one leaves no output.
pub fn apply(
    doc: &TapeDoc<'_>,
    program: &PathProgram,
    op: &ApplyOp<'_>,
    limits: &EvalLimits,
    doc_limits: DocLimits,
    meter: &mut EntryMeter,
) -> Result<ApplyOutcome, ApplyError> {
    if program.is_root() && matches!(op, ApplyOp::Del) {
        return Err(ApplyError::RootDelete);
    }
    debug_assert!(doc.is_plain(), "apply requires the plain canonical form (ADR-0038 D3)");
    let located = eval_located(program, doc.root(), limits, meter)?;
    plan_located(doc, located, op, doc_limits, meter)
}

/// [`apply`] over a filter path (ADR-0246 D3): its located walk judges each
/// filter's candidates by `filters`, every test before any plan (I8); a
/// filter path is never the root, so it deletes no document.
pub fn apply_filtered<F: NodeFilter>(
    doc: &TapeDoc<'_>,
    path: &FilterPath,
    op: &ApplyOp<'_>,
    limits: &EvalLimits,
    doc_limits: DocLimits,
    meter: &mut EntryMeter,
    filters: &mut F,
) -> Result<ApplyOutcome, FilteredError<ApplyError>> {
    debug_assert!(doc.is_plain(), "apply requires the plain canonical form (ADR-0038 D3)");
    let located = match eval_located_filtered(path, doc.root(), limits, meter, filters) {
        Ok(located) => located,
        Err(FilteredError::Eval(error)) => return Err(FilteredError::Eval(error.into())),
        Err(FilteredError::Fuel) => return Err(FilteredError::Fuel),
    };
    plan_located(doc, located, op, doc_limits, meter).map_err(FilteredError::Eval)
}

/// The plan and the output of a located walk's match set.
fn plan_located(
    doc: &TapeDoc<'_>,
    located: Located<'_>,
    op: &ApplyOp<'_>,
    doc_limits: DocLimits,
    meter: &mut EntryMeter,
) -> Result<ApplyOutcome, ApplyError> {
    #[allow(clippy::disallowed_methods, reason = "raw: a slice, for the two one-pass uses below")]
    let body = doc.body();
    let Located { matches, values } = located;
    let canon = matches.canonical();
    let sites = locate_all(body, &matches, &canon.ids);
    debug_assert_eq!(sites.len(), canon.ids.len(), "every match locates on its own tape");

    let last_start = sites.last().map_or(0, |site| site.value_start);
    let mut plan = Plan::new(op, last_start, doc_limits.body_bytes_max());
    for (site, &id) in sites.iter().zip(&canon.ids) {
        plan.add(site, values[id as usize], meter)?;
    }
    let Plan { op: planned, results, edits, .. } = plan;
    // A merge's buffer and indexes are not held beside the output.
    drop(planned);
    let results = raw_order_results(&matches, &canon.ids, &results);
    let applied = results.iter().filter(|r| !matches!(r, MatchResult::Skipped)).count() as u32;
    let kept = in_stream_order(edits);
    if kept.is_empty() {
        return Ok(ApplyOutcome { document: None, results, applied });
    }
    check_depth(&kept, op, doc_limits.depth_max())?;
    let bytes = build_output(body, &kept, doc_limits.body_bytes_max())?;
    #[allow(clippy::disallowed_methods, reason = "raw: O(1), it wraps the bytes it is given")]
    let document = CanonicalDoc::emitted(bytes);
    Ok(ApplyOutcome { document: Some(document), results, applied })
}

/// Refuse, before any output byte exists, a kept edit whose enclosing
/// containers plus the nesting its op writes pass `depth_max` (ADR-0169
/// D3). Every planned edit is kept, so no site inside an earlier one can
/// refuse an output that never contains it; the operand is walked once per
/// command.
#[allow(clippy::disallowed_methods, reason = "raw: the request's own operand, once a command")]
fn check_depth(kept: &[Edit<'_>], op: &ApplyOp<'_>, depth_max: usize) -> Result<(), ApplyError> {
    let below = match op.written() {
        Written::WithinPreImage => return Ok(()),
        Written::Value(value) => nesting_depth(value),
        // The wrapper array is one of the operand's containers, not written.
        Written::Elements(wrapper) => nesting_depth(wrapper).saturating_sub(1),
    };
    let enclosing = kept.iter().map(|edit| edit.patch.len()).max().unwrap_or(0);
    if enclosing + below > depth_max {
        return Err(ApplyError::DepthExceeded);
    }
    Ok(())
}

/// Wrap parsed value fragments into the single canonical **array**
/// operand `ARRAPPEND`/`ARRINSERT` carry (ADR-0042 D2 — one operand per
/// `DocDelta`). It refuses what the delta decoder would refuse: an element
/// nesting `DEPTH_MAX` makes the wrapper nest one more (`DepthExceeded`,
/// ADR-0169 D3), and a combined operand past the u24/document ceiling is
/// `TooLarge`. The command layer calls it while the operands parse, ahead
/// of path compile and key lookup.
#[allow(clippy::disallowed_methods, reason = "raw: the request's own operand, once a command")]
pub fn array_operand(fragments: &[&[u8]]) -> Result<Vec<u8>, ApplyError> {
    debug_assert!(!fragments.is_empty(), "command arity guarantees at least one value");
    if fragments.iter().any(|fragment| nesting_depth(fragment) >= DEPTH_MAX) {
        return Err(ApplyError::DepthExceeded);
    }
    let body: usize = fragments.iter().map(|f| f.len()).sum();
    if body > DOC_BYTES_MAX - 4 {
        return Err(ApplyError::TooLarge);
    }
    let mut out = Vec::with_capacity(4 + body);
    out.push(TAG_ARR);
    out.extend_from_slice(&(body as u32).to_le_bytes()[..3]);
    for fragment in fragments {
        out.extend_from_slice(fragment);
    }
    Ok(out)
}

/// The `JSON.MERGE` creation value (ADR-0042 D6): `MergePatch(absent,
/// patch)` — object patches merge into `{}` (nulls stripped through
/// object chains), everything else is literal — as a complete document
/// (header + body), ready for `json_set`. The receipt rests on a
/// canonical patch (ADR-0169 D4's trusted input): its nesting equals the
/// patch's.
#[allow(clippy::disallowed_methods, reason = "raw: O(1), it wraps the bytes it is given")]
pub fn merge_absent_document(patch_fragment: &[u8]) -> CanonicalDoc<'static> {
    let mut out = vec![0u8; HEADER_LEN];
    merge::merge_absent(patch_fragment, &mut out);
    let body_len = (out.len() - HEADER_LEN) as u32;
    header::patch(&mut out, 0, body_len);
    debug_assert!(TapeDoc::from_bytes(&out).is_ok(), "merge emits canonical documents");
    CanonicalDoc::emitted(out)
}

// ---- plan ------------------------------------------------------------------

/// One located match on the tape: byte extents plus the enclosing
/// container headers whose u24 lengths an edit here must re-cover.
struct Site {
    /// Entry start: the key tag for object members, `value_start`
    /// otherwise — `Del` removes the whole entry.
    entry_start: u32,
    value_start: u32,
    value_end: u32,
    /// Container header offsets from root to parent (ascending).
    ancestors: Vec<u32>,
}

impl Site {
    /// A range of this site's own container, as body offsets.
    fn inside(&self, range: TapeRange) -> (u32, u32) {
        let entries_at = self.value_start + CONTAINER_OPEN_LEN as u32;
        (entries_at + range.begin, entries_at + range.end)
    }

    fn bytes(&self) -> usize {
        (self.value_end - self.value_start) as usize
    }

    /// The edit of the whole value.
    fn replaced<'a>(&self, repl: Repl<'a>) -> Edit<'a> {
        Edit {
            start: self.value_start,
            end: self.value_end,
            depth: self.ancestors.len() as u16,
            repl,
            patch: self.ancestors.clone(),
        }
    }

    /// An edit of the container's own entries, `below` it.
    fn edited<'a>(&self, (start, end): (u32, u32), below: u16, repl: Repl<'a>) -> Edit<'a> {
        let mut patch = Vec::with_capacity(self.ancestors.len() + 1);
        patch.extend_from_slice(&self.ancestors);
        patch.push(self.value_start);
        Edit { start, end, depth: self.ancestors.len() as u16 + below, repl, patch }
    }
}

/// One planned byte edit. `depth` orders same-offset inserts:
/// a deeper container's append must land before its ancestor's
/// (both extend the same byte position; the deeper bytes belong to the
/// inner extent).
struct Edit<'a> {
    start: u32,
    end: u32,
    depth: u16,
    repl: Repl<'a>,
    /// Headers to grow/shrink by this edit's delta (site ancestors, plus
    /// the container itself for member inserts).
    patch: Vec<u32>,
}

/// The planned non-empty ranges a later site may still lie inside: the last
/// is the first one the sites, in document order, come to the end of.
#[derive(Default)]
struct OpenRanges {
    open: Vec<(u32, u32)>,
}

impl OpenRanges {
    /// Whether an earlier planned edit's range holds `site`'s value. The
    /// ranges the sites have passed close here.
    fn hold(&mut self, site: &Site) -> bool {
        while self.open.last().is_some_and(|&(_, end)| end <= site.value_start) {
            self.open.pop();
        }
        // The planted canary holds no site, so each inside an earlier edit is
        // planned one of its own.
        if cfg!(inf_canary_plan_contained_edits) {
            return false;
        }
        self.open
            .last()
            .is_some_and(|&(start, end)| start <= site.value_start && site.value_end <= end)
    }

    /// A range planned for the site just seen: it lies before every range
    /// still open, or in none.
    fn open(&mut self, edit: &Edit<'_>) {
        if edit.start == edit.end {
            return;
        }
        debug_assert!(
            cfg!(inf_canary_plan_contained_edits)
                || self.open.last().is_none_or(|&(start, _)| edit.end <= start),
            "a planned range lies before the ones still open"
        );
        self.open.push((edit.start, edit.end));
        debug_assert!(self.open.len() <= DEPTH_MAX + 1, "at most one a container that is open");
    }
}

/// An op as its sites take it: what its operand comes to is worked out once a
/// command, however many sites there are.
enum SiteOp<'a> {
    Replace(&'a [u8]),
    Member {
        key: &'a [u8],
        value: &'a [u8],
    },
    Del,
    Number {
        operand: Number,
        mul: bool,
    },
    StrAppend(&'a [u8]),
    Toggle,
    Clear,
    /// An insert at `index`, or at the end.
    Splice {
        index: Option<i64>,
        elements: &'a [u8],
        added: u64,
    },
    Pop {
        index: i64,
    },
    Trim {
        start: i64,
        stop: i64,
    },
    Merge(MergePatch<'a>),
}

impl<'a> SiteOp<'a> {
    fn of(op: &ApplyOp<'a>) -> SiteOp<'a> {
        match *op {
            ApplyOp::SetReplace { fragment } => SiteOp::Replace(fragment),
            ApplyOp::SetMember { key, fragment } => SiteOp::Member { key, value: fragment },
            ApplyOp::Del => SiteOp::Del,
            ApplyOp::NumIncrBy(operand) => SiteOp::Number { operand, mul: false },
            ApplyOp::NumMultBy(operand) => SiteOp::Number { operand, mul: true },
            ApplyOp::StrAppend(payload) => SiteOp::StrAppend(payload),
            ApplyOp::Toggle => SiteOp::Toggle,
            ApplyOp::Clear => SiteOp::Clear,
            ApplyOp::ArrAppend { elements } => SiteOp::splice(None, elements),
            ApplyOp::ArrInsert { index, elements } => SiteOp::splice(Some(index), elements),
            ApplyOp::ArrPop { index } => SiteOp::Pop { index },
            ApplyOp::ArrTrim { start, stop } => SiteOp::Trim { start, stop },
            ApplyOp::Merge { patch } => SiteOp::Merge(MergePatch::new(patch)),
        }
    }

    /// Over the one canonical array fragment of ADR-0042 D2.
    fn splice(index: Option<i64>, operand: &'a [u8]) -> SiteOp<'a> {
        let added = arr_len(operand, 0);
        debug_assert!(added > 0, "command arity guarantees at least one value");
        SiteOp::Splice { index, elements: &operand[CONTAINER_OPEN_LEN..], added }
    }
}

/// A site as the plan reads it.
struct SiteRead<'a, 's> {
    site: &'s Site,
    value: MatchValue<'a>,
    /// An earlier planned edit's range holds it: it is planned no edit.
    contained: bool,
    /// No site of the command lies past its value: an edit of that holds
    /// every site behind it.
    last: bool,
}

enum Verdict<'a> {
    Skip,
    /// A result and no edit.
    Keep(MatchResult),
    Edit(MatchResult, Edit<'a>),
}

struct Plan<'a> {
    op: SiteOp<'a>,
    /// Where the last site's value begins.
    last_start: u32,
    budget: ReplBudget,
    open: OpenRanges,
    results: Vec<MatchResult>,
    edits: Vec<Edit<'a>>,
}

impl<'a> Plan<'a> {
    fn new(op: &ApplyOp<'a>, last_start: u32, body_bytes_max: usize) -> Plan<'a> {
        Plan {
            op: SiteOp::of(op),
            last_start,
            budget: ReplBudget::new(body_bytes_max),
            open: OpenRanges::default(),
            results: Vec::new(),
            edits: Vec::new(),
        }
    }

    /// Plans the next site in document order.
    fn add(
        &mut self,
        site: &Site,
        value: MatchValue<'a>,
        meter: &mut EntryMeter,
    ) -> Result<(), ApplyError> {
        let contained = self.open.hold(site);
        let last = self.last_start < site.value_end;
        let read = SiteRead { site, value, contained, last };
        match plan_site(&mut self.op, &read, &mut self.budget, meter)? {
            Verdict::Skip => self.results.push(MatchResult::Skipped),
            Verdict::Keep(result) => self.results.push(result),
            Verdict::Edit(result, edit) => {
                self.results.push(result);
                // Behind the last site there is none to hold.
                if site.value_start < self.last_start {
                    self.open.open(&edit);
                }
                self.edits.push(edit);
            }
        }
        Ok(())
    }
}

/// Validate one op against one pre-mutation site and compute its edit: every
/// error path returns before any output byte exists. A contained
/// site answers what it answers alone and is planned nothing (ADR-0217 D9).
fn plan_site<'a>(
    op: &mut SiteOp<'a>,
    read: &SiteRead<'a, '_>,
    budget: &mut ReplBudget,
    meter: &mut EntryMeter,
) -> Result<Verdict<'a>, ApplyError> {
    let &SiteRead { site, value, contained, last } = read;
    // The planted canary drops a contained site's answer with its edit.
    if cfg!(inf_canary_plan_contained_skipped) && contained {
        return Ok(Verdict::Skip);
    }
    Ok(match op {
        SiteOp::Replace(_) if contained => Verdict::Keep(MatchResult::Set),
        SiteOp::Replace(fragment) => {
            Verdict::Edit(MatchResult::Set, site.replaced(budget.borrowed(fragment)?))
        }
        SiteOp::Member { key, value } => plan_member_set(read, key, value, budget, meter)?,
        SiteOp::Del if contained => Verdict::Keep(MatchResult::Removed),
        SiteOp::Del => {
            let edit = Edit { start: site.entry_start, ..site.replaced(budget.removal()) };
            Verdict::Edit(MatchResult::Removed, edit)
        }
        SiteOp::Number { operand, mul } => plan_number(read, *operand, *mul, budget)?,
        SiteOp::StrAppend(payload) => {
            let MatchValue::Str(old) = value else { return Ok(Verdict::Skip) };
            let result = MatchResult::Len((old.len() + payload.len()) as u64);
            Verdict::Edit(result, site.replaced(budget.appended(old, payload, meter)?))
        }
        SiteOp::Toggle => {
            let MatchValue::Bool(b) = value else { return Ok(Verdict::Skip) };
            let toggled: &[u8] = if b { &[TAG_FALSE] } else { &[TAG_TRUE] };
            Verdict::Edit(MatchResult::Toggled(!b), site.replaced(budget.borrowed(toggled)?))
        }
        SiteOp::Clear => match cleared(value) {
            None => Verdict::Skip,
            Some(_) if contained => Verdict::Keep(MatchResult::Cleared),
            Some(empty) => {
                Verdict::Edit(MatchResult::Cleared, site.replaced(budget.borrowed(empty)?))
            }
        },
        SiteOp::Splice { index, elements, added } => {
            let MatchValue::Arr(array) = value else { return Ok(Verdict::Skip) };
            let len = array.len(meter)?;
            let at = splice_at(site, array, *index, len, meter)?;
            let edit = site.edited((at, at), 1, budget.borrowed(elements)?);
            Verdict::Edit(MatchResult::Len(len + *added), edit)
        }
        SiteOp::Pop { index } => {
            let MatchValue::Arr(array) = value else { return Ok(Verdict::Skip) };
            plan_arr_pop(read, array, *index, budget, meter)?
        }
        SiteOp::Trim { start, stop } => {
            let MatchValue::Arr(array) = value else { return Ok(Verdict::Skip) };
            plan_arr_trim(read, array, (*start, *stop), budget, meter)?
        }
        // Overlap contract (ADR-0042 D6): every site's merge is a pure
        // function of the pre-mutation snapshot, and a site inside a changed
        // ancestor is superseded by it — for Merge the containment IS the
        // semantics, not merely a reverse-order equivalence (an ancestor's
        // merge depends on descendant values, so the two readings differ).
        SiteOp::Merge(_) if contained => Verdict::Keep(MatchResult::Set),
        SiteOp::Merge(patch) => {
            let site_bytes = site.bytes();
            match patch.merge(value, site_bytes, budget.left(), last, meter)? {
                // Byte-equal (`{}` into anything): the ADR-0041 D8 no-op
                // discipline — uncounted, no rewrite, no version.
                Merged::Unchanged => Verdict::Skip,
                Merged::Literal(patch) => {
                    Verdict::Edit(MatchResult::Set, site.replaced(budget.borrowed(patch)?))
                }
                Merged::Object(bytes) => {
                    Verdict::Edit(MatchResult::Set, site.replaced(budget.merged(bytes)?))
                }
            }
        }
    })
}

fn plan_number<'a>(
    read: &SiteRead<'a, '_>,
    operand: Number,
    mul: bool,
    budget: &mut ReplBudget,
) -> Result<Verdict<'a>, ApplyError> {
    let current = match read.value {
        MatchValue::I64(v) => Number::I64(v),
        MatchValue::F64(v) => Number::F64(v),
        MatchValue::Null
        | MatchValue::Bool(_)
        | MatchValue::Str(_)
        | MatchValue::Obj(_)
        | MatchValue::Arr(_) => return Ok(Verdict::Skip),
    };
    let result = number_op(current, operand, mul)?;
    Ok(Verdict::Edit(MatchResult::Num(result), read.site.replaced(budget.number(result)?)))
}

/// What `CLEAR` leaves of a value, O(1): an empty container, or the canonical
/// integer 0 (fixint). An already-clear one has none — a no-op edit must not
/// bump versions or (S17) log records (ADR-0041 D8).
fn cleared(value: MatchValue<'_>) -> Option<&'static [u8]> {
    match value {
        MatchValue::Obj(o) if !o.is_empty() => Some(&[TAG_OBJ, 0, 0, 0]),
        MatchValue::Arr(a) if !a.is_empty() => Some(&[TAG_ARR, 0, 0, 0]),
        MatchValue::I64(v) if v != 0 => Some(&[0x00]),
        MatchValue::F64(f) if f != 0.0 => Some(&[0x00]),
        MatchValue::Null
        | MatchValue::Bool(_)
        | MatchValue::I64(_)
        | MatchValue::F64(_)
        | MatchValue::Str(_)
        | MatchValue::Obj(_)
        | MatchValue::Arr(_) => None,
    }
}

/// Where a splice's elements land. Negatives resolve against the length; the
/// legal resolved range is `0..=len` (ADR-0042 D3).
fn splice_at(
    site: &Site,
    array: MatchArr<'_>,
    index: Option<i64>,
    len: u64,
    meter: &mut EntryMeter,
) -> Result<u32, ApplyError> {
    let ordinal = match index {
        None => len,
        Some(index) => u64::try_from(resolve_index(index, len))
            .ok()
            .filter(|&ordinal| ordinal <= len)
            .ok_or(ApplyError::OutOfBounds)?,
    };
    if ordinal == len {
        return Ok(site.value_end);
    }
    Ok(site.inside(element_range(array, ordinal, meter)?).0)
}

/// Where element `ordinal`, below the length, lies.
#[allow(clippy::disallowed_methods, reason = "raw: each element passed is charged")]
fn element_range(
    array: MatchArr<'_>,
    ordinal: u64,
    meter: &mut EntryMeter,
) -> Result<TapeRange, ApplyError> {
    let found = array.index_located(ordinal, meter)?;
    Ok(on_tape(found.and_then(|(_, range)| range)))
}

fn plan_arr_pop<'a>(
    read: &SiteRead<'a, '_>,
    array: MatchArr<'a>,
    index: i64,
    budget: &ReplBudget,
    meter: &mut EntryMeter,
) -> Result<Verdict<'a>, ApplyError> {
    let len = array.len(meter)?;
    if len == 0 {
        return Ok(Verdict::Keep(MatchResult::PoppedEmpty));
    }
    // Out-of-range indices round to the nearest end (ADR-0042 D3).
    let ordinal = resolve_index(index, len).clamp(0, len as i64 - 1) as u64;
    let element = read.site.inside(element_range(array, ordinal, meter)?);
    let result = MatchResult::Popped(PoppedAt(element.0));
    if read.contained {
        return Ok(Verdict::Keep(result));
    }
    Ok(Verdict::Edit(result, read.site.edited(element, 0, budget.removal())))
}

/// `ARRTRIM` keeps the inclusive `[start, stop]` window after negative
/// resolution and clamping — out-of-range never errors (ADR-0042 D3);
/// a window covering the whole array is a no-op (ADR-0041 D8).
///
/// Overlap contract (ADR-0042 D6): the kept window copies
/// **pre-mutation** bytes, so — like `Merge` — a matched descendant
/// inside an edited trim is superseded by it; containment is the pinned
/// semantics, not a reverse-order equivalence.
fn plan_arr_trim<'a>(
    read: &SiteRead<'a, '_>,
    array: MatchArr<'a>,
    (start, stop): (i64, i64),
    budget: &mut ReplBudget,
    meter: &mut EntryMeter,
) -> Result<Verdict<'a>, ApplyError> {
    let len = array.len(meter)?;
    let kept = |count: u64| MatchResult::Len(count);
    let first = resolve_index(start, len).max(0);
    let last = resolve_index(stop, len).min(len as i64 - 1);
    if len == 0 || (first == 0 && last == len as i64 - 1) {
        return Ok(Verdict::Keep(kept(len)));
    }
    let (count, window) = if first <= last {
        ((last - first) as u64 + 1, Some((first as u64, last as u64)))
    } else {
        (0, None)
    };
    if read.contained {
        return Ok(Verdict::Keep(kept(count)));
    }
    let range = match window {
        Some((first, last)) => {
            let begin = element_range(array, first, meter)?.begin;
            TapeRange { begin, end: element_range(array, last, meter)?.end }
        }
        None => TapeRange { begin: 0, end: 0 },
    };
    let repl = budget.window(array, range, meter)?;
    Ok(Verdict::Edit(kept(count), read.site.replaced(repl)))
}

/// Negative array indices resolve against the length (the RedisJSON
/// rule); callers decide clamping vs rejection per op (ADR-0042 D3).
fn resolve_index(index: i64, len: u64) -> i64 {
    if index < 0 { index.saturating_add_unsigned(len) } else { index }
}

/// `SetMember` on one matched parent object: replace the first entry
/// whose key matches (the pinned first-match rule, ADR-0036 D5) or
/// append a new entry at the end of the object body.
fn plan_member_set<'a>(
    read: &SiteRead<'a, '_>,
    key: &'a [u8],
    value: &'a [u8],
    budget: &mut ReplBudget,
    meter: &mut EntryMeter,
) -> Result<Verdict<'a>, ApplyError> {
    let MatchValue::Obj(object) = read.value else { return Ok(Verdict::Skip) };
    if read.contained {
        return Ok(Verdict::Keep(MatchResult::Set));
    }
    let site = read.site;
    let edit = match member_range(object, key, meter)? {
        Some(range) => site.edited(site.inside(range), 1, budget.borrowed(value)?),
        None => {
            let end = (site.value_end, site.value_end);
            site.edited(end, 1, budget.member(key, value)?)
        }
    };
    Ok(Verdict::Edit(MatchResult::Set, edit))
}

/// Where the member `key`'s value lies, each entry the search passes charged.
#[allow(clippy::disallowed_methods, reason = "raw: each entry passed is charged")]
fn member_range(
    object: MatchObj<'_>,
    key: &[u8],
    meter: &mut EntryMeter,
) -> Result<Option<TapeRange>, ApplyError> {
    Ok(object.get_located(key, meter)?.map(|(_, range)| on_tape(range)))
}

/// RedisJSON numeric model (ADR-0041 D8): i64 while both sides are
/// integers and the result is in range; f64 otherwise. i64 overflow and
/// non-finite f64 results abort the whole command — the oracle's error
/// arms, pinned `oracle-pending` until S21's container byte-diffs them.
pub(crate) fn number_op(current: Number, operand: Number, mul: bool) -> Result<Number, ApplyError> {
    if let (Number::I64(a), Number::I64(b)) = (current, operand) {
        let exact = if mul { a.checked_mul(b) } else { a.checked_add(b) };
        return exact.map(Number::I64).ok_or(ApplyError::Overflow);
    }
    let a = match current {
        Number::I64(v) => v as f64,
        Number::F64(v) => v,
    };
    let b = match operand {
        Number::I64(v) => v as f64,
        Number::F64(v) => v,
    };
    let result = if mul { a * b } else { a + b };
    if !result.is_finite() {
        return Err(ApplyError::NotANumber);
    }
    Ok(Number::F64(result))
}

// ---- locate ----------------------------------------------------------------

/// Locate every canonical match's byte extents in one document-order
/// walk. `canon_ids` index into `matches` sorted by location path —
/// exactly the order a depth-first tape walk visits them, so one pass
/// suffices (iterative, depth-bounded by the validated tape).
/// One open container during the locate walk.
struct Open {
    hdr: u32,
    end: u32,
    is_obj: bool,
    next_ord: u32,
}

/// The root value (empty location path) spans the whole body; every
/// other match requires the root to be a container to descend into.
/// Returns the first unlocated target index, or `None` when the walk
/// below has nothing left to find.
fn locate_root(
    body: &[u8],
    matches: &Matches,
    canon_ids: &[u32],
    sites: &mut Vec<Site>,
) -> Option<usize> {
    let mut k = 0usize;
    if k < canon_ids.len() && matches.get(canon_ids[k] as usize).is_empty() {
        sites.push(Site {
            entry_start: 0,
            value_start: 0,
            value_end: body.len() as u32,
            ancestors: Vec::new(),
        });
        k += 1;
    }
    if k == canon_ids.len() || !matches!(body[0], TAG_OBJ | TAG_ARR) {
        debug_assert_eq!(k, canon_ids.len(), "matches exist only inside containers");
        return None;
    }
    Some(k)
}

#[allow(clippy::disallowed_methods, reason = "raw: one merged pass in canonical order a command")]
fn locate_all(body: &[u8], matches: &Matches, canon_ids: &[u32]) -> Vec<Site> {
    let mut sites: Vec<Site> = Vec::with_capacity(canon_ids.len());
    let Some(mut k) = locate_root(body, matches, canon_ids, &mut sites) else {
        return sites;
    };
    let target = |k: usize| matches.get(canon_ids[k] as usize);
    let mut stack: Vec<Open> =
        vec![Open { hdr: 0, end: body.len() as u32, is_obj: body[0] == TAG_OBJ, next_ord: 0 }];
    let mut path: Vec<u32> = Vec::new();
    let mut off = 4usize; // past the root container header
    while k < canon_ids.len() {
        let top = stack.last_mut().expect("targets are real locations, so a frame remains");
        if off as u32 == top.end {
            stack.pop();
            path.pop();
            continue;
        }
        let ord = top.next_ord;
        top.next_ord += 1;
        let is_obj = top.is_obj;
        let entry_start = off;
        let value_start = if is_obj { skip_value(body, off) } else { off };
        let value_end = skip_value(body, value_start);
        let t = target(k);
        let matches_here =
            t.len() == path.len() + 1 && t[..path.len()] == path[..] && t[path.len()] == ord;
        if matches_here {
            let ancestors = stack.iter().map(|o| o.hdr).collect();
            sites.push(Site {
                entry_start: entry_start as u32,
                value_start: value_start as u32,
                value_end: value_end as u32,
                ancestors,
            });
            k += 1;
        }
        // Descend when the next unlocated target lies inside this value
        // (a strictly deeper path continuing through this ordinal) —
        // matches nest, so a located site may still need descending into.
        let descend = k < canon_ids.len() && {
            let t = target(k);
            t.len() > path.len() + 1 && t[..path.len()] == path[..] && t[path.len()] == ord
        };
        if descend {
            debug_assert!(matches!(body[value_start], TAG_OBJ | TAG_ARR), "targets are real");
            stack.push(Open {
                hdr: value_start as u32,
                end: value_end as u32,
                is_obj: body[value_start] == TAG_OBJ,
                next_ord: 0,
            });
            path.push(ord);
            off = value_start + 4;
        } else {
            off = value_end;
        }
    }
    sites
}

// ---- apply -----------------------------------------------------------------

/// The planned edits in stream order, which is not site order: a popped
/// element lies behind the sites inside the ones before it. Every planned
/// edit is kept, since none is planned inside an earlier one.
fn in_stream_order(mut edits: Vec<Edit<'_>>) -> Vec<Edit<'_>> {
    // Ascending start; same-offset inserts deepest-first (module docs on
    // `Edit::depth`).
    use core::cmp::Reverse;
    edits.sort_by_key(|e| (e.start, Reverse(e.depth)));
    debug_assert!(disjoint(&edits), "an edit lies inside an earlier planned one");
    edits
}

fn disjoint(edits: &[Edit<'_>]) -> bool {
    // The last non-empty range, as `(start, end)`.
    let mut covered: Option<(u32, u32)> = None;
    edits.iter().all(|edit| {
        let free = !covered.is_some_and(|range| inside(edit, range));
        if edit.end > edit.start {
            covered = Some((edit.start, edit.end));
        }
        free
    })
}

/// Whether `edit` lies inside the range `(start, end)`. Edits arrive
/// in ascending start order, so one that starts before `end` is inside.
/// An insert at `end` itself is inside when the container it inserts into
/// is: an append to an object ends on the byte the object ends on, so its
/// offset cannot tell it from a sibling that follows the range. An
/// insert's last patched header is its own container (`Site::edited`).
fn inside(edit: &Edit<'_>, (start, end): (u32, u32)) -> bool {
    if edit.start < end {
        return true;
    }
    let insert_at_end = edit.start == end && edit.end == edit.start;
    insert_at_end && edit.patch.last().is_some_and(|&container| container >= start)
}

/// Stream the new document in one pass: gaps memcpy, ancestor headers
/// re-cover their new body length, edit ranges emit their replacement.
#[allow(clippy::disallowed_methods, reason = "raw: one pass over one body a command")]
fn build_output(body: &[u8], kept: &[Edit<'_>], max_body: usize) -> Result<Vec<u8>, ApplyError> {
    // Per-header delta sums (BTreeMap: deterministic order, offsets are
    // walk order).
    let mut patches: BTreeMap<u32, i64> = BTreeMap::new();
    let mut total: i64 = 0;
    for edit in kept {
        let delta = edit.repl.len() as i64 - (edit.end - edit.start) as i64;
        total += delta;
        if delta == 0 {
            continue;
        }
        for &hdr in &edit.patch {
            *patches.entry(hdr).or_insert(0) += delta;
        }
    }
    let new_len = body.len() as i64 + total;
    debug_assert!(new_len > 0, "a document keeps a root value");
    if new_len as usize > max_body {
        return Err(ApplyError::TooLarge);
    }
    // Drop headers inside kept edit ranges (their subtree is replaced
    // wholesale) and zero-delta entries.
    let mut out = Vec::with_capacity(HEADER_LEN + new_len as usize);
    out.extend_from_slice(&[0u8; HEADER_LEN]);
    let mut pos = 0usize;
    let mut edit_iter = kept.iter().peekable();
    for (&hdr, &delta) in &patches {
        if delta == 0 {
            continue;
        }
        // Emit every edit that starts before this header.
        while let Some(e) = edit_iter.peek() {
            if e.start > hdr {
                break;
            }
            let e = edit_iter.next().expect("peeked");
            out.extend_from_slice(&body[pos..e.start as usize]);
            e.repl.write_into(&mut out);
            pos = e.end as usize;
        }
        debug_assert!(pos <= hdr as usize, "patched headers lie outside kept edit ranges");
        out.extend_from_slice(&body[pos..hdr as usize]);
        let old = read_u24(body, hdr as usize + 1) as i64;
        let new = old + delta;
        debug_assert!((0..=DOC_BYTES_MAX as i64).contains(&new), "u24 bound follows the doc cap");
        out.push(body[hdr as usize]);
        out.extend_from_slice(&(new as u32).to_le_bytes()[..3]);
        pos = hdr as usize + 4;
    }
    for e in edit_iter {
        out.extend_from_slice(&body[pos..e.start as usize]);
        e.repl.write_into(&mut out);
        pos = e.end as usize;
    }
    out.extend_from_slice(&body[pos..]);
    debug_assert_eq!(out.len() - HEADER_LEN, new_len as usize, "delta arithmetic is exact");
    header::patch(&mut out, 0, new_len as u32);
    debug_assert!(TapeDoc::from_bytes(&out).is_ok(), "apply emits canonical documents");
    Ok(out)
}

// ---- results ---------------------------------------------------------------

/// Map canonical-order results back onto the raw match order (replies
/// echo raw order — ADR-0217 D4). Duplicate raw matches (union members
/// selecting one node) share their canonical twin's result.
fn raw_order_results(
    matches: &Matches,
    canon_ids: &[u32],
    canon_results: &[MatchResult],
) -> Vec<MatchResult> {
    debug_assert_eq!(canon_ids.len(), canon_results.len());
    let mut results = vec![MatchResult::Skipped; matches.len()];
    for (i, &raw_id) in canon_ids.iter().enumerate() {
        results[raw_id as usize] = canon_results[i];
    }
    // Duplicates were deduplicated out of the canonical set; find each
    // one's twin by location path (binary search — canon is sorted).
    if canon_ids.len() != matches.len() {
        for (raw, result) in results.iter_mut().enumerate() {
            let twin =
                canon_ids.binary_search_by(|&id| matches.get(id as usize).cmp(matches.get(raw)));
            if let Ok(pos) = twin {
                *result = canon_results[pos];
            }
        }
    }
    results
}

#[cfg(test)]
#[allow(clippy::disallowed_methods, reason = "a test starts its own meter, not cell code")]
mod tests {
    use super::*;
    use crate::JsonParser;
    use crate::tape::VALUES_SKIPPED;

    /// A splice's operand is the request's, so its elements are charged to no
    /// meter: whatever its sites, a command passes them once for their count
    /// and once for their nesting.
    #[test]
    fn a_splices_operand_is_passed_once_a_command() {
        const ELEMENTS: usize = 1000;
        const SITES: usize = 64;
        let tape = |json: &str| JsonParser::new().parse(json.as_bytes()).expect("fixture parses");
        let zero = tape("0");
        let operand = array_operand(&[&zero[HEADER_LEN..]; ELEMENTS]).expect("operand");
        let bytes = tape(&format!("[{}]", vec!["[]"; SITES].join(",")));
        let doc = TapeDoc::from_validated_bytes(&bytes);
        let program = crate::path::compile(b"$[*]").expect("path compiles");
        let op = ApplyOp::ArrAppend { elements: &operand };
        let mut meter = EntryMeter::new();
        let before = VALUES_SKIPPED.get();
        let outcome =
            apply(&doc, &program, &op, &EvalLimits::default(), DocLimits::FORMAT, &mut meter);
        let skipped = VALUES_SKIPPED.get() - before;
        assert_eq!(outcome.expect("within the cap").applied, SITES as u32);
        assert!(skipped >= 2 * ELEMENTS as u64, "VACUOUS: {skipped} values skipped");
        assert!(skipped < 3 * ELEMENTS as u64, "{skipped} values skipped");
    }

    /// The probe asks its admit once, and only for an edit it would write: a
    /// missing path, a type skip and a width change ask nothing; a declined
    /// edit leaves both forms' bytes as they were (ADR-0223 D5, ADR-0099 A1).
    #[test]
    fn the_scalar_probe_asks_only_for_an_edit_it_writes() {
        use crate::arena::ArenaDoc;
        use inf_alloc::arena::{Arena, ArenaConfig};
        let original =
            JsonParser::new().parse(br#"{"n":40,"s":"x","b":false}"#).expect("fixture parses");
        let cases: [(&[u8], ApplyOp<'_>, bool); 5] = [
            (b"$.absent", ApplyOp::Toggle, false),
            (b"$.s", ApplyOp::Toggle, false),
            (b"$.n", ApplyOp::NumIncrBy(Number::I64(1 << 40)), false),
            (b"$.n", ApplyOp::NumIncrBy(Number::I64(1)), true),
            (b"$.b", ApplyOp::Toggle, true),
        ];
        for (path, op, writes) in cases {
            let program = crate::path::compile(path).expect("path compiles");
            for lane in [ScalarLane::Declined, ScalarLane::Open] {
                let mut asked = 0;
                let mut tape = original.clone();
                let verdict = patch_scalar_in_place(&mut tape, &program, &op, || {
                    asked += 1;
                    lane
                });
                let mut arena = Arena::new(ArenaConfig::default());
                let doc = TapeDoc::from_validated_bytes(&original);
                let mut tree = ArenaDoc::from_tape(&doc, &mut arena).expect("morph");
                let before = tree.freeze(&arena).expect("freeze");
                let tree_verdict = tree.patch_scalar(&mut arena, &program, &op, || {
                    asked += 1;
                    lane
                });
                let what = (String::from_utf8_lossy(path), lane);
                assert_eq!(asked, if writes { 2 } else { 0 }, "{what:?}");
                let declined = writes && lane == ScalarLane::Declined;
                let applied = |v: &Result<ScalarPatch, ApplyError>| {
                    matches!(v, Ok(ScalarPatch::Number(_) | ScalarPatch::Toggled(_)))
                };
                assert_eq!(applied(&verdict), writes && !declined, "{what:?}");
                assert_eq!(applied(&tree_verdict), writes && !declined, "{what:?}");
                if declined {
                    assert!(matches!(verdict, Ok(ScalarPatch::Unsupported(_))), "{what:?}");
                    assert_eq!(tape, original, "{what:?}: no byte changed");
                    let after = tree.freeze(&arena).expect("freeze");
                    assert_eq!(after, before, "{what:?}: no byte changed");
                }
            }
        }
    }
}
