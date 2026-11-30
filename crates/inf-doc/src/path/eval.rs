//! Deterministic path evaluation (ADR-0217 D3–D6).
//!
//! A frame-stack DFS over the metered views: each frame applies one op to
//! one node and iterates its selections; pops emit **program order**
//! (document order within every selector, member order across union
//! members, step order for slices — the frozen raw order, D4). A read keeps
//! each match's **value**; a mutation's walk also keeps its **location
//! path** — entry-ordinal steps from the root — the form-agnostic identity
//! that makes document-order sorting, dedup and the overlap of an ancestor
//! with its descendant pure integer work (D3). Both are one `run` (D5).
//!
//! Bounded everything (L9/L5): every entry a selection passes is charged to
//! the command's [`EntryMeter`], whose end is a typed refusal (ADR-0217
//! D6); the match set is capped with a typed error. A node budget yields
//! an **owned, borrow-free** [`EvalState`] on exhaustion (cursors never
//! cross a suspension boundary; resume re-derives them).

#![cfg_attr(
    not(test),
    deny(clippy::cast_possible_truncation, clippy::cast_sign_loss, clippy::cast_possible_wrap)
)]

use core::ops::ControlFlow;

use crate::cursor::{MatchArr, MatchArrIter, MatchObj, MatchObjIter, MatchValue};
use crate::limits::{ENTRY_COMPARE_BYTES, PATH_WALK_ENTRIES_MAX};

use super::PathProgram;
use super::program::{Op, read_op};

/// Evaluation bounds (ADR-0040 D6). `max_matches` is a product limit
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
    values: Vec<MatchValue<'a>>,
}

impl<'a> Evaluation<'a> {
    pub fn len(&self) -> usize {
        self.values.len()
    }

    pub fn is_empty(&self) -> bool {
        self.values.is_empty()
    }

    pub fn values(&self) -> &[MatchValue<'a>] {
        &self.values
    }

    pub fn into_values(self) -> Vec<MatchValue<'a>> {
        self.values
    }
}

impl core::fmt::Debug for Evaluation<'_> {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(f, "Evaluation({} values)", self.values.len())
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
/// allocation). Raw order is the frozen program order (ADR-0040 D4);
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

    pub fn is_empty(&self) -> bool {
        self.spans.is_empty()
    }

    /// Location path of match `i`, in raw (program) order.
    pub fn get(&self, i: usize) -> &[u32] {
        let span = self.spans[i];
        &self.steps[span.at as usize..span.at as usize + span.len as usize]
    }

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
}

pub enum EvalStep {
    Done(Matches),
    /// Budget exhausted: owned state, **no document borrows** (the
    /// INFINITY_STYLE suspension rule) — resume via [`eval_budgeted`].
    Yield(Box<EvalState>),
}

/// Owned suspension state (ADR-0040 D6): frame progress as counters,
/// the step trail, and matches so far. Cursors are re-derived on resume
/// by replaying the trail from the root — O(depth × container width)
/// once per yield, not per node.
#[derive(Clone, Debug)]
pub struct EvalState {
    frames: Vec<SavedFrame>,
    path: Vec<u32>,
    matches: Matches,
}

#[derive(Copy, Clone, Debug)]
struct SavedFrame {
    op_at: u32,
    next_pc: u32,
    stepped: bool,
    progress: SavedProgress,
}

#[derive(Copy, Clone, Debug)]
enum SavedProgress {
    Fresh,
    Done,
    Iter { next_ord: u32 },
    SliceForward { ord: u32, next: u32, stop: u32, step: u32 },
    SliceBackward { next: i64, stop: i64, step: i64 },
    Union { member: u8 },
    DescendIter { next_ord: u32 },
}

/// A read's evaluation: each match's value, every selection charged to the
/// command's `meter` (ADR-0217 D3, D6).
pub fn eval<'a>(
    program: &PathProgram,
    root: MatchValue<'a>,
    limits: &EvalLimits,
    meter: &mut EntryMeter,
) -> Result<Evaluation<'a>, EvalError> {
    let kept: Values<'a> = run(program, root, limits, meter)?;
    Ok(Evaluation { values: kept.kept })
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
    let kept: Placed<'a> = run(program, root, limits, meter)?;
    Ok(Located { matches: kept.trail.matches, values: kept.values })
}

