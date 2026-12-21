//! Predicate-program bytecode v1 (ADR-0079 D2): the serialized bytes
//! ARE the program — compiler output (S09/S13), fabric payload (S11),
//! and EXPLAIN input (S12) are one representation. `from_bytes` is the
//! trust boundary (fabric arrivals revalidate); `read_op` trusts
//! validated bytes (debug asserts only). The canonical rules —
//! first-reference-ordered, duplicate-free, fully-referenced pools;
//! canonical f64 constants; non-legacy embedded paths — are
//! validator-enforced, so accepted bytes re-encode identically from
//! their decoded tree: the fuzz target's standing law.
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

use inf_doc::path::PathProgram;
use inf_foundation::varint;

use super::{
    BOOL_ARITY_MAX, CONSTANTS_MAX, IN_MEMBERS_MAX, NESTING_DEPTH_MAX, OPS_MAX, PATHS_MAX,
    PROGRAM_BYTES_CEILING,
};
use crate::limits::reading_units;

pub(crate) const PROGRAM_VERSION: u8 = 1;

// Connectives. 0x00 is permanently invalid (zero-filled corruption is
// detectable, never decodable); 0x04–0x0F is successor connective space.
pub(crate) const OP_AND: u8 = 0x01;
pub(crate) const OP_OR: u8 = 0x02;
pub(crate) const OP_NOT: u8 = 0x03;
// Predicate leaves. 0x1A–0xFF is successor space — ADR-per-opcode-family
// (ADR-0079 D8); unknown opcodes reject, so old binaries fail closed.
pub(crate) const OP_EQ: u8 = 0x10;
pub(crate) const OP_NE: u8 = 0x11;
pub(crate) const OP_LT: u8 = 0x12;
pub(crate) const OP_LE: u8 = 0x13;
pub(crate) const OP_GT: u8 = 0x14;
pub(crate) const OP_GE: u8 = 0x15;
pub(crate) const OP_BETWEEN: u8 = 0x16;
pub(crate) const OP_BEGINS_WITH: u8 = 0x17;
pub(crate) const OP_IN: u8 = 0x18;
pub(crate) const OP_EXISTS: u8 = 0x19;

// Constant-pool tags. 0x00 invalid; 0x05+ successor space.
const CONST_I64: u8 = 0x01;
const CONST_F64: u8 = 0x02;
const CONST_BOOL: u8 = 0x03;
const CONST_UTF8: u8 = 0x04;

/// One comparison operator. `Ne` is existential like every comparator:
/// on a multi-match path it is NOT the negation of `Eq` (ADR-0079 D4 —
/// the subset spec documents the distinction).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CmpOp {
    Eq,
    Ne,
    Lt,
    Le,
    Gt,
    Ge,
}

impl CmpOp {
    fn opcode(self) -> u8 {
        match self {
            CmpOp::Eq => OP_EQ,
            CmpOp::Ne => OP_NE,
            CmpOp::Lt => OP_LT,
            CmpOp::Le => OP_LE,
            CmpOp::Gt => OP_GT,
            CmpOp::Ge => OP_GE,
        }
    }

    fn from_opcode(opcode: u8) -> Option<CmpOp> {
        Some(match opcode {
            OP_EQ => CmpOp::Eq,
            OP_NE => CmpOp::Ne,
            OP_LT => CmpOp::Lt,
            OP_LE => CmpOp::Le,
            OP_GT => CmpOp::Gt,
            OP_GE => CmpOp::Ge,
            _ => return None,
        })
    }
}

/// A typed operand constant (ADR-0079 D2). Constants keep their lexical
/// type — `10` stays i64, `10.0` stays f64 — and the imported ADR-0074
/// compare functions own cross-numeric truth at eval; folding them
/// together at compile would diverge at the 2⁵³/2⁶³ edges.
#[derive(Clone, Debug, PartialEq)]
pub enum Constant {
    I64(i64),
    /// Must be finite; `encode` normalizes `-0.0` to `+0.0` (the VM
    /// compares them equal, so one value gets one encoding — D2.3).
    F64(f64),
    Bool(bool),
    Utf8(String),
}

/// Type family for the D2.4 static checks: BETWEEN bounds share a
/// family and IN members are homogeneous. {I64, F64} mix freely — the
/// ADR-0074 truth table owns cross-numeric semantics.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ConstFamily {
    Numeric,
    Bool,
    Utf8,
}

impl Constant {
    fn family(&self) -> ConstFamily {
        match self {
            Constant::I64(_) | Constant::F64(_) => ConstFamily::Numeric,
            Constant::Bool(_) => ConstFamily::Bool,
            Constant::Utf8(_) => ConstFamily::Utf8,
        }
    }
}

/// A predicate expression tree — the compilers' (S09/S13) build target
/// and `decode`'s output. `encode` is the only writer of program bytes,
/// so the serialized form is canonical by construction.
#[derive(Clone, Debug, PartialEq)]
pub enum Predicate {
    /// n-ary conjunction, 2..=`BOOL_ARITY_MAX` operands, left-to-right
    /// short-circuit at eval.
    And(Vec<Predicate>),
    /// n-ary disjunction, same bounds and order as `And`.
    Or(Vec<Predicate>),
    /// Flips the verdict only; flags accumulate through it (D5).
    Not(Box<Predicate>),
    /// `path ⊙ constant` under the D4 type table (existential over the
    /// path's match set).
    Cmp { op: CmpOp, path: PathProgram, constant: Constant },
    /// Inclusive on both ends; reversed bounds are valid and
    /// unsatisfiable — always false, never an error (D3).
    Between { path: PathProgram, lo: Constant, hi: Constant },
    /// Prefix is typed `String`, not `Constant`: a non-utf8 operand is
    /// unrepresentable (the D2.4 rule as a type).
    BeginsWith { path: PathProgram, prefix: String },
    /// Membership in a family-homogeneous constant list; each test is
    /// an `Eq` under D4, numeric coercion included.
    In { path: PathProgram, members: Vec<Constant> },
    /// Path presence: ≥ 1 match. Explicit null and containers exist;
    /// never sets the MISSING flag (absence is its domain, D4/D5).
    Exists { path: PathProgram },
}

/// Decode/validate failure at the trust boundary — `{offset, kind}`,
/// the `PathError` shape. Foreign bytes are an operating condition,
/// never a panic.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PredicateError {
    pub offset: usize,
    pub kind: PredicateErrorKind,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PredicateErrorKind {
    /// Bytes end before the structure does.
    Truncated,
    /// Program at or past `PROGRAM_BYTES_CEILING`.
    ProgramTooLong,
    /// Unknown program version.
    BadVersion,
    /// Reserved flag bits set (must-be-zero in v1).
    BadFlags,
    /// Unknown opcode (successor space rejects — fail closed).
    BadOpcode,
    /// Unreadable or non-minimal varint.
    BadVarint,
    /// A count outside its bound (pool sizes, arity, IN members).
    BadCount,
    /// A constant that cannot decode: bad tag, bool byte, non-finite
    /// or `-0.0` f64 pattern, invalid UTF-8.
    BadConstant,
    /// An embedded path failing ADR-0217 validation, or one carrying
    /// the legacy flag (ADR-0079 D1).
    BadPath,
    /// A pool reference at or past its pool's length.
    BadPoolRef,
    /// Canonical-form violation: pool not first-reference ordered,
    /// duplicate entry, or unreferenced entry (ADR-0079 D2.1/D2.2).
    NotCanonical,
    /// BETWEEN bounds or IN members crossing type families, or a
    /// non-utf8 BEGINS_WITH operand (ADR-0079 D2.4).
    BadTypeFamily,
    /// Expression nesting past `NESTING_DEPTH_MAX`.
    TooDeep,
    /// More than `OPS_MAX` ops.
    TooManyOps,
    /// Bytes after the expression's end.
    TrailingBytes,
}

/// `encode` rejection — compiler-side operating conditions (a statement
/// too large or ill-typed for the format), surfaced by S09/S13 as
/// documented statement rejections (L8).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PredicateBuildError {
    TooManyPaths,
    TooManyConstants,
    TooManyOps,
    TooDeep,
    /// AND/OR arity outside 2..=`BOOL_ARITY_MAX`.
    BadArity,
    /// IN members outside 1..=`IN_MEMBERS_MAX`.
    BadInCount,
    /// NaN or ±∞ constant — no surface can produce one (D2.3), so this
    /// is compiler-input hygiene, not a user-reachable path.
    NonFiniteF64,
    MixedBetweenFamilies,
    MixedInFamilies,
    /// Embedded path carries the legacy flag (ADR-0079 D1).
    LegacyPath,
    ProgramTooLong,
}

/// A validated predicate program. Construction happens exactly two
/// ways: `encode` (valid by construction) and `from_bytes` (validating
/// — the fabric/replay entry). Equality/hash are byte equality; `Rc`
/// makes a cache-hit clone allocation-free without an atomic refcount
/// (cell-local, the ADR-0043 D1 argument `PathProgram` also uses).
///
/// It carries its path pool as the programs its construction proved, so the
/// one validation a path meets is the one that admitted it: `decode` and
/// the VM read them here and never from the bytes. Its constant pool's count
/// is kept beside them, for its reading's units.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct PredicateProgram {
    bytes: Rc<[u8]>,
    paths: Rc<[PathProgram]>,
    constants: usize,
}

impl PredicateProgram {
    /// The exact bytes access programs embed and `QueryOp` carries.
    #[inline]
    pub fn as_bytes(&self) -> &[u8] {
        &self.bytes
    }

    /// The path pool, by the ids the ops refer to it with.
    #[inline]
    pub(crate) fn paths(&self) -> &[PathProgram] {
        &self.paths
    }

    /// The work units a leg's reading of this program costs (ADR-0245 A1.1),
    /// from the counts its construction read: no pool is parsed for them.
    #[must_use]
    pub fn reading_units(&self) -> u64 {
        reading_units(self.paths.len(), self.constants, self.bytes.len())
    }

    pub fn heap_bytes(&self) -> usize {
        let own = inf_foundation::rc_allocation_bytes(self.bytes.as_ref())
            .saturating_add(inf_foundation::rc_allocation_bytes(self.paths.as_ref()));
        self.paths.iter().fold(own, |bytes, path| bytes.saturating_add(path.heap_bytes()))
    }

    pub(crate) fn shares_allocation(&self, other: &Self) -> bool {
        Rc::ptr_eq(&self.bytes, &other.bytes)
    }

    /// Validate foreign bytes (fabric arrival, fuzz) into a program.
    pub fn from_bytes(bytes: &[u8]) -> Result<PredicateProgram, PredicateError> {
        let (paths, constants) = validate(bytes)?;
        Ok(PredicateProgram { bytes: Rc::from(bytes), paths, constants })
    }

    /// Decode back to the expression tree (tests, EXPLAIN, the
    /// round-trip law — never the eval path, which reads ops in place).
    pub fn decode(&self) -> Predicate {
        let bytes: &[u8] = &self.bytes;
        let mut at = 2; // version, flags
        skip_paths(bytes, &mut at);
        let constants = decode_constants(bytes, &mut at);
        decode_expr(self, at, &self.paths, &constants)
    }
}

// ---------------------------------------------------------------------
// Encode (the only writer — canonical by construction)
// ---------------------------------------------------------------------

/// Entries up to which a pool's lookup is a scan. At this size and under it a
/// search costs a build more than the scan does (`encode` alone, one pinned
/// core), and a predicate past it is rare.
const POOL_SCAN_MAX: usize = 48;

/// One interning pool of at most `CAP` entries, in first-occurrence order:
/// an entry's index is the id the program carries. Entries are canonical
/// encoded bytes, and every encoding here is bijective (minimal varints,
/// canonical f64 bits, validated path programs), so byte equality is
/// semantic equality — the same argument the validator's duplicate rule
/// stands on.
#[derive(Default)]
struct Pool<const CAP: usize> {
    entries: Vec<Vec<u8>>,
    /// Empty until a lookup past `POOL_SCAN_MAX` entries; from then every
    /// entry's id, by the entries' byte order, for a binary search. A scan
    /// costs a predicate of n distinct entries n²/2 compares, and a command
    /// builds a predicate for each filter of each of its paths.
    ids_by_bytes: Vec<u16>,
}

