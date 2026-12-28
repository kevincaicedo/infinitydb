//! Path-program bytecode v1 (ADR-0217 D1/D2): the serialized bytes ARE
//! the program — compiled output, S10 cache value, and `DocDelta`
//! payload are one representation. `PathProgram::from_bytes` is the
//! trust boundary (replay revalidates); `read_op` trusts validated
//! bytes (debug asserts only). One program, one encoding (L7): the
//! validator rejects every non-canonical shape.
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

use std::rc::Rc;

use inf_foundation::varint;

use super::ast::{Member, PathAst, Segment, SliceSpec};
use super::filter::{FilterAst, FilterPathAst, FilterSegment};
use super::{PROGRAM_BYTES_CEILING, PathError, PathErrorKind, SEGMENTS_MAX, UNION_MEMBERS_MAX};

pub(crate) const PROGRAM_VERSION: u8 = 1;
pub(crate) const FLAG_LEGACY: u8 = 0b0000_0001;

pub(crate) const OP_ROOT: u8 = 0x01;
pub(crate) const OP_CHILD: u8 = 0x02;
pub(crate) const OP_CHILD_ANY: u8 = 0x03;
pub(crate) const OP_INDEX: u8 = 0x04;
pub(crate) const OP_SLICE: u8 = 0x05;
pub(crate) const OP_UNION: u8 = 0x06;
pub(crate) const OP_DESCEND: u8 = 0x07;
/// The in-memory filter op, `0x08 k` with k below `PATH_FILTERS_MAX`
/// (ADR-0246 D1): only [`FilterPath`]'s encoder writes it, and
/// [`PathProgram::from_bytes`] refuses it, so no persisted program holds one.
pub(crate) const OP_FILTER: u8 = 0x08;

const SLICE_HAS_START: u8 = 0b001;
const SLICE_HAS_END: u8 = 0b010;
const SLICE_HAS_STEP: u8 = 0b100;

/// A validated path program, filterless by its constructors (ADR-0246 I2):
/// `encode` over a `PathAst`, which has no filter variant (`compile`,
/// `compile_with_max_bytes`, `encode_ast`); `from_bytes`, which validates
/// bytecode v1 and refuses `0x08` (replay's entry); and `parent`'s cut of
/// one of those at a segment boundary. Equality/hash are byte equality —
/// the S10 cache relies on canonical encoding for that to be semantic
/// equality.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct PathProgram {
    // Programs are cell-local cache values. `Rc` makes a cache-hit clone
    // allocation-free without paying an atomic refcount (ADR-0043 D1).
    bytes: Rc<[u8]>,
}

impl PathProgram {
    /// The exact bytes `DocDelta` stores (S17) — no copy, no re-encode.
    #[inline]
    pub fn as_bytes(&self) -> &[u8] {
        &self.bytes
    }

    /// This program's Rc allocation, charged once by its retaining cache.
    pub fn heap_bytes(&self) -> usize {
        inf_foundation::rc_allocation_bytes(self.bytes.as_ref())
    }

    #[inline]
    pub fn is_legacy(&self) -> bool {
        self.bytes[1] & FLAG_LEGACY != 0
    }

    /// `true` for the bare-root program (`$`, legacy `.`/empty): exactly
    /// `version · flags · Root`. Root-shaped commands branch on this —
    /// root `JSON.SET` is a post-image, root `JSON.DEL` is a key delete
    /// (kernel-owned), never a path edit (ADR-0041 D6).
    #[inline]
    pub fn is_root(&self) -> bool {
        self.bytes.len() == 3
    }

    /// Validate foreign bytes (log replay, fuzz) into a program. A filter
    /// op is refused as any unknown opcode (ADR-0246 D1).
    pub fn from_bytes(bytes: &[u8]) -> Result<PathProgram, PathError> {
        // The planted canary admits the filter op into persisted bytes.
        let filters = if cfg!(inf_canary_filter_op_persisted) { FILTERS_MAX_U8 } else { 0 };
        validate(bytes, filters)?;
        Ok(PathProgram { bytes: Rc::from(bytes) })
    }

    /// Decode back to an AST (tests, diagnostics, the round-trip
    /// property — never the eval path, which reads ops in place).
    pub fn decode(&self) -> PathAst {
        let legacy = self.is_legacy();
        let mut segments = Vec::new();
        let mut at = 3; // version, flags, Root
        while at < self.bytes.len() {
            let (op, next) = read_op(&self.bytes, at);
            let segment = match op {
                Op::Descend => {
                    let (inner, inner_next) = read_op(&self.bytes, next);
                    at = inner_next;
                    Segment::Descend(Box::new(op_to_segment(inner)))
                }
                other @ (Op::Root
                | Op::Child(_)
                | Op::ChildAny
                | Op::Index(_)
                | Op::Slice(_)
                | Op::Union(_)
                | Op::Filter(_)) => {
                    at = next;
                    op_to_segment(other)
                }
            };
            segments.push(segment);
        }
        PathAst { legacy, segments }
    }
}

