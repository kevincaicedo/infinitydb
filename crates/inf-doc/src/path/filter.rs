//! The filter production of the JSONPath subset, `[?(…)]` (ADR-0246 D2):
//! its AST, its iterative parser and its printer. A filter is a predicate
//! over a candidate `@`; this module only reads it, and the predicate VM
//! behind the `NodeFilter` seam judges it (ADR-0079 D1: one evaluator).
//!
//! The AST is a prefix-ordered node list, as the VM's bytecode is, so
//! neither its drop nor its printer recurses. The parser keeps an explicit
//! stack of open groups, at most [`FILTER_NESTING_MAX`] deep, and refuses a
//! tree deeper than that bound, every level counted, the leaf included.
//! Grammar authority: `infinitydb/docs/jsonpath-subset.md`.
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

use super::ast::{PathAst, Segment};
use super::parse::{parse_opt_int, parse_quoted, skip_ws, starts_shorthand, take_shorthand};
use super::{PathError, PathErrorKind, PathProgram, SEGMENTS_MAX};
use crate::limits::FILTER_NESTING_MAX;

/// A comparison of a filter.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum FilterCmp {
    Eq,
    Ne,
    Lt,
    Le,
    Gt,
    Ge,
}

impl FilterCmp {
    /// `literal ⊙ @path` read as `@path ⊙′ literal`.
    fn mirrored(self) -> FilterCmp {
        match self {
            FilterCmp::Eq => FilterCmp::Eq,
            FilterCmp::Ne => FilterCmp::Ne,
            FilterCmp::Lt => FilterCmp::Gt,
            FilterCmp::Le => FilterCmp::Ge,
            FilterCmp::Gt => FilterCmp::Lt,
            FilterCmp::Ge => FilterCmp::Le,
        }
    }

    fn text(self) -> &'static str {
        match self {
            FilterCmp::Eq => "==",
            FilterCmp::Ne => "!=",
            FilterCmp::Lt => "<",
            FilterCmp::Le => "<=",
            FilterCmp::Gt => ">",
            FilterCmp::Ge => ">=",
        }
    }
}

/// A filter's literal. An `F64` is finite and never `-0.0` (ADR-0079 D2.3).
#[derive(Clone, Debug, PartialEq)]
pub enum FilterLiteral {
    I64(i64),
    F64(f64),
    Str(String),
    Bool(bool),
}

/// One node of a filter, in prefix order: a connective precedes its
/// operands. An `@` path is a filterless, non-legacy [`PathProgram`], so a
/// filter cannot hold a filter (ADR-0246 I6).
#[derive(Clone, Debug, PartialEq)]
pub enum FilterNode {
    /// n ≥ 2 operands follow.
    Or(u32),
    /// n ≥ 2 operands follow.
    And(u32),
    /// One operand follows.
    Not,
    /// `@path`: at least one match.
    Exists(PathProgram),
    /// `@path ⊙ literal`.
    Compare { path: PathProgram, op: FilterCmp, literal: FilterLiteral },
}

/// One parsed filter. Its only constructor is the parser, so its list is a
/// well-formed prefix tree no deeper than [`FILTER_NESTING_MAX`].
#[derive(Clone, Debug, PartialEq)]
pub struct FilterAst {
    nodes: Vec<FilterNode>,
}

/// What a fold makes of each node of a filter.
pub trait FilterFold {
    type Out;
    type Error;
    /// A test: `@path`'s presence, or `@path ⊙ literal`.
    fn leaf(
        &mut self,
        path: &PathProgram,
        compare: Option<(FilterCmp, &FilterLiteral)>,
    ) -> Result<Self::Out, Self::Error>;
    fn and(&mut self, operands: Vec<Self::Out>) -> Self::Out;
    fn or(&mut self, operands: Vec<Self::Out>) -> Self::Out;
    fn not(&mut self, operand: Self::Out) -> Self::Out;
}

impl FilterAst {
    /// The prefix-ordered nodes.
    pub fn nodes(&self) -> &[FilterNode] {
        &self.nodes
    }

