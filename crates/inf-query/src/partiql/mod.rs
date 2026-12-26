//! The PartiQL subset compiler (M4.5-S09, ADR-0238): statement text →
//! one access program, or a documented rejection. Total by
//! construction — there is no cost model, no plan search, and the
//! output type has exactly one access-step field (ADR-0024 D2).
//!
//! The compat contract — accepted productions, semantics, and every
//! rejection's exact string — is `infinitydb/docs/partiql-subset.md`;
//! the S09 table-driven suite pins it. `QlError`'s `Display` output IS
//! that contract's library layer (the RESP prefix is pinned at
//! S10/S11).

mod cache;
mod compile;
mod lex;
mod parse;

pub use cache::{QL_STATEMENT_CACHE_DOMAIN, STATEMENT_CACHE_DEFAULT_ENTRIES, StatementCache};

use inf_store::{IndexSpec, IndexState, NsId};

use crate::access::{Access, AccessProgram};
use crate::predicate::PredicateVm;

/// Statement-size ceiling: DynamoDB's PartiQL statement cap, deliberate
/// register parity (ADR-0238 D6). Config-lowerable; raising it is a
/// successor ADR.
pub const STATEMENT_BYTES_CEILING: usize = 8192;

/// The compiler's catalog input (ADR-0238 D5): planning reads **catalog**
/// state only (ADR-0216 D13) — per-cell machine states never influence
/// compilation. `inf-server` implements this over the real namespace
/// catalog + `IndexRegistry` (S10/S11); tests implement it over
/// fixtures. Monomorphized — no data-plane dispatch.
pub trait CatalogView {
    /// Namespace name → id, or `None` (unknown names reject).
    fn resolve_ns(&self, name: &[u8]) -> Option<NsId>;
    /// Exact-name lookup on `ns` (the `FROM ns.index` form).
    fn index_by_name(&self, ns: NsId, name: &[u8]) -> Option<&IndexSpec>;
    /// Every declaration on `ns`, catalog order (path matching scans
    /// them; ≤ 64 per node — never a data-plane cost).
    fn indexes(&self, ns: NsId) -> impl Iterator<Item = &IndexSpec>;
    /// Monotone DDL epoch: changes iff a statement could now compile
    /// differently (index create/drop/state/rebuild + namespace DDL).
    /// The statement cache guards entries with it (ADR-0238 D5.3).
    fn catalog_epoch(&self) -> u64;
}

/// One compiled statement — the cache value (ADR-0238 D5): the frozen
/// serialized form, its decoded fields (executors read these), and the
/// residual's VM with its constants pre-decoded (the S08 cold path lives
/// here, not per execution).
#[derive(Clone, Debug)]
pub struct CompiledStatement {
    pub program: AccessProgram,
    pub access: Access,
    pub vm: Option<PredicateVm>,
}

impl CompiledStatement {
    /// Complete resident cache charge: this Rc-owned value, the encoded
    /// program, decoded access buffers and prepared VM pools (ADR-0146 D1).
    /// Active command references after eviction are a separate population.
    pub fn heap_bytes(&self) -> usize {
        let bytes = inf_foundation::rc_allocation_bytes(self)
            .saturating_add(self.program.heap_bytes_beside(&self.access))
            .saturating_add(self.access.heap_bytes());
        bytes.saturating_add(
            self.vm
                .as_ref()
                .map_or(0, |vm| vm.heap_bytes_except_program(self.access.residual.as_ref())),
        )
    }
}

/// Compile a statement under the default size cap.
///
/// # Errors
/// A [`QlError`] whose `Display` string is the subset spec's documented
/// rejection (L8).
pub fn compile<C: CatalogView>(text: &[u8], catalog: &C) -> Result<CompiledStatement, QlError> {
    compile_with_max_bytes(text, catalog, STATEMENT_BYTES_CEILING)
}

