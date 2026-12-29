//! Deterministic path evaluation (ADR-0217 D3–D6).
//!
//! A frame-stack DFS over the metered views: each frame applies one op to
//! one node and iterates its selections; pops emit **program order**
//! (document order within every selector, member order across union
//! members, step order for slices — the frozen raw order, D4). A read keeps
//! each match's **value**; a mutation's walk also keeps its **location
//! path** — entry-ordinal steps from the root — the form-agnostic identity
//! that makes document-order sorting, dedup and the overlap of an ancestor
//! with its descendant pure integer work (D3). Both are one `run` (D5); a
//! read of a path of one value takes its hops instead ([`SinglePath::read`])
//! and is held to that walk by test.
//!
//! Bounded everything (L9/L5): every entry a selection passes is charged to
//! the command's [`EntryMeter`], whose end is a typed refusal (ADR-0217
//! D6); the match set is capped with a typed error. A walk has no
//! suspension point.

#![cfg_attr(
    not(test),
    deny(clippy::cast_possible_truncation, clippy::cast_sign_loss, clippy::cast_possible_wrap)
)]

use core::ops::ControlFlow;

use crate::cursor::{MatchArr, MatchArrIter, MatchObj, MatchObjIter, MatchValue};
use crate::limits::{ENTRY_COMPARE_BYTES, PATH_WALK_ENTRIES_MAX};

use super::program::{
    FilterPath, Op, SimpleStep, SimpleSteps, SinglePath, filter_operand, read_op,
};
use super::{ClassedPath, PathProgram};

/// Evaluation bounds (ADR-0217 D6). `max_matches` is a product limit
/// (documented at S22): the pathological `$..*` over a 16 MiB document
/// otherwise builds an unbounded plan set.
#[derive(Copy, Clone, Debug)]
pub struct EvalLimits {
    pub max_matches: u32,
}

impl Default for EvalLimits {
    fn default() -> EvalLimits {
        EvalLimits { max_matches: 65_536 }
    }
}

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum EvalError {
    /// Match set exceeded `EvalLimits::max_matches`.
    TooManyMatches,
    /// The command's [`EntryMeter`] is spent.
    TooManyEntries,
}

impl core::fmt::Display for EvalError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            EvalError::TooManyMatches => write!(f, "path matched too many values"),
            EvalError::TooManyEntries => write!(f, "path examined too many entries"),
        }
    }
}

impl core::error::Error for EvalError {}

/// The filter a `Filter(k)` op names, below `limits::PATH_FILTERS_MAX`.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct FilterIndex(u8);

impl FilterIndex {
    pub fn get(self) -> usize {
        usize::from(self.0)
    }
}

/// One test's verdict on one candidate and the fuel it spent, which the walk
/// charges to the command's meter (ADR-0246 D3).
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct FilterVerdict {
    pub selected: bool,
    pub fuel_used: u64,
}

/// Why a test stopped: its whole fuel cap spent, or the command's meter.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum FilterStop {
    Fuel,
    Entries,
}

/// The seam between the walk and the one predicate evaluator (ADR-0246 D3):
/// a test judges `candidate` by the path's k-th filter, synchronously, its
/// walks and compares charged to `meter`. It returns no continuation, so it
/// never suspends (I3).
pub trait NodeFilter {
    fn test(
        &mut self,
        k: FilterIndex,
        candidate: MatchValue<'_>,
        meter: &mut EntryMeter,
    ) -> Result<FilterVerdict, FilterStop>;
}

/// A filtered walk's stop (ADR-0246 D4): `E`'s own, or a test's fuel,
/// which no filterless walk can meet, so `EvalError` gains no arm.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum FilteredError<E = EvalError> {
    Eval(E),
    Fuel,
}

impl From<EvalError> for FilteredError {
    fn from(error: EvalError) -> Self {
        FilteredError::Eval(error)
    }
}

/// Whether a walk keeps an item the op at `op_at` selected: a `Filter(k)`
/// op's candidate as its test says, any other op's item always. The walk asks
/// after [`advance`], never inside it, so `advance` has no judge to be generic
/// over.
trait Judge {
    type Stop: From<EvalError> + core::fmt::Debug + PartialEq;
    fn keeps(
        &mut self,
        program: ProgramView<'_>,
        op_at: u32,
        item: MatchValue<'_>,
        meter: &mut EntryMeter,
    ) -> Result<bool, Self::Stop>;
}

/// A `PathProgram`'s judge: it holds no `Filter` op by its constructors
/// (ADR-0246 I2), so it keeps every item and a filterless walk keeps
/// `EvalError` as its stop.
struct NoFilter;

impl Judge for NoFilter {
    type Stop = EvalError;

    fn keeps(
        &mut self,
        program: ProgramView<'_>,
        op_at: u32,
        _: MatchValue<'_>,
        _: &mut EntryMeter,
    ) -> Result<bool, EvalError> {
        debug_assert!(program.filter_at(op_at).is_none(), "a PathProgram holds no filter op");
        Ok(true)
    }
}

/// A filter path's judge: the test, then its fuel charged to the meter, the
/// one place a test's work reaches it (ADR-0246 D3, I7).
struct Charged<'f, F: NodeFilter>(&'f mut F);

impl<F: NodeFilter> Judge for Charged<'_, F> {
    type Stop = FilteredError;

    fn keeps(
        &mut self,
        program: ProgramView<'_>,
        op_at: u32,
        item: MatchValue<'_>,
        meter: &mut EntryMeter,
    ) -> Result<bool, FilteredError> {
        let Some(k) = program.filter_at(op_at) else { return Ok(true) };
        let verdict = match self.0.test(k, item, meter) {
            Ok(verdict) => verdict,
            Err(FilterStop::Fuel) => return Err(FilteredError::Fuel),
            Err(FilterStop::Entries) => return Err(FilteredError::Eval(EvalError::TooManyEntries)),
        };
        // The planted canary drops the test's fuel: the meter rows go red.
        if !cfg!(inf_canary_filter_uncharged) {
            meter.charge(verdict.fuel_used)?;
        }
        Ok(verdict.selected)
    }
}

/// A command's meter on one cell: the document entries its loops may still
/// pass (ADR-0217 D6). A start is a lint's to count, so a command has one,
/// and it is lent, never copied: a handler that could copy it would take a
/// fresh budget a key or a path at a time.
///
/// ```compile_fail,E0277
/// fn copied<T: Clone>() {}
/// copied::<inf_doc::path::EntryMeter>();
/// ```
/// ```compile_fail,E0277
/// fn copied<T: Copy>() {}
/// copied::<inf_doc::path::EntryMeter>();
/// ```
/// ```compile_fail,E0277
/// fn started<T: Default>() {}
/// started::<inf_doc::path::EntryMeter>();
/// ```
#[derive(Debug)]
pub struct EntryMeter {
    left: u64,
    spent: Spent,
}

/// What a charge past what is left does.
#[derive(Copy, Clone, Debug)]
enum Spent {
    /// It spends nothing and is refused.
    Refuses,
    /// It spends what is left and goes on: replay's (ADR-0217 D7).
    Counts,
}

impl EntryMeter {
    /// A command's whole ceiling.
    #[allow(clippy::new_without_default, reason = "a meter is started by name, never defaulted")]
    pub fn new() -> EntryMeter {
        EntryMeter { left: PATH_WALK_ENTRIES_MAX, spent: Spent::Refuses }
    }

    /// At most `entries_max`, clamped to the ceiling: a limit lowers it and
    /// never raises it.
    pub fn with_limit(entries_max: u64) -> EntryMeter {
        EntryMeter { left: entries_max.min(PATH_WALK_ENTRIES_MAX), spent: Spent::Refuses }
    }

    /// Replay's: it counts and has no refusing path, so no build can refuse
    /// a write the log holds (ADR-0217 D7).
    pub fn replay() -> EntryMeter {
        // The planted canary starts it as a command's: a delta whose walk
        // passes the ceiling is refused at boot.
        if cfg!(inf_canary_replay_meter_refuses) {
            return EntryMeter { left: PATH_WALK_ENTRIES_MAX, spent: Spent::Refuses };
        }
        EntryMeter { left: u64::MAX, spent: Spent::Counts }
    }

    /// What is left, for [`eval`]'s debug re-run alone: the re-run starts
    /// from what the first run started with, and the caller's meter is
    /// charged once.
    #[cfg(debug_assertions)]
    pub(crate) fn scratch(&self) -> EntryMeter {
        EntryMeter { left: self.left, spent: self.spent }
    }

    /// Entries a charge may still spend.
    pub fn left(&self) -> u64 {
        self.left
    }

    /// Entries a walk may pass ahead of its charge: what is left, so the
    /// charge past it is refused, and any number where none is.
    pub(crate) fn reach(&self) -> u64 {
        match self.spent {
            Spent::Refuses if !cfg!(inf_canary_path_meter_off) => self.left,
            Spent::Refuses | Spent::Counts => u64::MAX,
        }
    }

    /// The last byte of a buffer, now `begin` long, that a writer ahead of
    /// its charge may reach: the blocks [`Self::reach`] pays for.
    pub(crate) fn reach_end(&self, begin: usize) -> usize {
        let blocks = usize::try_from(self.reach()).unwrap_or(usize::MAX);
        begin.saturating_add(blocks.saturating_mul(ENTRY_COMPARE_BYTES))
    }

    /// Spends `entries`, or refuses and spends nothing.
    #[inline]
    pub(crate) fn charge(&mut self, entries: u64) -> Result<(), EvalError> {
        // The planted canary spends nothing; every refused row must go red.
        if cfg!(inf_canary_path_meter_off) {
            return Ok(());
        }
        match (self.left.checked_sub(entries), self.spent) {
            (Some(left), Spent::Refuses | Spent::Counts) => self.left = left,
            (None, Spent::Refuses) => return Err(EvalError::TooManyEntries),
            (None, Spent::Counts) => self.left = 0,
        }
        Ok(())
    }
}

/// A key search's charge, a local of its loop: an entry passed costs a
/// register's subtraction where a charge of the meter is a store. Its end is
/// [`EntryMeter::spend`], which spends what a charge an entry spends and
/// refuses where that refuses. Lent, and never copied, as the meter is.
#[derive(Debug)]
#[must_use]
pub(crate) struct SearchCharge {
    reach: u64,
    left: u64,
    /// What an entry's compare charges, its length the key's.
    compared: u64,
    refused: bool,
}

impl SearchCharge {
    /// An entry passed, its key of the searched length or not; none when the
    /// meter cannot pay for it.
    #[inline(always)]
    pub(crate) fn pass(&mut self, same_length: bool) -> Option<()> {
        // Two branches, not a chosen charge: an entry of another length is
        // the common one, and its charge is a constant.
        if same_length { self.take(self.compared) } else { self.take(1) }
    }

    /// The key table's entry passed, where a needle's id is resolved.
    #[cfg(feature = "doc-intern-keys")]
    pub(crate) fn pass_table(&mut self, same_length: bool) -> Option<()> {
        self.take(table_charge(if same_length { self.compared } else { 1 }))
    }

    #[inline(always)]
    fn take(&mut self, entries: u64) -> Option<()> {
        match self.left.checked_sub(entries) {
            Some(left) => {
                self.left = left;
                Some(())
            }
            None => {
                self.refused = true;
                None
            }
        }
    }

    /// Whether the search was refused an entry.
    #[inline(always)]
    pub(crate) fn is_refused(&self) -> bool {
        self.refused
    }
}

impl EntryMeter {
    /// The charge of a search for a key of `key_bytes`.
    #[inline]
    pub(crate) fn search(&self, key_bytes: usize) -> SearchCharge {
        let reach = self.reach();
        SearchCharge { reach, left: reach, compared: compare_charge(key_bytes), refused: false }
    }

    /// Spends what a search passed, and refuses as it was refused.
    #[inline]
    pub(crate) fn spend(&mut self, search: SearchCharge) -> Result<(), EvalError> {
        self.charge(search.reach.abs_diff(search.left))?;
        if search.refused { Err(EvalError::TooManyEntries) } else { Ok(()) }
    }
}

// ---- the charge rule: what one selection passes (ADR-0217 D6) -----------------

/// What a compare of `compared_bytes` charges: its blocks, and one when it
/// reads none. A key search's covers its entry too.
pub(crate) fn compare_charge(compared_bytes: usize) -> u64 {
    blocks_of(compared_bytes).max(1)
}

/// What a copy of `bytes` charges.
pub(crate) fn blocks_of(bytes: usize) -> u64 {
    bytes.div_ceil(ENTRY_COMPARE_BYTES) as u64
}