    /// Folds the tree bottom-up without recursion: the list read from its
    /// end, each connective taking its operands off an explicit stack.
    pub fn fold<F: FilterFold>(&self, fold: &mut F) -> Result<F::Out, F::Error> {
        let mut stack: Vec<F::Out> = Vec::new();
        for node in self.nodes.iter().rev() {
            let built = match node {
                FilterNode::Exists(path) => fold.leaf(path, None)?,
                FilterNode::Compare { path, op, literal } => {
                    fold.leaf(path, Some((*op, literal)))?
                }
                FilterNode::Not => {
                    let operand = stack.pop().expect("a parsed filter is a well-formed tree");
                    fold.not(operand)
                }
                FilterNode::And(arity) => fold.and(take_operands(&mut stack, *arity)),
                FilterNode::Or(arity) => fold.or(take_operands(&mut stack, *arity)),
            };
            stack.push(built);
        }
        let root = stack.pop().expect("a parsed filter is a well-formed tree");
        debug_assert!(stack.is_empty(), "a filter is one tree");
        Ok(root)
    }

    /// The heap this filter holds, for the path cache's exact `bytes()`.
    pub(crate) fn heap_bytes(&self) -> usize {
        let mut total = self.nodes.capacity().saturating_mul(size_of::<FilterNode>());
        for node in &self.nodes {
            let inner = match node {
                FilterNode::Exists(path) => path.heap_bytes(),
                FilterNode::Compare { path, literal, .. } => match literal {
                    FilterLiteral::Str(text) => path.heap_bytes().saturating_add(text.capacity()),
                    FilterLiteral::I64(_) | FilterLiteral::F64(_) | FilterLiteral::Bool(_) => {
                        path.heap_bytes()
                    }
                },
                FilterNode::Or(_) | FilterNode::And(_) | FilterNode::Not => 0,
            };
            total = total.saturating_add(inner);
        }
        total
    }
}

/// The top `arity` operands, first operand first: the fold reads the list
/// backwards, so the leftmost operand is on top.
fn take_operands<T>(stack: &mut Vec<T>, arity: u32) -> Vec<T> {
    let count = arity as usize;
    let mut operands = Vec::with_capacity(count);
    for _ in 0..count {
        operands.push(stack.pop().expect("a parsed filter is a well-formed tree"));
    }
    operands
}

/// A path whose segments may hold filters: `compile_filtered`'s parse, never
/// `PathAst`'s (ADR-0246 D1).
#[derive(Clone, Debug, PartialEq)]
pub struct FilterPathAst {
    pub legacy: bool,
    pub segments: Vec<FilterSegment>,
}

#[derive(Clone, Debug, PartialEq)]
pub enum FilterSegment {
    Plain(Segment),
    /// `[?(…)]`.
    Filter(FilterAst),
    /// `..[?(…)]`.
    DescendFilter(FilterAst),
}

fn err<T>(offset: usize, kind: PathErrorKind) -> Result<T, PathError> {
    Err(PathError { offset, kind })
}

/// One operand before or after a comparison.
enum Operand {
    Path(PathProgram),
    Literal(FilterLiteral),
}

/// One open group: the filter's own parentheses or a `(` inside it. Its
/// or-operands are finished and-expressions; `and` is the one in progress.
struct Group {
    or: Vec<Built>,
    and: Vec<Built>,
    /// A `!` waits for this group's next unary.
    negate: bool,
    /// The `!` that opened this group, applied when it closes.
    negated: bool,
}

/// A finished subtree: its prefix nodes and its depth.
struct Built {
    nodes: Vec<FilterNode>,
    depth: usize,
}

/// `operands` under one connective, or the one operand alone.
#[allow(
    clippy::arithmetic_side_effects,
    reason = "bound: depth is at most FILTER_NESTING_MAX + 1, checked by every caller"
)]
fn connect(mut operands: Vec<Built>, head: fn(u32) -> FilterNode) -> Built {
    if operands.len() == 1 {
        return operands.pop().expect("one operand");
    }
    let depth = operands.iter().map(|b| b.depth).max().unwrap_or(0) + 1;
    let arity = u32::try_from(operands.len()).expect("operands are bounded by the path text");
    let mut nodes = vec![head(arity)];
    for operand in operands {
        nodes.extend(operand.nodes);
    }
    Built { nodes, depth }
}