/// Compile with a configured cap (clamped to the ceiling — config
/// lowers, never raises; the ParseLimits rule).
///
/// # Errors
/// See [`compile`].
pub fn compile_with_max_bytes<C: CatalogView>(
    text: &[u8],
    catalog: &C,
    max_bytes: usize,
) -> Result<CompiledStatement, QlError> {
    statement_size_gate(text, max_bytes)?;
    if let Err(e) = core::str::from_utf8(text) {
        return Err(QlError { offset: e.valid_up_to(), kind: QlErrorKind::InvalidUtf8 });
    }
    let statement = parse::parse(text)?;
    compile::compile_statement(statement, catalog)
}

/// The size gate a statement meets first, in the compiler and in the
/// statement cache alike (ADR-0238 D5.2): a text longer than `max_bytes`, or
/// than the ceiling whatever `max_bytes` says, is `StatementTooLong`. Config
/// lowers the cap, never raises it.
///
/// # Errors
/// `StatementTooLong` at offset 0.
pub(crate) fn statement_size_gate(text: &[u8], max_bytes: usize) -> Result<(), QlError> {
    // Canary: the ceiling dropped, the caller's cap alone.
    let cap = if cfg!(inf_canary_ql_statement_cap_unceiled) {
        max_bytes
    } else {
        max_bytes.min(STATEMENT_BYTES_CEILING)
    };
    if text.len() > cap {
        return Err(QlError { offset: 0, kind: QlErrorKind::StatementTooLong });
    }
    Ok(())
}

/// A documented statement rejection: byte offset + typed kind. The
/// `Display` strings are the compat contract (subset spec §7) — golden-
/// tested verbatim; changing one is a compat break.
#[derive(Clone, Debug, PartialEq)]
pub struct QlError {
    pub offset: usize,
    pub kind: QlErrorKind,
}

