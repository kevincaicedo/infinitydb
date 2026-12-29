//! The catalog writer's index book at the detached control inbox, under a
//! power cut at each step of each acceptance (ADR-0216 D2, D4, D20;
//! ADR-0215 D3). Each trace is one of D2's and D20's races: a declaration
//! delta, cell 0's readiness delta, and a namespace request whose export
//! comes from a cell whose registry has not applied the deltas yet.
//!
//! A trace runs once uncut, then once for each cut point and each
//! acceptance that point passes: the point fires there, the drain returns
//! the cut, the disk loses what was not durable, and a boot decodes `META`
//! from it. After every boot:
//! - `META` is the uncut run's catalog before the cut acceptance (a cut
//!   before its swap) or after it (a cut after its swap or its answer),
//!   whole;
//! - the word moved only for a cut after the answer: no verdict without
//!   its payload (`writer.ack_after_swap`);
//! - once the step that bars it is in `META`, the catalog holds no retired
//!   generation (`writer.no_resurrect`), no pair a delta never declared
//!   (`writer.no_phantom`) and no record of a dropped namespace
//!   (`writer.ns_live`);
//! - the boot accepts the catalog and derives the hint from it alone.
//!
//! Each swap the uncut run made is also cut inside `write_meta`, by the
//! disk's dead switch after each of its operations in turn, then a power
//! cut: `META` is the catalog before that swap or after it, whole, nothing
//! is answered, and the boot holds the checks above.
//!
//! Engagement: each cut point must cut at least one acceptance of a trace,
//! and each exactly as many as the uncut run had steps that moved the
//! persisted epoch: every acceptance passes all three, and in these traces
//! a step that moves the epoch is an acceptance that swapped. A path that
//! swaps and answers without passing the cuts moves the epoch uncut. And
//! at least one cut inside a swap must lose what was not durable: the power
//! cut changes the disk's image.

use std::path::Path;
use std::rc::Rc;
use std::sync::Arc;

use inf_foundation::CellCount;
use inf_foundation::bounded::CapCensus;
use inf_foundation::fault::{self, FaultSpec};
use inf_log::NsId;
use inf_log::fs::SegmentFs;
use inf_server::{ControlHandle, ControlInbox, SimDisk};
use inf_store::ddl::Answer;
use inf_store::{
    CatalogError, INDEXES_PER_NODE_MAX, IndexCatalog, IndexDeclaration, IndexId, IndexKeyType,
    IndexPair, IndexSpec, IndexState, Keyspace, NsCatalog, NsMode, NsSpec, ReadinessDelta,
    StoreConfig,
};

const DIR: &str = "/node";
/// The named namespaces of every trace; the first is never dropped.
const NAMED: [u32; 2] = [16, 17];
/// The namespace-id counter of every catalog here.
const NEXT_NS_ID: u32 = 40;
/// More disk operations than one `META` swap makes: a swap the dead switch
/// still cuts after this many is reported, not cut further.
const SWAP_OPS_MAX: u64 = 32;

/// One message to the writer.
#[derive(Clone, Copy, Debug)]
enum Step {
    /// A `Create` of `pair` on `ns`, sent under the ticket.
    Create {
        pair: IndexPair,
        ns: u32,
    },
    Retire(IndexPair),
    /// A `Rebuild` of `pair` to the generation the ticket reserves.
    Rebuild(IndexPair),
    /// Cell 0's readiness delta.
    Ready(IndexPair),
    /// A namespace `SET` whose export is the lagging cell's.
    Set,
    /// A namespace `DROP` whose export is the lagging cell's. Its fan has
    /// not ended, so no notice follows: the drop stays pending.
    Drop(u32),
}

/// A pair no catalog may hold once `from` steps are in it.
#[derive(Clone, Copy, Debug)]
struct Barred {
    pair: IndexPair,
    from: usize,
    property: &'static str,
}

/// One race.
struct Trace {
    name: &'static str,
    /// The boot catalog's index records.
    boot: Vec<IndexSpec>,
    /// What the lagging cell's registry holds: what no delta reached.
    cell: Vec<IndexSpec>,
    steps: Vec<Step>,
    barred: Vec<Barred>,
    /// A namespace no record may name once `.1` steps are in the catalog.
    dropped: Option<(u32, usize)>,
}