fn op_to_segment(op: Op<'_>) -> Segment {
    match op {
        Op::Child(key) => Segment::Child(key.to_vec()),
        Op::ChildAny => Segment::ChildAny,
        Op::Index(i) => Segment::Index(i),
        Op::Slice(s) => Segment::Slice(s),
        Op::Union(u) => Segment::Union(u.decode_members()),
        Op::Root | Op::Descend | Op::Filter(_) => unreachable!("validated position rules"),
    }
}

/// Encode a parsed AST — the only writer, so canonical by construction.
/// Encoding is not size-preserving (a child costs its varint length
/// prefix on top of the text's dot or quotes), so a text under the text
/// ceiling can encode past `PROGRAM_BYTES_CEILING`; that is refused here,
/// typed, and never emitted — the validator's bound is the writer's
/// bound (F-L10-04, review 2026-08-30).
pub(crate) fn encode(ast: &PathAst) -> Result<PathProgram, PathError> {
    let mut out = Vec::with_capacity(16);
    out.push(PROGRAM_VERSION);
    out.push(if ast.legacy { FLAG_LEGACY } else { 0 });
    out.push(OP_ROOT);
    for segment in &ast.segments {
        encode_segment(&mut out, segment)?;
    }
    if out.len() >= PROGRAM_BYTES_CEILING {
        return verr(PathErrorKind::PathTooLong, 0);
    }
    debug_assert!(validate(&out, 0).is_ok(), "encoder output validates");
    Ok(PathProgram { bytes: Rc::from(out) })
}

/// One selector accepted by the allocation-free scalar patch lane
/// (ADR-0043 D1). Every other selector keeps the canonical general
/// evaluator as its single semantic implementation.
#[derive(Copy, Clone, Debug)]
pub(crate) enum SimpleStep<'a> {
    Child(&'a [u8]),
    Index(i64),
}

pub(crate) struct SimpleSteps<'a> {
    bytes: &'a [u8],
    at: usize,
}

impl PathProgram {
    /// True when every selector is inside the M4.5 §3.1 indexable-path
    /// fence: dot/bracket child steps, array index, and the `[*]`
    /// wildcard. Recursive descent, slices, and unions are outside it —
    /// `..` makes per-mutation index maintenance cost proportional to
    /// document size regardless of relevance (ADR-0216 D11.4; growing
    /// the fence is ADR-per-extension). Zero-allocation walk over the
    /// validated bytes, the `simple_steps` shape.
    pub fn within_index_fence(&self) -> bool {
        let mut at = 3; // version, flags, Root
        while at < self.bytes.len() {
            let (op, next) = read_op(&self.bytes, at);
            if !matches!(op, Op::Child(_) | Op::ChildAny | Op::Index(_)) {
                return false;
            }
            at = next;
        }
        true
    }

    /// Zero-allocation step walk over the validated bytes for
    /// structural path comparison (the M4.5-S04 static path-overlap
    /// prune, ADR-0139 D6): the index-fence vocabulary plus [`PathStep::Other`]
    /// for everything outside it. Consumers must treat `Other` as "may
    /// match anything" — the conservative overlap verdict.
    pub fn steps(&self) -> PathSteps<'_> {
        PathSteps { bytes: &self.bytes, at: 3 }
    }

    /// Returns a zero-allocation iterator only when the whole validated
    /// program is a root followed by `Child`/`Index` selectors.
    pub(crate) fn simple_steps(&self) -> Option<SimpleSteps<'_>> {
        let mut at = 3;
        while at < self.bytes.len() {
            (_, at) = SimpleSteps::read(&self.bytes, at)?;
        }
        Some(self.classed_steps())
    }

    /// The program's one-value read, where it names at most one value, its
    /// class read off the bytes at this call: for an owner that evaluates a
    /// program once. One that keeps its program keeps a [`ClassedPath`].
    #[inline]
    #[must_use]
    pub fn single(&self) -> Option<SinglePath<'_>> {
        // The plant: no path is classed as one value, so each is evaluated.
        if cfg!(inf_canary_class_is_general) {
            return None;
        }
        self.simple_steps().map(|steps| SinglePath { steps })
    }

    /// The steps of a program that [`simple_steps`](PathProgram::simple_steps)
    /// found simple, now or when its [`ClassedPath`] was made.
    #[inline]
    fn classed_steps(&self) -> SimpleSteps<'_> {
        SimpleSteps { bytes: &self.bytes, at: 3 }
    }
}

/// A program and its class: whether every selector is a `Child` or an
/// `Index`, so that it names at most one value. The class is read off the
/// bytes once, here, for an owner that evaluates one program many times. The
/// bytes never change and nothing takes the program out or puts another in,
/// so a class is its own program's. It stands beside a `PathProgram` and not
/// inside one, where it would widen a path cache slot.
#[derive(Debug)]
pub struct ClassedPath {
    program: PathProgram,
    single: bool,
}

impl ClassedPath {
    #[must_use]
    pub fn new(program: PathProgram) -> ClassedPath {
        let single = program.simple_steps().is_some();
        ClassedPath { program, single }
    }

    #[inline]
    #[must_use]
    pub fn program(&self) -> &PathProgram {
        &self.program
    }