impl<const CAP: usize> Pool<CAP> {
    /// The id of `bytes`, entered if new; `None` when a new entry finds the
    /// pool full.
    fn intern(&mut self, bytes: impl AsRef<[u8]> + Into<Vec<u8>>) -> Option<u64> {
        if self.entries.len() <= POOL_SCAN_MAX {
            return match self.entries.iter().position(|entry| entry == bytes.as_ref()) {
                Some(id) => Some(id as u64),
                None => self.enter(bytes.into()).map(u64::from),
            };
        }
        let entries = &self.entries;
        if self.ids_by_bytes.is_empty() {
            self.ids_by_bytes = (0..).take(entries.len()).collect();
            self.ids_by_bytes.sort_unstable_by_key(|&id| &entries[usize::from(id)]);
        }
        let found = self
            .ids_by_bytes
            .binary_search_by(|&id| entries[usize::from(id)].as_slice().cmp(bytes.as_ref()));
        match found {
            Ok(rank) => Some(u64::from(self.ids_by_bytes[rank])),
            Err(rank) => {
                let id = self.enter(bytes.into())?;
                self.ids_by_bytes.insert(rank, id);
                Some(u64::from(id))
            }
        }
    }

    /// The id of a new entry, or `None` at the cap.
    fn enter(&mut self, bytes: Vec<u8>) -> Option<u16> {
        let count = self.entries.len();
        let id = u16::try_from(count).ok().filter(|_| count < CAP)?;
        self.entries.push(bytes);
        Some(id)
    }
}

#[derive(Default)]
struct Pools {
    paths: Pool<PATHS_MAX>,
    /// The path pool's entries as the programs they are, by their ids.
    programs: Vec<PathProgram>,
    constants: Pool<CONSTANTS_MAX>,
}

impl Pools {
    fn path_id(&mut self, path: &PathProgram) -> Result<u64, PredicateBuildError> {
        if path.is_legacy() {
            return Err(PredicateBuildError::LegacyPath);
        }
        let id = self.paths.intern(path.as_bytes()).ok_or(PredicateBuildError::TooManyPaths)?;
        // A new entry's id is the count of those before it.
        if id == self.programs.len() as u64 {
            self.programs.push(path.clone());
        }
        Ok(id)
    }

    fn constant_id(&mut self, encoded: Vec<u8>) -> Result<u64, PredicateBuildError> {
        self.constants.intern(encoded).ok_or(PredicateBuildError::TooManyConstants)
    }
}

fn constant_bytes(constant: &Constant) -> Result<Vec<u8>, PredicateBuildError> {
    let mut out = Vec::with_capacity(10);
    match constant {
        Constant::I64(v) => {
            out.push(CONST_I64);
            varint::encode_u64(varint::zigzag(*v), &mut out);
        }
        Constant::F64(f) => {
            if !f.is_finite() {
                return Err(PredicateBuildError::NonFiniteF64);
            }
            // -0.0 normalizes to +0.0: the VM compares them equal, so
            // one value gets one encoding (ADR-0079 D2.3).
            let canonical = if *f == 0.0 { 0.0 } else { *f };
            out.push(CONST_F64);
            out.extend_from_slice(&canonical.to_bits().to_be_bytes());
        }
        Constant::Bool(b) => {
            out.push(CONST_BOOL);
            out.push(u8::from(*b));
        }
        Constant::Utf8(s) => utf8_constant_bytes(s, &mut out),
    }
    Ok(out)
}

fn utf8_constant_bytes(s: &str, out: &mut Vec<u8>) {
    out.push(CONST_UTF8);
    varint::encode_u64(s.len() as u64, out);
    out.extend_from_slice(s.as_bytes());
}

/// Encode an expression tree — the compilers' (S09/S13) exit into the
/// serialized form. Iterative prefix walk: children are pushed reversed
/// so pops run left to right, which is both the evaluation order and
/// the first-reference pool order the validator enforces (D2.1).
#[allow(
    clippy::arithmetic_side_effects,
    reason = "bound: `ops` is refused past OPS_MAX on the line after its increment, and a \
              `depth` past NESTING_DEPTH_MAX returns before `depth + 1`, so each sum is at \
              most a small const plus one"
)]
pub fn encode(root: &Predicate) -> Result<PredicateProgram, PredicateBuildError> {
    let mut pools = Pools::default();
    let mut expr = Vec::with_capacity(32);
    let mut ops: usize = 0;
    let mut work: Vec<(&Predicate, usize)> = vec![(root, 1)];
    while let Some((node, depth)) = work.pop() {
        // Depth counts every expression level including the leaf — the
        // validator's stack-length rule, stated once in ADR-0079 D7.
        if depth > NESTING_DEPTH_MAX {
            return Err(PredicateBuildError::TooDeep);
        }
        ops += 1;
        if ops > OPS_MAX {
            return Err(PredicateBuildError::TooManyOps);
        }
        match node {
            Predicate::And(children) | Predicate::Or(children) => {
                if !(2..=BOOL_ARITY_MAX).contains(&children.len()) {
                    return Err(PredicateBuildError::BadArity);
                }
                let arity =
                    u8::try_from(children.len()).map_err(|_| PredicateBuildError::BadArity)?;
                expr.push(if matches!(node, Predicate::And(_)) { OP_AND } else { OP_OR });
                expr.push(arity);
                for child in children.iter().rev() {
                    work.push((child, depth + 1));
                }
            }
            Predicate::Not(inner) => {
                expr.push(OP_NOT);
                work.push((inner, depth + 1));
            }
            leaf @ (Predicate::Cmp { .. }
            | Predicate::Between { .. }
            | Predicate::BeginsWith { .. }
            | Predicate::In { .. }
            | Predicate::Exists { .. }) => encode_leaf(leaf, &mut pools, &mut expr)?,
        }
    }
    assemble(pools, &expr)
}

fn encode_leaf(
    leaf: &Predicate,
    pools: &mut Pools,
    expr: &mut Vec<u8>,
) -> Result<(), PredicateBuildError> {
    match leaf {
        Predicate::Cmp { op, path, constant } => {
            expr.push(op.opcode());
            emit_ref(pools.path_id(path)?, expr);
            emit_ref(pools.constant_id(constant_bytes(constant)?)?, expr);
        }
        Predicate::Between { path, lo, hi } => {
            if lo.family() != hi.family() {
                return Err(PredicateBuildError::MixedBetweenFamilies);
            }
            expr.push(OP_BETWEEN);
            emit_ref(pools.path_id(path)?, expr);
            emit_ref(pools.constant_id(constant_bytes(lo)?)?, expr);
            emit_ref(pools.constant_id(constant_bytes(hi)?)?, expr);
        }
        Predicate::BeginsWith { path, prefix } => {
            expr.push(OP_BEGINS_WITH);
            emit_ref(pools.path_id(path)?, expr);
            let mut encoded = Vec::with_capacity(prefix.len().saturating_add(3));
            utf8_constant_bytes(prefix, &mut encoded);
            emit_ref(pools.constant_id(encoded)?, expr);
        }
        Predicate::In { path, members } => {
            if !(1..=IN_MEMBERS_MAX).contains(&members.len()) {
                return Err(PredicateBuildError::BadInCount);
            }
            if members.iter().any(|m| m.family() != members[0].family()) {
                return Err(PredicateBuildError::MixedInFamilies);
            }
            let count = u8::try_from(members.len()).map_err(|_| PredicateBuildError::BadInCount)?;
            expr.push(OP_IN);
            emit_ref(pools.path_id(path)?, expr);
            expr.push(count);
            for member in members {
                emit_ref(pools.constant_id(constant_bytes(member)?)?, expr);
            }
        }
        Predicate::Exists { path } => {
            expr.push(OP_EXISTS);
            emit_ref(pools.path_id(path)?, expr);
        }
        Predicate::And(_) | Predicate::Or(_) | Predicate::Not(_) => {
            unreachable!("connectives handled by the walk")
        }
    }
    Ok(())
}

#[inline]
fn emit_ref(id: u64, out: &mut Vec<u8>) {
    varint::encode_u64(id, out);
}

fn assemble(pools: Pools, expr: &[u8]) -> Result<PredicateProgram, PredicateBuildError> {
    let mut out = Vec::with_capacity(expr.len().saturating_add(64));
    out.push(PROGRAM_VERSION);
    out.push(0); // flags: must-be-zero in v1
    varint::encode_u64(pools.paths.entries.len() as u64, &mut out);
    for path in &pools.paths.entries {
        varint::encode_u64(path.len() as u64, &mut out);
        out.extend_from_slice(path);
    }
    varint::encode_u64(pools.constants.entries.len() as u64, &mut out);
    for constant in &pools.constants.entries {
        out.extend_from_slice(constant);
    }
    out.extend_from_slice(expr);
    if out.len() >= PROGRAM_BYTES_CEILING {
        return Err(PredicateBuildError::ProgramTooLong);
    }
    debug_assert!(validate(&out).is_ok(), "encoder output validates: {:?}", validate(&out));
    let (paths, constants) = (Rc::from(pools.programs), pools.constants.entries.len());
    Ok(PredicateProgram { bytes: Rc::from(out), paths, constants })
}

// ---------------------------------------------------------------------
// Validate (the trust boundary — every rule from ADR-0079 D2/D7)
// ---------------------------------------------------------------------

fn verr<T>(kind: PredicateErrorKind, offset: usize) -> Result<T, PredicateError> {
    Err(PredicateError { offset, kind })
}

/// Every rule in the bytes' order, and the path pool as the programs its
/// validation proved, with the constant pool's count.
fn validate(bytes: &[u8]) -> Result<(Rc<[PathProgram]>, usize), PredicateError> {
    if bytes.len() < 2 {
        return verr(PredicateErrorKind::Truncated, bytes.len());
    }
    if bytes.len() >= PROGRAM_BYTES_CEILING {
        return verr(PredicateErrorKind::ProgramTooLong, 0);
    }
    if bytes[0] != PROGRAM_VERSION {
        return verr(PredicateErrorKind::BadVersion, 0);
    }
    if bytes[1] != 0 {
        return verr(PredicateErrorKind::BadFlags, 1);
    }
    let mut at = 2;
    let paths = validate_paths(bytes, &mut at)?;
    let constants = validate_constants(bytes, &mut at)?;
    validate_expr(bytes, at, paths.len(), &constants)?;
    Ok((paths.into_iter().map(|(_, path)| path).collect(), constants.len()))
}

#[allow(
    clippy::arithmetic_side_effects,
    reason = "bound: `used` counts bytes `decode_u64` read from `bytes[*at..]`, a slice indexed \
              on the line above, so `*at + used <= bytes.len()`"
)]
fn read_varint_at(bytes: &[u8], at: &mut usize) -> Result<u64, PredicateError> {
    let (value, used) = varint::decode_u64(&bytes[*at..])
        .ok_or(PredicateError { offset: *at, kind: PredicateErrorKind::BadVarint })?;
    *at += used;
    Ok(value)
}

/// Bounds-checked end offset for a length-prefixed region: an
/// attacker-controlled length must reject on overflow or overrun,
/// never wrap (the ADR-0217 D2 validator rule).
fn region_end(len: u64, start: usize, total: usize) -> Option<usize> {
    usize::try_from(len).ok().and_then(|l| l.checked_add(start)).filter(|e| *e <= total)
}

/// Entries up to which [`first_repeat`] is a scan: at this size and under it
/// an ordering costs a validation more than the scan does.
const REPEAT_SCAN_MAX: usize = 20;

/// The first of a pool's `count` entries, in the pool's order, that holds an
/// earlier entry's bytes. A client's statement sets how many a pool holds and
/// each leg's arrival asks this once a pool, so past `REPEAT_SCAN_MAX` the
/// entries are ordered by their bytes, where equal ones are neighbours, in
/// place of n²/2 compares. The order is the bytes' own: no choice of entries
/// brings the n² back, as one that collides under a hash would.
fn first_repeat<'b>(count: usize, entry: impl Fn(usize) -> &'b [u8]) -> Option<usize> {
    if count <= REPEAT_SCAN_MAX {
        return (1..count).find(|&id| (0..id).any(|earlier| entry(earlier) == entry(id)));
    }
    let entry = |id: u32| entry(id as usize);
    // An entry's first bytes are kept beside its id: a constant of a wide
    // pool is mostly whole in them, so its compares read no other memory.
    let keyed = |id: u32| (leading(entry(id)), id);
    let mut ordered: Vec<(u128, u32)> = (0..).take(count).map(keyed).collect();
    // Equal entries keep the pool's order, so a neighbour's second is a repeat.
    ordered.sort_unstable_by(|a, b| {
        a.0.cmp(&b.0).then_with(|| entry(a.1).cmp(entry(b.1))).then(a.1.cmp(&b.1))
    });
    let repeats = ordered.windows(2).filter(|pair| {
        let [first, second] = [pair[0], pair[1]];
        first.0 == second.0 && entry(first.1) == entry(second.1)
    });
    repeats.map(|pair| pair[1].1 as usize).min()
}

