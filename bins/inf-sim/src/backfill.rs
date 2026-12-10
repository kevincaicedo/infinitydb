//! `m45-backfill` (M4.5-S05, ADR-0216 D8, D15): crash-at-every-backfill-phase
//! under the deterministic full-node driver — the S05 AC 3 scenario.
//!
//! One seeded life: boot → durable-ns DDL → a document corpus → an
//! index-bearing catalog persisted through the production `META` swap →
//! then one power cut **at each backfill phase** (before the walk, mid-
//! walk, after a cell reported ready, after the fleet flipped), each
//! followed by a reboot that must regress every index to `backfilling`
//! (ADR-0216 D8), refuse bindings typed while rebuilding, restart the
//! walk from zero (ADR-0216 D15 — no watermark survives), and re-converge.
//! Foreground mutations race the mid-walk leg through the real plane
//! bracket.
//!
//! The oracle is the S05 "ready only with verified contents" rule made
//! executable: the **first moment** any cell's catalog entry reads
//! `ready`, that cell's tree must equal the from-scratch derivation off
//! its own recovered documents (the read-only digest walk — independent
//! of the maintenance/backfill code), and the final boot verifies every
//! cell × index the same way. `--verify-determinism` runs the scenario
//! twice and requires `trace_hash` identity (L7).

use crate::driver::{Clause, Violations};
use std::collections::BTreeSet;
use std::path::PathBuf;
use std::rc::Rc;

use inf_doc::path::{EntryMeter, EvalLimits, compile, eval};
use inf_doc::{MatchValue, PathProgram, TapeDoc};
use inf_foundation::CellId;
use inf_foundation::rng::{Entropy, SplitMix64};
use inf_foundation::time::{Clock, Nanos, VirtualClock};
use inf_log::fs::sim::{SimDisk, StallConfig};
use inf_store::{
    CheckpointImage, IndexId, IndexKeyBuf, IndexKeySink, IndexKeyType, IndexScalar, IndexSpec,
    IndexState, Keyspace, MaintLimits, NsId, OrderedCursor, SlotRouter, index_key_encode,
};

use crate::durable::{
    DurableScenario, DurableWorkload, MiniClient, Node, TraceObserver, WakeLeg, boot, build_disk,
};
use crate::net::Plant;

mod admit_wire;

/// The index of the trim and census legs: db 0's, a memory database, so a
/// flush reaches it.
const TRIM_INDEX: IndexId = IndexId(3);
/// [`TRIM_INDEX`]'s path: every string of a document's `t` array.
const TRIM_PATH: &str = "$.t[*]";

/// The two declarations under test: a numeric chain and a string chain
/// (the `[*]` multi-match class is store-level-proven in
/// `index_backfill_storm`; the sim exercises the machine, not the eval).
const INDEXES: &[(u32, &str, IndexKeyType)] =
    &[(1, "$.price", IndexKeyType::F64), (2, "$.tag", IndexKeyType::Utf8)];

/// Scenario knobs — the DSL v0 shape (a struct, not a language).
#[derive(Debug)]
pub struct BackfillScenario {
    pub seed: u64,
    pub cells: u16,
    /// Corpus documents written before the declarations persist.
    pub docs: u64,
    /// Max virtual nanoseconds per scheduler step.
    pub step_ns_max: u64,
}

impl BackfillScenario {
    #[must_use]
    pub fn m45_backfill(seed: u64) -> BackfillScenario {
        // The corpus is sized so the walk spans many MAINTAIN ticks —
        // the mid-walk cut must land inside a genuinely open window
        // (the cut record discloses the scanned count it landed on).
        BackfillScenario { seed, cells: 2, docs: 4000, step_ns_max: 2_000_000 }
    }
}

#[derive(Debug, Default)]
pub struct BackfillReport {
    pub violations: Violations,
    /// Cap census rows read at the end of every life, summed over the
    /// cells and lives (node sum): the census oracle's liveness.
    pub cap_rows_checked: u64,
    /// Census rows the crossing rule judged (their `crossings > 0`), summed
    /// the same way: the rule's engagement.
    pub cap_rows_crossed: u64,
    /// Boots driven (setup + one per phase cut).
    pub boots: u64,
    /// Power cuts in order, each with the walk progress it landed on.
    pub cuts: Vec<String>,
    /// Ready-implies-verified oracle checks that ran.
    pub ready_checks: u64,
    /// Trees whose structure the oracle walked (`IndexTree::validate`):
    /// zero at run end is itself a violation.
    pub tree_walks: u64,
    /// Typed binding refusals observed while a rebuild was in progress —
    /// zero at run end is itself a violation (the window went untested).
    pub refused_bindings: u64,
    /// Mid-walk foreground mutations that raced the walk.
    pub raced_mutations: u64,
    pub scheduler_steps: u64,
    pub trace_hash: u64,
    pub state_hash: u64,
}

impl BackfillReport {
    #[must_use]
    pub fn ok(&self) -> bool {
        self.violations.is_empty()
    }
}