/// One whole walk. In debug builds it runs twice, and the two agree in their
/// end, their spend and what they kept: the determinism invariant, absent
/// from release hot paths (ADR-0217 D5).
fn run<'a, R: Recorder<'a> + Default>(
    program: &PathProgram,
    root: MatchValue<'a>,
    limits: &EvalLimits,
    meter: &mut EntryMeter,
) -> Result<R, EvalError> {
    #[cfg(debug_assertions)]
    #[allow(clippy::disallowed_methods, reason = "meter: the debug re-run's own (ADR-0217 D6)")]
    let mut scratch = meter.scratch();
    let mut kept = R::default();
    let ended = walk_whole(program, root, limits, meter, &mut kept);
    #[cfg(debug_assertions)]
    {
        let mut again = R::default();
        let end_again = walk_whole(program, root, limits, &mut scratch, &mut again);
        debug_assert_eq!(ended, end_again, "a re-run ends as the first run did");
        debug_assert_eq!(meter.left, scratch.left, "a re-run spends what the first run spent");
        kept.assert_same(&again);
    }
    ended.map(|()| kept)
}

fn walk_whole<'a, R: Recorder<'a>>(
    program: &PathProgram,
    root: MatchValue<'a>,
    limits: &EvalLimits,
    meter: &mut EntryMeter,
    kept: &mut R,
) -> Result<(), EvalError> {
    let program = ProgramView::new(program);
    let mut stack = Vec::new();
    open_walk(program, root, &mut stack, kept, limits)?;
    walk(program, u64::MAX, meter, &mut stack, kept, limits).map(drop)
}

/// Evaluate under a node budget; `resume` continues a prior yield.
/// The budget is decremented once per visited node (the §4.1 `Descend`
/// yield row: the caller's slice budget is M).
pub fn eval_budgeted<'a>(
    program: &PathProgram,
    root: MatchValue<'a>,
    limits: &EvalLimits,
    budget_nodes: u64,
    resume: Option<Box<EvalState>>,
) -> Result<EvalStep, EvalError> {
    #[allow(clippy::disallowed_methods, reason = "meter: a node budget bounds this walk")]
    let mut meter = EntryMeter::replay();
    let program = ProgramView::new(program);
    let mut kept = Trail::default();
    let mut stack = Vec::new();
    match resume {
        Some(state) => {
            let state = *state;
            stack = rebuild_frames(&state.frames, &state.path, root, &mut meter)?;
            kept = Trail { path: state.path, matches: state.matches };
        }
        None => open_walk(program, root, &mut stack, &mut kept, limits)?,
    }
    match walk(program, budget_nodes, &mut meter, &mut stack, &mut kept, limits)? {
        WalkEnd::Done => Ok(EvalStep::Done(kept.matches)),
        WalkEnd::Yielded => Ok(EvalStep::Yield(Box::new(save(&stack, kept.path, kept.matches)))),
    }
}

/// The Root op (offset 2) selects the root node once.
fn open_walk<'a, R: Recorder<'a>>(
    program: ProgramView<'_>,
    root: MatchValue<'a>,
    stack: &mut Vec<Frame<'a>>,
    kept: &mut R,
    limits: &EvalLimits,
) -> Result<(), EvalError> {
    let item = Item { node: root, pc: 3, cont: cont_of(program, 3), step: None };
    consume(item, stack, kept, program_end(program), limits)
}

/// How a [`walk`] under a node budget ended.
enum WalkEnd {
    Done,
    Yielded,
}

fn walk<'a, R: Recorder<'a>>(
    program: ProgramView<'_>,
    mut budget: u64,
    meter: &mut EntryMeter,
    stack: &mut Vec<Frame<'a>>,
    kept: &mut R,
    limits: &EvalLimits,
) -> Result<WalkEnd, EvalError> {
    let end = program_end(program);
    loop {
        let Some(top) = stack.last_mut() else {
            return Ok(WalkEnd::Done);
        };
        let Some(item) = advance(top, program, meter)? else {
            let frame = stack.pop().expect("stack top exists");
            if frame.stepped {
                kept.leave();
            }
            continue;
        };
        // An item cannot be handed back to its parent's iterator, so it is
        // staged as a fresh frame before the yield: the saved state resumes
        // exactly here.
        consume(item, stack, kept, end, limits)?;
        if budget == 0 {
            return Ok(WalkEnd::Yielded);
        }
        budget -= 1;
    }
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
    /// The node budget ran out. There is no yield state: a predicate
    /// eval either completes within fuel or the caller surfaces the
    /// typed fuel error (ADR-0079 D6).
    Exhausted,
}