/// The first 16 of `bytes`, zeros past their end, as a number that orders as
/// they do.
fn leading(bytes: &[u8]) -> u128 {
    let mut first = [0u8; 16];
    let length = bytes.len().min(first.len());
    first[..length].copy_from_slice(&bytes[..length]);
    u128::from_be_bytes(first)
}

/// The path entries, each with where it starts.
fn validate_paths(
    bytes: &[u8],
    at: &mut usize,
) -> Result<Vec<(usize, PathProgram)>, PredicateError> {
    let count = read_varint_at(bytes, at)?;
    let Some(capacity) = usize::try_from(count).ok().filter(|&count| count <= PATHS_MAX) else {
        return verr(PredicateErrorKind::BadCount, *at);
    };
    let mut paths: Vec<(usize, PathProgram)> = Vec::with_capacity(capacity);
    let read = (0..count).try_for_each(|_| {
        paths.push(validate_path(bytes, at)?);
        Ok(())
    });
    // Path programs are canonical bytes, so byte equality is semantic
    // equality: a duplicate entry is non-canonical, and one before the entry
    // that refused `read` is the first error.
    if let Some(id) = first_repeat(paths.len(), |id| paths[id].1.as_bytes()) {
        return verr(PredicateErrorKind::NotCanonical, paths[id].0);
    }
    read.map(|()| paths)
}

/// One path entry's start and its program, valid and not legacy.
fn validate_path(bytes: &[u8], at: &mut usize) -> Result<(usize, PathProgram), PredicateError> {
    let len = read_varint_at(bytes, at)?;
    let start = *at;
    let Some(end) = region_end(len, start, bytes.len()) else {
        return verr(PredicateErrorKind::Truncated, start);
    };
    let Ok(program) = PathProgram::from_bytes(&bytes[start..end]) else {
        return verr(PredicateErrorKind::BadPath, start);
    };
    // Legacy mode is reply-shaping surface; inside a predicate it would only
    // give one path two spellings.
    if program.is_legacy() {
        return verr(PredicateErrorKind::BadPath, start);
    }
    *at = end;
    Ok((start, program))
}

type ConstantSpans = Vec<((usize, usize), ConstFamily)>;

fn validate_constants(bytes: &[u8], at: &mut usize) -> Result<ConstantSpans, PredicateError> {
    let count = read_varint_at(bytes, at)?;
    let Some(capacity) = usize::try_from(count).ok().filter(|&count| count <= CONSTANTS_MAX) else {
        return verr(PredicateErrorKind::BadCount, *at);
    };
    let mut constants: ConstantSpans = Vec::with_capacity(capacity);
    let read = (0..count).try_for_each(|_| {
        let start = *at;
        let family = validate_constant(bytes, at)?;
        constants.push(((start, *at), family));
        Ok(())
    });
    // Constant encodings are bijective (minimal varints, canonical f64
    // bits), so byte equality is value equality; a duplicate before the entry
    // that refused `read` is the first error.
    let span = |id: usize| constants[id].0;
    if let Some(id) = first_repeat(constants.len(), |id| &bytes[span(id).0..span(id).1]) {
        return verr(PredicateErrorKind::NotCanonical, span(id).0);
    }
    read.map(|()| constants)
}

#[allow(
    clippy::arithmetic_side_effects,
    reason = "bound: each `*at += 1` follows `bytes.get(*at)` returning a byte, so the sum is at \
              most `bytes.len()`"
)]
fn validate_constant(bytes: &[u8], at: &mut usize) -> Result<ConstFamily, PredicateError> {
    let tag_at = *at;
    let Some(&tag) = bytes.get(tag_at) else {
        return verr(PredicateErrorKind::Truncated, tag_at);
    };
    *at += 1;
    match tag {
        CONST_I64 => {
            read_varint_at(bytes, at)?;
            Ok(ConstFamily::Numeric)
        }
        CONST_F64 => {
            let Some(end) = (*at).checked_add(8).filter(|e| *e <= bytes.len()) else {
                return verr(PredicateErrorKind::Truncated, *at);
            };
            let bits = u64::from_be_bytes(bytes[*at..end].try_into().expect("8-byte slice"));
            let f = f64::from_bits(bits);
            // Finite only; the -0.0 pattern is a second spelling of
            // +0.0 and rejects (ADR-0079 D2.3).
            if !f.is_finite() || (f == 0.0 && bits != 0) {
                return verr(PredicateErrorKind::BadConstant, *at);
            }
            *at = end;
            Ok(ConstFamily::Numeric)
        }
        CONST_BOOL => {
            let Some(&b) = bytes.get(*at) else {
                return verr(PredicateErrorKind::Truncated, *at);
            };
            if b > 1 {
                return verr(PredicateErrorKind::BadConstant, *at);
            }
            *at += 1;
            Ok(ConstFamily::Bool)
        }
        CONST_UTF8 => {
            let len = read_varint_at(bytes, at)?;
            let start = *at;
            let Some(end) = region_end(len, start, bytes.len()) else {
                return verr(PredicateErrorKind::Truncated, start);
            };
            if str::from_utf8(&bytes[start..end]).is_err() {
                return verr(PredicateErrorKind::BadConstant, start);
            }
            *at = end;
            Ok(ConstFamily::Utf8)
        }
        _ => verr(PredicateErrorKind::BadConstant, tag_at),
    }
}

/// Pool-reference state for one expression walk: bounds, first-
/// reference order, and full reference verified in a single pass
/// (D2.1/D2.2 — the k-th distinct reference must be exactly id k).
struct ExprCheck<'a> {
    bytes: &'a [u8],
    constants: &'a [((usize, usize), ConstFamily)],
    path_count: usize,
    next_path: usize,
    next_constant: usize,
}

impl ExprCheck<'_> {
    fn path_ref(&mut self, at: &mut usize) -> Result<(), PredicateError> {
        read_pool_ref(self.bytes, at, self.path_count, &mut self.next_path).map(|_| ())
    }

    fn constant_ref(&mut self, at: &mut usize) -> Result<(ConstFamily, usize), PredicateError> {
        let offset = *at;
        let id = read_pool_ref(self.bytes, at, self.constants.len(), &mut self.next_constant)?;
        Ok((self.constants[id].1, offset))
    }
}

#[allow(
    clippy::arithmetic_side_effects,
    reason = "bound: `*next_new += 1` runs only when `*next_new == id < pool_len`, so the sum \
              is at most `pool_len`"
)]
fn read_pool_ref(
    bytes: &[u8],
    at: &mut usize,
    pool_len: usize,
    next_new: &mut usize,
) -> Result<usize, PredicateError> {
    let offset = *at;
    let id = read_varint_at(bytes, at)?;
    let Some(id) = usize::try_from(id).ok().filter(|&id| id < pool_len) else {
        return verr(PredicateErrorKind::BadPoolRef, offset);
    };
    if id > *next_new {
        return verr(PredicateErrorKind::NotCanonical, offset);
    }
    if id == *next_new {
        *next_new += 1;
    }
    Ok(id)
}

#[allow(
    clippy::arithmetic_side_effects,
    reason = "bound: `ops` is refused past OPS_MAX on the line after its increment; each \
              `at += 1` follows `bytes.get(at)` returning a byte; every frame is pushed >= 1 \
              (1, or an arity checked >= 2) and popped when it reaches 0, so `*top -= 1` \
              never runs on 0"
)]
fn validate_expr(
    bytes: &[u8],
    mut at: usize,
    path_count: usize,
    constants: &ConstantSpans,
) -> Result<(), PredicateError> {
    let mut check = ExprCheck { bytes, constants, path_count, next_path: 0, next_constant: 0 };
    // Remaining-children frames; the sentinel is the one root
    // expression. An op at nesting depth d is processed with d frames
    // open — the encoder's depth rule, congruent by construction.
    let mut stack: Vec<u8> = Vec::with_capacity(8);
    stack.push(1);
    let mut ops: usize = 0;
    while !stack.is_empty() {
        if stack.len() > NESTING_DEPTH_MAX {
            return verr(PredicateErrorKind::TooDeep, at);
        }
        ops += 1;
        if ops > OPS_MAX {
            return verr(PredicateErrorKind::TooManyOps, at);
        }
        let opcode_at = at;
        let Some(&opcode) = bytes.get(opcode_at) else {
            return verr(PredicateErrorKind::Truncated, opcode_at);
        };
        at += 1;
        let leaf = match opcode {
            OP_AND | OP_OR => {
                let Some(&n) = bytes.get(at) else {
                    return verr(PredicateErrorKind::Truncated, at);
                };
                if usize::from(n) < 2 || usize::from(n) > BOOL_ARITY_MAX {
                    return verr(PredicateErrorKind::BadCount, at);
                }
                at += 1;
                stack.push(n);
                false
            }
            OP_NOT => {
                stack.push(1);
                false
            }
            _ => {
                validate_leaf(opcode, opcode_at, &mut at, &mut check)?;
                true
            }
        };
        if leaf {
            // A completed leaf completes every ancestor whose last
            // child it was — cascade until a frame still has children.
            while let Some(top) = stack.last_mut() {
                *top -= 1;
                if *top > 0 {
                    break;
                }
                stack.pop();
            }
        }
    }
    if at != bytes.len() {
        return verr(PredicateErrorKind::TrailingBytes, at);
    }
    // Unreferenced pool entries are dead wire weight — non-canonical.
    if check.next_path != path_count || check.next_constant != constants.len() {
        return verr(PredicateErrorKind::NotCanonical, at);
    }
    Ok(())
}

#[allow(
    clippy::arithmetic_side_effects,
    reason = "bound: `*at += 1` follows `bytes.get(*at)` returning a byte, so the sum is at \
              most `bytes.len()`"
)]
fn validate_leaf(
    opcode: u8,
    opcode_at: usize,
    at: &mut usize,
    check: &mut ExprCheck<'_>,
) -> Result<(), PredicateError> {
    match opcode {
        OP_EQ | OP_NE | OP_LT | OP_LE | OP_GT | OP_GE => {
            check.path_ref(at)?;
            check.constant_ref(at)?;
        }
        OP_BETWEEN => {
            check.path_ref(at)?;
            let (lo, _) = check.constant_ref(at)?;
            let (hi, offset) = check.constant_ref(at)?;
            // Bounds share a family or the leaf is statically
            // meaningless under the D4 table (ADR-0079 D2.4).
            if lo != hi {
                return verr(PredicateErrorKind::BadTypeFamily, offset);
            }
        }
        OP_BEGINS_WITH => {
            check.path_ref(at)?;
            let (family, offset) = check.constant_ref(at)?;
            if family != ConstFamily::Utf8 {
                return verr(PredicateErrorKind::BadTypeFamily, offset);
            }
        }
        OP_IN => {
            check.path_ref(at)?;
            let Some(&n) = check.bytes.get(*at) else {
                return verr(PredicateErrorKind::Truncated, *at);
            };
            if usize::from(n) < 1 || usize::from(n) > IN_MEMBERS_MAX {
                return verr(PredicateErrorKind::BadCount, *at);
            }
            *at += 1;
            let (first, _) = check.constant_ref(at)?;
            for _ in 1..n {
                let (family, offset) = check.constant_ref(at)?;
                if family != first {
                    return verr(PredicateErrorKind::BadTypeFamily, offset);
                }
            }
        }
        OP_EXISTS => check.path_ref(at)?,
        _ => return verr(PredicateErrorKind::BadOpcode, opcode_at),
    }
    Ok(())
}

// ---------------------------------------------------------------------
// Trusted reads (validated bytes — the S08 eval path and `decode`)
// ---------------------------------------------------------------------

/// One decoded op on **validated** bytes; `read_op` returns it plus the
/// next op's offset. IN members stay in place ([`InMembersRef`]) — eval
/// iterates them without materializing.
#[derive(Clone, Copy, Debug)]
pub(crate) enum Op<'a> {
    And { arity: u8 },
    Or { arity: u8 },
    Not,
    Cmp { op: CmpOp, path: u32, constant: u32 },
    Between { path: u32, lo: u32, hi: u32 },
    BeginsWith { path: u32, prefix: u32 },
    In { path: u32, members: InMembersRef<'a> },
    Exists { path: u32 },
}

/// An IN op's member region: `count` constant references back-to-back.
#[derive(Clone, Copy, Debug)]
pub(crate) struct InMembersRef<'a> {
    program: &'a PredicateProgram,
    at: usize,
    count: u8,
}

impl<'a> InMembersRef<'a> {
    pub(crate) fn iter(&self) -> InMembers<'a> {
        InMembers { program: self.program, at: self.at, left: self.count }
    }
}

pub(crate) struct InMembers<'a> {
    program: &'a PredicateProgram,
    at: usize,
    left: u8,
}