impl Trace {
    /// A boot's refusal of `META`, named by the property it breaks: an
    /// index on the namespace this trace dropped is `writer.ns_live`; any
    /// other refusal is the decoder's alone and names no property.
    fn refusal(&self, err: &Unbootable) -> String {
        match err {
            Unbootable::Refused(CatalogError::IndexUnknownNamespace(ns))
                if self.dropped.is_some_and(|(dropped, _)| dropped == *ns) =>
            {
                format!("writer.ns_live: a boot refuses META: {err}")
            }
            Unbootable::Refused(_) | Unbootable::Unread(_) => {
                format!("a boot refuses META: {err}")
            }
        }
    }
}

/// Where a cut lands in an acceptance.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Cut {
    BeforeSwap,
    AfterSwap,
    AfterAnswer,
}

impl Cut {
    const ALL: [Cut; 3] = [Cut::BeforeSwap, Cut::AfterSwap, Cut::AfterAnswer];

    fn point(self) -> &'static str {
        match self {
            Cut::BeforeSwap => inf_server::fault::CATALOG_CUT_BEFORE_SWAP,
            Cut::AfterSwap => inf_server::fault::CATALOG_CUT_AFTER_SWAP,
            Cut::AfterAnswer => inf_server::fault::CATALOG_CUT_AFTER_ANSWER,
        }
    }

    /// Arms the cut at the `nth` acceptance after this call.
    fn arm(self, nth: u64) {
        match self {
            Cut::BeforeSwap => {
                fault::arm(inf_server::fault::CATALOG_CUT_BEFORE_SWAP, FaultSpec::Nth(nth));
            }
            Cut::AfterSwap => {
                fault::arm(inf_server::fault::CATALOG_CUT_AFTER_SWAP, FaultSpec::Nth(nth));
            }
            Cut::AfterAnswer => {
                fault::arm(inf_server::fault::CATALOG_CUT_AFTER_ANSWER, FaultSpec::Nth(nth));
            }
        }
    }
}

fn namespace(id: u32) -> NsSpec {
    NsSpec {
        id: NsId(id),
        name: format!("ns{id}").into_bytes(),
        mode: NsMode::Memory,
        fsync: None,
        policy: None,
        maxmemory: None,
        tier: None,
        path_entries_max: None,
    }
}

fn program() -> Vec<u8> {
    inf_doc::path::compile(b"$.price").expect("a valid path").as_bytes().to_vec()
}

fn pair(id: u32, generation: u64) -> IndexPair {
    IndexPair { id: IndexId(id), generation }
}

fn record(at: IndexPair, ns: u32, state: IndexState) -> IndexSpec {
    IndexSpec {
        id: at.id,
        generation: at.generation,
        ns: NsId(ns),
        name: format!("by{}", at.id.0).into_bytes(),
        program: program(),
        key_type: IndexKeyType::I64,
        state,
    }
}

/// A catalog of both namespaces and `records`, its counters past them.
fn catalog(records: &[IndexSpec]) -> NsCatalog {
    let next_id = records.iter().map(|r| r.id.0 + 1).max().unwrap_or(1);
    let next_generation = records.iter().map(|r| r.generation + 1).max().unwrap_or(1);
    let index = IndexCatalog { next_id, next_generation, entries: records.to_vec() };
    NsCatalog {
        next_id: NEXT_NS_ID,
        entries: NAMED.map(namespace).to_vec(),
        index,
        dropped: vec![],
    }
}

/// Why no boot reads a catalog from `META`.
#[derive(Debug)]
enum Unbootable {
    /// No `META`, or its envelope is unreadable.
    Unread(String),
    /// The payload's decoder refuses it.
    Refused(CatalogError),
}

impl std::fmt::Display for Unbootable {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Unbootable::Unread(err) => f.write_str(err),
            Unbootable::Refused(err) => write!(f, "{err}"),
        }
    }
}

/// `META` decoded as a boot decodes it, its refusal typed.
fn meta(disk: &SimDisk) -> Result<NsCatalog, Unbootable> {
    match inf_log::meta::read_meta(disk, Path::new(DIR)) {
        Ok(Some(payload)) => NsCatalog::decode(&payload).map_err(Unbootable::Refused),
        Ok(None) => Err(Unbootable::Unread("no META".to_owned())),
        Err(err) => Err(Unbootable::Unread(err.to_string())),
    }
}

/// A node at the detached inbox, and the cell whose registry lags.
struct Node {
    disk: SimDisk,
    control: Arc<ControlHandle>,
    inbox: ControlInbox,
    cell: Keyspace,
}