/// [`eval_visit`]'s result: how the walk ended plus the nodes it
/// consumed — the ADR-0040 D6 budget unit, the caller's fuel charge.
#[derive(Copy, Clone, Debug)]
pub struct VisitOutcome {
    pub end: VisitEnd,
    pub nodes_visited: u64,
}

/// Streaming evaluation (M4.5-S08): every match is handed to `on_match`
/// as a live view, with the meter the walk holds to read it by, instead of
/// being recorded as a location path — the predicate VM tests values
/// existentially and never materializes the match set (no `Evaluation`, no
/// step trail).
/// Selector semantics are [`advance`], the same core [`eval`] and
/// [`eval_budgeted`] drive, so this cannot diverge from the frozen
/// ADR-0040 order/dedup rules — this loop differs only in match
/// delivery and storage discipline; plain `Child`/`Index` chains take
/// the established ADR-0043 D1 simple lane ([`visit_simple`]) with
/// identical accounting. Matches stream in raw program order,
/// duplicates included ([`Matches::canonical`] is where dedup lives);
/// existential consumers are insensitive to both. The `max_matches`
/// cap does not apply — nothing accumulates; the node budget is the
/// bound. Zero heap allocation up to a [`VISIT_FRAMES_HOT`]-deep frame
/// spine; deeper general walks spill.
pub fn eval_visit<'a, F>(
    program: &PathProgram,
    root: MatchValue<'a>,
    budget_nodes: u64,
    mut on_match: F,
) -> VisitOutcome
where
    F: FnMut(MatchValue<'a>, &mut EntryMeter) -> ControlFlow<()>,
{
    // It refuses nothing; a spent one would end a walk as spent fuel does.
    #[allow(clippy::disallowed_methods, reason = "meter: the caller's fuel bounds this walk")]
    let mut meter = EntryMeter::replay();
    if let Some(steps) = program.simple_steps() {
        return visit_simple(steps, root, budget_nodes, &mut meter, on_match);
    }
    let program = ProgramView::new(program);
    let end = program_end(program);
    let mut frames = VisitFrames::new();
    let mut budget = budget_nodes;
    let mut nodes_visited: u64 = 0;
    // The Root op (offset 2) selects the root node once, unbudgeted —
    // the run() convention, so a completing walk consumes exactly the
    // nodes eval_budgeted would (the congruence tests pin it).
    let staged = Item { node: root, pc: 3, cont: cont_of(program, 3), step: None };
    if stage_visit(staged, &mut frames, end, &mut meter, &mut on_match).is_break() {
        return VisitOutcome { end: VisitEnd::Stopped, nodes_visited };
    }
    loop {
        let Some(top) = frames.last_mut() else {
            return VisitOutcome { end: VisitEnd::Complete, nodes_visited };
        };
        let item = match advance(top, program, &mut meter) {
            Ok(Some(item)) => item,
            Ok(None) => {
                frames.pop_discard();
                continue;
            }
            Err(EvalError::TooManyMatches | EvalError::TooManyEntries) => {
                return VisitOutcome { end: VisitEnd::Exhausted, nodes_visited };
            }
        };
        if budget == 0 {
            debug_assert_eq!(nodes_visited, budget_nodes, "exhaustion consumes the exact budget");
            return VisitOutcome { end: VisitEnd::Exhausted, nodes_visited };
        }
        budget -= 1;
        nodes_visited += 1;
        if stage_visit(item, &mut frames, end, &mut meter, &mut on_match).is_break() {
            return VisitOutcome { end: VisitEnd::Stopped, nodes_visited };
        }
    }
}

/// The ADR-0043 D1 lane for `Child`/`Index` chains: direct cursor hops,
/// no frames, no op re-decode — at most one match by construction.
/// Accounting is item-for-item what the general loop would do (each
/// successful hop is the one item [`advance`] would produce, checked
/// against the budget before it is consumed); the congruence proptest
/// pins the equivalence across both lanes.
fn visit_simple<'a, F>(
    steps: super::program::SimpleSteps<'_>,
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
        let child = match (step, node) {
            (super::program::SimpleStep::Child(key), MatchValue::Obj(object)) => {
                select_child(object, key, meter)
            }
            (super::program::SimpleStep::Index(index), MatchValue::Arr(array)) => {
                select_index(array, index, meter)
            }
            (
                super::program::SimpleStep::Child(_) | super::program::SimpleStep::Index(_),
                MatchValue::Null
                | MatchValue::Bool(_)
                | MatchValue::I64(_)
                | MatchValue::F64(_)
                | MatchValue::Str(_)
                | MatchValue::Obj(_)
                | MatchValue::Arr(_),
            ) => Ok(None),
        };
        let child = match child {
            Ok(Some((_, child))) => child,
            // A failed hop is an empty match set — no item was produced, so
            // no node counts (the general loop's accounting, exactly).
            Ok(None) => return VisitOutcome { end: VisitEnd::Complete, nodes_visited },
            Err(EvalError::TooManyMatches | EvalError::TooManyEntries) => {
                return VisitOutcome { end: VisitEnd::Exhausted, nodes_visited };
            }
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
/// trail run() maintains does not exist here — no caller reads location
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
        Op::ChildAny => advance_child_any(frame, program, meter),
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

/// `*`: each entry is one selection.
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
        Progress::Obj { it, next_ord } => (it.next(meter)?.map(|(_, value)| value), next_ord),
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
        Progress::DescendObj { it, next_ord } => {
            (it.next(meter)?.map(|(_, value)| value), next_ord)
        }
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

/// Serialize the live stack into owned counters. The trail and the match
/// set move in unchanged — a yield costs O(frames), never O(matches)
/// (ADR-0040 D6). Cloning the match set here made every yield pay for
/// every match so far: at a per-slice budget the churn is
/// O(nodes / budget × matches) — the `path_program` nightly OOM of
/// 2026-09-12 (three `..[union]..[union]` inputs on a 20-node fixture,
/// 139 MiB churned for 1,872 matches at budget 3).
fn save(stack: &[Frame<'_>], path: Vec<u32>, matches: Matches) -> EvalState {
    let frames = stack
        .iter()
        .map(|f| SavedFrame {
            op_at: f.op_at,
            next_pc: f.next_pc,
            stepped: f.stepped,
            progress: match &f.progress {
                Progress::Fresh => SavedProgress::Fresh,
                Progress::Done => SavedProgress::Done,
                Progress::Obj { next_ord, .. } | Progress::Arr { next_ord, .. } => {
                    SavedProgress::Iter { next_ord: *next_ord }
                }
                Progress::SliceForward { it: _, ord, next, stop, step } => {
                    SavedProgress::SliceForward { ord: *ord, next: *next, stop: *stop, step: *step }
                }
                Progress::SliceBackward { next, stop, step } => {
                    SavedProgress::SliceBackward { next: *next, stop: *stop, step: *step }
                }
                Progress::Union { member } => SavedProgress::Union { member: *member },
                Progress::DescendObj { next_ord, .. } | Progress::DescendArr { next_ord, .. } => {
                    SavedProgress::DescendIter { next_ord: *next_ord }
                }
            },
        })
        .collect();
    EvalState { frames, path, matches }
}

/// Re-derive live frames from saved counters: each frame's node comes
/// from its parent's node plus the step it pushed (the path trail holds
/// them in stack order); iterators are recreated and fast-forwarded.
fn rebuild_frames<'a>(
    saved: &[SavedFrame],
    path: &[u32],
    root: MatchValue<'a>,
    meter: &mut EntryMeter,
) -> Result<Vec<Frame<'a>>, EvalError> {
    let mut frames = Vec::with_capacity(saved.len());
    let mut node = root;
    let mut step_idx = 0usize;
    for sf in saved {
        if sf.stepped {
            let step = path[step_idx];
            step_idx += 1;
            let child = child_at(node, step, meter)?;
            node = child.expect("saved path resolves against the same document");
        }
        let progress = match sf.progress {
            SavedProgress::Fresh => Progress::Fresh,
            SavedProgress::Done => Progress::Done,
            SavedProgress::Iter { next_ord } => match node {
                MatchValue::Obj(o) => {
                    let mut it = o.entries();
                    for _ in 0..next_ord {
                        it.next(meter)?.expect("saved ordinal within container");
                    }
                    Progress::Obj { it, next_ord }
                }
                MatchValue::Arr(a) => {
                    let mut it = a.elements();
                    for _ in 0..next_ord {
                        it.next(meter)?.expect("saved ordinal within container");
                    }
                    Progress::Arr { it, next_ord }
                }
                MatchValue::Null
                | MatchValue::Bool(_)
                | MatchValue::I64(_)
                | MatchValue::F64(_)
                | MatchValue::Str(_) => unreachable!("iterating frame on a container"),
            },
            SavedProgress::SliceForward { ord, next, stop, step } => {
                let MatchValue::Arr(a) = node else { unreachable!("slice progress on array") };
                let mut it = a.elements();
                for _ in 0..ord {
                    if it.next(meter)?.is_none() {
                        break;
                    }
                }
                Progress::SliceForward { it, ord, next, stop, step }
            }
            SavedProgress::SliceBackward { next, stop, step } => {
                Progress::SliceBackward { next, stop, step }
            }
            SavedProgress::Union { member } => Progress::Union { member },
            SavedProgress::DescendIter { next_ord } => match node {
                MatchValue::Obj(o) => {
                    let mut it = o.entries();
                    for _ in 0..next_ord {
                        it.next(meter)?.expect("saved ordinal within container");
                    }
                    Progress::DescendObj { it, next_ord }
                }
                MatchValue::Arr(a) => {
                    let mut it = a.elements();
                    for _ in 0..next_ord {
                        it.next(meter)?.expect("saved ordinal within container");
                    }
                    Progress::DescendArr { it, next_ord }
                }
                MatchValue::Null
                | MatchValue::Bool(_)
                | MatchValue::I64(_)
                | MatchValue::F64(_)
                | MatchValue::Str(_) => unreachable!("descend-iterating frame on a container"),
            },
        };
        frames.push(Frame {
            op_at: sf.op_at,
            next_pc: sf.next_pc,
            node,
            stepped: sf.stepped,
            progress,
        });
    }
    debug_assert_eq!(step_idx, path.len(), "every path step belongs to a frame");
    Ok(frames)
}

/// A container's entry by ordinal: a saved step's.
fn child_at<'a>(
    node: MatchValue<'a>,
    step: u32,
    meter: &mut EntryMeter,
) -> Result<Option<MatchValue<'a>>, EvalError> {
    match node {
        MatchValue::Obj(object) => {
            let mut entries = object.entries();
            for _ in 0..step {
                entries.next(meter)?;
            }
            Ok(entries.next(meter)?.map(|(_, value)| value))
        }
        MatchValue::Arr(array) => array.index(u64::from(step), meter),
        MatchValue::Null
        | MatchValue::Bool(_)
        | MatchValue::I64(_)
        | MatchValue::F64(_)
        | MatchValue::Str(_) => Ok(None),
    }
}