impl QlError {
    /// The refusal of an index in `state`, which serves no statement: the
    /// compile's on its own cell, and the coordinator's where a leg's cell
    /// has yet to serve it.
    #[must_use]
    pub fn index_not_ready(name: &[u8], state: IndexState) -> QlError {
        let name = String::from_utf8_lossy(name).into_owned();
        QlError { offset: 0, kind: QlErrorKind::IndexNotReady { name, state: state.name() } }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub enum QlErrorKind {
    StatementTooLong,
    InvalidUtf8,
    UnexpectedChar,
    UnterminatedString,
    BadNumber,
    IntegerOutOfRange,
    NonFiniteNumber,
    /// `expected {what}` — the `{what}` spellings are enumerated in the
    /// spec (§7) and are contract text like everything else.
    Expected(&'static str),
    TrailingInput,
    TooDeep,
    DescendUnsupported,
    SliceUnionUnsupported,
    /// A path that lexes but fails the M3 path compiler.
    BadPath,
    InCount,
    LimitRange,
    UnknownFunction,
    BeginsWithArgs,
    ExistsArgs,
    UnknownPseudoPath,
    ColumnProjection,
    OrderByUnsupported,
    GroupByUnsupported,
    HavingUnsupported,
    JoinUnsupported,
    OffsetUnsupported,
    DmlUnsupported,
    IsNullUnsupported,
    LikeUnsupported,
    NullComparison,
    MixedInFamilies,
    MixedBetweenFamilies,
    UnknownNamespace(String),
    UnknownIndex(String),
    IndexNotReady {
        name: String,
        state: &'static str,
    },
    AmbiguousKeyCondition {
        first: String,
        second: String,
    },
    NoAccessPath,
    MultiValueRange(String),
    KeyTypeMismatch {
        name: String,
        key_type: &'static str,
    },
    UnconstrainedIndex(String),
    PkOp,
    PkPosition,
    PkType,
    PkDuplicate,
    PkWithScan,
    PkKeyLength,
    CountWithLimit,
    TooManyOps,
    TooManyPaths,
    TooManyConstants,
    ProgramTooLong,
}

/// What a rejection is about, the class `INF.QL`'s refusals are counted by:
/// the statement's own text, a missing access path, or the catalog it
/// resolves against. The kind decides it, never the line's text.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum QlErrorClass {
    /// Size, encoding, lexis, syntax, paths, functions, productions, the
    /// primary key's forms, paging and the program's bounds.
    Text,
    /// No key condition an index or the primary key serves: the index a
    /// client has not declared.
    NoAccessPath,
    /// The namespace or index the statement names, and how it binds.
    Resolution,
}

impl QlErrorKind {
    /// The kind's class: a `match` naming every kind, so a new kind does not
    /// build until it has one.
    pub fn class(&self) -> QlErrorClass {
        use QlErrorKind as K;
        match self {
            // The plant: the missing index counted as a resolution.
            K::NoAccessPath | K::UnconstrainedIndex(_)
                if cfg!(inf_canary_ql_no_access_path_as_resolution) =>
            {
                QlErrorClass::Resolution
            }
            K::NoAccessPath | K::UnconstrainedIndex(_) => QlErrorClass::NoAccessPath,
            K::UnknownNamespace(_)
            | K::UnknownIndex(_)
            | K::IndexNotReady { .. }
            | K::AmbiguousKeyCondition { .. }
            | K::MultiValueRange(_)
            | K::KeyTypeMismatch { .. } => QlErrorClass::Resolution,
            K::StatementTooLong
            | K::InvalidUtf8
            | K::UnexpectedChar
            | K::UnterminatedString
            | K::BadNumber
            | K::IntegerOutOfRange
            | K::NonFiniteNumber
            | K::Expected(_)
            | K::TrailingInput
            | K::TooDeep
            | K::DescendUnsupported
            | K::SliceUnionUnsupported
            | K::BadPath
            | K::InCount
            | K::LimitRange
            | K::UnknownFunction
            | K::BeginsWithArgs
            | K::ExistsArgs
            | K::UnknownPseudoPath
            | K::ColumnProjection
            | K::OrderByUnsupported
            | K::GroupByUnsupported
            | K::HavingUnsupported
            | K::JoinUnsupported
            | K::OffsetUnsupported
            | K::DmlUnsupported
            | K::IsNullUnsupported
            | K::LikeUnsupported
            | K::NullComparison
            | K::MixedInFamilies
            | K::MixedBetweenFamilies
            | K::PkOp
            | K::PkPosition
            | K::PkType
            | K::PkDuplicate
            | K::PkWithScan
            | K::PkKeyLength
            | K::CountWithLimit
            | K::TooManyOps
            | K::TooManyPaths
            | K::TooManyConstants
            | K::ProgramTooLong => QlErrorClass::Text,
        }
    }
}

impl core::fmt::Display for QlError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        use QlErrorKind as K;
        let o = self.offset;
        match &self.kind {
            K::StatementTooLong => write!(f, "statement exceeds the size limit"),
            K::InvalidUtf8 => write!(f, "statement is not valid UTF-8 at offset {o}"),
            K::UnexpectedChar => write!(f, "unexpected character at offset {o}"),
            K::UnterminatedString => write!(f, "unterminated string literal at offset {o}"),
            K::BadNumber => write!(f, "invalid number literal at offset {o}"),
            K::IntegerOutOfRange => write!(f, "integer literal out of i64 range at offset {o}"),
            K::NonFiniteNumber => write!(f, "number literal overflows f64 at offset {o}"),
            K::Expected(what) => write!(f, "expected {what} at offset {o}"),
            K::TrailingInput => write!(f, "unexpected input after statement end at offset {o}"),
            K::TooDeep => write!(f, "WHERE nesting exceeds depth 32 at offset {o}"),
            K::DescendUnsupported => write!(
                f,
                "recursive descent ('..') is not allowed in statement paths at offset {o}"
            ),
            K::SliceUnionUnsupported => {
                write!(f, "slices and unions are not allowed in statement paths at offset {o}")
            }
            K::BadPath => write!(f, "invalid document path at offset {o}"),
            K::InCount => write!(f, "IN list must hold 1 to 100 members at offset {o}"),
            K::LimitRange => write!(f, "LIMIT must be between 1 and 4294967295 at offset {o}"),
            K::UnknownFunction => {
                write!(f, "unknown function at offset {o} (supported: begins_with, exists)")
            }
            K::BeginsWithArgs => write!(f, "begins_with takes (path, 'prefix') at offset {o}"),
            K::ExistsArgs => write!(f, "exists takes (path) at offset {o}"),
            K::UnknownPseudoPath => {
                write!(f, "unknown pseudo-path at offset {o} ($key is the only pseudo-path)")
            }
            K::ColumnProjection => {
                write!(f, "unsupported projection: only * and COUNT(*) are in the subset")
            }
            K::OrderByUnsupported => {
                write!(f, "unsupported: ORDER BY (results follow index-key order)")
            }
            K::GroupByUnsupported => write!(f, "unsupported: GROUP BY"),
            K::HavingUnsupported => write!(f, "unsupported: HAVING"),
            K::JoinUnsupported => write!(f, "unsupported: JOIN (statements read one namespace)"),
            K::OffsetUnsupported => write!(f, "unsupported: OFFSET (pages resume from cursors)"),
            K::DmlUnsupported => write!(
                f,
                "unsupported: INSERT/UPDATE/DELETE (mutations use the native command set)"
            ),
            K::IsNullUnsupported => write!(
                f,
                "unsupported: IS NULL / IS MISSING (null is never indexed; exists(path) tests \
                 presence)"
            ),
            K::LikeUnsupported => write!(
                f,
                "unsupported: LIKE (begins_with(path, 'prefix') is the indexed prefix test)"
            ),
            K::NullComparison => write!(
                f,
                "unsupported: comparison to NULL (null is never indexed; exists(path) tests \
                 presence)"
            ),
            K::MixedInFamilies => write!(f, "IN members must share one type family"),
            K::MixedBetweenFamilies => write!(f, "BETWEEN bounds must share one type family"),
            K::UnknownNamespace(ns) => write!(f, "unknown namespace '{ns}'"),
            K::UnknownIndex(name) => write!(f, "unknown index '{name}'"),
            K::IndexNotReady { name, state } => {
                write!(f, "index '{name}' is {state}; only ready indexes serve queries")
            }
            K::AmbiguousKeyCondition { first, second } => write!(
                f,
                "the WHERE clause matches more than one ready index ('{first}', '{second}'); \
                 name one: FROM ns.\"index\""
            ),
            K::NoAccessPath => write!(
                f,
                "no key condition names the primary key or a ready index; declare one (INF.IDX \
                 CREATE) or scan with explicit consent (FROM ns.SCAN)"
            ),
            K::MultiValueRange(name) => write!(
                f,
                "index '{name}' is over a multi-valued path; only equality is servable (ranges \
                 would page duplicates)"
            ),
            K::KeyTypeMismatch { name, key_type } => write!(
                f,
                "key condition value does not match index '{name}' declared type {key_type}"
            ),
            K::UnconstrainedIndex(name) => write!(
                f,
                "no key condition constrains index '{name}'; walking a whole index needs FROM \
                 ns.SCAN consent"
            ),
            K::PkOp => write!(
                f,
                "the primary key supports equality only ($key = 'k'); ranges need a declared \
                 index"
            ),
            K::PkPosition => {
                write!(f, "$key is only valid as a top-level AND conjunct '$key = <string>'")
            }
            K::PkType => write!(f, "$key compares to a string literal"),
            K::PkDuplicate => write!(f, "more than one $key condition"),
            K::PkWithScan => {
                write!(f, "$key does not combine with FROM ns.SCAN (point lookups use FROM ns)")
            }
            K::PkKeyLength => write!(f, "primary key literals must be 1 to 255 bytes"),
            K::CountWithLimit => write!(
                f,
                "LIMIT does not apply to COUNT(*) (each page is bounded by the page budget and \
                 returns a partial count)"
            ),
            K::TooManyOps => write!(f, "the WHERE clause exceeds 256 operations"),
            K::TooManyPaths => write!(f, "the WHERE clause exceeds 64 distinct paths"),
            K::TooManyConstants => write!(f, "the WHERE clause exceeds 512 constants"),
            K::ProgramTooLong => {
                write!(f, "the compiled statement exceeds the program size ceiling")
            }
        }
    }
}

impl core::error::Error for QlError {}