    /// The program's one-value read, where it names at most one value.
    #[inline]
    #[must_use]
    pub fn single(&self) -> Option<SinglePath<'_>> {
        // The plant: no path is classed as one value, so each is evaluated.
        if cfg!(inf_canary_class_is_general) {
            return None;
        }
        self.single.then(|| SinglePath { steps: self.program.classed_steps() })
    }
}

/// A program that names at most one value ([`ClassedPath::single`],
/// [`PathProgram::single`]).
pub struct SinglePath<'a> {
    pub(super) steps: SimpleSteps<'a>,
}

impl<'a> SimpleSteps<'a> {
    /// The step at `at` and where the next one is, or none past the fence.
    #[inline]
    fn read(bytes: &'a [u8], at: usize) -> Option<(SimpleStep<'a>, usize)> {
        // The plant: a wildcard is classed as one value and read as `[0]`.
        if cfg!(inf_canary_single_takes_any)
            && let (Op::ChildAny, next) = read_op(bytes, at)
        {
            return Some((SimpleStep::Index(0), next));
        }
        read_simple(bytes, at)
    }
}

impl<'a> Iterator for SimpleSteps<'a> {
    type Item = SimpleStep<'a>;

    #[inline]
    fn next(&mut self) -> Option<Self::Item> {
        if self.at == self.bytes.len() {
            return None;
        }
        let Some((step, next)) = Self::read(self.bytes, self.at) else {
            unreachable!("simple_steps prevalidated the whole program")
        };
        self.at = next;
        Some(step)
    }
}

/// One decoded step for structural comparison ([`PathProgram::steps`]).
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum PathStep<'a> {
    /// A named child selector (`.name` / `['name']`).
    Child(&'a [u8]),
    /// An array index selector (`[i]`, possibly negative).
    Index(i64),
    /// The `[*]` / `.*` wildcard.
    Wild,
    /// Slice, union, or recursive descent — outside the index fence;
    /// consumers must treat it as "may match anything".
    Other,
}

/// Iterator behind [`PathProgram::steps`]. A `Descend` prefix op yields
/// `Other` and leaves its bound selector to the next call — harmless
/// because every consumer stops at the first `Other` (conservative
/// overlap), and exact continuation past one is never consulted.
pub struct PathSteps<'a> {
    bytes: &'a [u8],
    at: usize,
}

impl<'a> Iterator for PathSteps<'a> {
    type Item = PathStep<'a>;

    fn next(&mut self) -> Option<Self::Item> {
        if self.at >= self.bytes.len() {
            return None;
        }
        let (op, next) = read_op(self.bytes, self.at);
        self.at = next;
        Some(match op {
            Op::Child(key) => PathStep::Child(key),
            Op::Index(index) => PathStep::Index(index),
            Op::ChildAny => PathStep::Wild,
            Op::Slice(_) | Op::Union(_) | Op::Descend | Op::Filter(_) => PathStep::Other,
            Op::Root => unreachable!("Root only leads (validated)"),
        })
    }
}

/// `Descend(inner)` is the one nesting segment and the AST forbids a
/// descend inside it, so the encoder is a two-level walk (ADR-0125 A4).
fn encode_segment(out: &mut Vec<u8>, segment: &Segment) -> Result<(), PathError> {
    let Segment::Descend(inner) = segment else { return encode_leaf_segment(out, segment) };
    out.push(OP_DESCEND);
    encode_leaf_segment(out, inner)
}

/// The union member count as its one byte: the validator's range is the
/// writer's range, so an AST outside it is refused, never emitted.
fn union_count(members: &[Member]) -> Result<u8, PathError> {
    match u8::try_from(members.len()) {
        Ok(count) if (2..=UNION_MEMBERS_MAX).contains(&usize::from(count)) => Ok(count),
        Ok(_) | Err(_) => verr(PathErrorKind::BadUnionMember, 0),
    }
}

fn encode_leaf_segment(out: &mut Vec<u8>, segment: &Segment) -> Result<(), PathError> {
    match segment {
        Segment::Child(name) => {
            out.push(OP_CHILD);
            varint::encode_u64(name.len() as u64, out);
            out.extend_from_slice(name);
        }
        Segment::ChildAny => out.push(OP_CHILD_ANY),
        Segment::Index(i) => {
            out.push(OP_INDEX);
            varint::encode_u64(varint::zigzag(*i), out);
        }
        Segment::Slice(s) => encode_slice(out, s),
        Segment::Union(members) => {
            let count = union_count(members)?;
            out.push(OP_UNION);
            out.push(count);
            for member in members {
                match member {
                    Member::Name(name) => {
                        out.push(OP_CHILD);
                        varint::encode_u64(name.len() as u64, out);
                        out.extend_from_slice(name);
                    }
                    Member::Index(i) => {
                        out.push(OP_INDEX);
                        varint::encode_u64(varint::zigzag(*i), out);
                    }
                    Member::Slice(s) => encode_slice(out, s),
                }
            }
        }
        Segment::Descend(_) => unreachable!("descend never nests (AST invariant)"),
    }
    Ok(())
}