/// Boot parameters: no writers (traffic is scenario-driven), the
/// reorder-only device (F-L04-06: plain writes land off the timeline,
/// fsyncs instant so the phase windows stay tight), checkpoints effectively off (index sidecars are
/// S06 — this
/// scenario must exercise the rebuild-from-log path).
pub(crate) fn base(scenario: &BackfillScenario) -> DurableScenario {
    DurableScenario {
        seed: scenario.seed,
        workload: DurableWorkload::KeyValue,
        cells: scenario.cells,
        always_writers: 0,
        esec_think_ns_max: 0,
        always_think_ns_max: 0,
        esec_writers: 0,
        mem_writers: 0,
        ops_per_writer: 0,
        keys_per_writer: 0,
        value_max: 0,
        value_pad_max: 0,
        step_ns_max: scenario.step_ns_max,
        double_cut: false,
        plant: Plant::None,
        segment_bytes: 64 << 10,
        ckpt_interval_bytes: 1 << 30,
        ckpt_stream_bytes_per_sec: None,
        ckpt_section_bytes: None,
        ckpt_section_bound: None,
        stall: Some(StallConfig::write_reorder()),
        replay_canary: false,
        clean_stop: false,
        io_mode: inf_server::SegmentIoMode::Buffered,
        frames_in_flight: 1,
        device: Default::default(),
        budget_oracle: false,
        ckpt_overrun: None,
        reorder_oracle: false,
        ckpt_direct_refused_after: None,
        fill: Default::default(),
        group: Default::default(),
        ack_wakes_per_turn: inf_server::limits::ACK_WAKES_PER_TURN,
        prelude: None,
        recycle_slots: 0,
        prealloc: inf_server::PreallocPolicy::DEFAULT,
        recycle_oracle: false,
        recycle_open_fault: false,
        lift_regime: false,
        spin_iters: DurableScenario::SPIN_ITERS,
        tier_budget: None,
        epoch_marks: None,
        ledger_wedge: None,
        stop_tick: false,
        fill_dense: false,
        wake: WakeLeg::OFF,
        mget_audits: None,
    }
}

fn key_of(i: u64) -> Vec<u8> {
    format!("d:{i:05}").into_bytes()
}