/// What `added` bytes charge behind the `written` a buffer holds: ⌈b/64⌉ for
/// b bytes in all, however many copies write them.
pub(crate) fn append_charge(written: usize, added: usize) -> u64 {
    blocks_of(written.saturating_add(added)).saturating_sub(blocks_of(written))
}

/// What a walk of a document's key table charges for the entries it passes
/// (ADR-0038 D5): one each, with a compare's blocks where it compares.
#[inline(always)]
pub(crate) fn table_charge(entries: u64) -> u64 {
    // The planted canary walks the table free.
    if cfg!(inf_canary_table_walk_free) { 0 } else { entries }
}

/// `Child(key)`: the entry's ordinal beside its value, each entry the search
/// passes charged with its compare.
#[allow(clippy::disallowed_methods, reason = "raw: the search charges each entry it passes")]
fn select_child<'a>(
    object: MatchObj<'a>,
    key: &[u8],
    meter: &mut EntryMeter,
) -> Result<Option<(u32, MatchValue<'a>)>, EvalError> {
    object.find(key, meter)
}

/// An object's next value for a selection that reads no key, each entry
/// charged as it is yielded.
#[inline]
#[allow(clippy::disallowed_methods, reason = "raw: each entry passed is charged")]
fn next_value<'a>(
    entries: &mut MatchObjIter<'a>,
    meter: &mut EntryMeter,
) -> Result<Option<MatchValue<'a>>, EvalError> {
    entries.next_value(meter)
}

/// `Index(i)`: a negative one adds the length (the RedisJSON rule), charged
/// beside its element's ordinal.
fn select_index<'a>(
    array: MatchArr<'a>,
    index: i64,
    meter: &mut EntryMeter,
) -> Result<Option<(u32, MatchValue<'a>)>, EvalError> {
    let ordinal = match u64::try_from(index) {
        Ok(ordinal) => ordinal,
        Err(_) => match array.len(meter)?.checked_add_signed(index) {
            Some(ordinal) => ordinal,
            None => return Ok(None),
        },
    };
    let value = array.index(ordinal, meter)?;
    // A found ordinal is below an element count, which is a `u32`.
    Ok(value.and_then(|value| Some((u32::try_from(ordinal).ok()?, value))))
}

/// A read's matches, each one's value in raw order (ADR-0217 D3): a value is
/// its item's view, so no reader walks to a match again.
pub struct Evaluation<'a> {
    kept: Kept<'a>,
}

enum Kept<'a> {
    /// What a path of one value names, kept in place: no list is made for it.
    One(Option<MatchValue<'a>>),
    Listed(Vec<MatchValue<'a>>),
}

impl<'a> Evaluation<'a> {
    pub fn len(&self) -> usize {
        self.values().len()
    }

    pub fn is_empty(&self) -> bool {
        self.values().is_empty()
    }

    #[inline]
    pub fn values(&self) -> &[MatchValue<'a>] {
        match &self.kept {
            Kept::One(value) => value.as_slice(),
            Kept::Listed(values) => values,
        }
    }
}

impl core::fmt::Debug for Evaluation<'_> {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(f, "Evaluation({} values)", self.len())
    }
}

/// A mutation's matches: each one's location path and its value.
#[derive(Debug)]
pub struct Located<'a> {
    pub matches: Matches,
    pub values: Vec<MatchValue<'a>>,
}

/// What a walk keeps of its matches. Walks that keep differently share every
/// selection and every charge (ADR-0217 D5).
trait Recorder<'a> {
    /// A frame is entered by `step`, or by none when it stays on its node.
    fn enter(&mut self, step: Option<u32>);
    /// A frame that pushed a step is left.
    fn leave(&mut self);
    fn record(
        &mut self,
        value: MatchValue<'a>,
        step: Option<u32>,
        cap: u32,
    ) -> Result<(), EvalError>;
    /// A second walk of one program over one document kept the same.
    #[cfg(debug_assertions)]
    fn assert_same(&self, again: &Self);
}

/// A read's: each match's value and no path.
#[derive(Default)]
struct Values<'a> {
    kept: Vec<MatchValue<'a>>,
    /// The planted canary keeps each value one place late, its first twice
    /// and its last dropped: the count and the spend hold, the identities do
    /// not.
    #[cfg(inf_canary_path_read_shift)]
    late: Option<MatchValue<'a>>,
}

impl<'a> Recorder<'a> for Values<'a> {
    fn enter(&mut self, _step: Option<u32>) {}

    fn leave(&mut self) {}

    fn record(
        &mut self,
        value: MatchValue<'a>,
        _step: Option<u32>,
        cap: u32,
    ) -> Result<(), EvalError> {
        if self.kept.len() >= cap as usize {
            return Err(EvalError::TooManyMatches);
        }
        #[cfg(inf_canary_path_read_shift)]
        let value = self.late.replace(value).unwrap_or(value);
        self.kept.push(value);
        Ok(())
    }

    #[cfg(debug_assertions)]
    fn assert_same(&self, again: &Self) {
        assert_same_values(&self.kept, &again.kept);
    }
}

/// The read by hops': its one match, in place.
#[derive(Default)]
struct One<'a>(Option<MatchValue<'a>>);

impl<'a> Recorder<'a> for One<'a> {
    fn enter(&mut self, _step: Option<u32>) {}

    fn leave(&mut self) {}

    fn record(
        &mut self,
        value: MatchValue<'a>,
        _step: Option<u32>,
        cap: u32,
    ) -> Result<(), EvalError> {
        if cap == 0 {
            return Err(EvalError::TooManyMatches);
        }
        self.0 = Some(value);
        Ok(())
    }

    #[cfg(debug_assertions)]
    fn assert_same(&self, again: &Self) {
        assert_same_values(self.0.as_slice(), again.0.as_slice());
    }
}

/// The location paths: the open frames' steps and the matches' so far.
#[derive(Default)]
struct Trail {
    path: Vec<u32>,
    matches: Matches,
}

impl<'a> Recorder<'a> for Trail {
    fn enter(&mut self, step: Option<u32>) {
        self.path.extend(step);
    }

    fn leave(&mut self) {
        self.path.pop();
    }

    fn record(
        &mut self,
        _value: MatchValue<'a>,
        step: Option<u32>,
        cap: u32,
    ) -> Result<(), EvalError> {
        self.matches.record(&self.path, step, cap)
    }

    #[cfg(debug_assertions)]
    fn assert_same(&self, again: &Self) {
        debug_assert_eq!(self.matches, again.matches, "evaluation is deterministic (L7)");
    }
}

/// The located walk's: both.
#[derive(Default)]
struct Placed<'a> {
    trail: Trail,
    values: Vec<MatchValue<'a>>,
}

impl<'a> Recorder<'a> for Placed<'a> {
    fn enter(&mut self, step: Option<u32>) {
        Recorder::enter(&mut self.trail, step);
    }

    fn leave(&mut self) {
        Recorder::leave(&mut self.trail);
    }

    fn record(
        &mut self,
        value: MatchValue<'a>,
        step: Option<u32>,
        cap: u32,
    ) -> Result<(), EvalError> {
        self.trail.record(value, step, cap)?;
        self.values.push(value);
        Ok(())
    }

    #[cfg(debug_assertions)]
    fn assert_same(&self, again: &Self) {
        Recorder::assert_same(&self.trail, &again.trail);
        assert_same_values(&self.values, &again.values);
    }
}

#[cfg(debug_assertions)]
#[allow(
    clippy::disallowed_methods,
    reason = "raw: the re-run's identities, O(1) and reading no entry"
)]
fn assert_same_values(kept: &[MatchValue<'_>], again: &[MatchValue<'_>]) {
    debug_assert_eq!(kept.len(), again.len(), "a re-run matches as many");
    for (value, twin) in kept.iter().zip(again) {
        debug_assert_eq!(value.ident(), twin.ident(), "a re-run matches the same places (L7)");
    }
}

/// The match set: location paths flattened into one arena (no per-match
/// allocation). Raw order is the frozen program order (ADR-0217 D4);
/// [`Matches::canonical`] derives the document-order view §3.4 R5
/// consumes.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Matches {
    steps: Vec<u32>,
    spans: Vec<Span>,
}

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
struct Span {
    at: u32,
    len: u16,
}

impl Matches {
    pub fn len(&self) -> usize {
        self.spans.len()
    }

    #[cfg(any(test, fuzzing, feature = "test-support"))]
    pub fn is_empty(&self) -> bool {
        self.spans.is_empty()
    }

    /// Location path of match `i`, in raw (program) order.
    pub fn get(&self, i: usize) -> &[u32] {
        let span = self.spans[i];
        &self.steps[span.at as usize..span.at as usize + span.len as usize]
    }

    #[cfg(any(test, fuzzing, feature = "test-support"))]
    pub fn iter(&self) -> impl Iterator<Item = &[u32]> {
        (0..self.len()).map(|i| self.get(i))
    }

    /// Document-order view (§3.4 R5): match ids sorted by location path
    /// (lexicographic — document order on both physical forms),
    /// deduplicated, plus the ancestor/descendant overlap verdict the
    /// mutation planner branches on. Overlap detection is an adjacent
    /// prefix check: in lexicographic order every strict ancestor sorts
    /// immediately into its descendant run.
    #[allow(
        clippy::cast_possible_truncation,
        reason = "bound: record refuses growth when spans.len() >= its u32 cap; spans is private"
    )]
    pub fn canonical(&self) -> CanonicalMatches {
        let mut ids: Vec<u32> = (0..self.spans.len() as u32).collect();
        ids.sort_by(|&a, &b| self.get(a as usize).cmp(self.get(b as usize)));
        ids.dedup_by(|&mut a, &mut b| self.get(a as usize) == self.get(b as usize));
        let mut any_overlap = false;
        for pair in ids.windows(2) {
            let shorter = self.get(pair[0] as usize);
            let longer = self.get(pair[1] as usize);
            if longer.len() > shorter.len() && &longer[..shorter.len()] == shorter {
                any_overlap = true;
                break;
            }
        }
        CanonicalMatches { ids, any_overlap }
    }

    fn record(&mut self, path: &[u32], step: Option<u32>, cap: u32) -> Result<(), EvalError> {
        if self.spans.len() >= cap as usize {
            return Err(EvalError::TooManyMatches);
        }
        let len = path.len().checked_add(usize::from(step.is_some()));
        let len = len.and_then(|len| u16::try_from(len).ok()).ok_or(EvalError::TooManyMatches)?;
        let at = u32::try_from(self.steps.len()).map_err(|_| EvalError::TooManyMatches)?;
        at.checked_add(u32::from(len)).ok_or(EvalError::TooManyMatches)?;
        self.steps.extend_from_slice(path);
        if let Some(s) = step {
            self.steps.push(s);
        }
        self.spans.push(Span { at, len });
        Ok(())
    }
}

/// [`Matches::canonical`]'s result: ids into the raw set, document
/// order, deduplicated.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CanonicalMatches {
    pub ids: Vec<u32>,
    pub any_overlap: bool,
}

/// One live frame: `op_at` applies to `node`; selections continue at
/// `next_pc`. `stepped` marks whether entering this frame pushed one
/// step onto the shared path trail.
struct Frame<'a> {
    op_at: u32,
    next_pc: u32,
    node: MatchValue<'a>,
    stepped: bool,
    progress: Progress<'a>,
}

enum Progress<'a> {
    Fresh,
    /// One-shot op already fired.
    Done,
    Obj {
        it: MatchObjIter<'a>,
        next_ord: u32,
    },
    Arr {
        it: MatchArrIter<'a>,
        next_ord: u32,
    },
    /// A slice of a positive step: one pass from the array's start, entry
    /// `ord` next; the bounds are ordinals, `u32::MAX` past every array.
    SliceForward {
        it: MatchArrIter<'a>,
        ord: u32,
        next: u32,
        stop: u32,
        step: u32,
    },
    /// A slice of a negative step: each element indexed from the start.
    SliceBackward {
        next: i64,
        stop: i64,
        step: i64,
    },
    Union {
        member: u8,
    },
    /// Descend: the self item was emitted; children iterate below.
    DescendObj {
        it: MatchObjIter<'a>,
        next_ord: u32,
    },
    DescendArr {
        it: MatchArrIter<'a>,
        next_ord: u32,
    },
}

/// A produced work item: apply the op at `pc` to `node` (`pc == end`
/// means `node` is a match); `cont` is that op's continuation.
struct Item<'a> {
    node: MatchValue<'a>,
    pc: u32,
    cont: u32,
    step: Option<u32>,
}

/// Immutable bytes borrowed only from a validated, size-bounded program.
/// Carry the slice into the walker without reloading its Vec on each node.
#[derive(Clone, Copy)]
struct ProgramView<'a> {
    bytes: &'a [u8],
}

impl<'a> ProgramView<'a> {
    fn new(program: &'a PathProgram) -> Self {
        Self { bytes: program.as_bytes() }
    }