impl Iterator for InMembers<'_> {
    type Item = u32;

    #[allow(
        clippy::arithmetic_side_effects,
        reason = "bound: `left == 0` returned on the line above the decrement"
    )]
    fn next(&mut self) -> Option<u32> {
        if self.left == 0 {
            return None;
        }
        self.left -= 1;
        Some(trusted_ref(self.program, &mut self.at))
    }
}

#[allow(
    clippy::arithmetic_side_effects,
    reason = "bound: `used` counts bytes `decode_u64` read from `bytes[*at..]`, a slice indexed \
              on the line above, so `*at + used <= bytes.len()`"
)]
fn trusted_varint(bytes: &[u8], at: &mut usize) -> u64 {
    let (value, used) = varint::decode_u64(&bytes[*at..]).expect("validated varint");
    *at += used;
    value
}

#[allow(
    clippy::cast_possible_truncation,
    reason = "bound: a `PredicateProgram` holds validated bytes by type (`encode` or \
              `from_bytes`), and `read_pool_ref` refused every reference at or past its \
              pool's count, itself capped at PATHS_MAX / CONSTANTS_MAX (const-asserted below)"
)]
fn trusted_ref(program: &PredicateProgram, at: &mut usize) -> u32 {
    let id = trusted_varint(program.as_bytes(), at);
    debug_assert!(id < CONSTANTS_MAX.max(PATHS_MAX) as u64, "validated pool reference");
    id as u32
}
const _: () = assert!(PATHS_MAX <= u32::MAX as usize, "a path reference fits its u32");
const _: () = assert!(CONSTANTS_MAX <= u32::MAX as usize, "a constant reference fits its u32");

/// Decode the op at `at` on **validated** bytes; returns it plus the
/// next op's offset (for IN: past the whole member region). ~2–4
/// predictable branches per op — the S08 short-circuit skip walk uses
/// exactly this (skip-by-decode, no stored offsets — ADR-0079 D3).
#[allow(
    clippy::arithmetic_side_effects,
    reason = "bound: `at + 1` follows the index of `bytes[at]` and each `next += 1` the index \
              of `bytes[next]`, so each sum is at most `bytes.len() <= isize::MAX`"
)]
pub(crate) fn read_op(program: &PredicateProgram, at: usize) -> (Op<'_>, usize) {
    let bytes = program.as_bytes();
    debug_assert!(at < bytes.len(), "validated pc in bounds");
    let opcode = bytes[at];
    let mut next = at + 1;
    let op = match opcode {
        OP_AND | OP_OR => {
            let arity = bytes[next];
            next += 1;
            if opcode == OP_AND { Op::And { arity } } else { Op::Or { arity } }
        }
        OP_NOT => Op::Not,
        OP_BETWEEN => {
            let path = trusted_ref(program, &mut next);
            let lo = trusted_ref(program, &mut next);
            let hi = trusted_ref(program, &mut next);
            Op::Between { path, lo, hi }
        }
        OP_BEGINS_WITH => {
            let path = trusted_ref(program, &mut next);
            let prefix = trusted_ref(program, &mut next);
            Op::BeginsWith { path, prefix }
        }
        OP_IN => {
            let path = trusted_ref(program, &mut next);
            let count = bytes[next];
            next += 1;
            let members_at = next;
            for _ in 0..count {
                trusted_ref(program, &mut next);
            }
            Op::In { path, members: InMembersRef { program, at: members_at, count } }
        }
        OP_EXISTS => Op::Exists { path: trusted_ref(program, &mut next) },
        _ => {
            let op = CmpOp::from_opcode(opcode).expect("validated tape has no unknown opcodes");
            let path = trusted_ref(program, &mut next);
            let constant = trusted_ref(program, &mut next);
            Op::Cmp { op, path, constant }
        }
    };
    (op, next)
}

/// Moves the cursor past the path pool, whose entries the program carries.
pub(crate) fn skip_paths(bytes: &[u8], at: &mut usize) {
    for _ in 0..trusted_varint(bytes, at) {
        trusted_region(bytes, at).expect("validated path entry");
    }
}

/// A pool's capacity hint: its count, never more than the pool's cap.
fn pool_capacity(count: u64, cap: usize) -> usize {
    usize::try_from(count).map_or(cap, |count| count.min(cap))
}

/// The length-prefixed region at `*at`, the cursor moved past it; `None`
/// when the span leaves `bytes`, which validated bytes never do.
fn trusted_region<'a>(bytes: &'a [u8], at: &mut usize) -> Option<&'a [u8]> {
    let len = trusted_varint(bytes, at);
    let end = region_end(len, *at, bytes.len())?;
    let region = bytes.get(*at..end)?;
    *at = end;
    Some(region)
}

#[allow(
    clippy::arithmetic_side_effects,
    reason = "bound: each `*at += 1` follows the index of `bytes[*at]`, and `*at += 8` follows \
              `split_first_chunk::<8>` of `bytes[*at..]` succeeding, so each sum is at most \
              `bytes.len()`"
)]
pub(crate) fn decode_constants(bytes: &[u8], at: &mut usize) -> Vec<Constant> {
    let count = trusted_varint(bytes, at);
    let mut constants = Vec::with_capacity(pool_capacity(count, CONSTANTS_MAX));
    for _ in 0..count {
        let tag = bytes[*at];
        *at += 1;
        constants.push(match tag {
            CONST_I64 => Constant::I64(varint::unzigzag(trusted_varint(bytes, at))),
            CONST_F64 => {
                let (word, _) = bytes[*at..].split_first_chunk::<8>().expect("8-byte slice");
                *at += 8;
                Constant::F64(f64::from_bits(u64::from_be_bytes(*word)))
            }
            CONST_BOOL => {
                let b = bytes[*at];
                *at += 1;
                Constant::Bool(b == 1)
            }
            CONST_UTF8 => {
                let text = trusted_region(bytes, at).and_then(|span| str::from_utf8(span).ok());
                Constant::Utf8(text.expect("validated utf8").to_owned())
            }
            _ => unreachable!("validated constant tags"),
        });
    }
    constants
}

/// Iterative tree rebuild — a build-frame stack mirrors the prefix
/// walk; no recursion (L9 applies to every decoder, even cold ones).
fn decode_expr(
    program: &PredicateProgram,
    mut at: usize,
    paths: &[PathProgram],
    constants: &[Constant],
) -> Predicate {
    enum Frame {
        And { arity: u8, children: Vec<Predicate> },
        Or { arity: u8, children: Vec<Predicate> },
        Not,
    }
    let mut frames: Vec<Frame> = Vec::new();
    'ops: loop {
        let (op, next) = read_op(program, at);
        at = next;
        let mut completed = match op {
            Op::And { arity } => {
                frames.push(Frame::And { arity, children: Vec::with_capacity(arity.into()) });
                continue 'ops;
            }
            Op::Or { arity } => {
                frames.push(Frame::Or { arity, children: Vec::with_capacity(arity.into()) });
                continue 'ops;
            }
            Op::Not => {
                frames.push(Frame::Not);
                continue 'ops;
            }
            Op::Cmp { op, path, constant } => Predicate::Cmp {
                op,
                path: paths[path as usize].clone(),
                constant: constants[constant as usize].clone(),
            },
            Op::Between { path, lo, hi } => Predicate::Between {
                path: paths[path as usize].clone(),
                lo: constants[lo as usize].clone(),
                hi: constants[hi as usize].clone(),
            },
            Op::BeginsWith { path, prefix } => {
                let Constant::Utf8(prefix) = &constants[prefix as usize] else {
                    unreachable!("validated BEGINS_WITH operand is utf8")
                };
                Predicate::BeginsWith { path: paths[path as usize].clone(), prefix: prefix.clone() }
            }
            Op::In { path, members } => Predicate::In {
                path: paths[path as usize].clone(),
                members: members.iter().map(|id| constants[id as usize].clone()).collect(),
            },
            Op::Exists { path } => Predicate::Exists { path: paths[path as usize].clone() },
        };
        // Fold the completed expression into its ancestors.
        loop {
            match frames.last_mut() {
                None => {
                    debug_assert_eq!(
                        at,
                        program.as_bytes().len(),
                        "validated program ends with its expression"
                    );
                    return completed;
                }
                Some(Frame::Not) => {
                    frames.pop();
                    completed = Predicate::Not(Box::new(completed));
                }
                Some(Frame::And { arity, children }) => {
                    children.push(completed);
                    if children.len() < usize::from(*arity) {
                        continue 'ops;
                    }
                    let Some(Frame::And { children, .. }) = frames.pop() else {
                        unreachable!("just matched")
                    };
                    completed = Predicate::And(children);
                }
                Some(Frame::Or { arity, children }) => {
                    children.push(completed);
                    if children.len() < usize::from(*arity) {
                        continue 'ops;
                    }
                    let Some(Frame::Or { children, .. }) = frames.pop() else {
                        unreachable!("just matched")
                    };
                    completed = Predicate::Or(children);
                }
            }
        }
    }
}

// ---------------------------------------------------------------------
// EXPLAIN rendering (M4.5-S09, ADR-0080 D2): the residual op listing —
// a deterministic, stable-order text form of the *compiled* bytes. The
// S09 golden suite pins it; S12 renders it verbatim (L7 — never a
// re-derivation from the statement).
// ---------------------------------------------------------------------

/// Append the decoded op listing of `program` to `out`, one op per
/// line, `indent` leading spaces at the root, children +2. Iterative
/// walk (house rule) over the decoded tree; cold path, allocates.
pub(crate) fn explain(program: &PredicateProgram, indent: usize, out: &mut String) {
    let mut work: Vec<(Predicate, usize)> = vec![(program.decode(), indent)];
    while let Some((node, depth)) = work.pop() {
        for _ in 0..depth {
            out.push(' ');
        }
        match node {
            Predicate::And(children) => {
                out.push_str(&format!("and n={}\n", children.len()));
                for child in children.into_iter().rev() {
                    work.push((child, depth.saturating_add(2)));
                }
            }
            Predicate::Or(children) => {
                out.push_str(&format!("or n={}\n", children.len()));
                for child in children.into_iter().rev() {
                    work.push((child, depth.saturating_add(2)));
                }
            }
            Predicate::Not(inner) => {
                out.push_str("not\n");
                work.push((*inner, depth.saturating_add(2)));
            }
            Predicate::Cmp { op, path, constant } => {
                let op = match op {
                    CmpOp::Eq => "eq",
                    CmpOp::Ne => "ne",
                    CmpOp::Lt => "lt",
                    CmpOp::Le => "le",
                    CmpOp::Gt => "gt",
                    CmpOp::Ge => "ge",
                };
                out.push_str(&format!(
                    "cmp op={op} path={} const={}\n",
                    path_text(&path),
                    constant_text(&constant)
                ));
            }
            Predicate::Between { path, lo, hi } => {
                out.push_str(&format!(
                    "between path={} lo={} hi={}\n",
                    path_text(&path),
                    constant_text(&lo),
                    constant_text(&hi)
                ));
            }
            Predicate::BeginsWith { path, prefix } => {
                out.push_str(&format!("begins-with path={} prefix={prefix:?}\n", path_text(&path)));
            }
            Predicate::In { path, members } => {
                let rendered: Vec<String> = members.iter().map(constant_text).collect();
                out.push_str(&format!(
                    "in path={} members=[{}]\n",
                    path_text(&path),
                    rendered.join(", ")
                ));
            }
            Predicate::Exists { path } => {
                out.push_str(&format!("exists path={}\n", path_text(&path)));
            }
        }
    }
}

fn path_text(path: &PathProgram) -> String {
    inf_doc::path::ast::print(&path.decode())
}

/// Typed constant rendering: `{:?}` on f64 is the shortest round-trip
/// form (deterministic) and on strings the escaped double-quoted form.
fn constant_text(constant: &Constant) -> String {
    match constant {
        Constant::I64(v) => format!("i64:{v}"),
        Constant::F64(v) => format!("f64:{v:?}"),
        Constant::Bool(v) => format!("bool:{v}"),
        Constant::Utf8(s) => format!("utf8:{s:?}"),
    }
}

#[cfg(test)]
mod tests {
    use inf_doc::path;
    use proptest::prelude::*;

    use super::super::and_of;
    use super::*;

    /// Compile a non-legacy path for fixtures; panics only on a broken
    /// fixture, never on tested input.
    fn p(text: &str) -> PathProgram {
        path::compile(text.as_bytes()).expect("fixture path compiles")
    }

    fn exists(text: &str) -> Predicate {
        Predicate::Exists { path: p(text) }
    }

    fn kind_of(bytes: &[u8]) -> PredicateErrorKind {
        PredicateProgram::from_bytes(bytes).expect_err("case must reject").kind
    }

