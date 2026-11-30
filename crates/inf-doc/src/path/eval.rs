//! Deterministic path evaluation (ADR-0217 D3–D6).
//!
//! A frame-stack DFS over [`DocValue`] cursors: each frame applies one
//! op to one node and iterates its selections; pops emit **program
//! order** (document order within every selector, member order across
//! union members, step order for slices — the frozen raw order, D4).
//! Matches are identified by **location paths** — entry-ordinal steps
//! from the root — the form-agnostic identity that makes document-order
//! sorting, dedup, and §3.4 R5 prefix-overlap detection pure integer
//! work (D3).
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

use crate::cursor::{ArrCursor, ArrEntries, DocValue, ObjCursor, ObjEntries};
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
    fn reach(&self) -> u64 {
        match self.spent {
            Spent::Refuses if !cfg!(inf_canary_path_meter_off) => self.left,
            Spent::Refuses | Spent::Counts => u64::MAX,
        }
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

/// What a key compare of `compared_bytes` charges with its entry: the entry's
/// one covers the first block.
fn compare_charge(compared_bytes: usize) -> u64 {
    compared_bytes.div_ceil(ENTRY_COMPARE_BYTES).max(1) as u64
}

/// The entry `key` names and its ordinal. Each entry the search passes is
/// charged, with the bytes its compare may read: none when the two lengths
/// differ, as equal lengths are compared first.
fn select_key<'a>(
    object: ObjCursor<'a>,
    key: &[u8],
    meter: &mut EntryMeter,
) -> Result<Option<(u32, DocValue<'a>)>, EvalError> {
    let compared = compare_charge(key.len());
    for (ord, (name, value)) in (0u32..).zip(object.iter()) {
        let name = name.as_bytes();
        meter.charge(if name.len() == key.len() { compared } else { 1 })?;
        if name == key {
            return Ok(Some((ord, value)));
        }
    }
    Ok(None)
}

/// The array's length, charged: both forms count it as the tape walks it.
fn charged_len(array: ArrCursor<'_>, meter: &mut EntryMeter) -> Result<u64, EvalError> {
    let (_, passed) = array.index_within(u64::MAX, meter.reach());
    meter.charge(passed)?;
    Ok(passed)
}

/// The element at `ordinal`, the entries up to it charged, or the whole
/// array's when it has none. The walk stops one entry past what is left, so
/// a refused one is bounded by the meter before the charge is.
fn select_ordinal<'a>(
    array: ArrCursor<'a>,
    ordinal: u64,
    meter: &mut EntryMeter,
) -> Result<Option<(u32, DocValue<'a>)>, EvalError> {
    let (value, passed) = array.index_within(ordinal, meter.reach());
    meter.charge(passed)?;
    // A found ordinal is below an element count, which is a `u32`.
    Ok(value.and_then(|value| Some((u32::try_from(ordinal).ok()?, value))))
}

/// `Index(i)`: a negative one adds the length (the RedisJSON rule), charged
/// beside its element's ordinal.
fn select_index<'a>(
    array: ArrCursor<'a>,
    index: i64,
    meter: &mut EntryMeter,
) -> Result<Option<(u32, DocValue<'a>)>, EvalError> {
    let ordinal = match u64::try_from(index) {
        Ok(ordinal) => ordinal,
        Err(_) => match charged_len(array, meter)?.checked_add_signed(index) {
            Some(ordinal) => ordinal,
            None => return Ok(None),
        },
    };
    select_ordinal(array, ordinal, meter)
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

/// Resolve a location path against a root — O(depth) hops (each hop an
/// ordinal walk within one container).
pub fn resolve<'a>(root: DocValue<'a>, steps: &[u32]) -> Option<DocValue<'a>> {
    let mut node = root;
    for &step in steps {
        node = match node {
            DocValue::Obj(o) => o.iter().nth(step as usize)?.1,
            DocValue::Arr(a) => a.index(step as usize)?,
            DocValue::Null
            | DocValue::Bool(_)
            | DocValue::I64(_)
            | DocValue::F64(_)
            | DocValue::Str(_) => return None,
        };
    }
    Some(node)
}