impl Node {
    /// A fresh disk holding the trace's boot catalog, and its boot.
    fn fresh(trace: &Trace) -> Result<Node, String> {
        let disk = SimDisk::new();
        disk.create_dir_all(Path::new(DIR)).map_err(|e| e.to_string())?;
        let seed = catalog(&trace.boot).encode();
        inf_log::meta::write_meta(&disk, Path::new(DIR), &seed).map_err(|e| e.to_string())?;
        Node::boot(disk, &trace.cell)
    }

    fn boot(disk: SimDisk, lagging: &[IndexSpec]) -> Result<Node, String> {
        let meta = inf_store::DurableCatalog::open(&disk, Path::new(DIR))
            .map_err(|e| format!("a boot refuses META: {e}"))?;
        let cells = CellCount::new(2).expect("two cells");
        let parts = ControlHandle::detached_with_catalog::<SimDisk>(&meta, cells, 0);
        let (control, inbox, _issuers, _tier) =
            parts.map_err(|e| format!("a boot refuses the catalog: {e}"))?;
        let census: Rc<CapCensus> = CapCensus::new(inf_foundation::CellId(0)).0;
        let mut cell = Keyspace::new(
            StoreConfig::default(),
            &inf_foundation::bounded::CapCensus::new(inf_foundation::CellId(0)).0,
        );
        cell.seed_catalog(&catalog(lagging), &census).map_err(|e| format!("the cell: {e:?}"))?;
        Ok(Node { disk, control, inbox, cell })
    }

    /// Sends `step` and drains the inbox. `Ok(false)` is a declaration or
    /// a `DROP` that was not accepted; `Err` is the drain's, a cut.
    fn send(&mut self, step: Step) -> std::io::Result<bool> {
        let control = Arc::clone(&self.control);
        let word = control.catalog_word();
        let ticket = control.ddl_try_acquire(0).expect("the ticket is free between programs");
        let accepted = match step {
            Step::Create { pair, ns } => {
                let id = ticket.reserve_index_id().expect("an id is left");
                let generation = ticket.reserve_index_generation().expect("a generation is left");
                let name = format!("by{}", pair.id.0).into_bytes();
                let declared =
                    IndexDeclaration::try_new(pair, NsId(ns), name, program(), IndexKeyType::I64);
                let declared = declared.expect("a valid declaration");
                let token = control.request_index_create(declared, id, generation);
                self.inbox.drain(&self.disk, Path::new(DIR))?;
                matches!(token.answer(word), Answer::Accepted(_))
            }
            Step::Retire(pair) => {
                let token = control.request_index_retire(&ticket, pair);
                self.inbox.drain(&self.disk, Path::new(DIR))?;
                matches!(token.answer(word), Answer::Accepted(_))
            }
            Step::Rebuild(pair) => {
                let generation = ticket.reserve_index_generation().expect("a generation is left");
                let token = control.request_index_rebuild(pair, generation);
                self.inbox.drain(&self.disk, Path::new(DIR))?;
                matches!(token.answer(word), Answer::Accepted(_))
            }
            Step::Ready(pair) => {
                assert!(control.report_ready(ReadinessDelta(pair)), "the inbox has room");
                self.inbox.drain(&self.disk, Path::new(DIR))?;
                true
            }
            Step::Set => {
                let export = self.cell.export_catalog(NEXT_NS_ID);
                let token = control.request_set(export, NsId(NAMED[0]));
                self.inbox.drain(&self.disk, Path::new(DIR))?;
                matches!(token.answer(word), Answer::Accepted(_))
            }
            Step::Drop(ns) => {
                let export = self.cell.export_catalog(NEXT_NS_ID);
                let token = control.request_drop(export, NsId(ns), false);
                self.inbox.drain(&self.disk, Path::new(DIR))?;
                matches!(token.answer(word), Answer::Accepted(_))
            }
        };
        drop(ticket);
        Ok(accepted)
    }
}