    /// Assemble raw program bytes for validator cases the encoder can
    /// never produce (that unreachability is the point of the tests).
    fn raw(paths: &[&[u8]], constants: &[Vec<u8>], expr: &[u8]) -> Vec<u8> {
        let mut out = vec![PROGRAM_VERSION, 0];
        varint::encode_u64(paths.len() as u64, &mut out);
        for path in paths {
            varint::encode_u64(path.len() as u64, &mut out);
            out.extend_from_slice(path);
        }
        varint::encode_u64(constants.len() as u64, &mut out);
        for constant in constants {
            out.extend_from_slice(constant);
        }
        out.extend_from_slice(expr);
        out
    }

    fn c_i64(v: i64) -> Vec<u8> {
        constant_bytes(&Constant::I64(v)).expect("finite")
    }

    fn c_utf8(s: &str) -> Vec<u8> {
        constant_bytes(&Constant::Utf8(s.to_owned())).expect("utf8")
    }

    fn c_f64_bits(bits: u64) -> Vec<u8> {
        let mut out = vec![0x02];
        out.extend_from_slice(&bits.to_be_bytes());
        out
    }

    // -- Golden vectors (format freeze pins — a change here is a format
    // -- event, not a refactor) ---------------------------------------

    #[test]
    fn golden_exists_program() {
        let program = encode(&exists("$.a")).expect("encodes");
        // header · 1 path ($.a = 6 bytes) · 0 constants · EXISTS path#0.
        let expected = [
            0x01, 0x00, // version, flags
            0x01, 0x06, 0x01, 0x00, 0x01, 0x02, 0x01, 0x61, // path pool
            0x00, // constant pool
            0x19, 0x00, // EXISTS $.a
        ];
        assert_eq!(program.as_bytes(), expected);
    }

    #[test]
    fn golden_and_ge_begins_with() {
        let predicate = Predicate::And(vec![
            Predicate::Cmp { op: CmpOp::Ge, path: p("$.price"), constant: Constant::I64(10) },
            Predicate::BeginsWith { path: p("$.name"), prefix: "ab".to_owned() },
        ]);
        let program = encode(&predicate).expect("encodes");
        let expected = [
            0x01, 0x00, // version, flags
            0x02, // 2 paths
            0x0A, 0x01, 0x00, 0x01, 0x02, 0x05, 0x70, 0x72, 0x69, 0x63, 0x65, // $.price
            0x09, 0x01, 0x00, 0x01, 0x02, 0x04, 0x6E, 0x61, 0x6D, 0x65, // $.name
            0x02, // 2 constants
            0x01, 0x14, // I64(10), zigzag
            0x04, 0x02, 0x61, 0x62, // Utf8("ab")
            0x01, 0x02, // AND, arity 2
            0x15, 0x00, 0x00, // GE path#0 const#0
            0x17, 0x01, 0x01, // BEGINS_WITH path#1 const#1
        ];
        assert_eq!(program.as_bytes(), expected);
        assert_eq!(program.decode(), predicate);
    }

    #[test]
    fn golden_pool_dedup_shares_ids() {
        // The same path and constant referenced twice intern once —
        // first-reference order, one entry each (ADR-0079 D2.1/D2.2).
        let leaf = Predicate::Cmp { op: CmpOp::Eq, path: p("$.a"), constant: Constant::I64(1) };
        let program = encode(&Predicate::Or(vec![leaf.clone(), leaf])).expect("encodes");
        let expected = [
            0x01, 0x00, // version, flags
            0x01, 0x06, 0x01, 0x00, 0x01, 0x02, 0x01, 0x61, // one path
            0x01, 0x01, 0x02, // one constant: I64(1)
            0x02, 0x02, // OR, arity 2
            0x10, 0x00, 0x00, // EQ path#0 const#0
            0x10, 0x00, 0x00, // EQ path#0 const#0 (re-reference)
        ];
        assert_eq!(program.as_bytes(), expected);
    }

    // -- Canonical constants ------------------------------------------

    #[test]
    fn minus_zero_normalizes_to_plus_zero() {
        let predicate =
            Predicate::Cmp { op: CmpOp::Eq, path: p("$.a"), constant: Constant::F64(-0.0) };
        let program = encode(&predicate).expect("encodes");
        let Predicate::Cmp { constant: Constant::F64(decoded), .. } = program.decode() else {
            panic!("shape preserved");
        };
        assert_eq!(decoded.to_bits(), 0, "-0.0 must decode as canonical +0.0");
        // Round-trip equality still holds: -0.0 == +0.0.
        assert_eq!(program.decode(), predicate);
    }

    #[test]
    fn round_trip_covers_every_leaf_shape() {
        let predicate = Predicate::And(vec![
            Predicate::Not(Box::new(exists("$.gone"))),
            Predicate::Between { path: p("$.n"), lo: Constant::I64(3), hi: Constant::F64(9.5) },
            Predicate::In {
                path: p("$.tag"),
                members: vec![Constant::Utf8("a".into()), Constant::Utf8("b".into())],
            },
            Predicate::Cmp { op: CmpOp::Ne, path: p("$.b"), constant: Constant::Bool(true) },
        ]);
        let program = encode(&predicate).expect("encodes");
        let back = PredicateProgram::from_bytes(program.as_bytes()).expect("validates");
        assert_eq!(back.decode(), predicate);
        assert_eq!(encode(&back.decode()).expect("re-encodes").as_bytes(), program.as_bytes());
    }

    // -- Validator rejection matrix (crafted bytes the encoder cannot
    // -- produce) ------------------------------------------------------

    #[test]
    fn rejects_header_damage() {
        let good = encode(&exists("$.a")).expect("encodes").as_bytes().to_vec();
        let mut bad_version = good.clone();
        bad_version[0] = 2;
        assert_eq!(kind_of(&bad_version), PredicateErrorKind::BadVersion);
        let mut bad_flags = good.clone();
        bad_flags[1] = 1;
        assert_eq!(kind_of(&bad_flags), PredicateErrorKind::BadFlags);
        assert_eq!(kind_of(&[]), PredicateErrorKind::Truncated);
        assert_eq!(kind_of(&vec![0u8; PROGRAM_BYTES_CEILING]), PredicateErrorKind::ProgramTooLong);
    }

    #[test]
    fn rejects_every_proper_prefix() {
        // Totality at the trust boundary: no truncation point panics or
        // validates (the expression section is last, so nothing shorter
        // than the whole program can be complete).
        let good = encode(&Predicate::And(vec![
            Predicate::Cmp { op: CmpOp::Ge, path: p("$.price"), constant: Constant::I64(10) },
            Predicate::BeginsWith { path: p("$.name"), prefix: "ab".to_owned() },
        ]))
        .expect("encodes");
        let bytes = good.as_bytes();
        for cut in 0..bytes.len() {
            assert!(PredicateProgram::from_bytes(&bytes[..cut]).is_err(), "prefix {cut}");
        }
    }

    #[test]
    fn rejects_trailing_bytes() {
        let mut bytes = encode(&exists("$.a")).expect("encodes").as_bytes().to_vec();
        bytes.push(OP_EXISTS);
        assert_eq!(kind_of(&bytes), PredicateErrorKind::TrailingBytes);
    }

    #[test]
    fn rejects_unknown_opcodes() {
        let pa = p("$.a");
        for opcode in [0x00u8, 0x04, 0x0F, 0x1A, 0x7F, 0xFF] {
            let bytes = raw(&[pa.as_bytes()], &[], &[opcode, 0x00]);
            assert_eq!(kind_of(&bytes), PredicateErrorKind::BadOpcode, "opcode {opcode:#x}");
        }
    }

    #[test]
    fn rejects_pool_reference_violations() {
        let pa = p("$.a");
        let pb = p("$.b");
        // Out of range.
        let bytes = raw(&[pa.as_bytes()], &[], &[OP_EXISTS, 0x01]);
        assert_eq!(kind_of(&bytes), PredicateErrorKind::BadPoolRef);
        // First reference must be id 0 (first-reference order).
        let bytes = raw(
            &[pa.as_bytes(), pb.as_bytes()],
            &[],
            &[OP_AND, 0x02, OP_EXISTS, 0x01, OP_EXISTS, 0x00],
        );
        assert_eq!(kind_of(&bytes), PredicateErrorKind::NotCanonical);
        // Unreferenced constant.
        let bytes = raw(&[pa.as_bytes()], &[c_i64(1)], &[OP_EXISTS, 0x00]);
        assert_eq!(kind_of(&bytes), PredicateErrorKind::NotCanonical);
        // Duplicate pool entries.
        let bytes = raw(
            &[pa.as_bytes(), pa.as_bytes()],
            &[],
            &[OP_AND, 0x02, OP_EXISTS, 0x00, OP_EXISTS, 0x01],
        );
        assert_eq!(kind_of(&bytes), PredicateErrorKind::NotCanonical);
        let bytes = raw(
            &[pa.as_bytes()],
            &[c_i64(1), c_i64(1)],
            &[OP_AND, 0x02, OP_EQ, 0x00, 0x00, OP_EQ, 0x00, 0x01],
        );
        assert_eq!(kind_of(&bytes), PredicateErrorKind::NotCanonical);
    }

    #[test]
    fn rejects_non_canonical_constants() {
        let pa = p("$.a");
        let expr: &[u8] = &[OP_EQ, 0x00, 0x00];
        for (case, constant) in [
            ("bool byte 2", vec![0x03, 0x02]),
            ("NaN", c_f64_bits(f64::NAN.to_bits())),
            ("-0.0 pattern", c_f64_bits((-0.0f64).to_bits())),
            ("+inf", c_f64_bits(f64::INFINITY.to_bits())),
            ("-inf", c_f64_bits(f64::NEG_INFINITY.to_bits())),
            ("invalid utf8", vec![0x04, 0x01, 0xFF]),
            ("unknown tag", vec![0x05, 0x00]),
        ] {
            let bytes = raw(&[pa.as_bytes()], &[constant], expr);
            assert_eq!(kind_of(&bytes), PredicateErrorKind::BadConstant, "{case}");
        }
    }

    #[test]
    fn rejects_type_family_violations() {
        let pa = p("$.a");
        // BETWEEN bounds across families.
        let bytes = raw(&[pa.as_bytes()], &[c_i64(1), c_utf8("a")], &[OP_BETWEEN, 0, 0, 1]);
        assert_eq!(kind_of(&bytes), PredicateErrorKind::BadTypeFamily);
        // BEGINS_WITH with a non-utf8 operand.
        let bytes = raw(&[pa.as_bytes()], &[c_i64(1)], &[OP_BEGINS_WITH, 0, 0]);
        assert_eq!(kind_of(&bytes), PredicateErrorKind::BadTypeFamily);
        // IN with mixed-family members.
        let bytes = raw(&[pa.as_bytes()], &[c_i64(1), c_utf8("a")], &[OP_IN, 0, 2, 0, 1]);
        assert_eq!(kind_of(&bytes), PredicateErrorKind::BadTypeFamily);
    }

    #[test]
    fn rejects_count_violations() {
        let pa = p("$.a");
        for (case, expr) in [
            ("IN of zero members", vec![OP_IN, 0x00, 0x00]),
            ("IN past the member cap", vec![OP_IN, 0x00, IN_MEMBERS_MAX as u8 + 1]),
            ("arity 1", vec![OP_AND, 0x01, OP_EXISTS, 0x00]),
            ("arity 65", vec![OP_OR, BOOL_ARITY_MAX as u8 + 1]),
        ] {
            let bytes = raw(&[pa.as_bytes()], &[], &expr);
            assert_eq!(kind_of(&bytes), PredicateErrorKind::BadCount, "{case}");
        }
    }

    #[test]
    fn depth_boundary_is_exact() {
        let pa = p("$.a");
        // 31 NOT frames put the leaf at depth 32 — the maximum.
        let mut expr = vec![OP_NOT; NESTING_DEPTH_MAX - 1];
        expr.extend_from_slice(&[OP_EXISTS, 0x00]);
        assert!(PredicateProgram::from_bytes(&raw(&[pa.as_bytes()], &[], &expr)).is_ok());
        // One more NOT pushes the leaf to depth 33.
        let mut expr = vec![OP_NOT; NESTING_DEPTH_MAX];
        expr.extend_from_slice(&[OP_EXISTS, 0x00]);
        assert_eq!(kind_of(&raw(&[pa.as_bytes()], &[], &expr)), PredicateErrorKind::TooDeep);
    }