/// One live frame: `op_at` applies to `node`; selections continue at
/// `next_pc`. `stepped` marks whether entering this frame pushed one
/// step onto the shared path trail.
struct Frame<'a> {
    op_at: u32,
    next_pc: u32,
    node: DocValue<'a>,
    stepped: bool,
    progress: Progress<'a>,
}

enum Progress<'a> {
    Fresh,
    /// One-shot op already fired.
    Done,
    Obj {
        it: ObjEntries<'a>,
        next_ord: u32,
    },
    Arr {
        it: ArrEntries<'a>,
        next_ord: u32,
    },
    /// A slice of a positive step: one pass from the array's start, entry
    /// `ord` next; the bounds are ordinals, `u32::MAX` past every array.
    SliceForward {
        it: ArrEntries<'a>,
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
        it: ObjEntries<'a>,
        next_ord: u32,
    },
    DescendArr {
        it: ArrEntries<'a>,
        next_ord: u32,
    },
}

/// A produced work item: apply the op at `pc` to `node` (`pc == end`
/// means `node` is a match); `cont` is that op's continuation.
struct Item<'a> {
    node: DocValue<'a>,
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

/// Evaluate, every selection charged to the command's `meter`. In debug
/// builds the whole run is executed twice and compared, its spend too — the
/// determinism invariant (ADR-0217 D5), absent from release hot paths (the
/// DST fleet consumes [`Matches`] equality directly).
pub fn eval<'a>(
    program: &PathProgram,
    root: DocValue<'a>,
    limits: &EvalLimits,
    meter: &mut EntryMeter,
) -> Result<Matches, EvalError> {
    #[cfg(debug_assertions)]
    #[allow(clippy::disallowed_methods, reason = "meter: the debug re-run's own (ADR-0217 D6)")]
    let mut scratch = meter.scratch();
    let result = run_to_end(program, root, limits, meter);
    #[cfg(debug_assertions)]
    {
        let again = run_to_end(program, root, limits, &mut scratch);
        debug_assert_eq!(result, again, "evaluation is deterministic (L7)");
        debug_assert_eq!(meter.left, scratch.left, "a re-run spends what the first run spent");
    }
    result
}

fn run_to_end<'a>(
    program: &PathProgram,
    root: DocValue<'a>,
    limits: &EvalLimits,
    meter: &mut EntryMeter,
) -> Result<Matches, EvalError> {
    match run(program, root, limits, u64::MAX, None, meter)? {
        EvalStep::Done(matches) => Ok(matches),
        EvalStep::Yield(_) => unreachable!("unbounded budget cannot yield"),
    }
}

/// Evaluate under a node budget; `resume` continues a prior yield.
/// The budget is decremented once per visited node (the §4.1 `Descend`
/// yield row: the caller's slice budget is M).
pub fn eval_budgeted<'a>(
    program: &PathProgram,
    root: DocValue<'a>,
    limits: &EvalLimits,
    budget_nodes: u64,
    resume: Option<Box<EvalState>>,
) -> Result<EvalStep, EvalError> {
    #[allow(clippy::disallowed_methods, reason = "meter: a node budget bounds this walk")]
    let mut meter = EntryMeter::replay();
    run(program, root, limits, budget_nodes, resume, &mut meter)
}