fn doc_of(i: u64) -> Vec<u8> {
    // i64/f64 coercion diversity on `price` (the one-truth-table rule is
    // S02-proven; here it just keeps the corpus honest).
    let price = if i.is_multiple_of(3) { format!("{}", i % 97) } else { format!("{}.5", i % 97) };
    format!(r#"{{"price":{price},"tag":"t{}"}}"#, i % 17).into_bytes()
}

/// From-scratch truth for one `(cell, index)`: the read-only digest walk
/// over the cell's recovered documents, evaluated + encoded through
/// public APIs — independent of the hook and the walk (shared with the
/// S06 sidecar scenario).
pub(crate) fn cell_truth(
    ks: &Keyspace,
    ns: NsId,
    program: &PathProgram,
    key_type: IndexKeyType,
    now: Nanos,
) -> BTreeSet<(Vec<u8>, u64)> {
    let mut out = BTreeSet::new();
    // A numbered database's store is not a named namespace's.
    let numbered = || usize::try_from(ns.0).ok().and_then(|db| ks.db(db));
    let Some(store) = ks.ns_store(ns).or_else(numbered) else { return out };
    let mut buf = IndexKeyBuf::new();
    let mut cursor = 0u64;
    loop {
        cursor = store.digest_checkpoint_images(cursor, 128, now, |key, image, _expire| {
            let CheckpointImage::JsonDoc { idoc, .. } = image else { return };
            let tape = TapeDoc::from_validated_bytes(idoc);
            #[allow(clippy::disallowed_methods, reason = "meter: one a document of the truth scan")]
            let mut meter = EntryMeter::new();
            let Ok(evaluation) = eval(program, tape.root(), &EvalLimits::default(), &mut meter)
            else {
                return;
            };
            let hash = ks.hasher().hash(key);
            for &value in evaluation.values() {
                let key = match value {
                    MatchValue::Null => index_key_encode(key_type, IndexScalar::Null, &mut buf),
                    MatchValue::Bool(b) => {
                        index_key_encode(key_type, IndexScalar::Bool(b), &mut buf)
                    }
                    MatchValue::I64(v) => index_key_encode(key_type, IndexScalar::I64(v), &mut buf),
                    MatchValue::F64(f) => index_key_encode(key_type, IndexScalar::F64(f), &mut buf),
                    MatchValue::Str(text) => {
                        let mut sink = IndexKeySink::new(key_type, &mut buf);
                        let Ok(key) = text.text_into(&mut sink, &mut meter) else { return };
                        key
                    }
                    MatchValue::Obj(_) | MatchValue::Arr(_) => continue,
                };
                if key.is_ok() {
                    out.insert((buf.as_bytes().to_vec(), hash));
                }
            }
        });
        if cursor == 0 {
            return out;
        }
    }
}

pub(crate) fn cell_tree(ks: &Keyspace, ns: NsId, id: IndexId) -> BTreeSet<(Vec<u8>, u64)> {
    let mut out = BTreeSet::new();
    let Some(tree) = ks.idx_tree(ns, id) else { return out };
    let mut cursor = OrderedCursor::from_start();
    while let Some((key, entry_ref)) = tree.cursor_next(&mut cursor) {
        out.insert((key.to_vec(), entry_ref.to_raw()));
    }
    out
}

/// The tree's own check of its nodes, separators and heap, beside the oracle
/// that compares what it holds. Answers the trees walked.
pub(crate) fn walk_tree(
    ks: &Keyspace,
    cell: usize,
    ns: NsId,
    id: IndexId,
    context: &'static str,
    violations: &mut Violations,
) -> u64 {
    let Some(tree) = ks.idx_tree(ns, id) else { return 0 };
    if let Err(fault) = tree.validate() {
        violations.push(
            Clause::named(context),
            format!("{context}: cell {cell} index {} unsound: {fault:?}", id.0),
        );
    }
    1
}

/// The ready-implies-verified oracle for one cell × index (`spec` is an
/// `INDEXES` row).
fn verify_cell_index(
    node: &Node,
    cell: usize,
    ns: NsId,
    spec: (u32, &str, IndexKeyType),
    now: Nanos,
    context: &'static str,
    report: &mut BackfillReport,
) {
    let (id, path, key_type) = spec;
    let id = IndexId(id);
    let program = compile(path.as_bytes()).expect("valid index path");
    let ks = node.plane(cell).keyspace();
    let truth = cell_truth(&ks, ns, &program, key_type, now);
    let tree = cell_tree(&ks, ns, id);
    report.ready_checks += 1;
    report.tree_walks += walk_tree(&ks, cell, ns, id, context, &mut report.violations);
    if tree != truth {
        report.violations.push(
            Clause::named(context),
            format!(
                "{context}: cell {cell} index {} tree ≠ scan-derived truth \
             ({} tree entries vs {} derived)",
                id.0,
                tree.len(),
                truth.len()
            ),
        );
    }
    if ks.idx_degraded(ns, id) == Some(true) {
        report.violations.push(
            Clause::named(context),
            format!("{context}: cell {cell} index {} degraded", id.0),
        );
    }
}

/// Catalog state of `(cell, id)` as this cell's registry sees it.
fn catalog_state(node: &Node, cell: usize, id: IndexId) -> Option<IndexState> {
    node.plane(cell).keyspace().idx_registry().get_by_id(id).map(|s| s.state)
}

fn fleet_catalog_ready(node: &Node, cells: u16) -> bool {
    (0..usize::from(cells)).all(|cell| {
        INDEXES
            .iter()
            .all(|&(id, ..)| catalog_state(node, cell, IndexId(id)) == Some(IndexState::Ready))
    })
}

fn any_cell_machine_ready(node: &Node, cells: u16) -> bool {
    (0..usize::from(cells)).any(|cell| {
        let ks = node.plane(cell).keyspace();
        INDEXES
            .iter()
            .any(|&(id, ..)| ks.idx_registry().cell_state(IndexId(id)) == Some(IndexState::Ready))
    })
}

fn any_docs_scanned(node: &Node, cells: u16) -> bool {
    (0..usize::from(cells))
        .any(|cell| node.plane(cell).keyspace().idx_backfill_info().docs_scanned_total > 0)
}

/// True while at least one cell still has a walking job — the open
/// mid-walk window the phase-1 cut must land inside.
fn any_walk_open(node: &Node, cells: u16) -> bool {
    (0..usize::from(cells)).any(|cell| node.plane(cell).keyspace().idx_backfill_info().walking > 0)
}

/// The post-reboot serving contract (ADR-0216 D8 + the S05 AC): the
/// declarations survived, no state reads `declared` (the seed regresses
/// through `backfilling`), and — the load-bearing half — **a binding
/// that validates implies oracle-verified contents**, while a rebuild in
/// progress refuses typed (counted; the run must observe at least one
/// refusal, or the regression window was never exercised). "Still
/// backfilling at this instant" is deliberately *not* asserted: a fast
/// cell may have re-converged before the slowest cell's recovery
/// finished — completion is legal at any point, unverified serving never.
fn check_serving_contract(
    node: &Node,
    cells: u16,
    ns: NsId,
    now: Nanos,
    context: &'static str,
    report: &mut BackfillReport,
) {
    let mut verify: Vec<(usize, (u32, &'static str, IndexKeyType))> = Vec::new();
    for cell in 0..usize::from(cells) {
        let ks = node.plane(cell).keyspace();
        for &(id, path, key_type) in INDEXES {
            let idx = IndexId(id);
            match ks.idx_registry().get_by_id(idx) {
                None => report.violations.push(
                    Clause::named(context),
                    format!("{context}: cell {cell} lost declaration {id}"),
                ),
                Some(spec) => {
                    if matches!(spec.state, IndexState::Declared | IndexState::Dropping) {
                        report.violations.push(
                            Clause::named(context),
                            format!("{context}: cell {cell} index {id} seeded {:?}", spec.state),
                        );
                    }
                    if ks.idx_registry().validate_binding(ns, idx, spec.generation).is_ok() {
                        verify.push((cell, (id, path, key_type)));
                    } else {
                        report.refused_bindings += 1;
                    }
                }
            }
        }
    }
    for (cell, spec) in verify {
        verify_cell_index(node, cell, ns, spec, now, context, report);
    }
    no_attach_defects(node, cells, context, report);
    no_removal_degraded(node, cells, context, &mut report.violations);
}

/// Runs one seeded scenario. Structure: setup boot (DDL + corpus +
/// catalog persist) → one cut per phase, each reboot re-checked for the
/// regression contract → a final boot driven to fleet-ready and fully
/// oracle-verified.
fn run_observed(scenario: &BackfillScenario, observer: TraceObserver) -> BackfillReport {
    let clock = Rc::new(VirtualClock::new(Nanos(1)));
    let disk = build_disk(scenario.seed, base(scenario).stall.as_ref());
    let mut rng = SplitMix64::new(scenario.seed ^ 0xBACF_1115);
    let mut report = BackfillReport::default();
    let mut trace: Vec<u8> = scenario.seed.to_le_bytes().to_vec();
    let base = base(scenario);
    let dir = PathBuf::from("node");

    // Bounded drive: steps until `pred`, a stall verdict past the cap.
    macro_rules! drive_until {
        ($node:expr, $what:expr, $pred:expr) => {{
            let mut done = false;
            for _ in 0..400_000u64 {
                if $pred {
                    done = true;
                    break;
                }
                if let Err(err) = $node.step(&mut rng, &clock, &disk, scenario.step_ns_max) {
                    report
                        .violations
                        .push(Clause::here(), format!("{}: step failed: {err}", $what));
                    break;
                }
                report.scheduler_steps += 1;
            }
            if !done {
                report
                    .violations
                    .push(Clause::here(), format!("{}: stalled before the predicate", $what));
            }
            done
        }};
    }

    macro_rules! reboot {
        ($what:expr) => {{
            report.boots += 1;
            match boot(&base, dir.clone(), &disk, &clock, &observer) {
                Ok(node) => node,
                Err(err) => {
                    report
                        .violations
                        .push(Clause::here(), format!("{}: boot failed: {err}", $what));
                    report.trace_hash = inf_foundation::hash64(&trace, 0x4501_BACF);
                    return report;
                }
            }
        }};
    }

    // ---- setup boot: DDL + corpus + the index-bearing catalog ---------
    let mut node = reboot!("setup");
    if !drive_until!(node, "setup recovery", node.ready()) {
        report.trace_hash = inf_foundation::hash64(&trace, 0x4501_BACF);
        return report;
    }
    let mut client = MiniClient::connect(&mut node, 0);
    let mut call = |node: &mut Node,
                    rng: &mut SplitMix64,
                    report: &mut BackfillReport,
                    argv: &[&[u8]],
                    what: &'static str|
     -> bool {
        match client.call(node, rng, &clock, &disk, scenario.step_ns_max, argv) {
            Ok(Some(reply)) if reply.first() != Some(&b'-') => true,
            Ok(reply) => {
                report.violations.push(Clause::named(what), format!("{what}: answered {reply:?}"));
                false
            }
            Err(err) => {
                report.violations.push(Clause::named(what), format!("{what}: {err}"));
                false
            }
        }
    };
    let created =
        call(
            &mut node,
            &mut rng,
            &mut report,
            &[b"INF.NS", b"CREATE", b"bf", b"MODE", b"durable", b"FSYNC", b"always"],
            "ns create",
        ) && call(&mut node, &mut rng, &mut report, &[b"INF.NS", b"USE", b"bf"], "ns use");
    if created {
        for i in 0..scenario.docs {
            let key = key_of(i);
            let doc = doc_of(i);
            if !call(
                &mut node,
                &mut rng,
                &mut report,
                &[b"JSON.SET", &key, b"$", &doc],
                "corpus write",
            ) {
                break;
            }
        }
    }
    let Some(ns) = node.plane(0).keyspace().ns_iter().find(|s| s.name == b"bf").map(|s| s.id)
    else {
        report.violations.push(Clause::here(), "setup: namespace bf missing after DDL".into());
        report.trace_hash = inf_foundation::hash64(&trace, 0x4501_BACF);
        return report;
    };
    // Declarations enter through the durable catalog; the DDL fan is
    // S10's — boot-seeding is exactly the ADR-0216 D8 path this scenario
    // must exercise. One
    // pre-crash-`ready` entry rides along to cover the D8 hint class.
    // The trim leg's index on the default namespace rides first; the
    // counters `declare_indexes` writes cover it.
    let mut declared = vec![IndexSpec {
        id: TRIM_INDEX,
        generation: u64::from(TRIM_INDEX.0),
        ns: NsId(0),
        name: b"trim".to_vec(),
        program: compile(TRIM_PATH.as_bytes()).expect("valid index path").as_bytes().to_vec(),
        key_type: IndexKeyType::Utf8,
        state: IndexState::Declared,
    }];
    for &(id, path, key_type) in INDEXES {
        let program = compile(path.as_bytes()).expect("valid index path").as_bytes().to_vec();
        declared.push(IndexSpec {
            id: IndexId(id),
            generation: u64::from(id),
            ns,
            name: format!("by-{id}").into_bytes(),
            program,
            key_type,
            state: if id == 2 { IndexState::Ready } else { IndexState::Declared },
        });
    }
    if let Err(error) =
        crate::harness::declare_indexes(&disk, std::path::Path::new("node"), declared)
    {
        report.violations.push(Clause::here(), format!("setup: the declarations' META: {error}"));
    }
    for _ in 0..64 {
        if node.step(&mut rng, &clock, &disk, scenario.step_ns_max).is_err() {
            report.violations.push(Clause::here(), "setup: persist drain failed".into());
        }
        report.scheduler_steps += 1;
    }
    trace.extend_from_slice(b"setup-done");

    // ---- one cut per phase --------------------------------------------
    // Each iteration drives the live node **to** its phase, cuts there
    // (the scanned count at the cut is recorded — phase realism is an
    // artifact, not an assumption, L10), then reboots and re-checks the
    // serving contract. Phase 0 is the setup state itself (declarations
    // persisted, zero walk progress — the live registries never saw them:
    // the DDL fan is S10's, boot-seeding is the path under test). The
    // last iteration's reboot is the final life, driven to fleet-ready
    // and fully verified below.
    for phase in 0..4usize {
        let what: &'static str =
            ["before-backfill", "mid-walk", "cell-ready", "fleet-ready"][phase];
        match phase {
            0 => {}
            1 => {
                // Cut the instant an open walk shows progress — the cut
                // itself is the mid-walk event (the record discloses the
                // scanned count it landed on).
                drive_until!(
                    node,
                    what,
                    any_docs_scanned(&node, scenario.cells) && any_walk_open(&node, scenario.cells)
                );
            }
            2 => {
                // One cell ready while the other still walks — the wide
                // window; foreground mutations race the open walk here
                // through the real plane bracket.
                drive_until!(node, what, any_cell_machine_ready(&node, scenario.cells));
                // A life that ends in a cut: only the read before it sees the
                // plant's stopped removals, as the reboot builds every tree anew.
                plant_removal_lowered(&node, scenario.cells, ns);
                let mut writer = MiniClient::connect(&mut node, 0);
                let _ = writer.call(
                    &mut node,
                    &mut rng,
                    &clock,
                    &disk,
                    scenario.step_ns_max,
                    &[b"INF.NS", b"USE", b"bf"],
                );
                for round in 0..40u64 {
                    if !any_walk_open(&node, scenario.cells) {
                        break;
                    }
                    let i = rng.next_u64() % scenario.docs;
                    let key = key_of(i);
                    let outcome = if round % 5 == 4 {
                        writer.call(
                            &mut node,
                            &mut rng,
                            &clock,
                            &disk,
                            scenario.step_ns_max,
                            &[b"DEL", &key],
                        )
                    } else {
                        let doc = doc_of(i ^ round);
                        writer.call(
                            &mut node,
                            &mut rng,
                            &clock,
                            &disk,
                            scenario.step_ns_max,
                            &[b"JSON.SET", &key, b"$", &doc],
                        )
                    };
                    match outcome {
                        Ok(Some(_)) => report.raced_mutations += 1,
                        _ => break,
                    }
                }
            }
            _ => {
                if drive_until!(node, what, fleet_catalog_ready(&node, scenario.cells)) {
                    // Ready implies verified — the whole fleet, pre-cut.
                    let now = clock.now();
                    for cell in 0..usize::from(scenario.cells) {
                        for &spec in INDEXES {
                            verify_cell_index(
                                &node,
                                cell,
                                ns,
                                spec,
                                now,
                                "fleet-ready (pre-cut)",
                                &mut report,
                            );
                        }
                    }
                }
            }
        }
        let scanned: u64 = (0..usize::from(scenario.cells))
            .map(|c| node.plane(c).keyspace().idx_backfill_info().docs_scanned_total)
            .sum();
        let cut = format!("{what} (pre-cut)");
        no_removal_degraded(&node, scenario.cells, &cut, &mut report.violations);
        observer.power_cut(&disk, clock.now(), scenario.seed ^ (0xC0DE_0500 + phase as u64));
        report.cuts.push(format!("{what}(scanned={scanned})"));
        trace.extend_from_slice(what.as_bytes());
        trace.extend_from_slice(&scanned.to_le_bytes());
        node = reboot!(what);
        if !drive_until!(node, what, node.ready()) {
            break;
        }
        check_serving_contract(&node, scenario.cells, ns, clock.now(), what, &mut report);
    }

    // ---- the final life (post-fleet-ready cut): everything rebuilds ----
    if drive_until!(node, "final backfill", fleet_catalog_ready(&node, scenario.cells)) {
        let now = clock.now();
        for cell in 0..usize::from(scenario.cells) {
            {
                let ks = node.plane(cell).keyspace();
                for &(id, ..) in INDEXES {
                    let id = IndexId(id);
                    let generation = ks.idx_registry().get_by_id(id).map_or(0, |s| s.generation);
                    if ks.idx_registry().validate_binding(ns, id, generation).is_err() {
                        report.violations.push(
                            Clause::here(),
                            format!("final: cell {cell} index {} refuses a ready binding", id.0),
                        );
                    }
                }
            }
            for &spec in INDEXES {
                verify_cell_index(&node, cell, ns, spec, now, "final", &mut report);
            }
        }
        alias_leg(scenario, &mut node, &mut rng, &clock, &disk, ns, &mut report);
        census_leg(scenario, &mut node, &mut rng, &clock, &disk, &mut report);
        trim_leg(scenario, &mut node, &mut rng, &clock, &disk, &mut report);
        admit_wire::admit_wire_leg(scenario, &mut node, &mut rng, &clock, &disk, &mut report);
        let sim = (&mut rng, &clock, &disk);
        admit_wire::first_backfill_leg(scenario, &mut node, sim, ns, &mut report);
        no_attach_defects(&node, scenario.cells, "final", &mut report);
        no_removal_degraded(&node, scenario.cells, "final", &mut report.violations);
        for cell in 0..usize::from(scenario.cells) {
            let ks = node.plane(cell).keyspace();
            for &(id, ..) in INDEXES {
                let entries = cell_tree(&ks, ns, IndexId(id)).len() as u64;
                trace.extend_from_slice(&entries.to_le_bytes());
            }
        }
    }
    if report.refused_bindings == 0 {
        report.violations.push(
            Clause::here(),
            "no rebuild-window binding refusal was ever observed — the regression \
             path went unexercised"
                .into(),
        );
    }

    if report.tree_walks == 0 {
        report
            .violations
            .push(Clause::here(), "VACUOUS: no index tree's structure was walked".into());
    }

    trace.extend_from_slice(&report.boots.to_le_bytes());
    trace.extend_from_slice(&report.ready_checks.to_le_bytes());
    trace.extend_from_slice(&(report.violations.len() as u64).to_le_bytes());
    report.trace_hash = inf_foundation::hash64(&trace, 0x4501_BACF);
    report
}

/// The trim leg, through the wire on the converged fleet: documents of a
/// memory database fill its index on every cell, a flush empties the trees
/// in place, and MAINTAIN's ticks free their chunks, down to one a pool. The
/// leg asserts its own engagement on each cell.
fn trim_leg(
    scenario: &BackfillScenario,
    node: &mut Node,
    rng: &mut SplitMix64,
    clock: &Rc<VirtualClock>,
    disk: &SimDisk,
    report: &mut BackfillReport,
) {
    let figures = |node: &Node, cell: usize| {
        let ks = node.plane(cell).keyspace();
        let tree = ks.idx_tree(NsId(0), TRIM_INDEX);
        let tree = tree.map(|tree| (tree.len(), tree.chunks(), tree.memory().total_bytes()));
        let keys = ks.db(0).map_or(0, |store| store.len());
        (tree.unwrap_or_default(), ks.idx_backing(), keys)
    };
    let mut clients = [0, 1].map(|cell| MiniClient::connect(node, cell));
    let mut send = |node: &mut Node, report: &mut BackfillReport, from: usize, argv: &[&[u8]]| {
        let reply = clients[from].call(node, rng, clock, disk, scenario.step_ns_max, argv);
        let ok = matches!(&reply, Ok(Some(reply)) if reply.first() != Some(&b'-'));
        if !ok {
            report
                .violations
                .push(Clause::here(), format!("trim leg: {:?} answered {reply:?}", argv[0]));
        }
        ok
    };
    // 48 documents of 100 entries of 40 bytes, each written from a cell that
    // does not own it.
    let router = SlotRouter::new_contiguous(scenario.cells);
    for key in 0..48u32 {
        let entry = |n: u32| format!("\"{:040}\"", key * 100 + n);
        let doc = format!("{{\"t\":[{}]}}", (0..100).map(entry).collect::<Vec<_>>().join(","));
        let name = format!("trim:{key}");
        let from = usize::from(router.is_local(name.as_bytes(), CellId(0)));
        let set: [&[u8]; 4] = [b"JSON.SET", name.as_bytes(), b"$", doc.as_bytes()];
        if !send(node, report, from, &set) {
            return;
        }
    }
    let cells = 0..usize::from(scenario.cells);
    let filled: Vec<_> = cells.clone().map(|cell| figures(node, cell)).collect();
    if !send(node, report, 0, &[b"FLUSHDB"]) {
        return;
    }
    for _ in 0..256 {
        if node.step(rng, clock, disk, scenario.step_ns_max).is_err() {
            report.violations.push(Clause::here(), "trim leg: a step failed".into());
        }
        report.scheduler_steps += 1;
    }
    for cell in cells {
        let ((entries, chunks, bytes), before, keys) = filled[cell];
        let ((left, kept, held), after, _) = figures(node, cell);
        let freed = after.trim_allocations - before.trim_allocations;
        // A leaf, an internal and a heap chunk stay.
        if freed == 0 || chunks < 6 || entries == 0 {
            report.violations.push(Clause::here(), format!(
                "trim leg VACUOUS: cell {cell} freed {freed} of {chunks} chunks, {entries} entries \
                 of {keys} documents"
            ));
        }
        if left != 0 || kept > 3 || held >= bytes || after.tree_unsliced_drops != 0 {
            report.violations.push(
                Clause::here(),
                format!(
                    "trim leg: cell {cell} holds {left} entries, {kept} chunks, {held} of {bytes} \
                 bytes after a flush, {} chunks dropped at once",
                    after.tree_unsliced_drops
                ),
            );
        }
        let ks = node.plane(cell).keyspace();
        report.tree_walks +=
            walk_tree(&ks, cell, NsId(0), TRIM_INDEX, "trim leg", &mut report.violations);
    }
}

/// A numbered-db write entry (ADR-0139 A1.1 row 3).
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
enum Entry {
    /// The key's own cell executes the command as it parses it.
    Inline,
    /// The key's own cell stages the command and executes it with its batch.
    ParseStage,
    /// Another cell forwards the command; the owner runs its owned funnel.
    Owned,
}

impl Entry {
    fn name(self) -> &'static str {
        match self {
            Entry::Inline => "inline",
            Entry::ParseStage => "parse-stage",
            Entry::Owned => "owned",
        }
    }
}

/// A key cell 0 owns, named for its entry and role.
fn census_key(router: &SlotRouter, entry: Entry, role: &str) -> Vec<u8> {
    (0u32..)
        .map(|n| format!("census:{}:{role}:{n}", entry.name()).into_bytes())
        .find(|key| router.is_local(key, CellId(0)))
        .expect("cell 0 owns some key")
}

/// Every cell's db-0 tree against its from-scratch truth, after `context`.
/// Answers the truth's size on cell 0.
fn db0_against_truth(
    node: &Node,
    cells: u16,
    now: Nanos,
    context: &str,
    report: &mut BackfillReport,
) -> usize {
    let program = compile(TRIM_PATH.as_bytes()).expect("valid index path");
    let mut owner_truth = 0;
    for cell in 0..usize::from(cells) {
        let ks = node.plane(cell).keyspace();
        let truth = cell_truth(&ks, NsId(0), &program, IndexKeyType::Utf8, now);
        let tree = cell_tree(&ks, NsId(0), TRIM_INDEX);
        if tree != truth {
            report.violations.push(
                Clause::here(),
                format!(
                    "census leg: {context}: cell {cell} tree ≠ truth ({} missing, {} stale)",
                    truth.difference(&tree).count(),
                    tree.difference(&truth).count()
                ),
            );
        }
        report.tree_walks +=
            walk_tree(&ks, cell, NsId(0), TRIM_INDEX, "census leg", &mut report.violations);
        if cell == 0 {
            owner_truth = truth.len();
        }
    }
    owner_truth
}

/// The entry census (ADR-0185 D2; ADR-0139 A1.1 row 3), through
/// the wire on the converged fleet: on db 0's index and keys cell 0 owns, a
/// `JSON.SET`, a `SET` over a document and a `DEL` through each numbered-db
/// write entry: cell 0's own client inline and through the parse stage, and
/// cell 1's client through cell 0's owned funnel. The documents the `SET`
/// and the `DEL` replace are written first, from cell 1. After each entry's
/// commands every cell's tree must equal its from-scratch truth. The leg
/// asserts its own engagement: the parse stage ran exactly its entry's three
/// commands, and each entry's commands left cell 0's truth two entries larger
/// than before its setup (the new document's two, the replaced ones gone).
fn census_leg(
    scenario: &BackfillScenario,
    node: &mut Node,
    rng: &mut SplitMix64,
    clock: &Rc<VirtualClock>,
    disk: &SimDisk,
    report: &mut BackfillReport,
) {
    // A walk still running would index what an entry left out.
    let walked = |node: &Node| {
        (0..usize::from(scenario.cells)).all(|cell| {
            let ks = node.plane(cell).keyspace();
            ks.idx_registry().cell_state(TRIM_INDEX) == Some(IndexState::Ready)
        })
    };
    for _ in 0..400_000u64 {
        if walked(node) {
            break;
        }
        if node.step(rng, clock, disk, scenario.step_ns_max).is_err() {
            report.violations.push(Clause::here(), "census leg: a step failed".into());
            return;
        }
        report.scheduler_steps += 1;
    }
    if !walked(node) {
        report
            .violations
            .push(Clause::here(), "census leg: db 0's index never finished its walk".into());
        return;
    }
    let mut census = Census {
        router: SlotRouter::new_contiguous(scenario.cells),
        clients: [0, 1].map(|cell| MiniClient::connect(node, cell)),
        rng,
        clock,
        disk,
        step_ns_max: scenario.step_ns_max,
    };
    let mut before = db0_against_truth(node, scenario.cells, clock.now(), "before", report);
    for entry in [Entry::Inline, Entry::ParseStage, Entry::Owned] {
        let answered = census.entry(node, entry, report);
        let name = entry.name();
        let context = format!("{name}-entry");
        no_bracket_lost(node, scenario.cells, &context, report);
        let Some(staged) = answered else { return };
        let expected = if entry == Entry::ParseStage { 3 } else { 0 };
        if staged != expected {
            report.violations.push(
                Clause::here(),
                format!(
                    "census leg VACUOUS: {name} entry: the parse stage ran {staged} commands, \
                 not {expected}"
                ),
            );
        }
        let after = db0_against_truth(node, scenario.cells, clock.now(), &context, report);
        if after != before + 2 {
            report.violations.push(Clause::here(), format!(
                "census leg VACUOUS: {name} entry: cell 0's truth went from {before} to {after} \
                 entries, not two more"
            ));
        }
        before = after;
    }
}

/// A bracket whose commit never ran is a defect of the plane, never of the
/// input (ADR-0139 A1.1): its guard's exit closes the indexes it took part in,
/// so the leg's next write that meets one is refused. Every cell's count of
/// them stays 0, read after each entry whatever its commands answered.
fn no_bracket_lost(node: &Node, cells: u16, context: &str, report: &mut BackfillReport) {
    for cell in 0..usize::from(cells) {
        let lost = node.plane(cell).keyspace().idx_counters_total().bracket_lost;
        if lost != 0 {
            report.violations.push(
                Clause::here(),
                format!("census leg: {context}: cell {cell} lost {lost} index brackets"),
            );
        }
    }
}

/// An index state's call its edge does not leave is a defect: debug builds
/// assert, and a release build counts it. Every cell's count stays 0, read at
/// each life's check and after the final legs.
fn no_attach_defects(node: &Node, cells: u16, context: &'static str, report: &mut BackfillReport) {
    for cell in 0..usize::from(cells) {
        let defects = node.plane(cell).keyspace().idx_counters_total().attach_defects;
        if defects != 0 {
            report.violations.push(
                Clause::named(context),
                format!(
                    "{context}: cell {cell} counted {defects} index state defects, \
                 attach-defects:{defects}"
                ),
            );
        }
    }
}

/// A holder's removal never stops on its meter outside a lowered start
/// (ADR-0223 D15, I-M): every cell's `idx_meter_removal_degraded` stays 0.
/// A reboot builds a node with the counter at 0, so each life is read just
/// before its power cut, after its reboot's recovery, and at the end.
pub(crate) fn no_removal_degraded(node: &Node, cells: u16, context: &str, report: &mut Violations) {
    for cell in 0..usize::from(cells) {
        let degraded = node.plane(cell).keyspace().idx_counters_total().meter_removal_degraded;
        if degraded != 0 {
            report.push(
                Clause::here(),
                format!(
                    "{context}: cell {cell} stopped {degraded} holder removals on their meter, \
                 removal-degraded:{degraded}"
                ),
            );
        }
    }
}

/// The premise plant `inf_canary_sim_removal_lowered`: every cell's store of
/// `ns` takes a removal start of 0, as a store test lowers it, so the next
/// rewrite or delete of an indexed document stops its holder's removal and
/// [`no_removal_degraded`] must read it. Planted in a life that ends in a
/// power cut, where no other check reads the life after the plant: the read
/// before the cut is the one that can go red.
pub(crate) fn plant_removal_lowered(node: &Node, cells: u16, ns: NsId) {
    if cfg!(inf_canary_sim_removal_lowered) {
        let lowered = MaintLimits { removal_entries_max: 0, ..MaintLimits::SHIPPED };
        for cell in 0..usize::from(cells) {
            let planted = node.plane(cell).maint_limits_for_sim(ns, lowered);
            assert!(planted, "the plant's namespace has a store on cell {cell}");
        }
    }
}

/// The census leg's driver: its two clients, cell 0's and cell 1's.
struct Census<'a> {
    router: SlotRouter,
    clients: [MiniClient; 2],
    rng: &'a mut SplitMix64,
    clock: &'a Rc<VirtualClock>,
    disk: &'a SimDisk,
    step_ns_max: u64,
}

impl Census<'_> {
    /// `argv` from cell `from`'s client; `false` with a violation, which
    /// names `context` (the entry, or its setup), unless it answered without
    /// an error.
    fn send(
        &mut self,
        node: &mut Node,
        report: &mut BackfillReport,
        (from, context): (usize, &str),
        argv: &[&[u8]],
    ) -> bool {
        let reply =
            self.clients[from].call(node, self.rng, self.clock, self.disk, self.step_ns_max, argv);
        let ok = matches!(&reply, Ok(Some(reply)) if reply.first() != Some(&b'-'));
        if !ok {
            let command = String::from_utf8_lossy(argv[0]);
            let reply = reply.map(|r| r.map(|r| String::from_utf8_lossy(&r).into_owned()));
            report.violations.push(
                Clause::here(),
                format!("census leg: {context}: {command} answered {reply:?}"),
            );
        }
        ok
    }

    /// One entry's setup and its three commands; answers the commands cell
    /// 0's parse stage ran, `None` when a command was refused.
    fn entry(&mut self, node: &mut Node, entry: Entry, report: &mut BackfillReport) -> Option<u64> {
        let name = entry.name();
        let [set, over, del] =
            ["set", "over", "del"].map(|role| census_key(&self.router, entry, role));
        for (key, role) in [(&over, "over"), (&del, "del")] {
            let doc = format!("{{\"t\":[\"{name}-{role}\"]}}");
            let setup = (1, &*format!("{name}-setup"));
            if !self.send(node, report, setup, &[b"JSON.SET", key, b"$", doc.as_bytes()]) {
                return None;
            }
        }
        let from = if entry == Entry::Owned { 1 } else { 0 };
        node.plane_mut(0).set_parse_batch_prefetch(entry == Entry::ParseStage);
        let staged_before = node.plane(0).parse_stage_commands();
        let doc = format!("{{\"t\":[\"{name}-set-a\",\"{name}-set-b\"]}}");
        let script: [&[&[u8]]; 3] = [
            &[b"JSON.SET", &set, b"$", doc.as_bytes()],
            &[b"SET", &over, b"plain"],
            &[b"DEL", &del],
        ];
        let context = format!("{name}-entry");
        let mut answered = true;
        for argv in script {
            answered = answered && self.send(node, report, (from, &context), argv);
        }
        let staged = node.plane(0).parse_stage_commands() - staged_before;
        node.plane_mut(0).set_parse_batch_prefetch(false);
        answered.then_some(staged)
    }
}