fn encode_slice(out: &mut Vec<u8>, s: &SliceSpec) {
    out.push(OP_SLICE);
    let presence = s.start.map_or(0, |_| SLICE_HAS_START)
        | s.end.map_or(0, |_| SLICE_HAS_END)
        | s.step.map_or(0, |_| SLICE_HAS_STEP);
    out.push(presence);
    for field in [s.start, s.end, s.step].into_iter().flatten() {
        varint::encode_u64(varint::zigzag(field), out);
    }
}

/// One decoded op. `Union` defers member decode — eval walks members in
/// place, the AST decode materializes them.
#[derive(Copy, Clone, Debug)]
pub(crate) enum Op<'a> {
    Root,
    Child(&'a [u8]),
    ChildAny,
    Index(i64),
    Slice(SliceSpec),
    Union(UnionRef<'a>),
    Descend,
    /// A filter path's k-th filter, over the node's children.
    Filter(u8),
}

/// A union's member region: `count` members encoded back-to-back.
#[derive(Copy, Clone, Debug)]
pub(crate) struct UnionRef<'a> {
    pub count: u8,
    bytes: &'a [u8],
    members_at: usize,
}

impl<'a> UnionRef<'a> {
    /// Byte offset of member `m` (0-based) — O(m) sequential skips over
    /// L1-hot program bytes; unions cap at 16 members.
    pub(crate) fn member_at(&self, m: u8) -> usize {
        debug_assert!(m < self.count);
        let mut at = self.members_at;
        for _ in 0..m {
            let (_, next) = read_op(self.bytes, at);
            at = next;
        }
        at
    }

    fn decode_members(&self) -> Vec<Member> {
        let mut members = Vec::with_capacity(self.count as usize);
        let mut at = self.members_at;
        for _ in 0..self.count {
            let (op, next) = read_op(self.bytes, at);
            members.push(match op {
                Op::Child(key) => Member::Name(key.to_vec()),
                Op::Index(i) => Member::Index(i),
                Op::Slice(s) => Member::Slice(s),
                Op::Root | Op::ChildAny | Op::Union(_) | Op::Descend | Op::Filter(_) => {
                    unreachable!("validated member kinds")
                }
            });
            at = next;
        }
        members
    }
}

/// Decode the op at `at` on **validated** bytes; returns it plus the
/// next op's offset (for a union: past the whole member region). A
/// union's members are validated non-unions, so they are read by
/// [`read_leaf`] — one level, never a self-call (ADR-0125 A4).
#[allow(
    clippy::arithmetic_side_effects,
    reason = "bound: bytes[at] and then bytes[at + 1] are indexed before each sum, so at + 2 <= \
              bytes.len() <= isize::MAX"
)]
pub(crate) fn read_op(bytes: &[u8], at: usize) -> (Op<'_>, usize) {
    debug_assert!(at < bytes.len(), "validated pc in bounds");
    if bytes[at] != OP_UNION {
        return read_leaf(bytes, at);
    }
    let count = bytes[at + 1];
    let members_at = at + 2;
    let mut next = members_at;
    for _ in 0..count {
        let (_, after) = read_leaf(bytes, next);
        next = after;
    }
    (Op::Union(UnionRef { count, bytes, members_at }), next)
}

/// The k of a `Filter(k)` op at `at` on validated bytes; `None` for any other op.
pub(crate) fn filter_operand(bytes: &[u8], at: usize) -> Option<u8> {
    match bytes[at..] {
        [OP_FILTER, k, ..] => Some(k),
        _ => None,
    }
}

/// A `Child` or an `Index` at `at` on validated bytes and what is past it,
/// the one decode of either; none at any other op. A chain's walk decodes
/// each step twice, to class the program and to take the step, so it is kept
/// apart from the ops that take more, small enough to be inlined there.
#[allow(
    clippy::arithmetic_side_effects,
    clippy::cast_possible_truncation,
    reason = "bound: bytes[at] is indexed first, `used` counts bytes varint::decode_u64 read \
              from bytes[at + 1..], and the key is sliced out of bytes[data_at..] before its \
              length is added — every cursor is <= bytes.len() <= isize::MAX; u64 -> usize is \
              exact on the 64-bit usize inf-foundation const-asserts"
)]
#[inline]
fn read_simple(bytes: &[u8], at: usize) -> Option<(SimpleStep<'_>, usize)> {
    let opcode = bytes[at];
    if opcode != OP_CHILD && opcode != OP_INDEX {
        return None;
    }
    let (operand, used) = match bytes[at + 1] {
        byte if byte < 0x80 => (u64::from(byte), 1),
        _ => long_operand(&bytes[at + 1..]),
    };
    let next = at + 1 + used;
    if opcode == OP_INDEX {
        return Some((SimpleStep::Index(varint::unzigzag(operand)), next));
    }
    let key = &bytes[next..][..operand as usize];
    Some((SimpleStep::Child(key), next + key.len()))
}

/// A name's length from 128 up, or an index as far from either end: the
/// varint's loop, out of line so that [`read_simple`] stays in its walks.
#[inline(never)]
fn long_operand(bytes: &[u8]) -> (u64, usize) {
    varint::decode_u64(bytes).expect("validated varint")
}