fn run<'a>(
    program: &PathProgram,
    root: DocValue<'a>,
    limits: &EvalLimits,
    mut budget: u64,
    resume: Option<Box<EvalState>>,
    meter: &mut EntryMeter,
) -> Result<EvalStep, EvalError> {
    let program = ProgramView::new(program);
    let end = program_end(program);
    let mut path: Vec<u32>;
    let mut matches: Matches;
    let mut stack: Vec<Frame<'a>>;
    match resume {
        Some(state) => {
            let state = *state;
            path = state.path;
            matches = state.matches;
            stack = rebuild_frames(&state.frames, &path, root);
        }
        None => {
            path = Vec::new();
            matches = Matches::default();
            stack = Vec::new();
            // The Root op (offset 2) selects the root node once.
            let item = Item { node: root, pc: 3, cont: cont_of(program, 3), step: None };
            consume(item, &mut stack, &mut path, &mut matches, end, limits)?;
        }
    }
    loop {
        let Some(top) = stack.last_mut() else {
            return Ok(EvalStep::Done(matches));
        };
        let Some(item) = advance(top, program, meter)? else {
            let frame = stack.pop().expect("stack top exists");
            if frame.stepped {
                path.pop();
            }
            continue;
        };
        if budget == 0 {
            // Re-stage the item: rewinding the parent iterator is not
            // possible, so the item becomes a Fresh frame first — the
            // saved state then resumes exactly here.
            consume(item, &mut stack, &mut path, &mut matches, end, limits)?;
            return Ok(EvalStep::Yield(Box::new(save(&stack, path, matches))));
        }
        budget -= 1;
        consume(item, &mut stack, &mut path, &mut matches, end, limits)?;
    }
}