#[allow(
    clippy::arithmetic_side_effects,
    reason = "bound: depth is at most FILTER_NESTING_MAX, checked before the add"
)]
fn negated(built: Built) -> Built {
    let mut nodes = Vec::with_capacity(built.nodes.len().saturating_add(1));
    nodes.push(FilterNode::Not);
    nodes.extend(built.nodes);
    Built { nodes, depth: built.depth + 1 }
}

fn checked_depth(built: Built, at: usize) -> Result<Built, PathError> {
    if built.depth > FILTER_NESTING_MAX {
        return err(at, PathErrorKind::FilterTooDeep);
    }
    Ok(built)
}

impl Group {
    fn new(negated: bool) -> Group {
        Group { or: Vec::new(), and: Vec::new(), negate: false, negated }
    }

    /// A unary joins the and-expression in progress, under its `!`.
    fn push_unary(&mut self, built: Built, at: usize) -> Result<(), PathError> {
        let built = if core::mem::take(&mut self.negate) { negated(built) } else { built };
        self.and.push(checked_depth(built, at)?);
        Ok(())
    }

    fn end_and(&mut self, at: usize) -> Result<(), PathError> {
        let and = connect(core::mem::take(&mut self.and), FilterNode::And);
        self.or.push(checked_depth(and, at)?);
        Ok(())
    }

    fn close(mut self, at: usize) -> Result<Built, PathError> {
        self.end_and(at)?;
        let or = checked_depth(connect(self.or, FilterNode::Or), at)?;
        if self.negated { checked_depth(negated(or), at) } else { Ok(or) }
    }
}

/// Parses `?(…)` opening at `at` (`text[at] == '?'`, `text[at + 1] == '('`);
/// returns the filter and the offset past its `)`.
#[allow(
    clippy::arithmetic_side_effects,
    reason = "bound: every `+ 1`/`+ 2` is on a cursor text.get() has just returned Some for, \
              so it is < text.len() <= isize::MAX"
)]
pub(super) fn parse_filter(text: &[u8], at: usize) -> Result<(FilterAst, usize), PathError> {
    debug_assert_eq!(text.get(at..at + 2), Some(b"?(".as_slice()));
    let open = at + 1;
    let mut groups = vec![Group::new(false)];
    let mut at = skip_ws(text, open + 1);
    loop {
        // A unary: `!`, `(` or an operand.
        let open_groups = groups.len();
        let top = groups.last_mut().expect("the filter's own group is open");
        match text.get(at) {
            Some(b'!') if text.get(at + 1) != Some(&b'=') && !top.negate => {
                top.negate = true;
                at = skip_ws(text, at + 1);
                continue;
            }
            Some(b'(') => {
                if open_groups == FILTER_NESTING_MAX {
                    return err(at, PathErrorKind::FilterTooDeep);
                }
                let negated = core::mem::take(&mut top.negate);
                groups.push(Group::new(negated));
                at = skip_ws(text, at + 1);
                continue;
            }
            None => return err(open, PathErrorKind::Unterminated),
            Some(_) => {
                let (built, next) = parse_test(text, at)?;
                let top = groups.last_mut().expect("the filter's own group is open");
                top.push_unary(built, at)?;
                at = skip_ws(text, next);
            }
        }
        // After a unary: `&&`, `||`, or `)` closing a group.
        loop {
            match (text.get(at), text.get(at + 1)) {
                (Some(b'&'), Some(b'&')) => {
                    at = skip_ws(text, at + 2);
                    break;
                }
                (Some(b'|'), Some(b'|')) => {
                    let top = groups.last_mut().expect("the filter's own group is open");
                    top.end_and(at)?;
                    at = skip_ws(text, at + 2);
                    break;
                }
                (Some(b')'), _) => {
                    let closed = groups.pop().expect("the filter's own group is open");
                    let built = closed.close(at)?;
                    let Some(top) = groups.last_mut() else {
                        return Ok((FilterAst { nodes: built.nodes }, at + 1));
                    };
                    top.push_unary(built, at)?;
                    at = skip_ws(text, at + 1);
                }
                (None, _) => return err(open, PathErrorKind::Unterminated),
                (Some(_), _) => return err(at, PathErrorKind::UnexpectedChar),
            }
        }
    }
}