    #[test]
    fn rejects_too_many_ops() {
        // AND(64) of AND(4 × EXISTS) = 1 + 64 + 256 = 321 ops > 256,
        // at depth 3 — the op bound fires, not the depth bound.
        let pa = p("$.a");
        let mut expr = vec![OP_AND, BOOL_ARITY_MAX as u8];
        for _ in 0..BOOL_ARITY_MAX {
            expr.extend_from_slice(&[OP_AND, 0x04]);
            for _ in 0..4 {
                expr.extend_from_slice(&[OP_EXISTS, 0x00]);
            }
        }
        assert_eq!(kind_of(&raw(&[pa.as_bytes()], &[], &expr)), PredicateErrorKind::TooManyOps);
    }

    #[test]
    fn rejects_non_minimal_varints() {
        // Non-minimal path count [0x80, 0x00]: one value, one encoding.
        let bytes = [PROGRAM_VERSION, 0x00, 0x80, 0x00];
        assert_eq!(kind_of(&bytes), PredicateErrorKind::BadVarint);
    }

    #[test]
    fn rejects_bad_embedded_paths() {
        // Garbage path bytes.
        let bytes = raw(&[&[0xFF, 0xFF]], &[], &[OP_EXISTS, 0x00]);
        assert_eq!(kind_of(&bytes), PredicateErrorKind::BadPath);
        // A legacy-mode program: valid to inf-doc, rejected here (D1).
        let legacy = path::compile(b".a").expect("legacy fixture compiles");
        assert!(legacy.is_legacy(), "fixture must be legacy-mode");
        let bytes = raw(&[legacy.as_bytes()], &[], &[OP_EXISTS, 0x00]);
        assert_eq!(kind_of(&bytes), PredicateErrorKind::BadPath);
    }

    /// Pool counts and references are client varints: the cap, one past
    /// it, 2^32 and `u64::MAX` each refuse typed — none narrows first.
    #[test]
    fn pool_counts_and_references_refuse_past_their_bounds() {
        let program = |paths: u64, constants: u64| {
            let mut bytes = vec![PROGRAM_VERSION, 0];
            varint::encode_u64(paths, &mut bytes);
            if paths == 0 {
                varint::encode_u64(constants, &mut bytes);
            }
            bytes
        };
        for count in [PATHS_MAX as u64 + 1, 1 << 32, u64::MAX] {
            assert_eq!(kind_of(&program(count, 0)), PredicateErrorKind::BadCount, "{count}");
        }
        for count in [CONSTANTS_MAX as u64 + 1, 1 << 32, u64::MAX] {
            assert_eq!(kind_of(&program(0, count)), PredicateErrorKind::BadCount, "{count}");
        }
        // At the cap the count is admitted; the missing entries are what refuses.
        assert_eq!(kind_of(&program(PATHS_MAX as u64, 0)), PredicateErrorKind::BadVarint);

        let pa = p("$.a");
        for id in [1u64, 1 << 32, u64::MAX] {
            let mut expr = vec![OP_EXISTS];
            varint::encode_u64(id, &mut expr);
            let bytes = raw(&[pa.as_bytes()], &[], &expr);
            assert_eq!(kind_of(&bytes), PredicateErrorKind::BadPoolRef, "{id}");
        }
    }

    #[test]
    fn length_prefixed_regions_refuse_overrun_without_narrowing() {
        for length in [2u64, 1 << 32, u64::MAX] {
            let mut region = Vec::new();
            varint::encode_u64(length, &mut region);
            region.push(b'x');
            assert_eq!(trusted_region(&region, &mut 0), None, "length {length}");

            let mut paths = vec![PROGRAM_VERSION, 0, 1];
            paths.extend_from_slice(&region);
            assert_eq!(kind_of(&paths), PredicateErrorKind::Truncated);

            let mut constants = vec![PROGRAM_VERSION, 0, 0, 1, CONST_UTF8];
            constants.extend_from_slice(&region);
            assert_eq!(kind_of(&constants), PredicateErrorKind::Truncated);
        }
        let mut exact = vec![1, b'x'];
        assert_eq!(trusted_region(&exact, &mut 0), Some(b"x".as_slice()));
        exact.pop();
        assert_eq!(trusted_region(&exact, &mut 0), None);
    }

    #[test]
    fn full_path_and_constant_pools_validate_and_decode() {
        let paths = Predicate::And((0..PATHS_MAX).map(|i| exists(&format!("$.p{i}"))).collect());
        let values: Vec<_> = (0..CONSTANTS_MAX).map(|i| Constant::I64(i as i64)).collect();
        let constants = Predicate::And(
            values
                .chunks(IN_MEMBERS_MAX)
                .map(|members| Predicate::In { path: p("$.v"), members: members.to_vec() })
                .collect(),
        );
        for (predicate, path_count, constant_count) in
            [(paths, PATHS_MAX, 0), (constants, 1, CONSTANTS_MAX)]
        {
            let encoded = encode(&predicate).expect("exact cap encodes");
            let program =
                PredicateProgram::from_bytes(encoded.as_bytes()).expect("exact cap validates");
            let mut at = 2;
            assert_eq!(program.paths().len(), path_count);
            skip_paths(program.as_bytes(), &mut at);
            assert_eq!(decode_constants(program.as_bytes(), &mut at).len(), constant_count);
            assert_eq!(program.decode(), predicate);
        }
    }

    /// A refusal names the offending byte: the opcode, or the constant's
    /// tag — not the byte after it.
    #[test]
    fn bad_opcode_and_bad_tag_point_at_their_byte() {
        let pa = p("$.a");
        let bytes = raw(&[pa.as_bytes()], &[], &[0x7F, 0x00]);
        let e = PredicateProgram::from_bytes(&bytes).expect_err("rejects");
        assert_eq!((e.kind, e.offset), (PredicateErrorKind::BadOpcode, bytes.len() - 2));

        let bytes = raw(&[], &[vec![0x05]], &[]);
        let e = PredicateProgram::from_bytes(&bytes).expect_err("rejects");
        assert_eq!((e.kind, e.offset), (PredicateErrorKind::BadConstant, bytes.len() - 1));
    }

    #[test]
    fn zigzag_round_trips_at_the_integer_edges() {
        for (v, word) in
            [(0i64, 0u64), (-1, 1), (1, 2), (i64::MAX, u64::MAX - 1), (i64::MIN, u64::MAX)]
        {
            assert_eq!(varint::zigzag(v), word, "{v}");
            assert_eq!(varint::unzigzag(word), v, "{word}");
        }
    }

    /// The encoder's arity and member counts at their caps survive the
    /// trusted decode (the `u8` fields are exact, not truncated).
    #[test]
    fn arity_and_member_caps_round_trip() {
        let wide = Predicate::And(vec![exists("$.a"); BOOL_ARITY_MAX]);
        assert_eq!(encode(&wide).expect("at the cap").decode(), wide);
        let members: Vec<Constant> = (0..IN_MEMBERS_MAX as i64).map(Constant::I64).collect();
        let full = Predicate::In { path: p("$.a"), members };
        assert_eq!(encode(&full).expect("at the cap").decode(), full);
    }

    // -- Encoder rejections (compiler-side bounds) ---------------------

    #[test]
    fn encoder_rejects_out_of_bounds_trees() {
        let e = exists("$.a");
        assert_eq!(encode(&Predicate::And(vec![e.clone()])), Err(PredicateBuildError::BadArity));
        assert_eq!(
            encode(&Predicate::And(vec![e.clone(); BOOL_ARITY_MAX + 1])),
            Err(PredicateBuildError::BadArity)
        );
        assert_eq!(
            encode(&Predicate::In { path: p("$.a"), members: vec![] }),
            Err(PredicateBuildError::BadInCount)
        );
        assert_eq!(
            encode(&Predicate::In {
                path: p("$.a"),
                members: vec![Constant::I64(1); IN_MEMBERS_MAX + 1],
            }),
            Err(PredicateBuildError::BadInCount)
        );
        assert_eq!(
            encode(&Predicate::Cmp {
                op: CmpOp::Eq,
                path: p("$.a"),
                constant: Constant::F64(f64::NAN)
            }),
            Err(PredicateBuildError::NonFiniteF64)
        );
        assert_eq!(
            encode(&Predicate::Between {
                path: p("$.a"),
                lo: Constant::I64(1),
                hi: Constant::Utf8("z".into()),
            }),
            Err(PredicateBuildError::MixedBetweenFamilies)
        );
        assert_eq!(
            encode(&Predicate::In {
                path: p("$.a"),
                members: vec![Constant::I64(1), Constant::Bool(true)],
            }),
            Err(PredicateBuildError::MixedInFamilies)
        );
        let legacy = path::compile(b".a").expect("legacy fixture compiles");
        assert_eq!(
            encode(&Predicate::Exists { path: legacy }),
            Err(PredicateBuildError::LegacyPath)
        );
    }

    #[test]
    fn encoder_depth_boundary_matches_validator() {
        let mut tree = exists("$.a");
        for _ in 0..NESTING_DEPTH_MAX - 1 {
            tree = Predicate::Not(Box::new(tree));
        }
        assert!(encode(&tree).is_ok(), "leaf at depth 32 is the maximum");
        assert_eq!(encode(&Predicate::Not(Box::new(tree))), Err(PredicateBuildError::TooDeep));
    }

    #[test]
    fn encoder_rejects_pool_and_size_overflow() {
        // 65 distinct paths.
        let children: Vec<Predicate> =
            (0..BOOL_ARITY_MAX).map(|i| exists(&format!("$.k{i}"))).collect();
        let overflow = Predicate::And(vec![Predicate::And(children), exists("$.k64")]);
        assert_eq!(encode(&overflow), Err(PredicateBuildError::TooManyPaths));
        // 600 distinct constants across six full IN lists.
        let ins: Vec<Predicate> = (0..6)
            .map(|list| Predicate::In {
                path: p("$.a"),
                members: (0..IN_MEMBERS_MAX as i64)
                    .map(|i| Constant::I64(list * 1000 + i))
                    .collect(),
            })
            .collect();
        assert_eq!(encode(&Predicate::And(ins)), Err(PredicateBuildError::TooManyConstants));
        // 321 ops (the validator twin of `rejects_too_many_ops`).
        let inner = Predicate::And(vec![exists("$.a"); 4]);
        let wide = Predicate::And(vec![inner; BOOL_ARITY_MAX]);
        assert_eq!(encode(&wide), Err(PredicateBuildError::TooManyOps));
        // Past the byte ceiling on one giant IN of long strings.
        let big = Predicate::In {
            path: p("$.a"),
            members: (0..IN_MEMBERS_MAX).map(|i| Constant::Utf8(format!("{i:0>700}"))).collect(),
        };
        assert_eq!(encode(&big), Err(PredicateBuildError::ProgramTooLong));
    }

    // -- The pools against a linear reference --------------------------

    /// The encoding by its definition: a recursive prefix walk whose ids are
    /// found by scanning the entries so far. It shares the wire format and
    /// the caps with `encode`, not its walk or its pools.
    #[derive(Default)]
    struct Reference {
        paths: Vec<Vec<u8>>,
        constants: Vec<Vec<u8>>,
        expr: Vec<u8>,
        ops: usize,
    }

    impl Reference {
        fn encode(root: &Predicate) -> Result<Vec<u8>, PredicateBuildError> {
            let mut reference = Reference::default();
            reference.node(root, 1)?;
            let paths: Vec<&[u8]> = reference.paths.iter().map(Vec::as_slice).collect();
            let bytes = raw(&paths, &reference.constants, &reference.expr);
            if bytes.len() >= PROGRAM_BYTES_CEILING {
                return Err(PredicateBuildError::ProgramTooLong);
            }
            Ok(bytes)
        }

        fn node(&mut self, node: &Predicate, depth: usize) -> Result<(), PredicateBuildError> {
            if depth > NESTING_DEPTH_MAX {
                return Err(PredicateBuildError::TooDeep);
            }
            self.ops += 1;
            if self.ops > OPS_MAX {
                return Err(PredicateBuildError::TooManyOps);
            }
            match node {
                Predicate::And(children) => self.connective(OP_AND, children, depth),
                Predicate::Or(children) => self.connective(OP_OR, children, depth),
                Predicate::Not(inner) => {
                    self.expr.push(OP_NOT);
                    self.node(inner, depth + 1)
                }
                Predicate::Cmp { op, path, constant } => {
                    self.leaf(op.opcode(), path, None, std::slice::from_ref(constant))
                }
                Predicate::Between { path, lo, hi } => {
                    if lo.family() != hi.family() {
                        return Err(PredicateBuildError::MixedBetweenFamilies);
                    }
                    self.leaf(OP_BETWEEN, path, None, &[lo.clone(), hi.clone()])
                }
                Predicate::BeginsWith { path, prefix } => {
                    self.leaf(OP_BEGINS_WITH, path, None, &[Constant::Utf8(prefix.clone())])
                }
                Predicate::In { path, members } => {
                    if members.is_empty() || members.len() > IN_MEMBERS_MAX {
                        return Err(PredicateBuildError::BadInCount);
                    }
                    if members.windows(2).any(|pair| pair[0].family() != pair[1].family()) {
                        return Err(PredicateBuildError::MixedInFamilies);
                    }
                    self.leaf(OP_IN, path, Some(members.len() as u8), members)
                }
                Predicate::Exists { path } => self.leaf(OP_EXISTS, path, None, &[]),
            }
        }