#[cfg(test)]
#[allow(clippy::disallowed_methods, reason = "test-only: each walk starts its own meter")]
mod charge_tests {
    use core::ops::ControlFlow;

    use super::{
        EntryMeter, EvalLimits, PATH_WALK_ENTRIES_MAX, VisitEnd, VisitOutcome, eval, visit_simple,
    };
    use crate::cursor::MatchValue;
    use crate::path::{PathProgram, compile};
    use crate::{JsonParser, TapeDoc};

    fn visit(program: &PathProgram, root: MatchValue<'_>, meter: &mut EntryMeter) -> VisitOutcome {
        let steps = program.simple_steps().expect("a plain chain");
        visit_simple(steps, root, u64::MAX, meter, |_, _| ControlFlow::Continue(()))
    }

    /// The simple lane and the frame walk charge one path alike: a key found
    /// and absent, an index from either end and past it, a failed hop.
    #[test]
    fn the_simple_lane_charges_what_the_frame_walk_does() {
        let text = br#"{"a":0,"b":[[1,2,3],{"c":[4,5]}],"d":{}}"#;
        let bytes = JsonParser::new().parse(text).expect("fixture");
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
            eval(&program, root, &EvalLimits::default(), &mut frames).expect("under the ceiling");
            assert_eq!(PATH_WALK_ENTRIES_MAX - lane.left(), charged, "{path}: the lane's charge");
            assert_eq!(lane.left(), frames.left(), "{path}: the frame walk's charge");
            if let Some(short) = u64::checked_sub(charged, 1) {
                let mut short = EntryMeter::with_limit(short);
                assert_eq!(visit(&program, root, &mut short).end, VisitEnd::Exhausted, "{path}");
            }
        }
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