/// The checks of one boot from `disk`, whose `META` holds `steps` of the
/// trace.
fn judge_boot(trace: &Trace, disk: SimDisk, steps: usize, label: &str) -> Vec<String> {
    let meta = match meta(&disk) {
        Ok(meta) => meta,
        Err(err) => return vec![format!("{label}: {}", trace.refusal(&err))],
    };
    let mut found = Vec::new();
    for barred in trace.barred.iter().filter(|b| b.from <= steps) {
        let held = meta
            .index
            .entries
            .iter()
            .any(|r| r.id == barred.pair.id && r.generation == barred.pair.generation);
        if held {
            found.push(format!("{label}: {}: META holds {:?}", barred.property, barred.pair));
        }
    }
    if let Some((ns, from)) = trace.dropped
        && from <= steps
    {
        let named = meta.entries.iter().any(|e| e.id.0 == ns);
        let indexed = meta.index.entries.iter().any(|r| r.ns.0 == ns);
        if named || indexed {
            found.push(format!("{label}: writer.ns_live: META names dropped namespace {ns}"));
        }
    }
    let node = match Node::boot(disk, &[]) {
        Ok(node) => node,
        Err(err) => {
            found.push(format!("{label}: {err}"));
            return found;
        }
    };
    found.extend(judge_hint(&node, &meta, &format!("{label}: writer.hint_derived")));
    found
}

/// Every slot of `node`'s board against the hint `meta` derives: at a
/// record's rank among the live records, its generation if it is `Ready`.
fn judge_hint(node: &Node, meta: &NsCatalog, label: &str) -> Vec<String> {
    let mut live: Vec<&IndexSpec> =
        meta.index.entries.iter().filter(|r| r.state != IndexState::Dropping).collect();
    live.sort_by_key(|r| r.id);
    let board = node.control.index_board();
    let mut found = Vec::new();
    for slot in 0..INDEXES_PER_NODE_MAX {
        let want =
            live.get(slot).filter(|r| r.state == IndexState::Ready).map_or(0, |r| r.generation);
        if board.hint(slot) != want {
            found.push(format!("{label}: slot {slot} reads {}, want {want}", board.hint(slot)));
        }
    }
    found
}

/// The uncut run.
struct Uncut {
    /// `META` before each step and after the last.
    metas: Vec<NsCatalog>,
    /// The steps that moved the persisted epoch, in order.
    swapped: Vec<usize>,
    /// The final disk.
    disk: SimDisk,
}

fn uncut(trace: &Trace) -> Result<Uncut, String> {
    let mut node = Node::fresh(trace)?;
    let mut metas = vec![meta(&node.disk).map_err(|e| e.to_string())?];
    let mut swapped = Vec::new();
    for (at, step) in trace.steps.iter().enumerate() {
        let epoch = node.control.persisted_epoch();
        let accepted = node.send(*step).map_err(|e| format!("uncut: {step:?}: {e}"))?;
        if node.control.persisted_epoch() > epoch {
            swapped.push(at);
        }
        if !accepted {
            return Err(format!(
                "{}: uncut: {step:?} was refused: the race is not run",
                trace.name
            ));
        }
        // A `META` no boot decodes is named as `judge_boot` names it.
        let after = meta(&node.disk).map_err(|err| {
            format!("{}: uncut: after {step:?}: {}", trace.name, trace.refusal(&err))
        })?;
        metas.push(after);
    }
    Ok(Uncut { metas, swapped, disk: node.disk })
}

/// One run with `cut` armed at the `nth` acceptance: `None` when no
/// acceptance of the trace reaches it.
fn cut_run(trace: &Trace, cut: Cut, nth: u64, metas: &[NsCatalog]) -> Option<Vec<String>> {
    let label = format!("{}: {cut:?} #{nth}", trace.name);
    let mut node = match Node::fresh(trace) {
        Ok(node) => node,
        Err(err) => return Some(vec![format!("{label}: {err}")]),
    };
    fault::disarm_all();
    cut.arm(nth);
    let mut landed = None;
    for (at, step) in trace.steps.iter().enumerate() {
        let epoch = node.control.persisted_epoch();
        if node.send(*step).is_err() {
            landed = Some((at, epoch));
            break;
        }
    }
    let fired = fault::fired(cut.point());
    fault::disarm_all();
    let Some((at, epoch)) = landed else {
        return (fired != 0).then(|| vec![format!("{label}: the cut fired and the drain went on")]);
    };
    let mut found = Vec::new();
    let answered = node.control.persisted_epoch() > epoch;
    if answered != (cut == Cut::AfterAnswer) {
        found.push(format!("{label}: writer.ack_after_swap: the word moved: {answered}"));
    }
    // Before the answer the live hint is still the durable catalog's, the
    // one before the cut acceptance (I8).
    if cut != Cut::AfterAnswer {
        found.extend(judge_hint(&node, &metas[at], &format!("{label}: writer.hint_durable")));
    }
    let Node { disk, .. } = node;
    disk.power_cut(nth);
    let steps = if cut == Cut::BeforeSwap { at } else { at + 1 };
    match meta(&disk) {
        Ok(meta) if meta != metas[steps] => {
            found
                .push(format!("{label}: META is not the catalog of {steps} steps whole: {meta:?}"));
        }
        Ok(_) | Err(_) => {}
    }
    found.extend(judge_boot(trace, disk, steps, &label));
    Some(found)
}