    fn filtered(path: &'a FilterPath) -> Self {
        Self { bytes: path.op_bytes() }
    }

    /// The filter the op at `op_at` names, when it is a `Filter(k)`.
    fn filter_at(self, op_at: u32) -> Option<FilterIndex> {
        filter_operand(self.bytes, op_at as usize).map(FilterIndex)
    }
}

/// A read's evaluation: each match's value, every selection charged to the
/// command's `meter` (ADR-0217 D3, D6). A path of one value is read by its
/// hops ([`SinglePath::read`]), any other by the frame walk. The class is
/// read off the program here; an owner that evaluates one program many times
/// keeps it ([`ClassedPath::eval`]).
pub fn eval<'a>(
    program: &PathProgram,
    root: MatchValue<'a>,
    limits: &EvalLimits,
    meter: &mut EntryMeter,
) -> Result<Evaluation<'a>, EvalError> {
    match program.simple_steps() {
        Some(steps) => eval_single(&SinglePath { steps }, root, limits, meter),
        None => eval_frames(program, root, limits, meter),
    }
}

impl ClassedPath {
    /// [`eval`] by the class this path keeps: its program is not read for it.
    pub fn eval<'a>(
        &self,
        root: MatchValue<'a>,
        limits: &EvalLimits,
        meter: &mut EntryMeter,
    ) -> Result<Evaluation<'a>, EvalError> {
        match self.single() {
            Some(single) => eval_single(&single, root, limits, meter),
            None => eval_frames(self.program(), root, limits, meter),
        }
    }
}

/// The read by hops, its one match under the caller's cap.
#[inline]
fn eval_single<'a>(
    single: &SinglePath<'_>,
    root: MatchValue<'a>,
    limits: &EvalLimits,
    meter: &mut EntryMeter,
) -> Result<Evaluation<'a>, EvalError> {
    let kept: One<'a> =
        held_to_a_rerun(meter, |meter, kept: &mut One<'a>| match single.read(root, meter)? {
            Some(value) => kept.record(value, None, limits.max_matches),
            None => Ok(()),
        })?;
    Ok(Evaluation { kept: Kept::One(kept.0) })
}

/// The frame walk's read, of any program: what a read by hops is held to.
/// Apart from [`eval`], so a path of one value pays for none of its state.
#[inline(never)]
fn eval_frames<'a>(
    program: &PathProgram,
    root: MatchValue<'a>,
    limits: &EvalLimits,
    meter: &mut EntryMeter,
) -> Result<Evaluation<'a>, EvalError> {
    let view = ProgramView::new(program);
    let kept: Values<'a> = run(view, root, limits, meter, &mut NoFilter)?;
    Ok(Evaluation { kept: Kept::Listed(kept.kept) })
}

/// A filter path's read (ADR-0246 D3): [`eval`]'s walk, each `Filter(k)`
/// op's candidates judged by `filters` and each test's fuel charged to
/// `meter`. A stop leaves no partial match set.
pub fn eval_filtered<'a, F: NodeFilter>(
    path: &FilterPath,
    root: MatchValue<'a>,
    limits: &EvalLimits,
    meter: &mut EntryMeter,
    filters: &mut F,
) -> Result<Evaluation<'a>, FilteredError> {
    let view = ProgramView::filtered(path);
    let kept: Values<'a> = run(view, root, limits, meter, &mut Charged(filters))?;
    Ok(Evaluation { kept: Kept::Listed(kept.kept) })
}

/// A mutation's: each match's value and its location path, the step stream
/// the DST fleet compares (ADR-0217 D5). It selects and charges as [`eval`]
/// does.
pub fn eval_located<'a>(
    program: &PathProgram,
    root: MatchValue<'a>,
    limits: &EvalLimits,
    meter: &mut EntryMeter,
) -> Result<Located<'a>, EvalError> {
    let view = ProgramView::new(program);
    let kept: Placed<'a> = run(view, root, limits, meter, &mut NoFilter)?;
    Ok(Located { matches: kept.trail.matches, values: kept.values })
}

/// A filter path's located walk, `apply_filtered`'s.
pub(crate) fn eval_located_filtered<'a, F: NodeFilter>(
    path: &FilterPath,
    root: MatchValue<'a>,
    limits: &EvalLimits,
    meter: &mut EntryMeter,
    filters: &mut F,
) -> Result<Located<'a>, FilteredError> {
    let view = ProgramView::filtered(path);
    let kept: Placed<'a> = run(view, root, limits, meter, &mut Charged(filters))?;
    Ok(Located { matches: kept.trail.matches, values: kept.values })
}

/// One whole frame walk, its re-run beside it.
fn run<'a, R: Recorder<'a> + Default, J: Judge>(
    program: ProgramView<'_>,
    root: MatchValue<'a>,
    limits: &EvalLimits,
    meter: &mut EntryMeter,
    judge: &mut J,
) -> Result<R, J::Stop> {
    held_to_a_rerun(meter, |meter, kept| walk(program, root, limits, meter, kept, judge))
}

/// A walk by `once`. In debug builds it runs twice, and the two agree in
/// their end, their spend and what they kept: the determinism invariant,
/// absent from release hot paths (ADR-0217 D5). A filter's tests run in
/// both, and a test is pure, so both spend alike (ADR-0246 I9).
#[inline]
fn held_to_a_rerun<'a, R: Recorder<'a> + Default, E: core::fmt::Debug + PartialEq>(
    meter: &mut EntryMeter,
    mut once: impl FnMut(&mut EntryMeter, &mut R) -> Result<(), E>,
) -> Result<R, E> {
    #[cfg(debug_assertions)]
    #[allow(clippy::disallowed_methods, reason = "meter: the debug re-run's own (ADR-0217 D6)")]
    let mut scratch = meter.scratch();
    let mut kept = R::default();
    let ended = once(meter, &mut kept);
    #[cfg(debug_assertions)]
    {
        let mut again = R::default();
        let end_again = once(&mut scratch, &mut again);
        debug_assert_eq!(ended, end_again, "a re-run ends as the first run did");
        debug_assert_eq!(meter.left, scratch.left, "a re-run spends what the first run spent");
        kept.assert_same(&again);
    }
    ended.map(|()| kept)
}

fn walk<'a, R: Recorder<'a>, J: Judge>(
    program: ProgramView<'_>,
    root: MatchValue<'a>,
    limits: &EvalLimits,
    meter: &mut EntryMeter,
    kept: &mut R,
    judge: &mut J,
) -> Result<(), J::Stop> {
    let end = program_end(program);
    let mut stack = Vec::new();
    consume(root_item(program, root), &mut stack, kept, end, limits)?;
    while let Some(top) = stack.last_mut() {
        match advance(top, program, meter)? {
            Some(item) => {
                if judge.keeps(program, top.op_at, item.node, meter)? {
                    consume(item, &mut stack, kept, end, limits)?;
                }
            }
            None => {
                if top.stepped {
                    kept.leave();
                }
                stack.pop();
            }
        }
    }
    Ok(())
}

/// The Root op (offset 2) selects the root node once, and no node counts.
fn root_item<'a>(program: ProgramView<'_>, root: MatchValue<'a>) -> Item<'a> {
    Item { node: root, pc: 3, cont: cont_of(program, 3), step: None }
}

/// Record a finished item as a match, or push its frame.
fn consume<'a, R: Recorder<'a>>(
    item: Item<'a>,
    stack: &mut Vec<Frame<'a>>,
    kept: &mut R,
    end: u32,
    limits: &EvalLimits,
) -> Result<(), EvalError> {
    if item.pc == end {
        return kept.record(item.node, item.step, limits.max_matches);
    }
    kept.enter(item.step);
    stack.push(Frame {
        op_at: item.pc,
        next_pc: item.cont,
        node: item.node,
        stepped: item.step.is_some(),
        progress: Progress::Fresh,
    });
    Ok(())
}

/// Fixed hot capacity of [`VisitFrames`]. The live spine is one frame
/// per op application root-to-current (plus one per document level
/// under `..`), so 16 covers every realistic predicate path without
/// touching the heap; deeper walks spill (correctness path, not the
/// M4.5-S08 zero-allocation eval path).
const VISIT_FRAMES_HOT: usize = 16;

/// Frame storage for [`eval_visit`]'s general walk: a fixed hot array
/// (stack-resident — the S08 zero-allocation requirement) with heap
/// spill past realistic depth. Constructed only when a walk actually
/// needs frames — simple chains take the [`visit_simple`] lane and
/// never pay the array fill (the perf profile made the fill ~18% of a
/// two-leaf predicate eval before this split).
struct VisitFrames<'a> {
    hot: [Frame<'a>; VISIT_FRAMES_HOT],
    hot_len: usize,
    spill: Vec<Frame<'a>>,
}

impl<'a> VisitFrames<'a> {
    fn new() -> VisitFrames<'a> {
        let dummy = || Frame {
            op_at: 0,
            next_pc: 0,
            node: MatchValue::Null,
            stepped: false,
            progress: Progress::Fresh,
        };
        VisitFrames { hot: core::array::from_fn(|_| dummy()), hot_len: 0, spill: Vec::new() }
    }

    fn push(&mut self, frame: Frame<'a>) {
        // The spine is bounded: ≤ 2 frames per segment level (a union
        // frame plus its member's frame) plus one per document level
        // under `..` — all format-capped, so spill growth is finite (L9).
        debug_assert!(
            self.hot_len + self.spill.len() < 2 * super::SEGMENTS_MAX + crate::limits::DEPTH_MAX,
            "frame spine exceeds the segment + document-depth bound"
        );
        if self.hot_len < VISIT_FRAMES_HOT {
            self.hot[self.hot_len] = frame;
            self.hot_len += 1;
        } else {
            self.spill.push(frame);
        }
    }

    fn pop_discard(&mut self) {
        if !self.spill.is_empty() {
            self.spill.pop();
            return;
        }
        debug_assert!(self.hot_len > 0, "pop on an empty frame stack");
        self.hot_len -= 1;
    }

    fn last_mut(&mut self) -> Option<&mut Frame<'a>> {
        if !self.spill.is_empty() {
            return self.spill.last_mut();
        }
        if self.hot_len == 0 {
            return None;
        }
        Some(&mut self.hot[self.hot_len - 1])
    }
}

/// How a [`eval_visit`] walk ended.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum VisitEnd {
    /// Every match was delivered.
    Complete,
    /// The visitor broke early.
    Stopped,
    /// The node budget ran out, the whole of it used: a predicate eval
    /// either completes within fuel or the caller surfaces the typed fuel
    /// error (ADR-0079 D6).
    Exhausted,
    /// The caller's meter refused a selection, whatever fuel is left
    /// (ADR-0217 D11).
    EntriesSpent,
}

/// [`eval_visit`]'s result: how the walk ended plus the nodes it
/// consumed, the caller's fuel charge.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct VisitOutcome {
    pub end: VisitEnd,
    pub nodes_visited: u64,
}

