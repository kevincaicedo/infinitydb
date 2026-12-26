//! JSONPath subset → path programs → deterministic evaluation
//! (M3-S08/S09; ADR-0217; grammar: `infinitydb/docs/jsonpath-subset.md`).
//!
//! `compile` parses text and encodes bytecode v1; `PathProgram` carries
//! the exact bytes `DocDelta` records store; `compile_filtered` also reads
//! filter expressions into a `FilterPath`, an in-memory form no record
//! holds, judged behind the `NodeFilter` seam (ADR-0246); `eval` walks a document's
//! views and keeps each match's value, and a mutation's walk its **location
//! path** (entry-ordinal steps) too — the form-agnostic identity that gives document-order
//! sorting, dedup, and §3.4 R5 overlap detection on both physical forms.

pub mod ast;
mod cache;
mod eval;
pub mod filter;
mod parse;
mod program;

pub use ast::{Member, PathAst, Segment, SliceSpec};
pub use cache::{DOC_PATH_CACHE_DOMAIN, PROGRAM_CACHE_DEFAULT_ENTRIES, ProgramCache};
pub use filter::print_filtered;
// The located walk is `apply`'s; its step stream is the determinism oracle's
// input, so tests and the fuzz crate compare it too (ADR-0217 D5).
pub(crate) use eval::eval_located_filtered;
#[cfg(any(test, fuzzing, feature = "test-support"))]
pub use eval::{CanonicalMatches, Located, Matches, eval_located};
pub use eval::{
    EntryMeter, EvalError, EvalLimits, Evaluation, FilterIndex, FilterStop, FilterVerdict,
    FilteredError, NodeFilter, VisitEnd, VisitOutcome, eval, eval_filtered, eval_visit,
};
#[cfg(not(any(test, fuzzing, feature = "test-support")))]
pub(crate) use eval::{Located, Matches, eval_located};
pub(crate) use eval::{SearchCharge, append_charge, blocks_of, compare_charge, table_charge};
pub use filter::{
    FilterAst, FilterCmp, FilterFold, FilterLiteral, FilterNode, FilterPathAst, FilterSegment,
};
pub(crate) use program::SimpleStep;
pub use program::{
    ClassedPath, CompiledPath, FilterPath, PathProgram, PathStep, PathSteps, SinglePath,
};

/// Hard ceiling on path text and program bytes (u16-shaped lengths in
/// the S10 cache and delta accounting; ADR-0217 D12). Config lowers via
/// [`compile_with_max_bytes`]; only a successor ADR raises it.
pub const PATH_BYTES_CEILING: usize = 0xFFFF;
/// Default text cap (`doc_max_path_bytes` — S11 wires the config key).
pub const PATH_BYTES_DEFAULT: usize = 4096;
/// Segment cap — aligned with the document depth cap (ADR-0036 D6): a
/// deeper path cannot match anything a valid document holds.
pub const SEGMENTS_MAX: usize = 128;
/// Union member cap (ADR-0217 D2).
pub const UNION_MEMBERS_MAX: usize = 16;
pub(crate) const PROGRAM_BYTES_CEILING: usize = PATH_BYTES_CEILING;

/// Typed path error with the byte offset of the offending input (text
/// offsets from `compile`; program-byte offsets from
/// `PathProgram::from_bytes`). RESP phrasing is pinned at S11 against
/// the oracle; the library lines below are the stable substrate.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct PathError {
    pub offset: usize,
    pub kind: PathErrorKind,
}

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum PathErrorKind {
    /// `[?(` where the caller takes no filter: an index path, a statement
    /// path, `compile` and `parse_ast` (ADR-0246 D1).
    FilterNotAllowed,
    /// A filter past `limits::PATH_FILTERS_MAX`.
    FilterTooMany,
    /// A filter nesting past `limits::FILTER_NESTING_MAX`, every level counted.
    FilterTooDeep,
    /// An `@` path with `..`, a slice, a union or a filter.
    FilterPathShape,
    /// `null`, a `$` path, path against path, literal against literal, `=~`
    /// or a function (ADR-0079 D8).
    FilterOperand,
    UnexpectedChar,
    Unterminated,
    BadEscape,
    BadNumber,
    BadSlice,
    BadUnionMember,
    TrailingDescend,
    PathTooLong,
    PathTooDeep,
    InvalidUtf8,
    // Program-byte validation (`PathProgram::from_bytes`).
    Truncated,
    BadVersion,
    BadFlags,
    BadOpcode,
    MissingRoot,
}