/// One non-union op on validated bytes.
#[allow(
    clippy::arithmetic_side_effects,
    reason = "bound: bytes[at] is indexed first, and a one-byte operand before the sum past \
              it, so every cursor is <= bytes.len() <= isize::MAX"
)]
fn read_leaf(bytes: &[u8], at: usize) -> (Op<'_>, usize) {
    match read_simple(bytes, at) {
        Some((SimpleStep::Child(key), next)) => return (Op::Child(key), next),
        Some((SimpleStep::Index(index), next)) => return (Op::Index(index), next),
        None => {}
    }
    match bytes[at] {
        OP_ROOT => (Op::Root, at + 1),
        OP_CHILD_ANY => (Op::ChildAny, at + 1),
        OP_SLICE => {
            let (slice, next) = read_slice(bytes, at);
            (Op::Slice(slice), next)
        }
        OP_UNION => unreachable!("validated union members are never unions"),
        OP_DESCEND => (Op::Descend, at + 1),
        OP_FILTER => (Op::Filter(bytes[at + 1]), at + 2),
        _ => unreachable!("validated tape has no unknown opcodes"),
    }
}

#[allow(
    clippy::arithmetic_side_effects,
    reason = "bound: bytes[at] and then bytes[at + 1] are indexed before each sum, and each \
              `used` counts bytes varint::decode_u64 read from bytes[next..] — every cursor is \
              <= bytes.len() <= isize::MAX"
)]
fn read_slice(bytes: &[u8], at: usize) -> (SliceSpec, usize) {
    let opcode = bytes[at];
    debug_assert_eq!(opcode, OP_SLICE);
    let presence = bytes[at + 1];
    let mut spec = SliceSpec::default();
    let mut next = at + 2;
    for (bit, field) in [
        (SLICE_HAS_START, &mut spec.start),
        (SLICE_HAS_END, &mut spec.end),
        (SLICE_HAS_STEP, &mut spec.step),
    ] {
        if presence & bit != 0 {
            let (raw, used) = varint::decode_u64(&bytes[next..]).expect("validated varint");
            *field = Some(varint::unzigzag(raw));
            next += used;
        }
    }
    (spec, next)
}

fn verr<T>(kind: PathErrorKind, offset: usize) -> Result<T, PathError> {
    Err(PathError { offset, kind })
}

/// The validating walk (trust boundary): every rule from ADR-0217 D2, and
/// `0x08 k` with k below `filters` (ADR-0246 D1): zero for every persisted
/// program, the filter count for a [`FilterPath`]'s own encoder output.
/// Iterative; bounded by the byte length and `SEGMENTS_MAX`.
#[allow(
    clippy::arithmetic_side_effects,
    reason = "bound: bytes[at] is indexed under the loop guard before `at + 1`, and `at += 2` \
              follows bytes.get(at + 1) being Some, so each is <= bytes.len() <= isize::MAX; \
              segments is < SEGMENTS_MAX where it is incremented"
)]
fn validate(bytes: &[u8], filters: u8) -> Result<(), PathError> {
    if bytes.len() < 3 {
        return verr(PathErrorKind::Truncated, bytes.len());
    }
    if bytes.len() >= PROGRAM_BYTES_CEILING {
        return verr(PathErrorKind::PathTooLong, 0);
    }
    if bytes[0] != PROGRAM_VERSION {
        return verr(PathErrorKind::BadVersion, 0);
    }
    if bytes[1] & !FLAG_LEGACY != 0 {
        return verr(PathErrorKind::BadFlags, 1);
    }
    if bytes[2] != OP_ROOT {
        return verr(PathErrorKind::MissingRoot, 2);
    }
    let mut at = 3;
    let mut segments = 0usize;
    let mut descend_pending = false;
    while at < bytes.len() {
        if segments == SEGMENTS_MAX {
            return verr(PathErrorKind::PathTooDeep, at);
        }
        let opcode = bytes[at];
        match opcode {
            OP_DESCEND => {
                if descend_pending {
                    return verr(PathErrorKind::BadOpcode, at); // `Descend Descend`
                }
                descend_pending = true;
                at += 1;
                continue; // the selector it binds is the same segment
            }
            OP_UNION => {
                let Some(&count) = bytes.get(at + 1) else {
                    return verr(PathErrorKind::Truncated, at + 1);
                };
                if !(2..=UNION_MEMBERS_MAX).contains(&(count as usize)) {
                    return verr(PathErrorKind::BadUnionMember, at + 1);
                }
                at += 2;
                for _ in 0..count {
                    at = validate_selector(bytes, at, /*union_member=*/ true)?;
                }
            }
            OP_ROOT => return verr(PathErrorKind::BadOpcode, at), // Root only leads
            OP_FILTER if filters > 0 => match bytes.get(at + 1) {
                Some(&k) if k < filters => at += 2,
                Some(_) | None => return verr(PathErrorKind::BadOpcode, at),
            },
            _ => at = validate_selector(bytes, at, false)?,
        }
        descend_pending = false;
        segments += 1;
    }
    if descend_pending {
        return verr(PathErrorKind::TrailingDescend, bytes.len());
    }
    if segments == 0 && bytes.len() != 3 {
        return verr(PathErrorKind::Truncated, at);
    }
    Ok(())
}