/// The alias leg (ADR-0139 D2), through the wire on the converged
/// fleet: two keys that share one pk ref (the collision oracle's
/// `{shadow-collide}` shape — one hashtag, so one cell) are written with
/// the same document, then one is deleted. The survivor's entries must
/// stay: every cell's trees still equal their from-scratch truth. The
/// leg asserts its own engagement — a suppressed removal must have been
/// counted, or the rule was never reached.
fn alias_leg(
    scenario: &BackfillScenario,
    node: &mut Node,
    rng: &mut SplitMix64,
    clock: &Rc<VirtualClock>,
    disk: &SimDisk,
    ns: NsId,
    report: &mut BackfillReport,
) {
    let (first, second) = inf_store::forced_collision_pair(scenario.seed ^ 0xA11A_5ED0);
    let doc = doc_of(7);
    let mut client = MiniClient::connect(node, 0);
    let script: [&[&[u8]]; 4] = [
        &[b"INF.NS", b"USE", b"bf"],
        &[b"JSON.SET", &first, b"$", &doc],
        &[b"JSON.SET", &second, b"$", &doc],
        &[b"DEL", &first],
    ];
    for argv in script {
        match client.call(node, rng, clock, disk, scenario.step_ns_max, argv) {
            Ok(Some(reply)) if reply.first() != Some(&b'-') => {}
            other => {
                report
                    .violations
                    .push(Clause::here(), format!("alias leg: {argv:?} answered {other:?}"));
                return;
            }
        }
    }
    let now = clock.now();
    let mut kept = 0u64;
    for cell in 0..usize::from(scenario.cells) {
        for &spec in INDEXES {
            verify_cell_index(node, cell, ns, spec, now, "alias leg", report);
        }
        kept += node.plane(cell).keyspace().idx_counters_total().alias_kept;
    }
    if kept != INDEXES.len() as u64 {
        report.violations.push(
            Clause::here(),
            format!(
                "alias leg VACUOUS: {kept} suppressed removals, expected one per index ({})",
                INDEXES.len()
            ),
        );
    }
}