/// One run cut inside the swap of step `at` after `ops` disk operations:
/// `None` when the swap needs no more than `ops`, else the violations and
/// whether the power cut changed the disk's image.
fn swap_cut_run(
    trace: &Trace,
    at: usize,
    ops: u64,
    metas: &[NsCatalog],
) -> Option<(Vec<String>, bool)> {
    let label = format!("{}: inside swap #{at} after {ops} ops", trace.name);
    fault::disarm_all();
    let mut node = match Node::fresh(trace) {
        Ok(node) => node,
        Err(err) => return Some((vec![format!("{label}: {err}")], false)),
    };
    for step in &trace.steps[..at] {
        if let Err(err) = node.send(*step) {
            return Some((vec![format!("{label}: uncut {step:?}: {err}")], false));
        }
    }
    let epoch = node.control.persisted_epoch();
    node.disk.cut_after_ops(ops);
    if node.send(trace.steps[at]).is_ok() {
        return None;
    }
    let mut found = Vec::new();
    if node.control.persisted_epoch() > epoch {
        found.push(format!("{label}: writer.ack_after_swap: answered over a cut swap"));
    }
    found.extend(judge_hint(&node, &metas[at], &format!("{label}: writer.hint_durable")));
    let Node { disk, .. } = node;
    let image = disk.image_digest();
    disk.power_cut((at as u64) << 8 | ops);
    let changed = disk.image_digest() != image;
    let steps = match meta(&disk) {
        Ok(meta) if meta == metas[at + 1] => at + 1,
        Ok(meta) if meta == metas[at] => at,
        Ok(meta) => {
            found.push(format!("{label}: META is neither catalog around the swap whole: {meta:?}"));
            at
        }
        Err(_) => at,
    };
    found.extend(judge_boot(trace, disk, steps, &label));
    Some((found, changed))
}

/// Every check of `trace`: its uncut run, then each cut at each acceptance.
fn sweep(trace: &Trace) -> Vec<String> {
    let Uncut { metas, swapped, disk } = match uncut(trace) {
        Ok(run) => run,
        Err(err) => return vec![err],
    };
    let mut found = judge_boot(trace, disk, trace.steps.len(), &format!("{}: uncut", trace.name));
    let mut cuts = [0u64; 3];
    for (count, cut) in cuts.iter_mut().zip(Cut::ALL) {
        // An acceptance a step at most, so the bound passes every one.
        for nth in 1..=trace.steps.len() as u64 + 1 {
            let Some(violations) = cut_run(trace, cut, nth, &metas) else { break };
            *count += 1;
            found.extend(violations);
        }
    }
    if cuts[0] == 0 {
        found.push(format!("{}: VACUOUS: no acceptance reached a cut", trace.name));
    }
    let swaps = swapped.len() as u64;
    if cuts.iter().any(|&count| count != swaps) {
        found.push(format!(
            "{}: the three cuts landed {cuts:?} times, the uncut run swapped {swaps} times",
            trace.name
        ));
    }
    let mut lost = 0u64;
    for &at in &swapped {
        let mut ops = 0;
        while let Some((violations, changed)) = swap_cut_run(trace, at, ops, &metas) {
            found.extend(violations);
            lost += u64::from(changed);
            ops += 1;
            if ops == SWAP_OPS_MAX {
                found.push(format!("{}: swap #{at} took {ops} ops or more", trace.name));
                break;
            }
        }
    }
    fault::disarm_all();
    if lost == 0 {
        found.push(format!("{}: VACUOUS: no cut inside a swap lost a byte", trace.name));
    }
    found
}