/// Validate one selector op at `at`; union members restrict the set.
#[allow(
    clippy::arithmetic_side_effects,
    reason = "bound: bytes.get(at) is Some, so at + 1 <= bytes.len(); bytes.get(at + 1) is \
              Some before `at + 2`; each `used` counts bytes varint::decode_u64 read from the \
              tail it was given — every cursor is <= bytes.len() <= isize::MAX"
)]
fn validate_selector(bytes: &[u8], at: usize, union_member: bool) -> Result<usize, PathError> {
    let Some(&opcode) = bytes.get(at) else {
        return verr(PathErrorKind::Truncated, at);
    };
    match opcode {
        OP_CHILD => {
            let (len, used) = varint::decode_u64(&bytes[at + 1..])
                .ok_or(PathError { offset: at + 1, kind: PathErrorKind::Truncated })?;
            let data_at = at + 1 + used;
            // `len` is an attacker-controlled varint on this trust
            // boundary; a huge value must reject, never wrap `usize`.
            let next = usize::try_from(len).ok().and_then(|len| len.checked_add(data_at));
            let Some(next) = next.filter(|n| *n <= bytes.len()) else {
                return verr(PathErrorKind::Truncated, at);
            };
            if str::from_utf8(&bytes[data_at..next]).is_err() {
                return verr(PathErrorKind::InvalidUtf8, data_at);
            }
            Ok(next)
        }
        OP_INDEX => {
            let (_, used) = varint::decode_u64(&bytes[at + 1..])
                .ok_or(PathError { offset: at + 1, kind: PathErrorKind::Truncated })?;
            Ok(at + 1 + used)
        }
        OP_SLICE => {
            let Some(&presence) = bytes.get(at + 1) else {
                return verr(PathErrorKind::Truncated, at + 1);
            };
            if presence & !(SLICE_HAS_START | SLICE_HAS_END | SLICE_HAS_STEP) != 0 {
                return verr(PathErrorKind::BadFlags, at + 1);
            }
            let mut next = at + 2;
            for bit in [SLICE_HAS_START, SLICE_HAS_END, SLICE_HAS_STEP] {
                if presence & bit != 0 {
                    let (raw, used) = varint::decode_u64(&bytes[next..])
                        .ok_or(PathError { offset: next, kind: PathErrorKind::Truncated })?;
                    if bit == SLICE_HAS_STEP && varint::unzigzag(raw) == 0 {
                        return verr(PathErrorKind::BadSlice, next);
                    }
                    next += used;
                }
            }
            Ok(next)
        }
        OP_CHILD_ANY if !union_member => Ok(at + 1),
        _ => verr(
            if union_member { PathErrorKind::BadUnionMember } else { PathErrorKind::BadOpcode },
            at,
        ),
    }
}

/// [`crate::limits::PATH_FILTERS_MAX`] as the filter op's operand bound.
const FILTERS_MAX_U8: u8 = filters_max_u8();

#[allow(
    clippy::cast_possible_truncation,
    reason = "bound: the const assertion above the cast holds the value under u8::MAX"
)]
const fn filters_max_u8() -> u8 {
    assert!(crate::limits::PATH_FILTERS_MAX <= u8::MAX as usize);
    crate::limits::PATH_FILTERS_MAX as u8
}

/// A path holding at least one filter (ADR-0246 D1): its op bytes, with
/// `0x08 k` where the k-th filter stands, and its filters beside them. It
/// has no `as_bytes`, no `from_bytes` and no byte equality, so nothing can
/// log, persist or compare it as a program; its only constructor is
/// `compile_filtered`'s encoder, and `parent`'s cut of one.
///
/// One thin pointer, so a `CompiledPath` is as wide as a `PathProgram` and a
/// path cache slot holding no filter pays nothing for the arm (L5; the
/// const assertion beside `CompiledPath`).
#[derive(Clone, Debug)]
pub struct FilterPath {
    parts: Rc<FilterParts>,
}

#[derive(Debug)]
struct FilterParts {
    bytes: Box<[u8]>,
    /// Shared with a creation's parent, which keeps every filter.
    filters: Rc<[FilterAst]>,
}

impl FilterPath {
    /// The filters, the k-th the one `0x08 k` names.
    pub fn filters(&self) -> &[FilterAst] {
        &self.parts.filters
    }

    pub fn is_legacy(&self) -> bool {
        self.parts.bytes[1] & FLAG_LEGACY != 0
    }

    /// The op bytes, for the walk alone.
    pub(crate) fn op_bytes(&self) -> &[u8] {
        &self.parts.bytes
    }