        fn connective(
            &mut self,
            opcode: u8,
            children: &[Predicate],
            depth: usize,
        ) -> Result<(), PredicateBuildError> {
            if children.len() < 2 || children.len() > BOOL_ARITY_MAX {
                return Err(PredicateBuildError::BadArity);
            }
            self.expr.extend([opcode, children.len() as u8]);
            children.iter().try_for_each(|child| self.node(child, depth + 1))
        }

        fn leaf(
            &mut self,
            opcode: u8,
            path: &PathProgram,
            count: Option<u8>,
            constants: &[Constant],
        ) -> Result<(), PredicateBuildError> {
            if path.is_legacy() {
                return Err(PredicateBuildError::LegacyPath);
            }
            self.expr.push(opcode);
            let id = scanned_id(&mut self.paths, path.as_bytes().to_vec(), PATHS_MAX)
                .ok_or(PredicateBuildError::TooManyPaths)?;
            varint::encode_u64(id, &mut self.expr);
            self.expr.extend(count);
            for constant in constants {
                let id = scanned_id(&mut self.constants, constant_bytes(constant)?, CONSTANTS_MAX)
                    .ok_or(PredicateBuildError::TooManyConstants)?;
                varint::encode_u64(id, &mut self.expr);
            }
            Ok(())
        }
    }

    fn scanned_id(entries: &mut Vec<Vec<u8>>, bytes: Vec<u8>, cap: usize) -> Option<u64> {
        if let Some(id) = entries.iter().position(|entry| *entry == bytes) {
            return Some(id as u64);
        }
        if entries.len() == cap {
            return None;
        }
        entries.push(bytes);
        Some(entries.len() as u64 - 1)
    }

    fn encoded_bytes(predicate: &Predicate) -> Result<Vec<u8>, PredicateBuildError> {
        encode(predicate).map(|program| program.as_bytes().to_vec())
    }

    /// Each pool about its scan's bound and about its cap, its entries new in
    /// ascending, descending and scrambled order, then every entry again: a
    /// pool finds what it holds, and refuses only a new entry past its cap.
    #[test]
    fn a_pool_finds_its_entries_and_refuses_only_a_new_one_past_its_cap() {
        let counts = |cap: usize| {
            [POOL_SCAN_MAX, POOL_SCAN_MAX + 1, POOL_SCAN_MAX + 2, cap - 1, cap, cap + 1]
        };
        // Each step is prime to 521, itself past both caps: i ↦ i·step mod
        // 521 never repeats.
        for step in [1, 520, 191] {
            for count in counts(PATHS_MAX) {
                let leaves: Vec<Predicate> =
                    (1..=count).map(|i| exists(&format!("$.k{:03}", i * step % 521))).collect();
                let twice = and_of([leaves.clone(), leaves].concat());
                let bytes = encoded_bytes(&twice);
                assert_eq!(bytes, Reference::encode(&twice), "{count} paths, step {step}");
                let refused = bytes == Err(PredicateBuildError::TooManyPaths);
                assert_eq!(refused, count > PATHS_MAX, "{count} paths, step {step}: {bytes:?}");
            }
            for count in counts(CONSTANTS_MAX) {
                let constants: Vec<Constant> =
                    (1..=count).map(|i| Constant::I64((i * step % 521) as i64)).collect();
                let lists: Vec<Predicate> = constants
                    .chunks(IN_MEMBERS_MAX)
                    .map(|members| Predicate::In { path: p("$.a"), members: members.to_vec() })
                    .collect();
                let twice = and_of([lists.clone(), lists].concat());
                let bytes = encoded_bytes(&twice);
                assert_eq!(bytes, Reference::encode(&twice), "{count} constants, step {step}");
                let refused = bytes == Err(PredicateBuildError::TooManyConstants);
                assert_eq!(refused, count > CONSTANTS_MAX, "{count} constants, step {step}");
            }
        }
    }

    /// Constants drawn from `0..domain`: a small domain repeats them, a large
    /// one runs past the pool's cap.
    fn arb_pooled_numeric(domain: i64) -> impl Strategy<Value = Constant> {
        prop_oneof![
            6 => (0..domain).prop_map(move |n| Constant::I64(n - domain / 2)),
            2 => (0..domain).prop_map(|n| Constant::F64(n as f64 / 2.0)),
            1 => Just(Constant::F64(-0.0)),
        ]
    }

    /// Strings of `0..domain` zero-padded to `width`, so they differ in their
    /// last bytes; a wide one runs a program past its byte ceiling.
    fn arb_pooled_string(domain: i64, width: usize) -> impl Strategy<Value = String> {
        (0..domain).prop_map(move |n| format!("{n:0>width$}"))
    }

    fn arb_pooled_leaf(
        paths: usize,
        domain: i64,
        width: usize,
    ) -> impl Strategy<Value = Predicate> {
        let numeric = move || arb_pooled_numeric(domain);
        let string = move || arb_pooled_string(domain, width);
        let path = move || (0..paths).prop_map(|i| p(&format!("$.k{i}")));
        let list = 1..=IN_MEMBERS_MAX;
        prop_oneof![
            8 => (arb_cmp_op(), path(), numeric())
                .prop_map(|(op, path, constant)| Predicate::Cmp { op, path, constant }),
            4 => (arb_cmp_op(), path(), string()).prop_map(|(op, path, text)| Predicate::Cmp {
                op,
                path,
                constant: Constant::Utf8(text),
            }),
            1 => (path(), any::<bool>()).prop_map(|(path, value)| Predicate::Cmp {
                op: CmpOp::Eq,
                path,
                constant: Constant::Bool(value),
            }),
            2 => (path(), numeric(), numeric())
                .prop_map(|(path, lo, hi)| Predicate::Between { path, lo, hi }),
            2 => (path(), string())
                .prop_map(|(path, prefix)| Predicate::BeginsWith { path, prefix }),
            4 => path().prop_map(|path| Predicate::Exists { path }),
            1 => (path(), proptest::collection::vec(numeric(), list))
                .prop_map(|(path, members)| Predicate::In { path, members }),
        ]
    }

    /// One leaf `encode` refuses on its own, for a place among the others:
    /// the error returned must be the first in the walk's order.
    fn arb_refused_leaf() -> impl Strategy<Value = Predicate> {
        let members = |members| Predicate::In { path: p("$.k0"), members };
        prop_oneof![
            Just(Predicate::Exists { path: path::compile(b".a").expect("a legacy path") }),
            Just(Predicate::Cmp {
                op: CmpOp::Eq,
                path: p("$.new"),
                constant: Constant::F64(f64::INFINITY),
            }),
            Just(Predicate::Between {
                path: p("$.k0"),
                lo: Constant::I64(0),
                hi: Constant::Bool(true),
            }),
            Just(members(vec![])),
            Just(members(vec![Constant::I64(0); IN_MEMBERS_MAX + 1])),
            Just(members(vec![Constant::I64(0), Constant::Bool(true)])),
        ]
    }

    /// Trees of 1 to 300 leaves (`OPS_MAX` is 256), `fan` wide (past the
    /// arity cap at 65) and under `nots` more levels (past the depth cap).
    fn arb_pooled_predicate() -> impl Strategy<Value = Predicate> {
        let domains = (
            1..=PATHS_MAX + 16,
            prop_oneof![Just(8i64), Just(200), Just(4000)],
            prop_oneof![4 => Just(0usize), 4 => Just(4), 1 => Just(4000)],
        );
        let leaves = domains.prop_flat_map(|(paths, domain, width)| {
            proptest::collection::vec(arb_pooled_leaf(paths, domain, width), 1..=300)
        });
        let refused =
            proptest::option::weighted(0.2, (any::<proptest::sample::Index>(), arb_refused_leaf()));
        let nots = prop_oneof![4 => Just(0), 1 => 0..=NESTING_DEPTH_MAX];
        (leaves, refused, 2..=BOOL_ARITY_MAX + 1, nots).prop_map(|(leaves, refused, fan, nots)| {
            let mut level = leaves;
            if let Some((index, leaf)) = refused {
                level.insert(index.index(level.len() + 1), leaf);
            }
            let mut and = true;
            while level.len() > 1 {
                level = level
                    .chunks(fan)
                    .map(|children| match children {
                        [only] => only.clone(),
                        many if and => Predicate::And(many.to_vec()),
                        many => Predicate::Or(many.to_vec()),
                    })
                    .collect();
                and = !and;
            }
            let root = level.pop().expect("at least one leaf");
            (0..nots).fold(root, |inner, _| Predicate::Not(Box::new(inner)))
        })
    }

    proptest! {
        /// The pools' lookup is not observable: `encode` returns the linear
        /// reference's bytes, or its error, for any predicate, and carries
        /// the paths a validation of those bytes reads.
        #[test]
        fn encode_answers_as_the_linear_reference(predicate in arb_pooled_predicate()) {
            prop_assert_eq!(encoded_bytes(&predicate), Reference::encode(&predicate));
            if let Ok(program) = encode(&predicate) {
                prop_assert_eq!(PredicateProgram::from_bytes(program.as_bytes()), Ok(program));
            }
        }
    }

    // -- The validator's pools against a linear reference --------------

    /// The pools by their definition: each entry read, then compared with
    /// every one before it. Of the module it takes the caps, the tags and the
    /// error type; a path's own bytes are inf-doc's to judge. Answers where
    /// the pools end.
    fn linear_pools(bytes: &[u8]) -> Result<usize, PredicateError> {
        fn refuse<T>(kind: PredicateErrorKind, offset: usize) -> Result<T, PredicateError> {
            Err(PredicateError { offset, kind })
        }
        let varint_at = |at: usize| {
            varint::decode_u64(&bytes[at..])
                .map(|(value, used)| (value, at + used))
                .ok_or(PredicateError { offset: at, kind: PredicateErrorKind::BadVarint })
        };
        let region = |at: usize| {
            let (len, start) = varint_at(at)?;
            match (start as u64).checked_add(len) {
                Some(end) if end <= bytes.len() as u64 => Ok((start, end as usize)),
                _ => refuse(PredicateErrorKind::Truncated, start),
            }
        };
        let (count, mut at) = varint_at(2)?;
        if count > PATHS_MAX as u64 {
            return refuse(PredicateErrorKind::BadCount, at);
        }
        let mut paths: Vec<&[u8]> = Vec::new();
        for _ in 0..count {
            let (start, end) = region(at)?;
            let path = &bytes[start..end];
            if PathProgram::from_bytes(path).map_or(true, |path| path.is_legacy()) {
                return refuse(PredicateErrorKind::BadPath, start);
            }
            if paths.contains(&path) {
                return refuse(PredicateErrorKind::NotCanonical, start);
            }
            paths.push(path);
            at = end;
        }
        let (count, mut at) = varint_at(at)?;
        if count > CONSTANTS_MAX as u64 {
            return refuse(PredicateErrorKind::BadCount, at);
        }
        let mut constants: Vec<&[u8]> = Vec::new();
        for _ in 0..count {
            let (start, value) = (at, at + 1);
            at = match bytes.get(start) {
                None => return refuse(PredicateErrorKind::Truncated, start),
                Some(&CONST_I64) => varint_at(value)?.1,
                Some(&CONST_F64) => {
                    let Some(word) = bytes.get(value..value + 8) else {
                        return refuse(PredicateErrorKind::Truncated, value);
                    };
                    let number = f64::from_be_bytes(word.try_into().expect("eight bytes"));
                    if number.is_nan() || number.is_infinite() || number.to_bits() == 1 << 63 {
                        return refuse(PredicateErrorKind::BadConstant, value);
                    }
                    value + 8
                }
                Some(&CONST_BOOL) => match bytes.get(value) {
                    None => return refuse(PredicateErrorKind::Truncated, value),
                    Some(0 | 1) => value + 1,
                    Some(_) => return refuse(PredicateErrorKind::BadConstant, value),
                },
                Some(&CONST_UTF8) => {
                    let (text, end) = region(value)?;
                    if std::str::from_utf8(&bytes[text..end]).is_err() {
                        return refuse(PredicateErrorKind::BadConstant, text);
                    }
                    end
                }
                Some(_) => return refuse(PredicateErrorKind::BadConstant, start),
            };
            if constants.contains(&&bytes[start..at]) {
                return refuse(PredicateErrorKind::NotCanonical, start);
            }
            constants.push(&bytes[start..at]);
        }
        Ok(at)
    }