/// Streaming evaluation (M4.5-S08): every match is handed to `on_match`
/// as a live view, with the caller's meter to read it by, instead of
/// being recorded as a location path — the predicate VM tests values
/// existentially and never materializes the match set (no `Evaluation`, no
/// step trail).
/// Selector semantics and charges are [`advance`], the same core the
/// recorded walks drive, so this cannot diverge from the frozen order/dedup rules
/// (ADR-0217 D4) — this loop differs only in match
/// delivery and storage discipline; plain `Child`/`Index` chains take
/// the established ADR-0043 D1 simple lane ([`visit_simple`]) with
/// identical accounting. Matches stream in raw program order,
/// duplicates included ([`Matches::canonical`] is where dedup lives);
/// existential consumers are insensitive to both. The `max_matches`
/// cap does not apply — nothing accumulates; the node budget and the
/// meter are the bounds (ADR-0217 D11). Zero heap allocation up to a
/// [`VISIT_FRAMES_HOT`]-deep frame spine; deeper general walks spill.
pub fn eval_visit<'a, F>(
    program: &PathProgram,
    root: MatchValue<'a>,
    budget_nodes: u64,
    meter: &mut EntryMeter,
    on_match: F,
) -> VisitOutcome
where
    F: FnMut(MatchValue<'a>, &mut EntryMeter) -> ControlFlow<()>,
{
    match program.simple_steps() {
        Some(steps) => visit_simple(steps, root, budget_nodes, meter, on_match),
        None => visit_frames(program, root, budget_nodes, meter, on_match),
    }
}

/// The general lane: the recorded walk's loop over [`VisitFrames`]. It takes a
/// `PathProgram`, which holds no filter op, so it has no [`Judge`] to ask.
fn visit_frames<'a, F>(
    program: &PathProgram,
    root: MatchValue<'a>,
    budget_nodes: u64,
    meter: &mut EntryMeter,
    mut on_match: F,
) -> VisitOutcome
where
    F: FnMut(MatchValue<'a>, &mut EntryMeter) -> ControlFlow<()>,
{
    let program = ProgramView::new(program);
    let end = program_end(program);
    let mut frames = VisitFrames::new();
    let mut budget = budget_nodes;
    let mut nodes_visited: u64 = 0;
    let staged = root_item(program, root);
    if stage_visit(staged, &mut frames, end, meter, &mut on_match).is_break() {
        return VisitOutcome { end: VisitEnd::Stopped, nodes_visited };
    }
    loop {
        let Some(top) = frames.last_mut() else {
            return VisitOutcome { end: VisitEnd::Complete, nodes_visited };
        };
        let item = match advance(top, program, meter) {
            Ok(Some(item)) => item,
            Ok(None) => {
                frames.pop_discard();
                continue;
            }
            Err(refused) => return refused_visit(refused, nodes_visited),
        };
        if budget == 0 {
            debug_assert_eq!(nodes_visited, budget_nodes, "exhaustion consumes the exact budget");
            return VisitOutcome { end: VisitEnd::Exhausted, nodes_visited };
        }
        budget -= 1;
        nodes_visited += 1;
        if stage_visit(item, &mut frames, end, meter, &mut on_match).is_break() {
            return VisitOutcome { end: VisitEnd::Stopped, nodes_visited };
        }
    }
}

/// A refused selection ends the visit apart from its fuel. A visit records
/// no match, so the match cap is no end of its.
fn refused_visit(refused: EvalError, nodes_visited: u64) -> VisitOutcome {
    match refused {
        EvalError::TooManyEntries | EvalError::TooManyMatches => {
            VisitOutcome { end: VisitEnd::EntriesSpent, nodes_visited }
        }
    }
}

/// One hop of a `Child`/`Index` chain: the value a step selects below `node`,
/// or none, charged by the evaluator's own searches. Every walk of such a
/// chain takes it, so the charge rule and the search have one copy.
#[inline]
fn hop<'a>(
    step: SimpleStep<'_>,
    node: MatchValue<'a>,
    meter: &mut EntryMeter,
) -> Result<Option<MatchValue<'a>>, EvalError> {
    let found = match (step, node) {
        (SimpleStep::Child(key), MatchValue::Obj(object)) => select_child(object, key, meter)?,
        (SimpleStep::Index(index), MatchValue::Arr(array)) => select_index(array, index, meter)?,
        (
            SimpleStep::Child(_) | SimpleStep::Index(_),
            MatchValue::Null
            | MatchValue::Bool(_)
            | MatchValue::I64(_)
            | MatchValue::F64(_)
            | MatchValue::Str(_)
            | MatchValue::Obj(_)
            | MatchValue::Arr(_),
        ) => None,
    };
    Ok(found.map(|(_, child)| child))
}

impl SinglePath<'_> {
    /// The value the path names below `root`, or none: the frame walk's one
    /// match, its charge and its stop, with no frame and no list. No match
    /// cap applies; a caller that has one holds it.
    pub fn read<'a>(
        &self,
        root: MatchValue<'a>,
        meter: &mut EntryMeter,
    ) -> Result<Option<MatchValue<'a>>, EvalError> {
        let mut node = root;
        for step in self.steps.clone() {
            let before = meter.left;
            let child = hop(step, node, meter);
            // The planted canary reads every entry free.
            if cfg!(inf_canary_single_uncharged) {
                meter.left = before;
            }
            let Some(child) = child? else { return Ok(None) };
            node = child;
        }
        Ok(Some(node))
    }
}

/// The ADR-0043 D1 lane for `Child`/`Index` chains: direct cursor hops,
/// no frames, no op re-decode — at most one match by construction.
/// Accounting is item-for-item what the general loop would do (each
/// successful hop is the one item [`advance`] would produce, checked
/// against the budget before it is consumed); `charge_tests` pins the
/// equivalence across both lanes, at every budget and every limit.
fn visit_simple<'a, F>(
    steps: SimpleSteps<'_>,
    root: MatchValue<'a>,
    budget_nodes: u64,
    meter: &mut EntryMeter,
    mut on_match: F,
) -> VisitOutcome
where
    F: FnMut(MatchValue<'a>, &mut EntryMeter) -> ControlFlow<()>,
{
    let mut node = root;
    let mut budget = budget_nodes;
    let mut nodes_visited: u64 = 0;
    for step in steps {
        let child = match hop(step, node, meter) {
            Ok(Some(child)) => child,
            // A failed hop is an empty match set — no item was produced, so
            // no node counts (the general loop's accounting, exactly).
            Ok(None) => return VisitOutcome { end: VisitEnd::Complete, nodes_visited },
            Err(refused) => return refused_visit(refused, nodes_visited),
        };
        if budget == 0 {
            debug_assert_eq!(nodes_visited, budget_nodes, "exhaustion consumes the exact budget");
            return VisitOutcome { end: VisitEnd::Exhausted, nodes_visited };
        }
        budget -= 1;
        nodes_visited += 1;
        node = child;
    }
    let end = if on_match(node, meter).is_break() { VisitEnd::Stopped } else { VisitEnd::Complete };
    VisitOutcome { end, nodes_visited }
}

/// Deliver a finished item to the visitor, or push its frame. The step
/// trail the recorded walk keeps does not exist here — no caller reads location
/// paths, so `stepped` is dead weight kept false.
fn stage_visit<'a, F>(
    item: Item<'a>,
    frames: &mut VisitFrames<'a>,
    end: u32,
    meter: &mut EntryMeter,
    on_match: &mut F,
) -> ControlFlow<()>
where
    F: FnMut(MatchValue<'a>, &mut EntryMeter) -> ControlFlow<()>,
{
    if item.pc == end {
        return on_match(item.node, meter);
    }
    frames.push(Frame {
        op_at: item.pc,
        next_pc: item.cont,
        node: item.node,
        stepped: false,
        progress: Progress::Fresh,
    });
    ControlFlow::Continue(())
}

/// Continuation of the op at `pc` (== `end` when `pc` is the last op).
#[allow(
    clippy::cast_possible_truncation,
    reason = "bound: ProgramView borrows PathProgram's validated u16::MAX-bounded bytes; \
              read_op returns at or before its end, including the complete union member region"
)]
fn cont_of(program: ProgramView<'_>, pc: u32) -> u32 {
    let bytes = program.bytes;
    if pc as usize >= bytes.len() {
        return bytes.len() as u32;
    }
    read_op(bytes, pc as usize).1 as u32
}

#[allow(
    clippy::cast_possible_truncation,
    reason = "bound: ProgramView borrows only PathProgram's validated u16::MAX-bounded bytes"
)]
fn program_end(program: ProgramView<'_>) -> u32 {
    program.bytes.len() as u32
}

/// Advance one frame by one selection, charged before it is handed on.
/// `None` ⇒ the frame is exhausted.
fn advance<'a>(
    frame: &mut Frame<'a>,
    program: ProgramView<'_>,
    meter: &mut EntryMeter,
) -> Result<Option<Item<'a>>, EvalError> {
    let (op, _) = read_op(program.bytes, frame.op_at as usize);
    match op {
        Op::Child(key) => {
            if !take_once(frame) {
                return Ok(None);
            }
            let MatchValue::Obj(object) = frame.node else { return Ok(None) };
            let found = select_child(object, key, meter)?;
            Ok(found.map(|(ord, value)| child_item(frame, program, value, ord)))
        }
        Op::Index(index) => {
            if !take_once(frame) {
                return Ok(None);
            }
            let MatchValue::Arr(array) = frame.node else { return Ok(None) };
            let found = select_index(array, index, meter)?;
            Ok(found.map(|(ord, value)| child_item(frame, program, value, ord)))
        }
        // A filter's candidates; the walk's judge tests each.
        Op::ChildAny | Op::Filter(_) => advance_child_any(frame, program, meter),
        Op::Slice(spec) => advance_slice(frame, program, &spec, meter),
        Op::Union(u) => {
            let member = match &frame.progress {
                Progress::Fresh => 0,
                Progress::Union { member } => *member,
                Progress::Done
                | Progress::Obj { .. }
                | Progress::Arr { .. }
                | Progress::SliceForward { .. }
                | Progress::SliceBackward { .. }
                | Progress::DescendObj { .. }
                | Progress::DescendArr { .. } => return Ok(None),
            };
            if member == u.count {
                return Ok(None);
            }
            meter.charge(1)?;
            frame.progress = Progress::Union { member: member + 1 };
            // The member op applies to this same node; its continuation
            // is past the whole union (ADR-0217 D4 member order).
            let pc = union_member_pc(&u, member);
            Ok(Some(Item { node: frame.node, pc, cont: frame.next_pc, step: None }))
        }
        Op::Descend => advance_descend(frame, program, meter),
        Op::Root => unreachable!("Root never becomes a frame"),
    }
}

/// Every walk's step is one plain function. Generic over a judge, it is
/// compiled again in each crate that walks, and its copies share helpers that
/// are then called, not inlined: each item of a filterless walk is handed back
/// through memory once more, 6 to 21 % of the cycles of the measured walks.
type Advance = for<'a> fn(
    &mut Frame<'a>,
    ProgramView<'_>,
    &mut EntryMeter,
) -> Result<Option<Item<'a>>, EvalError>;
const _: Advance = advance;

/// Whether a one-shot op's frame has not fired yet; it has now.
fn take_once(frame: &mut Frame<'_>) -> bool {
    let fresh = matches!(frame.progress, Progress::Fresh);
    frame.progress = Progress::Done;
    fresh
}

#[allow(
    clippy::cast_possible_truncation,
    reason = "bound: union offsets lie in ProgramView's validated u16::MAX-bounded bytes"
)]
fn union_member_pc(union: &super::program::UnionRef<'_>, member: u8) -> u32 {
    union.member_at(member) as u32
}

/// `*`, and a filter's candidates: each entry is one selection.
fn advance_child_any<'a>(
    frame: &mut Frame<'a>,
    program: ProgramView<'_>,
    meter: &mut EntryMeter,
) -> Result<Option<Item<'a>>, EvalError> {
    if let Progress::Fresh = frame.progress {
        frame.progress = match frame.node {
            MatchValue::Obj(o) => Progress::Obj { it: o.entries(), next_ord: 0 },
            MatchValue::Arr(a) => Progress::Arr { it: a.elements(), next_ord: 0 },
            MatchValue::Null
            | MatchValue::Bool(_)
            | MatchValue::I64(_)
            | MatchValue::F64(_)
            | MatchValue::Str(_) => Progress::Done,
        };
    }
    let (value, next_ord) = match &mut frame.progress {
        Progress::Obj { it, next_ord } => (next_value(it, meter)?, next_ord),
        Progress::Arr { it, next_ord } => (it.next(meter)?, next_ord),
        Progress::Fresh
        | Progress::Done
        | Progress::SliceForward { .. }
        | Progress::SliceBackward { .. }
        | Progress::Union { .. }
        | Progress::DescendObj { .. }
        | Progress::DescendArr { .. } => return Ok(None),
    };
    let Some(value) = value else { return Ok(None) };
    let ord = *next_ord;
    *next_ord += 1;
    // The plant: `[*]` steps over an array's last element.
    if cfg!(inf_canary_eval_drops_last_element)
        && let MatchValue::Arr(array) = frame.node
        && array.len(meter)? == u64::from(*next_ord)
    {
        return Ok(None);
    }
    Ok(Some(child_item(frame, program, value, ord)))
}

/// A positive step passes the array once, every entry up to the slice's stop
/// charged, selected or not; a negative one indexes each element.
fn advance_slice<'a>(
    frame: &mut Frame<'a>,
    program: ProgramView<'_>,
    spec: &super::ast::SliceSpec,
    meter: &mut EntryMeter,
) -> Result<Option<Item<'a>>, EvalError> {
    if let Progress::Fresh = frame.progress {
        frame.progress = match frame.node {
            MatchValue::Arr(array) => open_slice(array, spec, meter)?,
            MatchValue::Null
            | MatchValue::Bool(_)
            | MatchValue::I64(_)
            | MatchValue::F64(_)
            | MatchValue::Str(_)
            | MatchValue::Obj(_) => Progress::Done,
        };
    }
    match &mut frame.progress {
        Progress::SliceForward { it, ord, next, stop, step } => {
            while *ord < *stop
                && let Some(value) = it.next(meter)?
            {
                let at = *ord;
                *ord = at.saturating_add(1);
                if at == *next {
                    // Saturating: past the last `u32` is past every array.
                    *next = next.saturating_add(*step);
                    return Ok(Some(child_item(frame, program, value, at)));
                }
            }
            Ok(None)
        }
        Progress::SliceBackward { next, stop, step } => {
            let at = *next;
            if at <= *stop {
                return Ok(None);
            }
            // Saturating: a step of any magnitude lands past `stop`
            // (`i64::MIN <= stop`), so the guard above ends the slice on the
            // next call and keeps `at` inside `[0, len)`.
            *next = at.saturating_add(*step);
            let MatchValue::Arr(array) = frame.node else {
                unreachable!("slice progress on array")
            };
            let found = select_index(array, at, meter)?;
            let (ord, value) = found.expect("resolved slice indices are in range");
            Ok(Some(child_item(frame, program, value, ord)))
        }
        Progress::Fresh
        | Progress::Done
        | Progress::Obj { .. }
        | Progress::Arr { .. }
        | Progress::Union { .. }
        | Progress::DescendObj { .. }
        | Progress::DescendArr { .. } => Ok(None),
    }
}