/// `Retire X`, then a readiness delta of `Y`, then a `SET` from a cell
/// that still holds `X`.
fn retire_then_ready() -> Trace {
    let (x, y) = (pair(1, 1), pair(2, 2));
    let boot =
        vec![record(x, NAMED[0], IndexState::Ready), record(y, NAMED[0], IndexState::Backfilling)];
    Trace {
        name: "retire_then_ready",
        cell: boot.clone(),
        boot,
        steps: vec![Step::Retire(x), Step::Ready(y), Step::Set],
        barred: vec![Barred { pair: x, from: 1, property: "writer.no_resurrect" }],
        dropped: None,
    }
}

/// A `Create Z` never sent, then a readiness delta of `Y`, then a `SET`
/// from a cell that declared `Z`.
fn create_never_sent() -> Trace {
    let (y, z) = (pair(2, 2), pair(3, 3));
    let boot = vec![record(y, NAMED[0], IndexState::Backfilling)];
    let cell = vec![boot[0].clone(), record(z, NAMED[0], IndexState::Declared)];
    Trace {
        name: "create_never_sent",
        boot,
        cell,
        steps: vec![Step::Ready(y), Step::Set],
        barred: vec![Barred { pair: z, from: 0, property: "writer.no_phantom" }],
        dropped: None,
    }
}

/// `Rebuild X`, a readiness delta at its old generation, in `order`, then
/// a `SET` from a cell that holds the old generation.
fn rebuild_and_old(rebuild_first: bool) -> Trace {
    let old = pair(1, 1);
    let boot = vec![record(old, NAMED[0], IndexState::Backfilling)];
    let (steps, from) = if rebuild_first {
        (vec![Step::Rebuild(old), Step::Ready(old), Step::Set], 1)
    } else {
        (vec![Step::Ready(old), Step::Rebuild(old), Step::Set], 2)
    };
    Trace {
        name: if rebuild_first { "rebuild_then_old" } else { "old_then_rebuild" },
        cell: boot.clone(),
        boot,
        steps,
        barred: vec![Barred { pair: old, from, property: "writer.no_resurrect" }],
        dropped: None,
    }
}

/// A namespace `DROP`, then a readiness delta of its index, then one of
/// another namespace's index, whose swap writes the namespace section the
/// writer retained, then a `SET` from a cell that still serves the dropped
/// namespace and its index.
fn drop_then_ready() -> Trace {
    let (x, y) = (pair(1, 1), pair(2, 2));
    let boot = vec![
        record(x, NAMED[1], IndexState::Backfilling),
        record(y, NAMED[0], IndexState::Backfilling),
    ];
    Trace {
        name: "drop_then_ready",
        cell: boot.clone(),
        boot,
        steps: vec![Step::Drop(NAMED[1]), Step::Ready(x), Step::Ready(y), Step::Set],
        barred: vec![Barred { pair: x, from: 1, property: "writer.ns_live" }],
        dropped: Some((NAMED[1], 1)),
    }
}

/// A readiness delta ahead of its `Create`, the `Create`, the delta
/// applied and confirmed, then a `Retire`: every kind of acceptance cut.
fn ahead_of_create() -> Trace {
    let x = pair(1, 1);
    Trace {
        name: "ahead_of_create",
        boot: Vec::new(),
        cell: Vec::new(),
        steps: vec![
            Step::Ready(x),
            Step::Create { pair: x, ns: NAMED[0] },
            Step::Ready(x),
            Step::Ready(x),
            Step::Retire(x),
        ],
        barred: vec![Barred { pair: x, from: 5, property: "writer.no_resurrect" }],
        dropped: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn clean(trace: &Trace) {
        let found = sweep(trace);
        assert!(found.is_empty(), "{} violations:\n{}", found.len(), found.join("\n"));
    }

    #[test]
    fn a_retired_index_stays_retired_through_every_cut() {
        clean(&retire_then_ready());
    }

    #[test]
    fn an_index_never_declared_reaches_no_catalog_through_any_cut() {
        clean(&create_never_sent());
    }

    #[test]
    fn a_rebuilt_index_keeps_no_old_generation_through_any_cut() {
        clean(&rebuild_and_old(true));
    }

    #[test]
    fn a_ready_index_rebuilt_keeps_no_old_generation_through_any_cut() {
        clean(&rebuild_and_old(false));
    }

    #[test]
    fn a_dropped_namespace_keeps_no_index_through_any_cut() {
        clean(&drop_then_ready());
    }

    #[test]
    fn every_kind_of_acceptance_is_cut_at_each_step() {
        clean(&ahead_of_create());
    }
}