/// One test: `@path`, or a comparison of an `@path` and a literal in either
/// order; anything else is a refused operand (ADR-0246 D2).
#[allow(
    clippy::arithmetic_side_effects,
    reason = "bound: each `+ 1`/`+ 2` follows text.get() returning Some at that cursor"
)]
fn parse_test(text: &[u8], at: usize) -> Result<(Built, usize), PathError> {
    let (left, next) = parse_operand(text, at)?;
    let cmp_at = skip_ws(text, next);
    let cmp = match (text.get(cmp_at), text.get(cmp_at + 1)) {
        (Some(b'='), Some(b'=')) => Some((FilterCmp::Eq, 2)),
        (Some(b'!'), Some(b'=')) => Some((FilterCmp::Ne, 2)),
        (Some(b'<'), Some(b'=')) => Some((FilterCmp::Le, 2)),
        (Some(b'>'), Some(b'=')) => Some((FilterCmp::Ge, 2)),
        (Some(b'<'), _) => Some((FilterCmp::Lt, 1)),
        (Some(b'>'), _) => Some((FilterCmp::Gt, 1)),
        // `=~` and a lone `=`: a regex is absent (ADR-0079 D8).
        (Some(b'='), _) => return err(cmp_at, PathErrorKind::FilterOperand),
        _ => None,
    };
    let Some((op, width)) = cmp else {
        return match left {
            Operand::Path(path) => Ok((leaf(FilterNode::Exists(path)), next)),
            Operand::Literal(_) => err(at, PathErrorKind::FilterOperand),
        };
    };
    let right_at = skip_ws(text, cmp_at + width);
    let (right, end) = parse_operand(text, right_at)?;
    let node = match (left, right) {
        (Operand::Path(path), Operand::Literal(literal)) => {
            FilterNode::Compare { path, op, literal }
        }
        (Operand::Literal(literal), Operand::Path(path)) => {
            FilterNode::Compare { path, op: op.mirrored(), literal }
        }
        (Operand::Path(_), Operand::Path(_)) => return err(right_at, PathErrorKind::FilterOperand),
        (Operand::Literal(_), Operand::Literal(_)) => {
            return err(right_at, PathErrorKind::FilterOperand);
        }
    };
    Ok((leaf(node), end))
}

fn leaf(node: FilterNode) -> Built {
    Built { nodes: vec![node], depth: 1 }
}

/// An `@path`, a number, a string or a boolean; `null`, a `$` path and a
/// function are refused operands.
#[allow(
    clippy::arithmetic_side_effects,
    reason = "bound: the keyword's length is added only after text[at..] starts with it"
)]
fn parse_operand(text: &[u8], at: usize) -> Result<(Operand, usize), PathError> {
    match text.get(at) {
        Some(b'@') => {
            let (path, next) = parse_rel_path(text, at)?;
            Ok((Operand::Path(path), next))
        }
        Some(b'\'') | Some(b'"') => {
            let (bytes, next) = parse_quoted(text, at)?;
            let Ok(string) = String::from_utf8(bytes) else {
                return err(at, PathErrorKind::InvalidUtf8);
            };
            Ok((Operand::Literal(FilterLiteral::Str(string)), next))
        }
        Some(b'-') | Some(b'0'..=b'9') => {
            let (literal, next) = parse_number(text, at)?;
            Ok((Operand::Literal(literal), next))
        }
        Some(&b) if starts_shorthand(b) => {
            let (word, next) = take_shorthand(text, at);
            match word.as_slice() {
                b"true" => Ok((Operand::Literal(FilterLiteral::Bool(true)), next)),
                b"false" => Ok((Operand::Literal(FilterLiteral::Bool(false)), next)),
                // `null`, and a function's name before its `(`.
                _ => err(at, PathErrorKind::FilterOperand),
            }
        }
        Some(b'$') => err(at, PathErrorKind::FilterOperand),
        None => err(at, PathErrorKind::Unterminated),
        Some(_) => err(at, PathErrorKind::UnexpectedChar),
    }
}