/// The length is taken, and charged, only for a bound or a step that needs
/// it: a forward slice of non-negative bounds ends where its iterator does.
fn open_slice<'a>(
    array: MatchArr<'a>,
    spec: &super::ast::SliceSpec,
    meter: &mut EntryMeter,
) -> Result<Progress<'a>, EvalError> {
    let backward = spec.step.is_some_and(|step| step < 0);
    let from_end = [spec.start, spec.end].into_iter().flatten().any(|bound| bound < 0);
    // An array's element count is a `u32`.
    let len = match backward || from_end {
        true => i64::try_from(array.len(meter)?).unwrap_or(i64::MAX),
        false => i64::MAX,
    };
    let (next, stop, step) = resolve_slice(spec, len);
    if backward {
        return Ok(Progress::SliceBackward { next, stop, step });
    }
    let ordinal = |bound: i64| u32::try_from(bound).unwrap_or(u32::MAX);
    Ok(Progress::SliceForward {
        it: array.elements(),
        ord: 0,
        next: ordinal(next),
        stop: ordinal(stop),
        step: ordinal(step),
    })
}

/// `..`: the node itself first (pre-order), then each child, one selection
/// each; a child recurses the descend op.
fn advance_descend<'a>(
    frame: &mut Frame<'a>,
    program: ProgramView<'_>,
    meter: &mut EntryMeter,
) -> Result<Option<Item<'a>>, EvalError> {
    let sel_at = frame.op_at + 1;
    let (value, next_ord) = match &mut frame.progress {
        Progress::Fresh => {
            meter.charge(1)?;
            frame.progress = match frame.node {
                MatchValue::Obj(o) => Progress::DescendObj { it: o.entries(), next_ord: 0 },
                MatchValue::Arr(a) => Progress::DescendArr { it: a.elements(), next_ord: 0 },
                MatchValue::Null
                | MatchValue::Bool(_)
                | MatchValue::I64(_)
                | MatchValue::F64(_)
                | MatchValue::Str(_) => Progress::Done,
            };
            let cont = cont_of(program, sel_at);
            return Ok(Some(Item { node: frame.node, pc: sel_at, cont, step: None }));
        }
        Progress::DescendObj { it, next_ord } => (next_value(it, meter)?, next_ord),
        Progress::DescendArr { it, next_ord } => (it.next(meter)?, next_ord),
        Progress::Done
        | Progress::Obj { .. }
        | Progress::Arr { .. }
        | Progress::SliceForward { .. }
        | Progress::SliceBackward { .. }
        | Progress::Union { .. } => return Ok(None),
    };
    let Some(value) = value else { return Ok(None) };
    let ord = *next_ord;
    *next_ord += 1;
    Ok(Some(Item { node: value, pc: frame.op_at, cont: sel_at, step: Some(ord) }))
}

fn child_item<'a>(
    frame: &Frame<'a>,
    program: ProgramView<'_>,
    value: MatchValue<'a>,
    ord: u32,
) -> Item<'a> {
    Item { node: value, pc: frame.next_pc, cont: cont_of(program, frame.next_pc), step: Some(ord) }
}

/// Grammar §4: Python slice index resolution, pinned.
fn resolve_slice(spec: &super::ast::SliceSpec, len: i64) -> (i64, i64, i64) {
    let step = spec.step.unwrap_or(1);
    debug_assert_ne!(step, 0, "validator rejects step 0");
    let resolve = |v: i64| if v < 0 { v + len } else { v };
    if step > 0 {
        let start = spec.start.map(resolve).unwrap_or(0).clamp(0, len);
        let stop = spec.end.map(resolve).unwrap_or(len).clamp(0, len);
        (start, stop, step)
    } else {
        let start = spec.start.map(resolve).unwrap_or(len - 1).clamp(-1, len - 1);
        let stop = spec.end.map(resolve).unwrap_or(-1).clamp(-1, len - 1);
        (start, stop, step)
    }
}

#[cfg(test)]
#[allow(clippy::disallowed_methods, reason = "test-only: each walk starts its own meter")]
mod charge_tests {
    use core::ops::ControlFlow;

    use super::{
        EntryMeter, EvalLimits, PATH_WALK_ENTRIES_MAX, VisitEnd, VisitOutcome, eval_frames,
        eval_visit, visit_frames, visit_simple,
    };
    use crate::cursor::MatchValue;
    use crate::path::{PathProgram, compile};
    use crate::{JsonParser, TapeDoc};

    const TEXT: &[u8] = br#"{"a":0,"b":[[1,2,3],{"c":[4,5]}],"d":{}}"#;

    fn visit(program: &PathProgram, root: MatchValue<'_>, meter: &mut EntryMeter) -> VisitOutcome {
        eval_visit(program, root, u64::MAX, meter, |_, _| ControlFlow::Continue(()))
    }

    /// The simple lane and the frame walk charge one path alike: a key found
    /// and absent, an index from either end and past it, a failed hop.
    #[test]
    fn the_simple_lane_charges_what_the_frame_walk_does() {
        let bytes = JsonParser::new().parse(TEXT).expect("fixture");
        let doc = TapeDoc::from_bytes(&bytes).expect("validates");
        let root = doc.root();
        for (path, charged) in [
            ("$", 0),
            ("$.b", 2),
            ("$.zz", 3),
            ("$.b[0][2]", 2 + 1 + 3),
            ("$.b[-1].c[-2]", 2 + (2 + 2) + 1 + (2 + 1)),
            ("$.b[0][9]", 2 + 1 + 3),
            ("$.b[0][-9].zz", 2 + 1 + 3),
            ("$.a.b", 1),
            ("$.d[0]", 3),
        ] {
            let program = compile(path.as_bytes()).expect("compiles");
            let mut lane = EntryMeter::new();
            assert_eq!(visit(&program, root, &mut lane).end, VisitEnd::Complete, "{path}");
            let mut frames = EntryMeter::new();
            eval_frames(&program, root, &EvalLimits::default(), &mut frames)
                .expect("under the ceiling");
            assert_eq!(PATH_WALK_ENTRIES_MAX - lane.left(), charged, "{path}: the lane's charge");
            assert_eq!(lane.left(), frames.left(), "{path}: the frame walk's charge");
            if let Some(short) = u64::checked_sub(charged, 1) {
                let mut short = EntryMeter::with_limit(short);
                assert_eq!(visit(&program, root, &mut short).end, VisitEnd::EntriesSpent, "{path}");
            }
        }
    }

    /// Both lanes over one plain chain, at every node budget and every limit
    /// up to what the whole walk takes: they end alike, and the two bounds
    /// end a walk apart (ADR-0217 D11). Spent fuel is the whole budget;
    /// a spent meter leaves what its refused charge would have passed.
    #[test]
    fn the_lanes_end_alike_at_every_budget_and_every_limit() {
        let bytes = JsonParser::new().parse(TEXT).expect("fixture");
        let doc = TapeDoc::from_bytes(&bytes).expect("validates");
        let root = doc.root();
        let (mut fuel_ends, mut meter_ends) = (0, 0);
        for path in ["$", "$.b", "$.zz", "$.b[0][2]", "$.b[-1].c[-2]", "$.b[0][-9].zz", "$.a.b"] {
            let program = compile(path.as_bytes()).expect("compiles");
            let whole = visit(&program, root, &mut EntryMeter::new());
            for (budget, limit) in (0..=4).flat_map(|b| (0..=12).map(move |limit| (b, limit))) {
                let mut seen = [Vec::new(), Vec::new()];
                let mut meters = [EntryMeter::with_limit(limit), EntryMeter::with_limit(limit)];
                let steps = program.simple_steps().expect("a plain chain");
                let [of_lane, of_frames] = &mut seen;
                let lane = visit_simple(steps, root, budget, &mut meters[0], |value, _| {
                    of_lane.push(value.ident());
                    ControlFlow::Continue(())
                });
                let frames = visit_frames(&program, root, budget, &mut meters[1], |value, _| {
                    of_frames.push(value.ident());
                    ControlFlow::Continue(())
                });
                let at = format!("{path} at {budget} nodes, {limit} entries");
                assert_eq!(lane, frames, "{at}: ends");
                assert_eq!(meters[0].left(), meters[1].left(), "{at}: charges");
                assert_eq!(seen[0], seen[1], "{at}: matches");
                match lane.end {
                    VisitEnd::Complete => assert_eq!(lane, whole, "{at}: the whole walk"),
                    VisitEnd::Exhausted => {
                        fuel_ends += 1;
                        assert_eq!(lane.nodes_visited, budget, "{at}: the exact fuel");
                        assert!(budget < whole.nodes_visited, "{at}: fuel short of the walk");
                    }
                    VisitEnd::EntriesSpent => {
                        meter_ends += 1;
                        assert!(lane.nodes_visited <= budget, "{at}: no more than its fuel");
                    }
                    VisitEnd::Stopped => panic!("{at}: no visitor broke"),
                }
            }
        }
        assert!(fuel_ends > 0, "VACUOUS: no walk spent its fuel");
        assert!(meter_ends > 0, "VACUOUS: no walk spent its meter");
    }
}

/// A value's identity, and the read walk held to the located one by it
/// (ADR-0217 D5).
#[cfg(test)]
#[allow(clippy::disallowed_methods, reason = "test-only: each walk starts its own meter")]
mod ident_tests {
    use inf_alloc::arena::{Arena, ArenaConfig};
    use proptest::prelude::*;

    use super::{EntryMeter, EvalLimits, eval, eval_located};
    use crate::cursor::{MatchValue, ValueIdent};
    use crate::model::{self, Value};
    use crate::path::{PathProgram, compile};
    use crate::{ArenaDoc, JsonParser, TapeDoc};

    fn tape(json: &str) -> Vec<u8> {
        JsonParser::new().parse(json.as_bytes()).expect("fixture parses")
    }