/// Runs the scenario and seals state evidence after every node has been dropped.
#[must_use]
pub fn run_backfill_scenario(scenario: &BackfillScenario) -> BackfillReport {
    let observer = TraceObserver::default();
    let mut report = run_observed(scenario, observer.clone());
    let sealed = observer.seal();
    report.state_hash = sealed.state_hash;
    report.cap_rows_checked = sealed.census.rows_checked;
    report.cap_rows_crossed = sealed.census.rows_crossed;
    report.violations.extend(sealed.census.violations);
    report
}

#[cfg(all(test, feature = "dst"))]
mod tests {
    use inf_store::{IndexSpec, StoreConfig};

    use super::*;

    /// A fault planted in a tree is a violation of the walk that reads it,
    /// and a sound tree is none; each is a tree walked.
    #[test]
    fn a_walk_reports_a_planted_fault() {
        let (ns, id) = (NsId(0), IndexId(1));
        let mut ks = Keyspace::new(
            StoreConfig::default(),
            &inf_foundation::bounded::CapCensus::new(inf_foundation::CellId(0)).0,
        );
        ks.idx_create(IndexSpec {
            id,
            generation: 1,
            ns,
            name: b"by-n".to_vec(),
            program: compile(b"$.n").expect("a path").as_bytes().to_vec(),
            key_type: IndexKeyType::I64,
            state: IndexState::Declared,
        })
        .expect("declare");
        ks.db_mut(0);
        let mut violations = Violations::default();
        assert_eq!(walk_tree(&ks, 0, ns, id, "a sound tree", &mut violations), 1);
        assert!(violations.is_empty());
        ks.idx_plant_fault(ns, id);
        assert_eq!(walk_tree(&ks, 0, ns, id, "a planted fault", &mut violations), 1);
        assert!(!violations.is_empty(), "the walk reported nothing");
    }
}