    /// The heap this path holds: its parts, its bytes, its filter list and
    /// every filter's nodes (ADR-0239 D2's exact `bytes()`, as ADR-0246
    /// changes it).
    pub fn heap_bytes(&self) -> usize {
        let parts = &*self.parts;
        let filters =
            parts.filters.iter().map(FilterAst::heap_bytes).fold(0, usize::saturating_add);
        inf_foundation::rc_allocation_bytes(parts)
            .saturating_add(parts.bytes.len())
            .saturating_add(inf_foundation::rc_allocation_bytes(parts.filters.as_ref()))
            .saturating_add(filters)
    }

    fn new(bytes: Box<[u8]>, filters: Rc<[FilterAst]>) -> FilterPath {
        FilterPath { parts: Rc::new(FilterParts { bytes, filters }) }
    }

    /// Decode back to an AST (tests, the printer's round trip).
    pub fn decode(&self) -> FilterPathAst {
        let bytes = self.op_bytes();
        let mut segments = Vec::new();
        let mut at = 3; // version, flags, Root
        while at < bytes.len() {
            let (op, next) = read_op(bytes, at);
            at = next;
            let segment = match op {
                Op::Filter(k) => FilterSegment::Filter(self.filter(k).clone()),
                Op::Descend => {
                    let (inner, inner_next) = read_op(bytes, at);
                    at = inner_next;
                    match inner {
                        Op::Filter(k) => FilterSegment::DescendFilter(self.filter(k).clone()),
                        other @ (Op::Root
                        | Op::Child(_)
                        | Op::ChildAny
                        | Op::Index(_)
                        | Op::Slice(_)
                        | Op::Union(_)
                        | Op::Descend) => {
                            FilterSegment::Plain(Segment::Descend(Box::new(op_to_segment(other))))
                        }
                    }
                }
                other @ (Op::Root
                | Op::Child(_)
                | Op::ChildAny
                | Op::Index(_)
                | Op::Slice(_)
                | Op::Union(_)) => FilterSegment::Plain(op_to_segment(other)),
            };
            segments.push(segment);
        }
        FilterPathAst { legacy: self.is_legacy(), segments }
    }

    fn filter(&self, k: u8) -> &FilterAst {
        &self.filters()[usize::from(k)]
    }

    /// The canary's delta program: each `0x08 k` read as `*` (`0x03`), a
    /// program a delta could log. Never built outside the plant.
    #[cfg(inf_canary_filter_delta)]
    pub fn as_wildcard_program(&self) -> PathProgram {
        let bytes = self.op_bytes();
        let mut out = bytes[..3].to_vec();
        let mut at = 3;
        while at < bytes.len() {
            let (op, next) = read_op(bytes, at);
            match op {
                Op::Filter(_) => out.push(OP_CHILD_ANY),
                Op::Root
                | Op::Child(_)
                | Op::ChildAny
                | Op::Index(_)
                | Op::Slice(_)
                | Op::Union(_)
                | Op::Descend => out.extend_from_slice(&bytes[at..next]),
            }
            at = next;
        }
        PathProgram::from_bytes(&out).expect("a filter read as * is a v1 program")
    }
}

/// A path text compiled for the `JSON.*` surface (ADR-0246 D1): a plain
/// program, or a path holding filters. Every consumer matches both arms.
#[derive(Clone, Debug)]
pub enum CompiledPath {
    Plain(PathProgram),
    Filtered(FilterPath),
}

// A path cache slot holds a `CompiledPath`: the filter arm adds no width to
// a slot that holds none (L5, ADR-0239 D2's per-entry bytes).
const _: () = assert!(size_of::<CompiledPath>() == size_of::<PathProgram>());

impl CompiledPath {
    pub fn is_legacy(&self) -> bool {
        match self {
            CompiledPath::Plain(program) => program.is_legacy(),
            CompiledPath::Filtered(path) => path.is_legacy(),
        }
    }

    /// The bare root; a filter path never is one.
    pub fn is_root(&self) -> bool {
        match self {
            CompiledPath::Plain(program) => program.is_root(),
            CompiledPath::Filtered(_) => false,
        }
    }

    /// The plain program, when the path holds no filter.
    pub fn plain(&self) -> Option<&PathProgram> {
        match self {
            CompiledPath::Plain(program) => Some(program),
            CompiledPath::Filtered(_) => None,
        }
    }

    pub fn heap_bytes(&self) -> usize {
        match self {
            CompiledPath::Plain(program) => program.heap_bytes(),
            CompiledPath::Filtered(path) => path.heap_bytes(),
        }
    }

    /// A creation's parent (ADR-0239 D6): when the last segment is a plain
    /// name, the path before it, its arm and its filters kept, and the name
    /// read in place; else `None`. A cut of validated bytes at a segment
    /// boundary is validated bytes, so it needs no parse and no encode.
    pub fn parent(&self) -> Option<(CompiledPath, &[u8])> {
        match self {
            CompiledPath::Plain(program) => {
                let (cut, name) = last_name(&program.bytes)?;
                let bytes: Rc<[u8]> = Rc::from(&program.bytes[..cut]);
                debug_assert!(validate(&bytes, 0).is_ok(), "a cut at a boundary validates");
                Some((CompiledPath::Plain(PathProgram { bytes }), name))
            }
            CompiledPath::Filtered(path) => {
                let (cut, name) = last_name(path.op_bytes())?;
                let bytes: Box<[u8]> = Box::from(&path.op_bytes()[..cut]);
                debug_assert!(validate(&bytes, FILTERS_MAX_U8).is_ok(), "a cut validates");
                let filters = Rc::clone(&path.parts.filters);
                Some((CompiledPath::Filtered(FilterPath::new(bytes, filters)), name))
            }
        }
    }
}