    fn idents(values: &[MatchValue<'_>]) -> Vec<ValueIdent> {
        values.iter().map(MatchValue::ident).collect()
    }

    /// Runs `check` on the document's root, on the tape and on the arena.
    fn on_both_forms(doc: &[u8], mut check: impl FnMut(&str, MatchValue<'_>)) {
        let tape = TapeDoc::from_bytes(doc).expect("a valid document");
        check("tape", tape.root());
        let mut arena = Arena::new(ArenaConfig::default());
        let built = ArenaDoc::from_tape(&tape, &mut arena).expect("morphs");
        check("arena", built.root_value(&arena));
        built.free(&mut arena);
    }

    /// A read keeps the places the located walk does, for the same spend.
    fn hold_read_to_located(program: &PathProgram, doc: &[u8]) {
        on_both_forms(doc, |form, root| {
            let limits = EvalLimits::default();
            let (mut read_meter, mut located_meter) = (EntryMeter::new(), EntryMeter::new());
            let read = eval(program, root, &limits, &mut read_meter);
            let located = eval_located(program, root, &limits, &mut located_meter);
            assert_eq!(read_meter.left(), located_meter.left(), "on the {form}: spends");
            assert_eq!(read.as_ref().err(), located.as_ref().err(), "on the {form}: ends");
            if let (Ok(read), Ok(located)) = (read, located) {
                assert_eq!(
                    idents(read.values()),
                    idents(&located.values),
                    "on the {form}: a read's identities are the located walk's"
                );
            }
        });
    }

    /// Equal values in different places: without it the re-run's identity
    /// check compares what it must tell apart.
    #[test]
    fn equal_values_in_different_places_have_different_identities() {
        for (json, matched) in [
            (r#"{"a":[1],"b":[1]}"#, "$.*"),
            (r#"{"a":{"k":1},"b":{"k":1}}"#, "$.*"),
            (r#"{"a":"same text","b":"same text"}"#, "$.*"),
            (r#"{"a":[],"b":[]}"#, "$.*"),
        ] {
            let program = compile(matched.as_bytes()).expect("compiles");
            on_both_forms(&tape(json), |form, root| {
                let evaluation =
                    eval(&program, root, &EvalLimits::default(), &mut EntryMeter::new())
                        .expect("under the ceiling");
                let [a, b] = *evaluation.values() else { panic!("two values") };
                let decoded = |value: MatchValue<'_>| model::from_cursor(value);
                assert_eq!(decoded(a), decoded(b), "{json} on the {form}: equal values");
                assert_ne!(a.ident(), b.ident(), "{json} on the {form}: one place each");
                assert_eq!(a.ident(), a.ident(), "{json} on the {form}: a place is itself");
            });
        }
    }

    /// The planted recorder that keeps each value a place late is red here.
    #[test]
    fn a_read_keeps_the_places_the_located_walk_does() {
        let program = compile(b"$.*").expect("compiles");
        hold_read_to_located(&program, &tape(r#"{"a":[1],"b":[1]}"#));
    }

    fn arb_value() -> impl Strategy<Value = Value> {
        let leaf = prop_oneof![
            Just(Value::Null),
            any::<bool>().prop_map(Value::Bool),
            (-3i64..3).prop_map(Value::I64),
            "[ab]{0,3}".prop_map(Value::Str),
        ];
        leaf.prop_recursive(4, 48, 5, |inner| {
            prop_oneof![
                prop::collection::vec(inner.clone(), 0..5).prop_map(Value::Arr),
                prop::collection::btree_map("[abc]", inner, 0..4)
                    .prop_map(|members| Value::Obj(members.into_iter().collect())),
            ]
        })
    }

    fn arb_path() -> impl Strategy<Value = String> {
        let segment = prop_oneof![
            Just(".a"),
            Just(".b"),
            Just(".*"),
            Just("..a"),
            Just("..*"),
            Just("[0]"),
            Just("[-1]"),
            Just("[0,0,-1]"),
            Just("[1:]"),
            Just("[::-1]"),
            Just("['a','b','a']"),
        ];
        prop::collection::vec(segment, 0..4).prop_map(|parts| format!("${}", parts.concat()))
    }

    proptest! {
        // The canary's planted reds would write their seeds into the tree.
        #![proptest_config(ProptestConfig { failure_persistence: None, ..Default::default() })]

        #[test]
        fn a_read_is_the_located_walk_less_its_paths(value in arb_value(), path in arb_path()) {
            let program = compile(path.as_bytes()).expect("compiles");
            hold_read_to_located(&program, &model::encode(&value).expect("encodes"));
        }
    }
}

/// The debug re-run is live in each thing it compares: a walk that is no
/// function of its inputs is red by it (ADR-0217 D5).
#[cfg(all(test, debug_assertions))]
#[allow(clippy::disallowed_methods, reason = "test-only: each walk starts its own meter")]
mod rerun_tests {
    use super::{EntryMeter, EvalError, One, Recorder, held_to_a_rerun};
    use crate::cursor::MatchValue;

    /// A walk that is told which of the two runs it is.
    fn told(walk: impl Fn(u32, &mut EntryMeter, &mut One<'static>) -> Result<(), EvalError>) {
        let mut runs = 0;
        let kept = held_to_a_rerun(&mut EntryMeter::new(), |meter, kept| {
            runs += 1;
            walk(runs, meter, kept)
        });
        assert!(kept.is_ok_and(|kept: One<'static>| kept.0.is_some()), "a walk that keeps a value");
    }

    fn keep(value: u32, kept: &mut One<'static>) -> Result<(), EvalError> {
        kept.record(MatchValue::I64(i64::from(value)), None, 1)
    }

    #[test]
    fn a_walk_of_its_inputs_alone_passes() {
        told(|_, meter, kept| meter.charge(3).and_then(|()| keep(7, kept)));
    }

    #[test]
    #[should_panic(expected = "a re-run ends as the first run did")]
    fn a_re_run_that_ends_otherwise_is_red() {
        told(|run, _, kept| {
            keep(7, kept).and(if run == 1 { Ok(()) } else { Err(EvalError::TooManyMatches) })
        });
    }

    #[test]
    #[should_panic(expected = "a re-run spends what the first run spent")]
    fn a_re_run_that_spends_otherwise_is_red() {
        told(|run, meter, kept| meter.charge(u64::from(run)).and_then(|()| keep(7, kept)));
    }

    #[test]
    #[should_panic(expected = "a re-run matches as many")]
    fn a_re_run_that_matches_fewer_is_red() {
        told(|run, _, kept| if run == 1 { keep(7, kept) } else { Ok(()) });
    }

    #[test]
    #[should_panic(expected = "a re-run matches the same places")]
    fn a_re_run_that_matches_elsewhere_is_red() {
        told(|run, _, kept| keep(run, kept));
    }
}

/// A one-value path's direct read against the evaluator: one value, one
/// charge, one stop, whatever the document, the path and the meter.
#[cfg(test)]
#[allow(clippy::disallowed_methods, reason = "test-only: each walk starts its own meter")]
mod single_tests {
    use core::cell::Cell;

    use inf_alloc::arena::{Arena, ArenaConfig};
    use proptest::prelude::*;
    use proptest::test_runner::{RngAlgorithm, TestRng, TestRunner};

    use super::{
        EntryMeter, EvalError, EvalLimits, Evaluation, PATH_WALK_ENTRIES_MAX, eval, eval_frames,
    };
    use crate::cursor::{MatchValue, ValueIdent};
    use crate::model::{self, Value};
    use crate::path::{ClassedPath, PathProgram, SEGMENTS_MAX, compile};
    use crate::{ArenaDoc, TapeDoc};

    /// What the reads met, so none of it is vacuous.
    #[derive(Default)]
    struct Seen {
        found: Cell<u64>,
        missed: Cell<u64>,
        stopped: Cell<u64>,
        general: Cell<u64>,
    }

    impl Seen {
        fn assert_engaged(&self) {
            for (what, count) in [
                ("found", &self.found),
                ("missed", &self.missed),
                ("stopped", &self.stopped),
                ("general", &self.general),
            ] {
                assert!(count.get() > 0, "VACUOUS: no read was {what}");
            }
        }
    }

    fn bump(count: &Cell<u64>) {
        count.set(count.get() + 1);
    }

    /// One read under `entries_max` by each: what it answered, by identity,
    /// and what it left of its meter.
    type Read = (Result<Vec<ValueIdent>, EvalError>, u64);

    type Walk = for<'a> fn(
        &PathProgram,
        MatchValue<'a>,
        &EvalLimits,
        &mut EntryMeter,
    ) -> Result<Evaluation<'a>, EvalError>;

    fn direct(path: &ClassedPath, root: MatchValue<'_>, entries_max: u64) -> Option<Read> {
        let mut meter = EntryMeter::with_limit(entries_max);
        let read = path.single()?.read(root, &mut meter);
        Some((read.map(|value| value.iter().map(MatchValue::ident).collect()), meter.left()))
    }

    fn read_by(
        walk: Walk,
        program: &PathProgram,
        root: MatchValue<'_>,
        max_matches: u32,
        entries_max: u64,
    ) -> Read {
        let mut meter = EntryMeter::with_limit(entries_max);
        let read = walk(program, root, &EvalLimits { max_matches }, &mut meter);
        (read.map(|kept| kept.values().iter().map(MatchValue::ident).collect()), meter.left())
    }

    /// The frame walk's read, which every other is held to.
    fn evaluated(program: &PathProgram, root: MatchValue<'_>, entries_max: u64) -> Read {
        read_by(eval_frames, program, root, EvalLimits::default().max_matches, entries_max)
    }

    /// Holds [`eval`] and [`ClassedPath::eval`], which take the direct read
    /// where a path has one, to the frame walk: at the default match cap, and
    /// at none, where a match is refused once it is paid for.
    fn assert_command_alike(at: &str, path: &ClassedPath, root: MatchValue<'_>, entries: u64) {
        let program = path.program();
        for max_matches in [EvalLimits::default().max_matches, 0] {
            let frames = read_by(eval_frames, program, root, max_matches, entries);
            let command = read_by(eval, program, root, max_matches, entries);
            assert_eq!(command, frames, "{at}: a command's read under {max_matches} matches");
            let mut meter = EntryMeter::with_limit(entries);
            let kept = path.eval(root, &EvalLimits { max_matches }, &mut meter);
            let values =
                |kept: Evaluation<'_>| kept.values().iter().map(MatchValue::ident).collect();
            let classed: Read = (kept.map(values), meter.left());
            assert_eq!(classed, frames, "{at}: a recheck's read under {max_matches} matches");
        }
    }

    fn assert_alike(at: &str, direct: &Read, evaluated: &Read) {
        assert_eq!(direct.0, evaluated.0, "{at}: a one-value read is the evaluator's");
        assert_eq!(direct.1, evaluated.1, "{at}: a one-value read is charged as the evaluator's");
    }

    /// Holds `path`'s direct read to the evaluator on `doc`, in both its
    /// forms, under every meter up to what the whole read takes. A path of
    /// one-value steps has the read; what else has it answers alike too.
    fn hold(path: &str, one_value: bool, doc: &Value, seen: &Seen) {
        let classed = ClassedPath::new(compile(path.as_bytes()).expect("compiles"));
        let program = classed.program();
        let bytes = model::encode(doc).expect("encodes");
        let tape = TapeDoc::from_bytes(&bytes).expect("a valid document");
        let mut arena = Arena::new(ArenaConfig::default());
        let built = ArenaDoc::from_tape(&tape, &mut arena).expect("morphs");
        for (form, root) in [("tape", tape.root()), ("arena", built.root_value(&arena))] {
            let at = format!("{path} on the {form} of {doc:?}");
            let evaluator = evaluated(program, root, PATH_WALK_ENTRIES_MAX);
            let Some(whole) = direct(&classed, root, PATH_WALK_ENTRIES_MAX) else {
                assert!(!one_value, "{at}: a path of one-value steps has its direct read");
                assert_command_alike(&at, &classed, root, PATH_WALK_ENTRIES_MAX);
                bump(&seen.general);
                continue;
            };
            assert_alike(&at, &whole, &evaluator);
            assert_command_alike(&at, &classed, root, PATH_WALK_ENTRIES_MAX);
            let missed = whole.0.as_ref().is_ok_and(Vec::is_empty);
            bump(if missed { &seen.missed } else { &seen.found });
            for entries_max in 0..PATH_WALK_ENTRIES_MAX - whole.1 {
                let short = direct(&classed, root, entries_max).expect("classed alike");
                assert_eq!(short.0, Err(EvalError::TooManyEntries), "{at}: {entries_max} entries");
                assert_alike(&at, &short, &evaluated(program, root, entries_max));
                assert_command_alike(&at, &classed, root, entries_max);
                bump(&seen.stopped);
            }
        }
        built.free(&mut arena);
    }

    /// Member names, a repeated one among them by the draws alone: the empty
    /// name, one that takes escapes in either quote, one past a compare's
    /// block, and one in two bytes a character.
    const NAMES: [&str; 6] = [
        "a",
        "b",
        "",
        "q\"'\\\n",
        "a name longer than the sixty-four bytes one compare is charged, by some",
        "\u{e9}",
    ];

    /// `name` as a selector: by shorthand where it has one, quoted, or every
    /// character by its `\uXXXX` escape.
    fn named(name: &str, spelling: u8) -> String {
        let escaped = |unit: u16| format!("\\u{unit:04x}");
        match spelling % 3 {
            0 if matches!(name, "a" | "b" | "\u{e9}") => format!(".{name}"),
            0 | 1 => {
                let quoted = name.replace('\\', "\\\\").replace('\'', "\\'");
                format!("['{}']", quoted.replace('\n', "\\n"))
            }
            _ => format!("[\"{}\"]", name.encode_utf16().map(escaped).collect::<String>()),
        }
    }

    /// The selectors that may name many values, one or more of each kind.
    const MANY: [&str; 7] = ["[*]", ".*", "..a", "..[0]", "[0,-1]", "['a','b']", "[0:1]"];

    /// One step's draws: which of its kinds, which child, how it is written.
    type Pick = (u8, u8, u8);

    /// A path drawn against `doc`: most steps take a child the walk is at,
    /// so it goes deep; the rest name what may not be there, step into a
    /// scalar, or may name many. Answers its text and whether none may.
    fn drawn(doc: &Value, picks: &[Pick]) -> (String, bool) {
        let (mut path, mut one_value, mut at) = ("$".to_string(), true, Some(doc));
        for &(kind, child, spelling) in picks {
            let nth = usize::from(child);
            let step = match (kind, at) {
                (0, _) => {
                    one_value = false;
                    path.push_str(MANY[nth % MANY.len()]);
                    None
                }
                (1, _) => {
                    path.push_str(&named(NAMES[nth % NAMES.len()], spelling));
                    None
                }
                (2, _) => {
                    path.push_str(&format!("[{}]", i64::from(child % 12) - 6));
                    None
                }
                (_, Some(Value::Obj(members))) if !members.is_empty() => {
                    let name = &members[nth % members.len()].0;
                    path.push_str(&named(name, spelling));
                    members.iter().find(|member| member.0 == *name).map(|member| &member.1)
                }
                (_, Some(Value::Arr(items))) if !items.is_empty() => {
                    let ordinal = nth % items.len();
                    let from_end = if spelling % 2 == 0 { 0 } else { items.len() as i64 };
                    path.push_str(&format!("[{}]", ordinal as i64 - from_end));
                    Some(&items[ordinal])
                }
                (_, _) => {
                    path.push_str(".a");
                    None
                }
            };
            at = step;
        }
        (path, one_value)
    }

    fn arb_doc() -> impl Strategy<Value = Value> {
        let leaf = prop_oneof![
            Just(Value::Null),
            any::<bool>().prop_map(Value::Bool),
            any::<i64>().prop_map(Value::I64),
            Just(Value::F64(0.5)),
            "[ab]{0,3}".prop_map(Value::Str),
        ];
        leaf.prop_recursive(5, 48, 5, |inner| {
            let member = (0..NAMES.len(), inner.clone());
            let member = member.prop_map(|(name, value)| (NAMES[name].to_string(), value));
            prop_oneof![
                prop::collection::vec(inner, 0..5).prop_map(Value::Arr),
                prop::collection::vec(member, 0..6).prop_map(Value::Obj),
            ]
        })
    }

    /// The document and the path each edge names.
    fn edges() -> Vec<(Value, String, bool)> {
        let text = |json: &str| {
            let bytes = crate::JsonParser::new().parse(json.as_bytes()).expect("fixture");
            model::from_cursor(TapeDoc::from_bytes(&bytes).expect("validates").root())
        };
        let member = |name: &str, value| (name.to_string(), value);
        let twice = Value::Obj(vec![
            member("a", Value::I64(1)),
            member("a", Value::Arr(vec![Value::I64(2)])),
            member("b", Value::I64(3)),
        ]);
        let row = |doc: &Value, path: &str, one_value| (doc.clone(), path.to_string(), one_value);
        let nested = text(r#"{"s":7,"three":[1,"x",{"k":null}],"o":{"p":{"q":2}}}"#);
        let mut rows = vec![
            row(&twice, "$.a", true),
            row(&twice, "$.a[0]", true),
            row(&twice, "$.b", true),
            row(&nested, "$", true),
            row(&nested, "$['\\u0074hree'][0]", true),
            row(&nested, "$.three[-1].k", true),
            row(&nested, "$.three[-3]", true),
            row(&nested, "$.three[-9]", true),
            row(&nested, "$.three[9]", true),
            row(&nested, "$.three[9223372036854775807]", true),
            row(&nested, "$.three[-9223372036854775808]", true),
            row(&nested, "$.three[4294967296]", true),
            row(&nested, "$.o.none.q", true),
            row(&nested, "$.s.p", true),
            row(&nested, "$.s[0]", true),
            row(&nested, "$.o[0]", true),
            row(&nested, "$.three.k", true),
            row(&nested, "$.three[*]", false),
            row(&nested, "$.o.*.q", false),
            row(&nested, "$..q", false),
            row(&nested, "$.three[0,2]", false),
            row(&nested, "$['s','o']", false),
            row(&nested, "$.three[1:2]", false),
            // The legacy spellings, which carry a flag in the program.
            row(&nested, ".", true),
            row(&nested, "o.p.q", true),
            row(&nested, ".three[-1].k", true),
            row(&nested, "three[*]", false),
        ];
        // A name's length passes one byte of the program at 128.
        for length in [127, 128, 4_000] {
            let name = "n".repeat(length);
            let named = Value::Obj(vec![member("n", Value::Null), member(&name, Value::I64(5))]);
            rows.push((named.clone(), format!("$.{name}"), true));
            rows.push((named, format!("$.{name}n"), true));
        }
        for steps in [1, SEGMENTS_MAX - 1, SEGMENTS_MAX] {
            let deep = (0..steps).fold(Value::I64(9), |inner, _| Value::Arr(vec![inner]));
            rows.push((deep, format!("${}", "[0]".repeat(steps)), true));
        }
        rows
    }

    #[test]
    fn a_single_path_reads_as_the_evaluator() {
        let edge = Seen::default();
        for (doc, path, one_value) in edges() {
            hold(&path, one_value, &doc, &edge);
        }
        edge.assert_engaged();
        let past = format!("${}", "[0]".repeat(SEGMENTS_MAX + 1));
        assert!(compile(past.as_bytes()).is_err(), "a step past the cap compiles to no program");

        // The canaries' planted reds would write their seeds into the tree.
        let config = ProptestConfig { cases: 512, failure_persistence: None, ..Default::default() };
        let rng = TestRng::deterministic_rng(RngAlgorithm::ChaCha);
        let picks = prop::collection::vec((0..12u8, any::<u8>(), any::<u8>()), 0..6);
        let drawn_seen = Seen::default();
        TestRunner::new_with_rng(config, rng)
            .run(&(arb_doc(), picks), |(doc, picks)| {
                let (path, one_value) = drawn(&doc, &picks);
                hold(&path, one_value, &doc, &drawn_seen);
                Ok(())
            })
            .expect("a one-value path reads as the evaluator does");
        drawn_seen.assert_engaged();
    }
}

/// The views' charges, and what they print.
#[cfg(test)]
#[allow(clippy::disallowed_methods, reason = "test-only: each walk starts its own meter")]
mod view_tests {
    use core::cmp::Ordering;

    use inf_alloc::arena::{Arena, ArenaConfig};

    use super::{EntryMeter, EvalError, PATH_WALK_ENTRIES_MAX};
    use crate::cursor::{MatchStr, MatchValue, StrSink};
    use crate::ser::{
        Reply, ReplyTooLarge, SerializeOpts, SerializeStop, serialize_into_bounded,
        serialize_reply_into_bounded,
    };
    use crate::tape::{Dict, TAG_ARR, TAG_OBJ, read_value};
    use crate::{ArenaDoc, JsonParser, TapeDoc};

    fn tape(json: &str) -> Vec<u8> {
        JsonParser::new().parse(json.as_bytes()).expect("fixture parses")
    }

    /// Counts what it is lent and keeps none of it.
    #[derive(Default)]
    struct CountingSink {
        lent: usize,
    }

    impl StrSink for CountingSink {
        type Out = usize;

        fn take(&mut self, text: &str) -> usize {
            self.lent += 1;
            text.len()
        }
    }

    /// What `read` spends on the document's root, on both forms alike.
    fn spent<T: PartialEq + core::fmt::Debug>(
        json: &str,
        read: impl Fn(MatchValue<'_>, &mut EntryMeter) -> T,
    ) -> (T, u64) {
        let doc = tape(json);
        let tape = TapeDoc::from_bytes(&doc).expect("a valid document");
        let mut meter = EntryMeter::new();
        let answer = read(tape.root(), &mut meter);
        let charged = PATH_WALK_ENTRIES_MAX - meter.left();
        let mut arena = Arena::new(ArenaConfig::default());
        let built = ArenaDoc::from_tape(&tape, &mut arena).expect("morphs");
        let mut meter = EntryMeter::new();
        assert_eq!(read(built.root_value(&arena), &mut meter), answer, "the arena's answer");
        assert_eq!(PATH_WALK_ENTRIES_MAX - meter.left(), charged, "the arena's charge");
        built.free(&mut arena);
        (answer, charged)
    }

    /// What a compare of a string charges.
    fn compared<T: PartialEq + core::fmt::Debug>(
        text: &str,
        read: impl Fn(MatchStr<'_>, &mut EntryMeter) -> Result<T, EvalError>,
    ) -> (Result<T, EvalError>, u64) {
        spent(&format!("\"{text}\""), |value, meter| match value {
            MatchValue::Str(s) => read(s, meter),
            _ => panic!("a string"),
        })
    }

    #[test]
    fn a_string_compare_is_charged_the_bytes_it_may_read() {
        let long = "a".repeat(4 << 20);
        let differs = format!("{}b", &long[1..]);
        let eq = |other: &str| compared(&long, |s, m| s.eq(other.as_bytes(), m));
        assert_eq!(eq(&differs), (Ok(false), 65_536), "entries charged");
        assert_eq!(eq(&long[1..]), (Ok(false), 1), "another length reads no byte");
        let short = "a".repeat(65);
        let cmp = |other: &str| compared(&short, |s, m| s.cmp(other.as_bytes(), m));
        assert_eq!(cmp(&short), (Ok(Ordering::Equal), 2));
        assert_eq!(cmp("b"), (Ok(Ordering::Less), 1));
        assert_eq!(cmp(""), (Ok(Ordering::Greater), 1), "k needles cost at least k");
        let starts = |prefix: &str| compared(&short, |s, m| s.starts_with(prefix.as_bytes(), m));
        assert_eq!(starts(&short), (Ok(true), 2));
        assert_eq!(starts(&"a".repeat(64)), (Ok(true), 1));
        assert_eq!(starts(&"a".repeat(66)), (Ok(false), 1), "a longer prefix reads no byte");
        let copied = |len: usize| {
            compared(&"a".repeat(len), |s, m| {
                let mut out = b"-".to_vec();
                s.copy_into(&mut out, m)?;
                Ok(out.len())
            })
        };
        assert_eq!(copied(0), (Ok(1), 0));
        assert_eq!(copied(64), (Ok(65), 1));
        assert_eq!(copied(65), (Ok(66), 2));
    }

    #[test]
    fn a_sink_is_lent_the_text_once_and_charged_its_length() {
        let lent = |len: usize| {
            compared(&"a".repeat(len), |s, m| {
                let mut sink = CountingSink::default();
                let text = s.text_into(&mut sink, m)?;
                Ok((sink.lent, text))
            })
        };
        assert_eq!(lent(0), (Ok((1, 0)), 0));
        assert_eq!(lent(64), (Ok((1, 64)), 1), "entries charged");
        assert_eq!(lent(65), (Ok((1, 65)), 2));
        let refused = compared(&"a".repeat(65), |s, _| {
            let mut sink = CountingSink::default();
            let refusal = s.text_into(&mut sink, &mut EntryMeter::with_limit(1));
            assert_eq!(sink.lent, 0, "a refused string is not lent");
            refusal
        });
        assert_eq!(refused, (Err(EvalError::TooManyEntries), 0));
    }

    /// A caller's own limit buys no free byte: what a bounded serialization
    /// writes is charged, and it stops where the meter can pay no more.
    #[test]
    fn a_bounded_serialization_is_charged_the_bytes_it_writes() {
        let doc = tape(&format!("\"{}\"", "a".repeat(4 << 20)));
        let value = TapeDoc::from_bytes(&doc).expect("a valid document").root();
        let opts = SerializeOpts::default();
        let mut meter = EntryMeter::new();
        let mut out = Vec::new();
        for call in 1..=63u64 {
            out.clear();
            serialize_into_bounded(value, &opts, &mut out, usize::MAX, &mut meter)
                .unwrap_or_else(|stop| panic!("call {call}: {stop:?}"));
            assert_eq!(out.len(), (4 << 20) + 2);
            assert_eq!(PATH_WALK_ENTRIES_MAX - meter.left(), 65_537 * call, "entries charged");
        }
        let left = meter.left();
        out.clear();
        assert_eq!(
            serialize_into_bounded(value, &opts, &mut out, usize::MAX, &mut meter),
            Err(SerializeStop::TooManyEntries)
        );
        assert_eq!(meter.left(), left, "a refusal spends nothing");
        assert!(out.len() < (4 << 20) + 2, "the refused text stops where the meter could pay");
        let reply = Reply::Array(vec![Reply::Value(value)]);
        assert_eq!(
            serialize_reply_into_bounded(&reply, &opts, &mut out, usize::MAX, &mut meter),
            Err(SerializeStop::TooManyEntries)
        );
    }

    /// The nearer of the two bounds names the refusal, at its exact edge.
    #[test]
    fn a_serialization_refusal_names_the_bound_it_met() {
        let doc = tape(&format!("[{}0]", "0,".repeat(99)));
        let value = TapeDoc::from_bytes(&doc).expect("a valid document").root();
        let opts = SerializeOpts::default();
        // 100 digits, 99 commas, 2 brackets: 201 bytes, 4 blocks.
        let write = |limit: usize, meter: &mut EntryMeter| {
            let mut out = b"already here".to_vec();
            serialize_into_bounded(value, &opts, &mut out, 12 + limit, meter)
        };
        let mut meter = EntryMeter::with_limit(4);
        assert_eq!(write(201, &mut meter), Ok(()));
        assert_eq!(meter.left(), 0);
        let too_large = Err(SerializeStop::TooLarge(ReplyTooLarge));
        assert_eq!(write(200, &mut EntryMeter::with_limit(4)), too_large);
        let spent = Err(SerializeStop::TooManyEntries);
        assert_eq!(write(201, &mut EntryMeter::with_limit(3)), spent);
        // Three blocks reach byte 192: there the two bounds meet, and the
        // limit, which no meter moves, names the refusal.
        let meet = |limit: usize| write(limit, &mut EntryMeter::with_limit(3));
        assert_eq!(meet(192), too_large, "where the bounds meet");
        assert_eq!(meet(193), spent, "one byte past where they meet");
        assert_eq!(write(usize::MAX - 12, &mut EntryMeter::with_limit(0)), spent);
        assert_eq!(write(usize::MAX - 12, &mut EntryMeter::replay()), Ok(()));
    }

    #[test]
    fn a_container_read_is_charged_the_entries_it_passes() {
        let array = "[10,20,30]";
        let in_array = |read: fn(&crate::cursor::MatchArr<'_>, &mut EntryMeter) -> Option<u64>| {
            spent(array, |value, meter| match value {
                MatchValue::Arr(a) => read(&a, meter),
                _ => panic!("an array"),
            })
        };
        assert_eq!(in_array(|a, m| a.len(m).ok()), (Some(3), 3), "entries charged");
        assert_eq!(in_array(|a, m| a.index(1, m).ok()?.map(|_| 0)), (Some(0), 2));
        assert_eq!(in_array(|a, m| a.index(3, m).ok()?.map(|_| 0)), (None, 3));
        let stepped = |a: &crate::cursor::MatchArr<'_>, m: &mut EntryMeter| {
            let mut elements = a.elements();
            let mut count = 0;
            while elements.next(m).ok()?.is_some() {
                count += 1;
            }
            Some(count)
        };
        assert_eq!(in_array(stepped), (Some(3), 3), "the end is free");
        let object = r#"{"a":1,"b":2}"#;
        let in_object = |read: fn(&crate::cursor::MatchObj<'_>, &mut EntryMeter) -> Option<u64>| {
            spent(object, |value, meter| match value {
                MatchValue::Obj(o) => read(&o, meter),
                _ => panic!("an object"),
            })
        };
        assert_eq!(in_object(|o, m| o.len(m).ok()), (Some(2), 2));
        assert_eq!(in_object(|o, m| o.get(b"b", m).ok()?.map(|_| 0)), (Some(0), 2));
        assert_eq!(in_object(|o, m| o.get(b"c", m).ok()?.map(|_| 0)), (None, 2));
        let walked = |o: &crate::cursor::MatchObj<'_>, m: &mut EntryMeter| {
            let mut entries = o.entries();
            let mut count = 0;
            while entries.next(m).ok()?.is_some() {
                count += 1;
            }
            Some(count)
        };
        assert_eq!(in_object(walked), (Some(2), 2));
    }

    /// The reads a write plans and merges by spend what their public twins
    /// do, on both forms.
    #[test]
    fn a_located_read_is_charged_as_its_twin() {
        let object = format!(r#"{{"a":1,"{0}y":[2],"{0}x":3}}"#, "k".repeat(99));
        let long = format!("{}x", "k".repeat(99));
        for (key, charged) in [("a", 1), (long.as_str(), 1 + 2 + 2), ("z", 3)] {
            let twins = |value: MatchValue<'_>, meter: &mut EntryMeter| {
                let MatchValue::Obj(object) = value else { panic!("an object") };
                let start = meter.left();
                let read = object.get(key.as_bytes(), meter).expect("a whole meter").is_some();
                let middle = meter.left();
                let located = object.get_located(key.as_bytes(), meter).expect("a whole meter");
                (read, located.is_some(), start - middle, middle - meter.left())
            };
            let (read, located, plain, twin) = spent(&object, twins).0;
            assert_eq!((read, plain), (located, twin), "{key}: entries charged");
            assert_eq!(plain, charged, "{key}: entries charged");
        }
        for ordinal in [0, 2, 3] {
            let twins = |value: MatchValue<'_>, meter: &mut EntryMeter| {
                let MatchValue::Arr(array) = value else { panic!("an array") };
                let start = meter.left();
                let read = array.index(ordinal, meter).expect("a whole meter").is_some();
                let middle = meter.left();
                let located = array.index_located(ordinal, meter).expect("a whole meter");
                (read, located.is_some(), start - middle, middle - meter.left())
            };
            let (read, located, plain, twin) = spent("[10,20,30]", twins).0;
            assert_eq!((read, plain), (located, twin), "{ordinal}: entries charged");
        }
        let walked = |value: MatchValue<'_>, meter: &mut EntryMeter| {
            let MatchValue::Obj(object) = value else { panic!("an object") };
            let mut entries = object.entries();
            let mut count = 0;
            while entries.next_located(meter).expect("a whole meter").is_some() {
                count += 1;
            }
            count
        };
        assert_eq!(spent(&object, walked), (3, 3), "entries charged");
    }

    /// A range names its entry's own bytes, which a copy charges by the block
    /// its buffer grows by; on the arena form there is none, and no key index.
    #[test]
    fn a_range_names_its_entrys_bytes_on_the_tape_alone() {
        let json = format!(r#"{{"a":[1,2],"b":"{}","c":7}}"#, "s".repeat(100));
        let doc = tape(&json);
        let tape_doc = TapeDoc::from_bytes(&doc).expect("a valid document");
        let body = &doc[crate::HEADER_LEN..];
        let MatchValue::Obj(object) = tape_doc.root() else { panic!("an object") };
        let mut meter = EntryMeter::new();
        let mut entries = object.entries();
        let mut copied = Vec::new();
        while let Some((_, _, at)) = entries.next_located(&mut meter).expect("a whole meter") {
            let at = at.expect("the tape form");
            assert_eq!(at.key.end, at.value.begin, "a value adjoins its key");
            for range in [at.key, at.value] {
                object.copy_range_into(range, &mut copied, &mut meter).expect("a whole meter");
            }
        }
        assert_eq!(copied, &body[4..], "the entries' bytes in order");
        let charged = PATH_WALK_ENTRIES_MAX - meter.left();
        assert_eq!(charged, 3 + (body.len() as u64 - 4).div_ceil(64), "entries charged");

        let mut arena = Arena::new(ArenaConfig::default());
        let built = ArenaDoc::from_tape(&tape_doc, &mut arena).expect("morphs");
        let MatchValue::Obj(object) = built.root_value(&arena) else { panic!("an object") };
        let found = object.get_located(b"a", &mut meter).expect("a whole meter");
        let (value, range) = found.expect("a member");
        assert!(range.is_none());
        let MatchValue::Arr(array) = value else { panic!("an array") };
        let element = array.index_located(1, &mut meter).expect("a whole meter");
        assert!(element.expect("an element").1.is_none());
        assert!(object.key_index(&mut meter).expect("a whole meter").is_none());
        built.free(&mut arena);
    }

    /// Each looping read is refused at a spent meter, and what is free is not.
    #[test]
    fn a_spent_meter_refuses_every_read_that_loops() {
        let doc = tape(r#"{"a":[1],"s":"t"}"#);
        let tape = TapeDoc::from_bytes(&doc).expect("a valid document");
        let MatchValue::Obj(object) = tape.root() else { panic!("an object") };
        let mut meter = EntryMeter::new();
        let array = object.get(b"a", &mut meter).expect("under the ceiling");
        let Some(MatchValue::Arr(array)) = array else { panic!("an array") };
        let text = object.get(b"s", &mut meter).expect("under the ceiling");
        let Some(MatchValue::Str(text)) = text else { panic!("a string") };
        let none = &mut EntryMeter::with_limit(0);
        let refused = Err(EvalError::TooManyEntries);
        assert_eq!(object.len(none), refused, "a spent meter refuses");
        assert_eq!(object.get(b"a", none).map(|_| ()), refused.map(|_: u64| ()));
        assert_eq!(object.entries().next(none).map(|_| ()), refused.map(|_: u64| ()));
        assert_eq!(array.len(none), refused);
        assert_eq!(array.index(0, none).map(|_| ()), refused.map(|_: u64| ()));
        assert_eq!(array.elements().next(none).map(|_| ()), refused.map(|_: u64| ()));
        assert_eq!(text.eq(b"t", none), Err(EvalError::TooManyEntries));
        assert_eq!(text.cmp(b"t", none), Err(EvalError::TooManyEntries));
        assert_eq!(text.starts_with(b"t", none), Err(EvalError::TooManyEntries));
        assert_eq!(text.copy_into(&mut Vec::new(), none), Err(EvalError::TooManyEntries));
        assert!(!object.is_empty());
        assert!(!array.is_empty());
        assert_eq!(text.len(), 1);
    }

    /// A read ahead of its charge stops one entry past what is left. The
    /// fixtures' entry behind that one is no token, which a walk that reads
    /// on panics at.
    #[test]
    fn a_read_ahead_of_its_charge_stops_one_entry_past_what_is_left() {
        let unreadable_past = |tag: u8, entry: &[u8]| {
            let mut tape = vec![tag, 0, 0, 0];
            for _ in 0..4 {
                tape.extend_from_slice(entry);
            }
            tape.push(0xAF);
            tape[1] = u8::try_from(tape.len() - 4).expect("a short fixture");
            tape
        };
        let refused = Err(EvalError::TooManyEntries);
        let tape = unreadable_past(TAG_ARR, &[1]);
        let MatchValue::Arr(array) = MatchValue::of_tape(read_value(&tape, Dict::empty(), 0).0)
        else {
            panic!("an array")
        };
        let meter = &mut EntryMeter::with_limit(3);
        assert_eq!(array.len(meter), refused);
        assert_eq!(array.index(9, meter).map(|_| 0), refused);
        assert_eq!(array.index_located(9, meter).map(|_| 0), refused);
        assert_eq!(meter.left(), 3, "a refusal spends nothing");
        assert!(matches!(array.index(2, meter), Ok(Some(MatchValue::I64(1)))));
        let tape = unreadable_past(TAG_OBJ, &[0x81, b'k', 1]);
        let MatchValue::Obj(object) = MatchValue::of_tape(read_value(&tape, Dict::empty(), 0).0)
        else {
            panic!("an object")
        };
        let meter = &mut EntryMeter::with_limit(3);
        assert_eq!(object.len(meter), refused);
        assert_eq!(meter.left(), 3, "a refusal spends nothing");
        assert_eq!(object.get(b"z", meter).map(|_| 0), refused);
        assert_eq!(meter.left(), 0, "a search spends the entries before its refusal");
    }

    /// `Debug` is O(1): a reply and a read derive one over a value.
    #[test]
    fn a_value_prints_its_variant_and_no_document_data() {
        let string = tape(&format!("\"{}\"", "a".repeat(4 << 20)));
        let array = tape(&format!("[{}0]", "0,".repeat(999_999)));
        let object = tape(r#"{"key":1}"#);
        for (doc, want) in [(&string, "Str(4194304 bytes)"), (&array, "Arr"), (&object, "Obj")] {
            let tape = TapeDoc::from_bytes(doc).expect("a valid document");
            let printed = format!("{:?}", tape.root());
            assert_eq!(printed, want);
            assert!(printed.len() <= 64);
        }
        for scalar in [MatchValue::F64(f64::MIN), MatchValue::I64(i64::MIN), MatchValue::Null] {
            assert!(format!("{scalar:?}").len() <= 64, "{scalar:?}");
        }
    }
}

#[cfg(test)]
mod bounds_tests {
    use super::{EvalError, Matches};

    #[test]
    fn match_refusal_keeps_both_arenas_unchanged() {
        let mut matches = Matches::default();
        matches.record(&[1, 2], Some(3), 1).unwrap();
        let before = matches.clone();
        for cap in [0, 1] {
            assert_eq!(matches.record(&[4], None, cap), Err(EvalError::TooManyMatches));
            assert_eq!(matches, before);
        }
        let too_deep = vec![0; usize::from(u16::MAX)];
        assert_eq!(matches.record(&too_deep, Some(0), u32::MAX), Err(EvalError::TooManyMatches));
        assert_eq!(matches, before);
    }

    #[test]
    fn match_depth_width_accepts_equality() {
        let path = vec![7; usize::from(u16::MAX)];
        let mut matches = Matches::default();
        matches.record(&path, None, 1).unwrap();
        assert_eq!(matches.get(0), path);
        assert_eq!(matches.canonical().ids, [0]);
    }
}
