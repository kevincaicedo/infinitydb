//! A `JSON.*` path argument compiled for one command (ADR-0246 D1, D3): a
//! plain program, or a filter path with its filters' VMs, built once a
//! command from the cell's cached `FilterPath` and dropped at its end.
//! Every consumer reads it through these methods, which match both arms.

use inf_doc::TapeDoc;
use inf_doc::apply::{ApplyError, ApplyOp, ApplyOutcome, apply};
use inf_doc::cursor::MatchValue;
use inf_doc::limits::DocLimits;
use inf_doc::path::{
    CompiledPath, EntryMeter, EvalLimits, Evaluation, FilteredError, PathProgram, SinglePath, eval,
};

use super::reply::ReplyError;
use std::collections::BTreeMap;

pub(super) enum JsonPath {
    Plain(PathProgram),
    Filtered(FilteredPath),
}

/// What a path edit logs (ADR-0246 I4): a delta names a `PathProgram`, which
/// no filter reaches, so a filter path's write logs its full image.
#[derive(Clone, Copy)]
pub(super) enum EditLog<'p> {
    Delta(&'p PathProgram),
    #[cfg_attr(not(feature = "query"), allow(dead_code, reason = "a doc-only build has no filter"))]
    Full,
}

impl JsonPath {
    /// The cached compile's arm, a filter path's VMs built here, before any
    /// read; a command with more than one path builds through
    /// [`CommandPaths`], once a distinct filter path (ADR-0246 D3).
    pub(super) fn new(compiled: &CompiledPath) -> Result<JsonPath, ReplyError<'static>> {
        match compiled {
            CompiledPath::Plain(program) => Ok(JsonPath::Plain(program.clone())),
            CompiledPath::Filtered(path) => Ok(JsonPath::Filtered(FilteredPath::build(path)?)),
        }
    }

    pub(super) fn is_root(&self) -> bool {
        match self {
            JsonPath::Plain(program) => program.is_root(),
            JsonPath::Filtered(_) => false,
        }
    }

    pub(super) fn is_legacy(&self) -> bool {
        match self {
            JsonPath::Plain(program) => program.is_legacy(),
            JsonPath::Filtered(path) => path.is_legacy(),
        }
    }

    /// The plain program, for the scalar probe and the index prune alone.
    pub(super) fn plain(&self) -> Option<&PathProgram> {
        match self {
            JsonPath::Plain(program) => Some(program),
            JsonPath::Filtered(_) => None,
        }
    }

    /// The path's one-value read, where it names at most one value and
    /// `limits` admits a match: [`Self::eval`]'s value, charge and stop.
    pub(super) fn single(&self, limits: &EvalLimits) -> Option<SinglePath<'_>> {
        self.plain().filter(|_| limits.max_matches > 0)?.single()
    }

    pub(super) fn log(&self) -> EditLog<'_> {
        match self {
            JsonPath::Plain(program) => EditLog::Delta(program),
            JsonPath::Filtered(path) => path.log(),
        }
    }

    pub(super) fn eval<'a>(
        &mut self,
        root: MatchValue<'a>,
        limits: &EvalLimits,
        meter: &mut EntryMeter,
    ) -> Result<Evaluation<'a>, FilteredError> {
        match self {
            JsonPath::Plain(program) => Ok(eval(program, root, limits, meter)?),
            JsonPath::Filtered(path) => path.eval(root, limits, meter),
        }
    }

    pub(super) fn apply(
        &mut self,
        doc: &TapeDoc<'_>,
        op: &ApplyOp<'_>,
        limits: &EvalLimits,
        doc_limits: DocLimits,
        meter: &mut EntryMeter,
    ) -> Result<ApplyOutcome, FilteredError<ApplyError>> {
        match self {
            JsonPath::Plain(program) => {
                apply(doc, program, op, limits, doc_limits, meter).map_err(FilteredError::Eval)
            }
            JsonPath::Filtered(path) => path.apply(doc, op, limits, doc_limits, meter),
        }
    }

    /// A creation's parent and name (ADR-0239 D6): `CompiledPath::parent`'s
    /// cut, never a re-parse; a filter path's parent keeps its VMs.
    pub(super) fn into_parent(self) -> Option<(JsonPath, Vec<u8>)> {
        match self {
            JsonPath::Plain(program) => {
                let compiled = CompiledPath::Plain(program);
                let (parent, name) = compiled.parent()?;
                let parent = match parent {
                    CompiledPath::Plain(program) => JsonPath::Plain(program),
                    CompiledPath::Filtered(_) => return None,
                };
                Some((parent, name.to_vec()))
            }
            JsonPath::Filtered(path) => path.into_parent(),
        }
    }
}