/// Where the last segment starts and its name, when it is a plain `Child`
/// (a `Descend` binds its selector into one segment, so `$..a` has none).
fn last_name(bytes: &[u8]) -> Option<(usize, &[u8])> {
    let mut at = 3;
    let mut last = None;
    while at < bytes.len() {
        let start = at;
        let (op, next) = read_op(bytes, at);
        at = next;
        last = match op {
            Op::Child(name) => Some((start, name)),
            Op::Descend => {
                at = read_op(bytes, at).1;
                None
            }
            Op::Root
            | Op::ChildAny
            | Op::Index(_)
            | Op::Slice(_)
            | Op::Union(_)
            | Op::Filter(_) => None,
        };
    }
    last
}

/// Encode a filter-bearing AST: plain segments as `encode` writes them, each
/// filter as `0x08 k` (k in source order), the filters beside the bytes.
pub(crate) fn encode_filtered(ast: FilterPathAst) -> Result<FilterPath, PathError> {
    let mut out = Vec::with_capacity(16);
    out.push(PROGRAM_VERSION);
    out.push(if ast.legacy { FLAG_LEGACY } else { 0 });
    out.push(OP_ROOT);
    let mut filters = Vec::new();
    for segment in ast.segments {
        let filter = match segment {
            FilterSegment::Plain(segment) => {
                encode_segment(&mut out, &segment)?;
                continue;
            }
            FilterSegment::Filter(filter) => filter,
            FilterSegment::DescendFilter(filter) => {
                out.push(OP_DESCEND);
                filter
            }
        };
        let Ok(k) = u8::try_from(filters.len()) else {
            return verr(PathErrorKind::FilterTooMany, 0);
        };
        if k >= FILTERS_MAX_U8 {
            return verr(PathErrorKind::FilterTooMany, 0);
        }
        out.push(OP_FILTER);
        out.push(k);
        filters.push(filter);
    }
    if out.len() >= PROGRAM_BYTES_CEILING {
        return verr(PathErrorKind::PathTooLong, 0);
    }
    debug_assert!(!filters.is_empty(), "a filter path holds a filter");
    debug_assert!(validate(&out, FILTERS_MAX_U8).is_ok(), "encoder output validates");
    Ok(FilterPath::new(out.into_boxed_slice(), Rc::from(filters)))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn union_of(count: usize) -> PathAst {
        let members = (0..count).map(|i| Member::Index(i as i64)).collect();
        PathAst { legacy: false, segments: vec![Segment::Union(members)] }
    }

    /// The writer's union bound is the validator's: 2..=16, refused
    /// outside it in every build.
    #[test]
    fn union_member_count_is_bounded_by_the_writer() {
        for count in [0, 1, UNION_MEMBERS_MAX + 1, 255, 256, 257] {
            let refused = encode(&union_of(count)).expect_err("outside 2..=16");
            assert_eq!(refused.kind, PathErrorKind::BadUnionMember, "{count} members");
        }
        for count in [2, 3, UNION_MEMBERS_MAX - 1, UNION_MEMBERS_MAX] {
            let program = encode(&union_of(count)).expect("inside 2..=16");
            assert_eq!(program.decode(), union_of(count), "{count} members round-trip");
            let nested = PathAst {
                legacy: false,
                segments: vec![Segment::Descend(Box::new(union_of(count).segments.remove(0)))],
            };
            assert_eq!(encode(&nested).expect("descend union").decode(), nested);
        }
    }

    /// A child length is a foreign varint: at the end, one past it, and at
    /// the integer maxima it is `Truncated`, never a wrapped offset.
    #[test]
    fn child_length_boundaries() {
        let program = |len: u64, data: &[u8]| {
            let mut bytes = vec![PROGRAM_VERSION, 0, OP_ROOT, OP_CHILD];
            varint::encode_u64(len, &mut bytes);
            bytes.extend_from_slice(data);
            PathProgram::from_bytes(&bytes).map(|p| p.decode().segments)
        };
        assert_eq!(program(0, b""), Ok(vec![Segment::Child(Vec::new())]));
        assert_eq!(program(1, b"a"), Ok(vec![Segment::Child(b"a".to_vec())]));
        assert_eq!(program(3, b"abc"), Ok(vec![Segment::Child(b"abc".to_vec())]));
        for len in [4, u64::from(u32::MAX), 1 << 32, i64::MAX as u64, u64::MAX - 5, u64::MAX] {
            let refused = program(len, b"abc").expect_err("length past the program");
            assert_eq!(refused.kind, PathErrorKind::Truncated, "child length {len}");
            assert_eq!(refused.offset, 3, "the child op's offset");
        }
    }
}