impl core::fmt::Display for PathError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self.kind {
            PathErrorKind::FilterNotAllowed => {
                write!(f, "filter expression not allowed in this path at offset {}", self.offset)
            }
            PathErrorKind::FilterTooMany => write!(f, "path has too many filter expressions"),
            PathErrorKind::FilterTooDeep => {
                write!(f, "filter expression nests too deeply at offset {}", self.offset)
            }
            PathErrorKind::FilterPathShape => {
                write!(f, "filter path takes only names, indexes and * at offset {}", self.offset)
            }
            PathErrorKind::FilterOperand => {
                write!(f, "unsupported filter operand at offset {}", self.offset)
            }
            PathErrorKind::UnexpectedChar => {
                write!(f, "unexpected character in path at offset {}", self.offset)
            }
            PathErrorKind::Unterminated => {
                write!(f, "unterminated bracket or string in path at offset {}", self.offset)
            }
            PathErrorKind::BadEscape => {
                write!(f, "invalid escape in path at offset {}", self.offset)
            }
            PathErrorKind::BadNumber => {
                write!(f, "invalid number in path at offset {}", self.offset)
            }
            PathErrorKind::BadSlice => write!(f, "slice step cannot be zero"),
            PathErrorKind::BadUnionMember => {
                write!(f, "invalid union member in path at offset {}", self.offset)
            }
            PathErrorKind::TrailingDescend => write!(f, "recursive descent needs a selector"),
            PathErrorKind::PathTooLong => write!(f, "path is too long"),
            PathErrorKind::PathTooDeep => write!(f, "path has too many segments"),
            PathErrorKind::InvalidUtf8 => {
                write!(f, "invalid UTF-8 in path at offset {}", self.offset)
            }
            PathErrorKind::Truncated => write!(f, "truncated path program"),
            PathErrorKind::BadVersion => write!(f, "unsupported path program version"),
            PathErrorKind::BadFlags => write!(f, "unsupported path program flags"),
            PathErrorKind::BadOpcode => write!(f, "invalid path program opcode"),
            PathErrorKind::MissingRoot => write!(f, "path program does not begin at root"),
        }
    }
}

impl core::error::Error for PathError {}

/// Compile path text (either mode, auto-detected) with the default cap.
pub fn compile(text: &[u8]) -> Result<PathProgram, PathError> {
    compile_with_max_bytes(text, PATH_BYTES_DEFAULT)
}

/// Compile with a configured text cap (clamped to the ceiling — config
/// lowers, never raises; the ParseLimits rule).
pub fn compile_with_max_bytes(text: &[u8], max_bytes: usize) -> Result<PathProgram, PathError> {
    admit(text, max_bytes)?;
    let ast = parse::parse(text)?;
    program::encode(&ast)
}

/// The one admission both compiles take: the text cap (clamped to the
/// ceiling) and UTF-8, before any parse.
fn admit(text: &[u8], max_bytes: usize) -> Result<(), PathError> {
    admit_length(text, max_bytes)?;
    if !inf_simd::utf8_is_valid(text) {
        let offset = core::str::from_utf8(text).map_err(|e| e.valid_up_to()).err().unwrap_or(0);
        return Err(PathError { offset, kind: PathErrorKind::InvalidUtf8 });
    }
    Ok(())
}

/// The text cap, clamped to the ceiling (config lowers, never raises): the
/// path cache reads it before its lookup, so a lower-capped namespace is
/// never served an over-cap cached program (ADR-0239 D1).
pub(crate) fn admit_length(text: &[u8], max_bytes: usize) -> Result<(), PathError> {
    if text.len() > max_bytes.min(PATH_BYTES_CEILING) {
        return Err(PathError { offset: 0, kind: PathErrorKind::PathTooLong });
    }
    Ok(())
}

/// Compile path text that may hold filters (ADR-0246 D1): the path cache's
/// entry, so every `JSON.*` path. A text with no filter is `Plain`, the
/// program `compile_with_max_bytes` makes; one with a filter is `Filtered`.
pub fn compile_filtered(text: &[u8], max_bytes: usize) -> Result<CompiledPath, PathError> {
    admit(text, max_bytes)?;
    // Plain segments until the first filter, then the filter form.
    let mut plain: Vec<Segment> = Vec::new();
    let mut filtered: Option<Vec<FilterSegment>> = None;
    let mut filters = 0usize;
    let legacy = parse::parse_pieces(text, true, |at, piece| {
        let segment = match piece {
            parse::Piece::Segment(segment) => match filtered.as_mut() {
                None => {
                    plain.push(segment);
                    return Ok(());
                }
                Some(_) => FilterSegment::Plain(segment),
            },
            parse::Piece::Filter { descend, filter } => {
                if filters == crate::limits::PATH_FILTERS_MAX {
                    return Err(PathError { offset: at, kind: PathErrorKind::FilterTooMany });
                }
                filters = filters.saturating_add(1);
                match descend {
                    true => FilterSegment::DescendFilter(filter),
                    false => FilterSegment::Filter(filter),
                }
            }
        };
        let segments =
            filtered.get_or_insert_with(|| plain.drain(..).map(FilterSegment::Plain).collect());
        segments.push(segment);
        Ok(())
    })?;
    match filtered {
        None => Ok(CompiledPath::Plain(program::encode(&PathAst { legacy, segments: plain })?)),
        Some(segments) => Ok(CompiledPath::Filtered(program::encode_filtered(FilterPathAst {
            legacy,
            segments,
        })?)),
    }
}

/// Parse without encoding (tests and the printer property).
pub fn parse_ast(text: &[u8]) -> Result<PathAst, PathError> {
    if text.len() > PATH_BYTES_CEILING {
        return Err(PathError { offset: 0, kind: PathErrorKind::PathTooLong });
    }
    if !inf_simd::utf8_is_valid(text) {
        let offset = core::str::from_utf8(text).map_err(|e| e.valid_up_to()).err().unwrap_or(0);
        return Err(PathError { offset, kind: PathErrorKind::InvalidUtf8 });
    }
    parse::parse(text)
}

/// Encode an AST the caller built — the round-trip property's second
/// leg, and the parent-path derivation (a prefix of an accepted program).
///
/// # Errors
/// `PathTooLong` when the encoding reaches the program ceiling (an AST
/// decoded from accepted bytes, or a prefix of one, never does).
pub fn encode_ast(ast: &PathAst) -> Result<PathProgram, PathError> {
    program::encode(ast)
}