/// A command's path arguments, compiled before any read (ADR-0246 D3): one
/// `JsonPath` a distinct filter path text, so an argument that repeats one
/// reads the VMs its first occurrence built and pays no build of its own.
/// Keyed by text, the cache's own key (a compiled path is a function of its
/// text), so a cache off or an eviction between two occurrences still builds
/// once. The map is ordered, no hashing, and holds at most an argv's paths.
///
/// A path with no filter pays nothing for this (ADR-0246 I2): until a filter
/// path repeats, argument `at` is entry `at`, so a command whose filter paths
/// do not repeat allocates only `distinct`, the one list a command's paths
/// always took, and an empty map allocates nothing.
pub(super) struct CommandPaths<'t> {
    /// One entry an argument, except an argument that repeats a filter path
    /// an earlier one built.
    distinct: Vec<JsonPath>,
    /// Each argument's entry of `distinct`, made at the first repeat, which
    /// is the first argument whose entry is not its own position.
    slots: Option<Vec<usize>>,
    built: BTreeMap<&'t [u8], usize>,
    arguments: usize,
}

impl<'t> CommandPaths<'t> {
    pub(super) fn with_capacity(arguments: usize) -> CommandPaths<'t> {
        CommandPaths {
            distinct: Vec::with_capacity(arguments),
            slots: None,
            built: BTreeMap::new(),
            arguments,
        }
    }

    /// The next argument: a filter path text an earlier argument built reads
    /// that build; any other text is compiled by `compile`, whose error is the
    /// command's. Each call records exactly one argument, so every argument
    /// keeps its own position and no caller can shift a later one.
    pub(super) fn add<E>(
        &mut self,
        text: &'t [u8],
        compile: impl FnOnce() -> Result<JsonPath, E>,
    ) -> Result<(), E> {
        if let Some(&entry) = self.built.get(text) {
            let owned = self.distinct.len();
            let arguments = self.arguments;
            let slots = self.slots.get_or_insert_with(|| {
                let mut slots = Vec::with_capacity(arguments);
                slots.extend(0..owned);
                slots
            });
            slots.push(entry);
            return Ok(());
        }
        let path = compile()?;
        let entry = self.distinct.len();
        if let JsonPath::Filtered(_) = path {
            let earlier = self.built.insert(text, entry);
            debug_assert!(earlier.is_none(), "a built text is read, never built again");
        }
        self.distinct.push(path);
        if let Some(slots) = &mut self.slots {
            slots.push(entry);
        }
        Ok(())
    }

    /// The `at`-th argument's path.
    pub(super) fn argument(&mut self, at: usize) -> &mut JsonPath {
        let entry = match &self.slots {
            None => at,
            Some(slots) => slots[at],
        };
        &mut self.distinct[entry]
    }
}

/// A doc-only build's refusal of a filter path, before any read (L11).
#[cfg_attr(feature = "query", allow(dead_code, reason = "the doc-only build's line"))]
const FILTER_NEEDS_QUERY: &str = "ERR filter expressions need the query engine";

#[cfg(feature = "query")]
pub(super) use with_query::FilteredPath;
#[cfg(not(feature = "query"))]
pub(super) use without_query::FilteredPath;

