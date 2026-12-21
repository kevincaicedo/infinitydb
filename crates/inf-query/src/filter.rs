//! JSONPath filter expressions over the predicate VM (ADR-0246 D3): the one
//! implementor of `inf_doc`'s `NodeFilter` seam. Each filter of a path is
//! built through the path an `INF.QL` residual takes, `Predicate` →
//! `encode` → `PredicateVm`, with the AND/OR builder PartiQL shares, so a
//! filter and its statement twin are one program and one verdict (ADR-0079
//! D1).
//!
//! A test is the VM over the candidate as its root, handed the whole
//! `QL_PREDICATE_FUEL` (ADR-0245 D7.2's one cap); the walk charges the fuel
//! it used to the command's meter after it.

use inf_doc::cursor::MatchValue;
use inf_doc::path::{
    EntryMeter, FilterAst, FilterCmp, FilterFold, FilterIndex, FilterLiteral, FilterPath,
    FilterStop, FilterVerdict, NodeFilter, PathProgram,
};

use crate::limits::QL_PREDICATE_FUEL;
use crate::predicate::{
    CmpOp, Constant, Predicate, PredicateBuildError, PredicateEvalError, PredicateProgram,
    PredicateVm, and_of, encode, or_of,
};

/// A filter past one of the predicate program's bounds (ADR-0079 D7), found
/// where the program is built, before any read.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum FilterBuildError {
    TooManyOps,
    TooManyPaths,
    TooManyConstants,
    ProgramTooLong,
    TooDeep,
}

impl FilterBuildError {
    /// The reply line, in the words `INF.QL` refuses the same bounds with.
    pub fn line(self) -> &'static str {
        match self {
            FilterBuildError::TooManyOps => "ERR the filter exceeds 256 operations",
            FilterBuildError::TooManyPaths => "ERR the filter exceeds 64 distinct paths",
            FilterBuildError::TooManyConstants => "ERR the filter exceeds 512 constants",
            FilterBuildError::ProgramTooLong => "ERR the filter exceeds the program size ceiling",
            FilterBuildError::TooDeep => "ERR the filter exceeds 32 levels",
        }
    }
}

/// One VM a filter of one path, built once a command and dropped at its end
/// (ADR-0246 D3): at most `PATH_FILTERS_MAX` builds.
#[derive(Debug)]
pub struct VmFilters {
    vms: Vec<PredicateVm>,
}

impl VmFilters {
    /// Builds each filter of `path` into its VM.
    pub fn compile(path: &FilterPath) -> Result<VmFilters, FilterBuildError> {
        let mut vms = Vec::with_capacity(path.filters().len());
        for filter in path.filters() {
            vms.push(PredicateVm::new(&program_of(filter)?));
        }
        Ok(VmFilters { vms })
    }

    /// The k-th filter's program, `encode`'s bytes: a filter and its
    /// statement twin compile to equal ones.
    pub fn program(&self, k: usize) -> Option<&PredicateProgram> {
        self.vms.get(k).map(PredicateVm::program)
    }
}

impl NodeFilter for VmFilters {
    fn test(
        &mut self,
        k: FilterIndex,
        candidate: MatchValue<'_>,
        meter: &mut EntryMeter,
    ) -> Result<FilterVerdict, FilterStop> {
        let vm =
            self.vms.get(k.get()).expect("a path's VmFilters holds a VM for each of its filters");
        // The planted canary hands the VM no cap: the cap rows go red.
        let fuel = if cfg!(inf_canary_filter_fuel_uncapped) { u64::MAX } else { QL_PREDICATE_FUEL };
        match vm.eval(candidate, fuel, meter) {
            Ok(outcome) => {
                Ok(FilterVerdict { selected: outcome.verdict, fuel_used: outcome.fuel_used })
            }
            Err(PredicateEvalError::FuelExhausted) => Err(FilterStop::Fuel),
            Err(PredicateEvalError::TooManyEntries) => Err(FilterStop::Entries),
        }
    }
}

/// A filter's predicate program: its tree folded into a `Predicate` through
/// the shared builder, then `encode`d.
pub fn program_of(filter: &FilterAst) -> Result<PredicateProgram, FilterBuildError> {
    let Ok(predicate) = filter.fold(&mut ToPredicate);
    encode(&predicate).map_err(build_error)
}

struct ToPredicate;

impl FilterFold for ToPredicate {
    type Out = Predicate;
    type Error = core::convert::Infallible;

    fn leaf(
        &mut self,
        path: &PathProgram,
        compare: Option<(FilterCmp, &FilterLiteral)>,
    ) -> Result<Predicate, Self::Error> {
        Ok(match compare {
            None => Predicate::Exists { path: path.clone() },
            Some((op, literal)) => {
                Predicate::Cmp { op: cmp_op(op), path: path.clone(), constant: constant(literal) }
            }
        })
    }

    fn and(&mut self, operands: Vec<Predicate>) -> Predicate {
        and_of(operands)
    }

    fn or(&mut self, operands: Vec<Predicate>) -> Predicate {
        or_of(operands)
    }

    fn not(&mut self, operand: Predicate) -> Predicate {
        Predicate::Not(Box::new(operand))
    }
}

fn cmp_op(op: FilterCmp) -> CmpOp {
    match op {
        FilterCmp::Eq => CmpOp::Eq,
        FilterCmp::Ne => CmpOp::Ne,
        // The planted canary judges `<` as `<=`: the three-surface corpus
        // (ADR-0246 F1) goes red.
        FilterCmp::Lt if cfg!(inf_canary_filter_second_evaluator) => CmpOp::Le,
        FilterCmp::Lt => CmpOp::Lt,
        FilterCmp::Le => CmpOp::Le,
        FilterCmp::Gt => CmpOp::Gt,
        FilterCmp::Ge => CmpOp::Ge,
    }
}

fn constant(literal: &FilterLiteral) -> Constant {
    match literal {
        FilterLiteral::I64(value) => Constant::I64(*value),
        FilterLiteral::F64(value) => Constant::F64(*value),
        FilterLiteral::Str(text) => Constant::Utf8(text.clone()),
        FilterLiteral::Bool(value) => Constant::Bool(*value),
    }
}

fn build_error(error: PredicateBuildError) -> FilterBuildError {
    match error {
        PredicateBuildError::TooManyOps => FilterBuildError::TooManyOps,
        PredicateBuildError::TooManyPaths => FilterBuildError::TooManyPaths,
        PredicateBuildError::TooManyConstants => FilterBuildError::TooManyConstants,
        PredicateBuildError::ProgramTooLong => FilterBuildError::ProgramTooLong,
        PredicateBuildError::TooDeep => FilterBuildError::TooDeep,
        // The builder flattens AND/OR to 2..=64; `@` paths are non-legacy;
        // literals are finite; the grammar has no IN or BETWEEN.
        PredicateBuildError::BadArity
        | PredicateBuildError::LegacyPath
        | PredicateBuildError::NonFiniteF64
        | PredicateBuildError::BadInCount
        | PredicateBuildError::MixedBetweenFamilies
        | PredicateBuildError::MixedInFamilies => {
            unreachable!("the filter parse excludes {error:?}")
        }
    }
}