/// `@` then names, indexes and `*` (OD-2 (a)); `..`, a slice, a union and a
/// filter are refused shapes.
#[allow(
    clippy::arithmetic_side_effects,
    reason = "bound: each `+ 1` is on a cursor text.get() has just returned Some for"
)]
fn parse_rel_path(text: &[u8], at: usize) -> Result<(PathProgram, usize), PathError> {
    debug_assert_eq!(text.get(at), Some(&b'@'));
    let mut segments = Vec::new();
    let mut i = at + 1;
    loop {
        let segment_at = i;
        let (segment, next) = match (text.get(i), text.get(i + 1)) {
            (Some(b'.'), Some(b'.')) => return err(i, PathErrorKind::FilterPathShape),
            (Some(b'.'), Some(b'*')) => (Segment::ChildAny, i + 2),
            (Some(b'.'), Some(&b)) if starts_shorthand(b) => {
                let (name, next) = take_shorthand(text, i + 1);
                (Segment::Child(name), next)
            }
            (Some(b'.'), _) => return err(i + 1, PathErrorKind::UnexpectedChar),
            (Some(b'['), _) => parse_rel_bracket(text, i)?,
            _ => break,
        };
        if segments.len() == SEGMENTS_MAX {
            return err(segment_at, PathErrorKind::PathTooDeep);
        }
        segments.push(segment);
        i = next;
    }
    let program = super::program::encode(&PathAst { legacy: false, segments })
        .map_err(|error| PathError { offset: at, kind: error.kind })?;
    Ok((program, i))
}

#[allow(
    clippy::arithmetic_side_effects,
    reason = "bound: each `+ 1` is on a cursor text.get() has just returned Some for"
)]
fn parse_rel_bracket(text: &[u8], open: usize) -> Result<(Segment, usize), PathError> {
    let at = skip_ws(text, open + 1);
    let (segment, next) = match text.get(at) {
        Some(b'*') => (Segment::ChildAny, at + 1),
        Some(b'\'') | Some(b'"') => {
            let (name, next) = parse_quoted(text, at)?;
            (Segment::Child(name), next)
        }
        Some(b'-') | Some(b'0'..=b'9') => {
            let (index, next) = parse_opt_int(text, at)?;
            let Some(index) = index else { return err(at, PathErrorKind::BadNumber) };
            (Segment::Index(index), next)
        }
        Some(b':') | Some(b'?') => return err(at, PathErrorKind::FilterPathShape),
        None => return err(open, PathErrorKind::Unterminated),
        Some(_) => return err(at, PathErrorKind::UnexpectedChar),
    };
    let close = skip_ws(text, next);
    match text.get(close) {
        Some(b']') => Ok((segment, close + 1)),
        // A slice's `:` or a union's `,`: outside the `@` path's shapes.
        Some(b':') | Some(b',') => err(close, PathErrorKind::FilterPathShape),
        None => err(open, PathErrorKind::Unterminated),
        Some(_) => err(close, PathErrorKind::UnexpectedChar),
    }
}

/// `-? int ( frac )? ( exp )?`: an integer within i64 is `I64` by the index
/// grammar's rule (no leading zero, no `-0`); a fraction or an exponent is a
/// finite `F64`, `-0.0` read as `+0.0` (ADR-0079 D2.3); past either range,
/// `BadNumber`.
#[allow(
    clippy::arithmetic_side_effects,
    reason = "bound: every `+ 1` is on a cursor text.get() has just returned Some for"
)]
fn parse_number(text: &[u8], at: usize) -> Result<(FilterLiteral, usize), PathError> {
    let digits = |mut i: usize| {
        while matches!(text.get(i), Some(b'0'..=b'9')) {
            i += 1;
        }
        i
    };
    let int_at = at + usize::from(text.get(at) == Some(&b'-'));
    let int_end = digits(int_at);
    if int_end == int_at || (text[int_at] == b'0' && int_end > int_at + 1) {
        return err(at, PathErrorKind::BadNumber);
    }
    let mut end = int_end;
    if text.get(end) == Some(&b'.') {
        let frac_end = digits(end + 1);
        if frac_end == end + 1 {
            return err(at, PathErrorKind::BadNumber);
        }
        end = frac_end;
    }
    if matches!(text.get(end), Some(b'e') | Some(b'E')) {
        let sign = usize::from(matches!(text.get(end + 1), Some(b'+') | Some(b'-')));
        let exp_end = digits(end + 1 + sign);
        if exp_end == end + 1 + sign {
            return err(at, PathErrorKind::BadNumber);
        }
        end = exp_end;
    }
    if end == int_end {
        // The index grammar's integer: its own checks, `-0` included.
        let (Some(value), _) = parse_opt_int(&text[..end], at)? else {
            return err(at, PathErrorKind::BadNumber);
        };
        return Ok((FilterLiteral::I64(value), end));
    }
    let Ok(number) = str::from_utf8(&text[at..end]) else {
        return err(at, PathErrorKind::BadNumber);
    };
    match number.parse::<f64>() {
        Ok(value) if value.is_finite() => {
            let value = if value == 0.0 { 0.0 } else { value };
            Ok((FilterLiteral::F64(value), end))
        }
        Ok(_) | Err(_) => err(at, PathErrorKind::BadNumber),
    }
}