#[cfg(feature = "query")]
mod with_query {
    use inf_doc::apply::apply_filtered;
    use inf_doc::path::{FilterPath, eval_filtered};
    use inf_query::filter::VmFilters;

    use super::*;

    /// A filter path and its VMs, paired by its one constructor.
    pub(in crate::json) struct FilteredPath {
        path: FilterPath,
        filters: VmFilters,
        /// The planted canary's delta program: each filter read as `*`.
        #[cfg(inf_canary_filter_delta)]
        delta: PathProgram,
    }

    impl FilteredPath {
        pub(super) fn build(path: &FilterPath) -> Result<FilteredPath, ReplyError<'static>> {
            let filters =
                VmFilters::compile(path).map_err(|error| ReplyError::Line(error.line()))?;
            Ok(FilteredPath {
                path: path.clone(),
                filters,
                #[cfg(inf_canary_filter_delta)]
                delta: path.as_wildcard_program(),
            })
        }

        pub(super) fn is_legacy(&self) -> bool {
            self.path.is_legacy()
        }

        pub(super) fn log(&self) -> EditLog<'_> {
            #[cfg(inf_canary_filter_delta)]
            return EditLog::Delta(&self.delta);
            #[cfg(not(inf_canary_filter_delta))]
            EditLog::Full
        }

        pub(super) fn eval<'a>(
            &mut self,
            root: MatchValue<'a>,
            limits: &EvalLimits,
            meter: &mut EntryMeter,
        ) -> Result<Evaluation<'a>, FilteredError> {
            eval_filtered(&self.path, root, limits, meter, &mut self.filters)
        }

        pub(super) fn apply(
            &mut self,
            doc: &TapeDoc<'_>,
            op: &ApplyOp<'_>,
            limits: &EvalLimits,
            doc_limits: DocLimits,
            meter: &mut EntryMeter,
        ) -> Result<ApplyOutcome, FilteredError<ApplyError>> {
            apply_filtered(doc, &self.path, op, limits, doc_limits, meter, &mut self.filters)
        }

        pub(super) fn into_parent(self) -> Option<(JsonPath, Vec<u8>)> {
            let compiled = CompiledPath::Filtered(self.path);
            let (parent, name) = compiled.parent()?;
            let parent = match parent {
                CompiledPath::Filtered(path) => JsonPath::Filtered(FilteredPath {
                    #[cfg(inf_canary_filter_delta)]
                    delta: path.as_wildcard_program(),
                    path,
                    filters: self.filters,
                }),
                CompiledPath::Plain(program) => JsonPath::Plain(program),
            };
            Some((parent, name.to_vec()))
        }
    }
}

#[cfg(not(feature = "query"))]
mod without_query {
    use super::*;

    /// A doc-only build holds no filter path: `build` refuses each.
    pub(in crate::json) enum FilteredPath {}

    impl FilteredPath {
        pub(super) fn build(
            _: &inf_doc::path::FilterPath,
        ) -> Result<FilteredPath, ReplyError<'static>> {
            Err(ReplyError::Line(FILTER_NEEDS_QUERY))
        }

        pub(super) fn is_legacy(&self) -> bool {
            match *self {}
        }

        pub(super) fn log(&self) -> EditLog<'_> {
            match *self {}
        }

        pub(super) fn eval<'a>(
            &mut self,
            _: MatchValue<'a>,
            _: &EvalLimits,
            _: &mut EntryMeter,
        ) -> Result<Evaluation<'a>, FilteredError> {
            match *self {}
        }

        pub(super) fn apply(
            &mut self,
            _: &TapeDoc<'_>,
            _: &ApplyOp<'_>,
            _: &EvalLimits,
            _: DocLimits,
            _: &mut EntryMeter,
        ) -> Result<ApplyOutcome, FilteredError<ApplyError>> {
            match *self {}
        }

        pub(super) fn into_parent(self) -> Option<(JsonPath, Vec<u8>)> {
            match self {}
        }
    }
}