/// Record a finished item as a match, or push its frame.
fn consume<'a>(
    item: Item<'a>,
    stack: &mut Vec<Frame<'a>>,
    path: &mut Vec<u32>,
    matches: &mut Matches,
    end: u32,
    limits: &EvalLimits,
) -> Result<(), EvalError> {
    if item.pc == end {
        return matches.record(path, item.step, limits.max_matches);
    }
    if let Some(step) = item.step {
        path.push(step);
    }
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
            node: DocValue::Null,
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
/// as a live cursor instead of being recorded as a location path — the
/// predicate VM tests values existentially and never materializes the
/// match set (no `Matches`, no step trail, no second `resolve` walk).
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
    root: DocValue<'a>,
    budget_nodes: u64,
    mut on_match: F,
) -> VisitOutcome
where
    F: FnMut(DocValue<'a>) -> ControlFlow<()>,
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
    if stage_visit(staged, &mut frames, end, &mut on_match).is_break() {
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
        if stage_visit(item, &mut frames, end, &mut on_match).is_break() {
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
    root: DocValue<'a>,
    budget_nodes: u64,
    meter: &mut EntryMeter,
    mut on_match: F,
) -> VisitOutcome
where
    F: FnMut(DocValue<'a>) -> ControlFlow<()>,
{
    let mut node = root;
    let mut budget = budget_nodes;
    let mut nodes_visited: u64 = 0;
    for step in steps {
        let child = match (step, node) {
            (super::program::SimpleStep::Child(key), DocValue::Obj(object)) => {
                select_key(object, key, meter)
            }
            (super::program::SimpleStep::Index(index), DocValue::Arr(array)) => {
                select_index(array, index, meter)
            }
            (
                super::program::SimpleStep::Child(_) | super::program::SimpleStep::Index(_),
                DocValue::Null
                | DocValue::Bool(_)
                | DocValue::I64(_)
                | DocValue::F64(_)
                | DocValue::Str(_)
                | DocValue::Obj(_)
                | DocValue::Arr(_),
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
    let end = if on_match(node).is_break() { VisitEnd::Stopped } else { VisitEnd::Complete };
    VisitOutcome { end, nodes_visited }
}

/// Deliver a finished item to the visitor, or push its frame. The step
/// trail run() maintains does not exist here — no caller reads location
/// paths, so `stepped` is dead weight kept false.
fn stage_visit<'a, F>(
    item: Item<'a>,
    frames: &mut VisitFrames<'a>,
    end: u32,
    on_match: &mut F,
) -> ControlFlow<()>
where
    F: FnMut(DocValue<'a>) -> ControlFlow<()>,
{
    if item.pc == end {
        return on_match(item.node);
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
            let DocValue::Obj(object) = frame.node else { return Ok(None) };
            let found = select_key(object, key, meter)?;
            Ok(found.map(|(ord, value)| child_item(frame, program, value, ord)))
        }
        Op::Index(index) => {
            if !take_once(frame) {
                return Ok(None);
            }
            let DocValue::Arr(array) = frame.node else { return Ok(None) };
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
            DocValue::Obj(o) => Progress::Obj { it: o.iter(), next_ord: 0 },
            DocValue::Arr(a) => Progress::Arr { it: a.iter(), next_ord: 0 },
            DocValue::Null
            | DocValue::Bool(_)
            | DocValue::I64(_)
            | DocValue::F64(_)
            | DocValue::Str(_) => Progress::Done,
        };
    }
    let (value, next_ord) = match &mut frame.progress {
        Progress::Obj { it, next_ord } => (it.next().map(|(_, value)| value), next_ord),
        Progress::Arr { it, next_ord } => (it.next(), next_ord),
        Progress::Fresh
        | Progress::Done
        | Progress::SliceForward { .. }
        | Progress::SliceBackward { .. }
        | Progress::Union { .. }
        | Progress::DescendObj { .. }
        | Progress::DescendArr { .. } => return Ok(None),
    };
    let Some(value) = value else { return Ok(None) };
    meter.charge(1)?;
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
            DocValue::Arr(array) => open_slice(array, spec, meter)?,
            DocValue::Null
            | DocValue::Bool(_)
            | DocValue::I64(_)
            | DocValue::F64(_)
            | DocValue::Str(_)
            | DocValue::Obj(_) => Progress::Done,
        };
    }
    match &mut frame.progress {
        Progress::SliceForward { it, ord, next, stop, step } => {
            while *ord < *stop
                && let Some(value) = it.next()
            {
                meter.charge(1)?;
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
            let DocValue::Arr(array) = frame.node else { unreachable!("slice progress on array") };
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
    array: ArrCursor<'a>,
    spec: &super::ast::SliceSpec,
    meter: &mut EntryMeter,
) -> Result<Progress<'a>, EvalError> {
    let backward = spec.step.is_some_and(|step| step < 0);
    let from_end = [spec.start, spec.end].into_iter().flatten().any(|bound| bound < 0);
    // An array's element count is a `u32`.
    let len = match backward || from_end {
        true => i64::try_from(charged_len(array, meter)?).unwrap_or(i64::MAX),
        false => i64::MAX,
    };
    let (next, stop, step) = resolve_slice(spec, len);
    if backward {
        return Ok(Progress::SliceBackward { next, stop, step });
    }
    let ordinal = |bound: i64| u32::try_from(bound).unwrap_or(u32::MAX);
    Ok(Progress::SliceForward {
        it: array.iter(),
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
                DocValue::Obj(o) => Progress::DescendObj { it: o.iter(), next_ord: 0 },
                DocValue::Arr(a) => Progress::DescendArr { it: a.iter(), next_ord: 0 },
                DocValue::Null
                | DocValue::Bool(_)
                | DocValue::I64(_)
                | DocValue::F64(_)
                | DocValue::Str(_) => Progress::Done,
            };
            let cont = cont_of(program, sel_at);
            return Ok(Some(Item { node: frame.node, pc: sel_at, cont, step: None }));
        }
        Progress::DescendObj { it, next_ord } => (it.next().map(|(_, value)| value), next_ord),
        Progress::DescendArr { it, next_ord } => (it.next(), next_ord),
        Progress::Done
        | Progress::Obj { .. }
        | Progress::Arr { .. }
        | Progress::SliceForward { .. }
        | Progress::SliceBackward { .. }
        | Progress::Union { .. } => return Ok(None),
    };
    let Some(value) = value else { return Ok(None) };
    meter.charge(1)?;
    let ord = *next_ord;
    *next_ord += 1;
    Ok(Some(Item { node: value, pc: frame.op_at, cont: sel_at, step: Some(ord) }))
}

fn child_item<'a>(
    frame: &Frame<'a>,
    program: ProgramView<'_>,
    value: DocValue<'a>,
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
fn rebuild_frames<'a>(saved: &[SavedFrame], path: &[u32], root: DocValue<'a>) -> Vec<Frame<'a>> {
    let mut frames = Vec::with_capacity(saved.len());
    let mut node = root;
    let mut step_idx = 0usize;
    for sf in saved {
        if sf.stepped {
            let step = path[step_idx];
            step_idx += 1;
            node = resolve(node, &[step]).expect("saved path resolves against the same document");
        }
        let progress = match sf.progress {
            SavedProgress::Fresh => Progress::Fresh,
            SavedProgress::Done => Progress::Done,
            SavedProgress::Iter { next_ord } => match node {
                DocValue::Obj(o) => {
                    let mut it = o.iter();
                    for _ in 0..next_ord {
                        it.next().expect("saved ordinal within container");
                    }
                    Progress::Obj { it, next_ord }
                }
                DocValue::Arr(a) => {
                    let mut it = a.iter();
                    for _ in 0..next_ord {
                        it.next().expect("saved ordinal within container");
                    }
                    Progress::Arr { it, next_ord }
                }
                DocValue::Null
                | DocValue::Bool(_)
                | DocValue::I64(_)
                | DocValue::F64(_)
                | DocValue::Str(_) => unreachable!("iterating frame on a container"),
            },
            SavedProgress::SliceForward { ord, next, stop, step } => {
                let DocValue::Arr(a) = node else { unreachable!("slice progress on array") };
                let mut it = a.iter();
                it.by_ref().take(ord as usize).for_each(drop);
                Progress::SliceForward { it, ord, next, stop, step }
            }
            SavedProgress::SliceBackward { next, stop, step } => {
                Progress::SliceBackward { next, stop, step }
            }
            SavedProgress::Union { member } => Progress::Union { member },
            SavedProgress::DescendIter { next_ord } => match node {
                DocValue::Obj(o) => {
                    let mut it = o.iter();
                    for _ in 0..next_ord {
                        it.next().expect("saved ordinal within container");
                    }
                    Progress::DescendObj { it, next_ord }
                }
                DocValue::Arr(a) => {
                    let mut it = a.iter();
                    for _ in 0..next_ord {
                        it.next().expect("saved ordinal within container");
                    }
                    Progress::DescendArr { it, next_ord }
                }
                DocValue::Null
                | DocValue::Bool(_)
                | DocValue::I64(_)
                | DocValue::F64(_)
                | DocValue::Str(_) => unreachable!("descend-iterating frame on a container"),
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
    frames
}

#[cfg(test)]
#[allow(clippy::disallowed_methods, reason = "test-only: each walk starts its own meter")]
mod charge_tests {
    use core::ops::ControlFlow;

    use super::{
        EntryMeter, EvalLimits, PATH_WALK_ENTRIES_MAX, VisitEnd, VisitOutcome, eval, visit_simple,
    };
    use crate::cursor::DocValue;
    use crate::path::{PathProgram, compile};
    use crate::{JsonParser, TapeDoc};

    fn visit(program: &PathProgram, root: DocValue<'_>, meter: &mut EntryMeter) -> VisitOutcome {
        let steps = program.simple_steps().expect("a plain chain");
        visit_simple(steps, root, u64::MAX, meter, |_| ControlFlow::Continue(()))
    }

    /// The simple lane and the frame walk charge one path alike: a key found
    /// and absent, an index from either end and past it, a failed hop.
    #[test]
    fn the_simple_lane_charges_what_the_frame_walk_does() {
        let text = br#"{"a":0,"b":[[1,2,3],{"c":[4,5]}],"d":{}}"#;
        let bytes = JsonParser::new().parse(text).expect("fixture");
        let doc = TapeDoc::from_bytes(&bytes).expect("validates");
        let root = DocValue::from(doc.root());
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