    /// What `validate` answers for a program's pools: its first error if the
    /// pools hold it, else where they end.
    fn validated_pools(bytes: &[u8]) -> Result<usize, PredicateError> {
        let mut at = 2;
        validate_paths(bytes, &mut at)?;
        validate_constants(bytes, &mut at)?;
        Ok(at)
    }

    /// The k-th of 521 distinct entries of a pool, in an order `step` picks:
    /// ascending bytes at 1, descending at 520, scrambled between.
    fn path_entry(k: usize, step: usize) -> Vec<u8> {
        p(&format!("$.k{:03}", (k + 1) * step % 521)).as_bytes().to_vec()
    }

    fn constant_entry(k: usize, step: usize) -> Vec<u8> {
        let n = (k + 1) * step % 521;
        // The families mixed, the strings alike but for their last bytes.
        match n % 3 {
            0 => c_i64(n as i64 - 260),
            1 => c_f64_bits((n as f64 / 2.0).to_bits()),
            _ => c_utf8(&format!("{n:0>24}")),
        }
    }

    /// Where entry `id` starts, for an error to name: after its length for a
    /// path, at its tag for a constant.
    fn entry_offset(entries: &[Vec<u8>], id: usize, prefixed: bool) -> usize {
        let mut head = vec![PROGRAM_VERSION, 0];
        if !prefixed {
            varint::encode_u64(0, &mut head);
        }
        varint::encode_u64(entries.len() as u64, &mut head);
        for (k, entry) in entries.iter().enumerate() {
            if prefixed {
                varint::encode_u64(entry.len() as u64, &mut head);
            }
            if k == id {
                break;
            }
            head.extend_from_slice(entry);
        }
        head.len()
    }

    /// Each pool about its scan's bound and at its cap, in three orders: no
    /// repeat passes; a repeat is refused at its own offset wherever it and
    /// its first stand; of two repeats, and of a repeat and an entry that
    /// does not read, the first in the pool's order is the error.
    #[test]
    fn a_pools_first_repeat_is_refused_at_its_offset_at_every_size() {
        let near = [2, REPEAT_SCAN_MAX - 1, REPEAT_SCAN_MAX, REPEAT_SCAN_MAX + 1];
        type Entry = fn(usize, usize) -> Vec<u8>;
        let pools: [(bool, usize, Entry); 2] =
            [(true, PATHS_MAX, path_entry), (false, CONSTANTS_MAX, constant_entry)];
        for (prefixed, cap, entry) in pools {
            let program = |entries: &[Vec<u8>]| {
                let slices: Vec<&[u8]> = entries.iter().map(Vec::as_slice).collect();
                if prefixed { raw(&slices, &[], &[]) } else { raw(&[], entries, &[]) }
            };
            for (count, step) in near
                .into_iter()
                .chain([cap - 1, cap])
                .flat_map(|count| [1, 520, 191].map(|step| (count, step)))
            {
                let distinct: Vec<Vec<u8>> = (0..count).map(|k| entry(k, step)).collect();
                let case = format!("{count} of {cap}, step {step}");
                let answer = |entries: &[Vec<u8>]| {
                    let bytes = program(entries);
                    let answer = validated_pools(&bytes);
                    assert_eq!(answer, linear_pools(&bytes), "{case}");
                    answer.map(|_| ())
                };
                let refused = |entries: &[Vec<u8>], id, kind| {
                    let offset = entry_offset(entries, id, prefixed);
                    assert_eq!(answer(entries), Err(PredicateError { offset, kind }), "{case}");
                };
                assert_eq!(answer(&distinct), Ok(()), "{case}: no repeat");
                let (last, middle) = (count - 1, count / 2);
                for (first, repeat) in [(0, 1), (0, last), (last - 1, last), (middle - 1, middle)] {
                    let mut entries = distinct.clone();
                    entries[repeat] = entries[first].clone();
                    refused(&entries, repeat, PredicateErrorKind::NotCanonical);
                    // A second repeat, of another entry, behind the first.
                    if repeat < last && first != last - 1 {
                        entries[last] = entries[last - 1].clone();
                        refused(&entries, repeat, PredicateErrorKind::NotCanonical);
                    }
                }
                if count > 3 {
                    // An entry that does not read, behind a repeat and before one.
                    let (unread, kind) = match prefixed {
                        true => (vec![0xFF, 0xFF], PredicateErrorKind::BadPath),
                        false => (vec![0x05], PredicateErrorKind::BadConstant),
                    };
                    let mut entries = distinct.clone();
                    entries[1] = entries[0].clone();
                    entries[last] = unread.clone();
                    refused(&entries, 1, PredicateErrorKind::NotCanonical);
                    let mut entries = distinct;
                    entries[last] = entries[0].clone();
                    entries[1] = unread;
                    refused(&entries, 1, kind);
                }
            }
        }
    }

    /// Pools of 0 to their cap in entries, few of them repeated by chance,
    /// then up to three entries overwritten by another's bytes or by bytes
    /// that do not read, up to three bytes changed, and a cut.
    fn arb_pool_bytes() -> impl Strategy<Value = Vec<u8>> {
        use proptest::collection::vec;
        use proptest::sample::Index;
        let scan = REPEAT_SCAN_MAX;
        let size = |cap: usize| prop_oneof![2 => 0..=scan, 2 => 0..=2 * scan, 1 => 0..=cap];
        let edits = || vec((any::<Index>(), proptest::option::of(any::<Index>())), 0..=3);
        let step = || prop_oneof![Just(1usize), Just(520), Just(191)];
        let pools = (size(PATHS_MAX), step(), edits(), size(CONSTANTS_MAX), step(), edits());
        let damage = vec((any::<Index>(), any::<u8>()), 0..=3);
        let cut = proptest::option::weighted(0.1, any::<Index>());
        (pools, damage, cut, vec(any::<u8>(), 0..8)).prop_map(
            |((paths, path_step, path_edits, constants, step, edits), damage, cut, expr)| {
                let edited = |mut entries: Vec<Vec<u8>>, edits: Vec<(Index, Option<Index>)>| {
                    let edits = if entries.is_empty() { Vec::new() } else { edits };
                    for (at, from) in edits {
                        let entry = match from {
                            Some(from) => entries[from.index(entries.len())].clone(),
                            None => vec![0x05],
                        };
                        let at = at.index(entries.len());
                        entries[at] = entry;
                    }
                    entries
                };
                let paths = (0..paths).map(|k| path_entry(k, path_step)).collect();
                let constants = (0..constants).map(|k| constant_entry(k, step)).collect();
                let paths: Vec<Vec<u8>> = edited(paths, path_edits);
                let paths: Vec<&[u8]> = paths.iter().map(Vec::as_slice).collect();
                let mut bytes = raw(&paths, &edited(constants, edits), &expr);
                for (at, byte) in damage {
                    let at = 2 + at.index(bytes.len() - 2);
                    bytes[at] = byte;
                }
                if let Some(cut) = cut {
                    bytes.truncate(2 + cut.index(bytes.len() - 1));
                }
                bytes
            },
        )
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(1024))]
        /// How a pool's repeats are found is not observable: the validator
        /// answers the linear reference's error, kind and offset, or its end.
        #[test]
        fn the_pools_answer_as_the_linear_reference(bytes in arb_pool_bytes()) {
            prop_assert_eq!(validated_pools(&bytes), linear_pools(&bytes));
        }
    }

    // -- Generative round-trip + mutation totality ---------------------

    fn arb_path() -> impl Strategy<Value = PathProgram> {
        prop_oneof![
            Just(p("$")),
            Just(p("$.a")),
            Just(p("$.a.b")),
            Just(p("$.items[0]")),
            Just(p("$.items[*].price")),
            Just(p("$..k")),
        ]
    }

    fn arb_string() -> impl Strategy<Value = String> {
        proptest::collection::vec(
            prop_oneof![Just('a'), Just('b'), Just('\0'), Just('é'), Just('9')],
            0..8,
        )
        .prop_map(|chars| chars.into_iter().collect())
    }

    fn arb_f64() -> impl Strategy<Value = f64> {
        prop_oneof![
            any::<f64>().prop_filter("finite constants only", |f| f.is_finite()),
            Just(0.0),
            Just(-0.0),
            Just(f64::MAX),
            Just(5e-324),
        ]
    }

    fn arb_numeric() -> impl Strategy<Value = Constant> {
        prop_oneof![any::<i64>().prop_map(Constant::I64), arb_f64().prop_map(Constant::F64)]
    }

    fn arb_constant() -> impl Strategy<Value = Constant> {
        prop_oneof![
            arb_numeric(),
            any::<bool>().prop_map(Constant::Bool),
            arb_string().prop_map(Constant::Utf8),
        ]
    }

    fn arb_cmp_op() -> impl Strategy<Value = CmpOp> {
        prop_oneof![
            Just(CmpOp::Eq),
            Just(CmpOp::Ne),
            Just(CmpOp::Lt),
            Just(CmpOp::Le),
            Just(CmpOp::Gt),
            Just(CmpOp::Ge),
        ]
    }

    /// Same-family BETWEEN bounds and IN members — the generator
    /// respects D2.4 so `encode` succeeds; the crafted-bytes tests own
    /// the violation side.
    fn arb_leaf() -> impl Strategy<Value = Predicate> {
        prop_oneof![
            (arb_cmp_op(), arb_path(), arb_constant())
                .prop_map(|(op, path, constant)| Predicate::Cmp { op, path, constant }),
            (arb_path(), arb_numeric(), arb_numeric())
                .prop_map(|(path, lo, hi)| Predicate::Between { path, lo, hi }),
            (arb_path(), arb_string(), arb_string()).prop_map(|(path, lo, hi)| {
                Predicate::Between { path, lo: Constant::Utf8(lo), hi: Constant::Utf8(hi) }
            }),
            (arb_path(), arb_string())
                .prop_map(|(path, prefix)| Predicate::BeginsWith { path, prefix }),
            (arb_path(), proptest::collection::vec(arb_numeric(), 1..=5))
                .prop_map(|(path, members)| Predicate::In { path, members }),
            (arb_path(), proptest::collection::vec(arb_string(), 1..=4)).prop_map(
                |(path, members)| Predicate::In {
                    path,
                    members: members.into_iter().map(Constant::Utf8).collect(),
                }
            ),
            arb_path().prop_map(|path| Predicate::Exists { path }),
        ]
    }

    fn arb_predicate() -> impl Strategy<Value = Predicate> {
        arb_leaf().prop_recursive(4, 24, 3, |inner| {
            prop_oneof![
                proptest::collection::vec(inner.clone(), 2..=3).prop_map(Predicate::And),
                proptest::collection::vec(inner.clone(), 2..=3).prop_map(Predicate::Or),
                inner.prop_map(|inner| Predicate::Not(Box::new(inner))),
            ]
        })
    }

    proptest! {
        /// The S07 AC: byte-exact serialization round-trip.
        #[test]
        fn round_trip_is_byte_exact(predicate in arb_predicate()) {
            let program = encode(&predicate).expect("generated predicates are within bounds");
            let back = PredicateProgram::from_bytes(program.as_bytes())
                .expect("encoder output validates");
            prop_assert_eq!(&back, &program, "the paths each carries are its bytes' own");
            let decoded = back.decode();
            prop_assert_eq!(&decoded, &predicate);
            let re = encode(&decoded).expect("decoded tree re-encodes");
            prop_assert_eq!(re.as_bytes(), program.as_bytes());
        }

        /// Totality at the trust boundary (the fuzz target's law, kept
        /// green in the debug lane too).
        #[test]
        fn arbitrary_bytes_never_panic(bytes in proptest::collection::vec(any::<u8>(), 0..256)) {
            let _ = PredicateProgram::from_bytes(&bytes);
        }

        /// One flipped byte either rejects typed or yields a program
        /// that is itself canonically stable — never a panic, never a
        /// second encoding of the same meaning.
        #[test]
        fn single_byte_mutations_stay_total_and_canonical(
            predicate in arb_predicate(),
            index in any::<proptest::sample::Index>(),
            byte in any::<u8>(),
        ) {
            let program = encode(&predicate).expect("in bounds");
            let mut bytes = program.as_bytes().to_vec();
            let flip = index.index(bytes.len());
            bytes[flip] = byte;
            if let Ok(mutated) = PredicateProgram::from_bytes(&bytes) {
                let re = encode(&mutated.decode()).expect("accepted bytes re-encode");
                prop_assert_eq!(re.as_bytes(), &bytes[..]);
            }
        }
    }
}