/// The canonical text of one filter, `?(` and `)` included: every
/// connective parenthesized, so `parse(print(ast)) == ast`. Iterative: a
/// stack of open connectives, each with the operands it still awaits.
#[allow(
    clippy::arithmetic_side_effects,
    reason = "bound: `left` is decremented only while it is positive, the loop's guard"
)]
pub(super) fn print_filter(out: &mut String, filter: &FilterAst) {
    // (operands left, separator, the first operand still to come)
    let mut open: Vec<(u32, &'static str, bool)> = Vec::new();
    out.push_str("?(");
    for node in &filter.nodes {
        if let Some((_, separator, first)) = open.last_mut() {
            if !*first {
                out.push_str(separator);
            }
            *first = false;
        }
        match node {
            FilterNode::Or(arity) => {
                out.push('(');
                open.push((*arity, " || ", true));
                continue;
            }
            FilterNode::And(arity) => {
                out.push('(');
                open.push((*arity, " && ", true));
                continue;
            }
            FilterNode::Not => {
                out.push_str("!(");
                open.push((1, "", true));
                continue;
            }
            FilterNode::Exists(path) => print_rel_path(out, path),
            FilterNode::Compare { path, op, literal } => {
                print_rel_path(out, path);
                out.push(' ');
                out.push_str(op.text());
                out.push(' ');
                print_literal(out, literal);
            }
        }
        // A subtree ended: each connective it completes closes.
        while let Some((left, _, _)) = open.last_mut() {
            *left -= 1;
            if *left > 0 {
                break;
            }
            out.push(')');
            open.pop();
        }
    }
    out.push(')');
}

fn print_rel_path(out: &mut String, path: &PathProgram) {
    out.push('@');
    for segment in &path.decode().segments {
        match segment {
            Segment::ChildAny => out.push_str("[*]"),
            other @ (Segment::Child(_)
            | Segment::Index(_)
            | Segment::Slice(_)
            | Segment::Union(_)
            | Segment::Descend(_)) => super::ast::print_leaf_segment(out, other),
        }
    }
}

fn print_literal(out: &mut String, literal: &FilterLiteral) {
    match literal {
        FilterLiteral::I64(value) => out.push_str(&value.to_string()),
        // `{:?}` is the shortest text that reads back to the same bits, and
        // it always carries a `.` or an exponent, so it reads back an `F64`.
        FilterLiteral::F64(value) => out.push_str(&format!("{value:?}")),
        FilterLiteral::Str(text) => super::ast::print_quoted(out, text.as_bytes()),
        FilterLiteral::Bool(value) => out.push_str(if *value { "true" } else { "false" }),
    }
}

/// The canonical text of a filter-bearing path (grammar §5).
pub fn print_filtered(ast: &FilterPathAst) -> String {
    let mut out = String::new();
    if !ast.legacy {
        out.push('$');
    }
    for segment in &ast.segments {
        match segment {
            FilterSegment::Plain(segment) => super::ast::print_segment(&mut out, segment),
            FilterSegment::Filter(filter) => {
                out.push('[');
                print_filter(&mut out, filter);
                out.push(']');
            }
            FilterSegment::DescendFilter(filter) => {
                out.push_str("..[");
                print_filter(&mut out, filter);
                out.push(']');
            }
        }
    }
    out
}
