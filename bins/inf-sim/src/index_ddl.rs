//! `m45-ddl` (M4.5-S10, ADR-0216 D3 to D7, ADR-0227 D21): `INF.IDX`'s
//! programs on a two-cell node, judged by a naive model of the index
//! lifecycle that shares no code with the plane. Each row drives clients and
//! test hosts' faults into the node and the same act into the model; at the
//! row's quiet point (no ticket held, the fleet settled) the model's
//! expectation is compared with the catalog (`META`, decoded as a boot
//! decodes it), each cell's rows (registry, attach state) and the readiness
//! board (words and stop marks), no cell holds a reservation, and each copy
//! the model reads serving holds its cell's documents. Every index declares
//! [`PATH`], a string each document carries, so no tree compared is empty.
//!
//! The rows: a `CREATE`; one refused by a peer's validate leg
//! (`idx_validate_refuse`); a `REBUILD`; a lost bracket on a `Ready` index,
//! then an operator's `REBUILD`; one index asked by a loss, whose program
//! starts within one tick of the ask; a first walk's stop on one cell,
//! which parks every copy by its mark, then a `REBUILD`; a copy a `CREATE`'s
//! apply installs after its cell read a peer's mark (the test host's per-cell
//! apply); a `DROP` and its reclaim. Cell 1's own programs (ADR-0216 D6): two asked
//! at once, a refused one at the shipped retry delay and at its floor, a
//! client's `REBUILD` racing from either side, the slot behind the ticket a
//! client's `CREATE` holds, a refused one on a quiet cell, and a refusal held
//! on one of two, these two also at the delay's floor. Then three power cuts,
//! each followed by a boot
//! that must agree with the model: the log behind the catalog under
//! `everysec`, cut between a walk's end and its log's sync and again after
//! the sync (no durable `Ready` before it, and none kept over a document
//! after the boot), and a loss during a first walk cut while its restart is
//! owed. Three wide lives follow, each a loss at once on one cell: every
//! index the node may hold at one cell and at two, and one index at 64 cells.
//! Every row asserts its own engagement.
//!
//! `m45-ddl-cut` ([`cut`]) is the sweep's half: one life a seed, its power cut
//! drawn from the programs' stages. `m45-index-equiv` ([`equiv`]) drives the
//! same node under typed indexes, judged by the documents alone.

mod cut;
pub mod equiv;

pub use cut::{CUT_POINTS, Landing, run_ddl_cut_scenario};

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::rc::Rc;

use inf_doc::path::compile;
use inf_foundation::CellId;
use inf_foundation::fault::{self, FaultSpec};
use inf_foundation::rng::{Entropy, SplitMix64};
use inf_foundation::time::{Clock, Nanos, VirtualClock};
use inf_log::fs::sim::SimDisk;
use inf_server::BracketPlant;
use inf_store::{
    AttachState, IdxCounters, IndexId, IndexKeyType, IndexSpec, IndexState, NsCatalog, NsId,
    ParkedBy, RebuildRequest, SlotRouter, StopCause,
};

use crate::backfill::{BackfillScenario, base};
use crate::driver::{Clause, Violations};
use crate::durable::{BootShape, MiniClient, Node, TraceObserver, boot_shaped, build_disk};
use crate::index_truth::{difference, tree_rows, truth_rows};

const DIR: &str = "node";
/// Steps a wait may take: a hang bound, never a verdict.
const STEPS_MAX: u64 = 400_000;
/// The test host's index of the fan-once row: above any id the catalog
/// hands out in this life, so no program meets it.
const HOST_INDEX: IndexId = IndexId(63);
const RESERVE: &[u8] = b"-OOM index reservation refused\r\n";
/// `CapacityBusy(Index)`: a write meeting an index whose rebuild is asked.
const BUSY: &[u8] = b"-TRYAGAIN index capacity in use\r\n";
/// The refusals of a write that meets an index a DDL is moving: its rebuild
/// asked or walking, or its copy closed.
const LIMIT_LINES: [&[u8]; 2] = [BUSY, b"-ERR index limit reached\r\n"];
/// The path every index of both scenarios declares: a string in every
/// document (the corpus's `price` is a number, which a `string` index never
/// holds), so each tree holds an entry a document.
const PATH: &str = "$.tag";

#[derive(Debug)]
pub struct DdlScenario {
    pub seed: u64,
    pub cells: u16,
    /// Documents of each namespace's corpus.
    pub docs: u64,
    pub step_ns_max: u64,
}

impl DdlScenario {
    #[must_use]
    pub fn m45_ddl(seed: u64) -> DdlScenario {
        DdlScenario { seed, cells: 2, docs: 6_000, step_ns_max: 2_000_000 }
    }

    /// The sweep's life: a corpus whose trees take a few ticks to walk and
    /// to free, so a cut lands inside a walk and inside a reclamation.
    #[must_use]
    pub fn m45_ddl_cut(seed: u64) -> DdlScenario {
        DdlScenario { seed, cells: 2, docs: 2_400, step_ns_max: 2_000_000 }
    }
}

#[derive(Debug, Default)]
pub struct DdlReport {
    pub violations: Violations,
    /// The rows run to their end, in order.
    pub rows: Vec<&'static str>,
    /// Quiet points the model was compared at.
    pub quiet_checks: u64,
    /// Served copies compared with their cell's documents, each non-empty.
    pub trees_compared: u64,
    pub cuts: Vec<String>,
    /// `m45-ddl-cut`'s drawn cut point and where it landed.
    pub landing: Option<(&'static str, Landing)>,
    pub boots: u64,
    pub scheduler_steps: u64,
    pub trace_hash: u64,
    pub state_hash: u64,
}

impl DdlReport {
    #[must_use]
    pub fn ok(&self) -> bool {
        self.violations.is_empty()
    }
}

/// What the model expects of an index at a quiet point.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Want {
    /// `Ready` in the catalog and on every cell, converged and served, its
    /// word on the board.
    Ready,
    /// A first walk stopped on `by`: its own copy parked by its measure,
    /// every other parked by its mark, no word, the catalog not `Ready`.
    Parked { by: u16 },
}

#[derive(Clone, Copy, Debug)]
struct Expect {
    ns: NsId,
    id: IndexId,
    generation: u64,
    want: Want,
}

/// The naive model: names to what each must read, and the writer's two
/// counters as a program's reservation moves them.
#[derive(Debug, Default)]
struct Model {
    live: BTreeMap<Vec<u8>, Expect>,
    next_id: u32,
    next_generation: u64,
}

impl Model {
    fn create(&mut self, name: &[u8], ns: NsId) -> Expect {
        let expect = Expect {
            ns,
            id: IndexId(self.next_id),
            generation: self.next_generation,
            want: Want::Ready,
        };
        self.next_id += 1;
        self.next_generation += 1;
        self.live.insert(name.to_vec(), expect);
        expect
    }

    fn rebuild(&mut self, name: &[u8]) {
        if let Some(expect) = self.live.get_mut(name) {
            expect.generation = self.next_generation;
            expect.want = Want::Ready;
            self.next_generation += 1;
        }
    }

    /// A boot regresses every index and walks it again from zero (ADR-0216
    /// D8): every stop and loss is gone with the life.
    fn boot(&mut self) {
        for expect in self.live.values_mut() {
            expect.want = Want::Ready;
        }
    }
}

struct Run<'a> {
    scenario: &'a DdlScenario,
    rng: SplitMix64,
    clock: Rc<VirtualClock>,
    disk: SimDisk,
    observer: TraceObserver,
    report: DdlReport,
    model: Model,
    router: SlotRouter,
    trace: Vec<u8>,
    /// The next boots'.
    boot_shape: BootShape,
}

impl Run<'_> {
    fn step(&mut self, node: &mut Node) -> bool {
        self.report.scheduler_steps += 1;
        match node.step(&mut self.rng, &self.clock, &self.disk, self.scenario.step_ns_max) {
            Ok(()) => true,
            Err(err) => {
                self.report.violations.push(Clause::here(), format!("step failed: {err}"));
                false
            }
        }
    }

    /// Steps until `done`; a stall past the bound is the row's violation.
    fn until(&mut self, node: &mut Node, row: &'static str, done: impl Fn(&Node) -> bool) -> bool {
        for _ in 0..STEPS_MAX {
            if done(node) {
                return true;
            }
            if !self.step(node) {
                return false;
            }
        }
        self.report.violations.push_named(row, "stalled before its predicate".to_owned());
        false
    }

    fn call(&mut self, node: &mut Node, client: &mut MiniClient, argv: &[&[u8]]) -> Vec<u8> {
        let (rng, clock, disk) = (&mut self.rng, &self.clock, &self.disk);
        match client.call(node, rng, clock, disk, self.scenario.step_ns_max, argv) {
            Ok(Some(reply)) => reply,
            Ok(None) => b"(no reply)".to_vec(),
            Err(err) => format!("(io: {err})").into_bytes(),
        }
    }

    fn expect_reply(&mut self, row: &'static str, reply: &[u8], want: &[u8]) {
        if reply != want {
            self.report.violations.push_named(
                row,
                format!(
                    "answered {:?}, not {:?}",
                    String::from_utf8_lossy(reply),
                    String::from_utf8_lossy(want)
                ),
            );
        }
    }

    /// A row's red ends the life: each later row stands on the earlier ones,
    /// and a planted defect may stop the node at the next program.
    fn red(&self) -> bool {
        !self.report.violations.is_empty()
    }

    fn reboot(&mut self, what: &'static str) -> Option<Node> {
        let mut node = self.start(what)?;
        self.until(&mut node, what, Node::ready).then_some(node)
    }

    /// A boot begun: its recovery has taken no step.
    fn start(&mut self, what: &'static str) -> Option<Node> {
        self.report.boots += 1;
        let base = base(&BackfillScenario {
            seed: self.scenario.seed,
            cells: self.scenario.cells,
            docs: 0,
            step_ns_max: self.scenario.step_ns_max,
        });
        let (dir, shape) = (PathBuf::from(DIR), self.boot_shape);
        match boot_shaped(&base, shape, dir, &self.disk, &self.clock, &self.observer) {
            Ok(node) => Some(node),
            Err(err) => {
                self.report.violations.push_named(what, format!("boot failed: {err}"));
                None
            }
        }
    }

    fn cut(&mut self, node: Node, what: &'static str) -> Option<Node> {
        self.power_off(node, what);
        self.reboot(what)
    }

    fn power_off(&mut self, node: Node, what: &'static str) {
        let salt = self.report.cuts.len() as u64;
        self.observer.power_cut(
            &self.disk,
            self.clock.now(),
            self.scenario.seed ^ (0xDD1_0000 + salt),
        );
        drop(node);
        self.report.cuts.push(what.to_owned());
        self.trace.extend_from_slice(what.as_bytes());
        self.model.boot();
    }

    /// A key of the corpus that cell `cell` owns.
    fn key_on(&self, cell: u16) -> Vec<u8> {
        (0..self.scenario.docs)
            .map(key_of)
            .find(|k| self.router.is_local(k, CellId(cell)))
            .expect("a corpus spans every cell")
    }
}

fn key_of(i: u64) -> Vec<u8> {
    format!("d:{i:05}").into_bytes()
}

fn doc_of(i: u64) -> Vec<u8> {
    format!(r#"{{"price":{},"tag":"t{}"}}"#, i % 89, i % 13).into_bytes()
}

fn meta(disk: &SimDisk) -> Option<NsCatalog> {
    match inf_log::meta::read_meta(disk, Path::new(DIR)) {
        Ok(Some(payload)) => NsCatalog::decode(&payload).ok(),
        _ => None,
    }
}

fn ns_id(node: &Node, name: &[u8]) -> Option<NsId> {
    node.plane(0).keyspace().ns_get(name).map(|spec| spec.id)
}

/// Whether every cell's copy reads what `want` names: the fleet settled.
fn settled(node: &Node, cells: u16, expect: &Expect) -> bool {
    (0..cells).all(|cell| {
        let ks = node.plane(usize::from(cell)).keyspace();
        let phase = ks.idx_phase(expect.ns, expect.id);
        let spec = ks.idx_registry().get_by_id(expect.id).map(|s| (s.generation, s.state));
        match expect.want {
            Want::Ready => {
                spec == Some((expect.generation, IndexState::Ready))
                    && phase == Some(AttachState::Converged)
            }
            Want::Parked { .. } => matches!(phase, Some(AttachState::Parked(_))),
        }
    })
}

/// The quiet point: no ticket held and every expected index settled, then
/// the model compared with the catalog, each cell's rows and the board.
fn quiet(run: &mut Run<'_>, node: &mut Node, row: &'static str) {
    let cells = run.scenario.cells;
    let expects: Vec<Expect> = run.model.live.values().copied().collect();
    let done = |node: &Node| {
        node.control.ddl_holder().is_none()
            && expects.iter().all(|expect| settled(node, cells, expect))
    };
    if !run.until(node, row, done) {
        // Name what did not settle: the holder, and each index whose cells
        // read otherwise than the model.
        let holder = node.control.ddl_holder();
        run.report.violations.push_named(row, format!("the DDL ticket's holder {holder:?}"));
        for expect in expects.iter().filter(|expect| !settled(node, cells, expect)) {
            let reads: Vec<_> = (0..cells)
                .map(|cell| {
                    let ks = node.plane(usize::from(cell)).keyspace();
                    let spec = ks.idx_registry().get_by_id(expect.id);
                    let request = ks.idx_rebuild_request(expect.ns, expect.id);
                    let phase = ks.idx_phase(expect.ns, expect.id);
                    (spec.map(|s| (s.generation, s.state)), phase, request)
                })
                .collect();
            run.report.violations.push_named(row, format!("{expect:?} unsettled: {reads:?}"));
        }
        return;
    }
    // A few ticks more: a quiet fleet stays as it settled.
    for _ in 0..32 {
        run.step(node);
    }
    run.report.quiet_checks += 1;
    run.trace.extend_from_slice(row.as_bytes());
    run.trace.extend_from_slice(&run.report.scheduler_steps.to_le_bytes());
    let mut found = Vec::new();
    compare_catalog(&run.model, &run.disk, &mut found);
    for cell in 0..cells {
        compare_cell(&run.model, node, cell, &mut found);
    }
    for line in found {
        run.report.violations.push_named(row, line);
    }
    trees_hold(run, node, row);
}

/// Each copy the model reads serving (`Ready`, and not the closed cell's)
/// is the derivation off its cell's documents (ADR-0216 D8: a boot walks
/// every copy again). A copy whose documents derive nothing compares empty
/// sets: the row's `VACUOUS`, never its green.
fn trees_hold(run: &mut Run<'_>, node: &Node, row: &'static str) {
    let now = run.clock.now();
    for (name, expect) in &run.model.live {
        let label = String::from_utf8_lossy(name);
        for cell in 0..run.scenario.cells {
            let serving = match expect.want {
                Want::Ready => true,
                Want::Parked { .. } => false,
            };
            if !serving {
                continue;
            }
            let ks = node.plane(usize::from(cell)).keyspace();
            let truth = truth_rows(&ks, expect.ns, PATH, IndexKeyType::Utf8, now);
            let tree = tree_rows(&ks, expect.ns, expect.id, IndexKeyType::Utf8);
            run.report.trees_compared += 1;
            if truth.is_empty() {
                run.report.violations.push(
                    Clause::here(),
                    format!(
                        "tree-truth VACUOUS: {row}: cell {cell}'s {label} has no entry to compare"
                    ),
                );
            } else if tree != truth {
                run.report.violations.push(
                    Clause::here(),
                    format!(
                        "tree-truth: {row}: cell {cell}'s {label} is not its documents': {}",
                        difference(&truth, &tree)
                    ),
                );
            }
        }
    }
}

fn compare_catalog(model: &Model, disk: &SimDisk, found: &mut Vec<String>) {
    let Some(catalog) = meta(disk) else { return found.push("META unreadable".into()) };
    let book = &catalog.index;
    if (book.next_id, book.next_generation) != (model.next_id, model.next_generation) {
        found.push(format!(
            "catalog counters {:?}, the model's {:?}",
            (book.next_id, book.next_generation),
            (model.next_id, model.next_generation)
        ));
    }
    for spec in &book.entries {
        let Some(expect) = model.live.get(&spec.name) else {
            found.push(format!(
                "catalog holds {:?}, which the model dropped or never named",
                spec.name
            ));
            continue;
        };
        // A copy that never read `Ready` leaves its record as the program
        // wrote it: never `Ready` in the catalog.
        let ready = !matches!(expect.want, Want::Parked { .. });
        let state =
            if ready { spec.state == IndexState::Ready } else { spec.state != IndexState::Ready };
        if (spec.id, spec.generation, state) != (expect.id, expect.generation, true) {
            found.push(format!(
                "catalog {:?} reads {:?}, the model's {:?}, Ready: {ready}",
                String::from_utf8_lossy(&spec.name),
                (spec.id, spec.generation, spec.state),
                (expect.id, expect.generation)
            ));
        }
    }
    if book.entries.len() != model.live.len() {
        found.push(format!(
            "catalog holds {} indexes, the model {}",
            book.entries.len(),
            model.live.len()
        ));
    }
}

fn compare_cell(model: &Model, node: &Node, cell: u16, found: &mut Vec<String>) {
    let plane = node.plane(usize::from(cell));
    if plane.idx_reservation_held() {
        found
            .push(format!("reservation-ends: cell {cell} holds a reservation with no ticket held"));
    }
    let board = node.control.index_board();
    let ks = plane.keyspace();
    let ranks = ks.idx_slot_ranks();
    if ks.idx_registry().len() != model.live.len() {
        found.push(format!(
            "cell {cell} holds {} indexes, the model {}",
            ks.idx_registry().len(),
            model.live.len()
        ));
    }
    if ks.idx_reclaim_backlog() != (0, 0) {
        found.push(format!(
            "cell {cell}'s reclaim queue holds {:?} at rest",
            ks.idx_reclaim_backlog()
        ));
    }
    for (name, expect) in &model.live {
        let label = String::from_utf8_lossy(name);
        let Some(spec) = ks.idx_registry().get_by_id(expect.id) else {
            found.push(format!("cell {cell} lacks {label}"));
            continue;
        };
        let phase = ks.idx_phase(expect.ns, expect.id);
        let slot = ranks.slot(expect.id).unwrap_or(usize::MAX);
        let word = if slot == usize::MAX { 0 } else { board.cell_ready_generation(cell, slot) };
        let mark = if slot == usize::MAX { 0 } else { board.stop_generation(cell, slot) };
        let want = match expect.want {
            Want::Ready => (Some(AttachState::Converged), expect.generation, 0),
            Want::Parked { by } if by == cell => (
                Some(AttachState::Parked(ParkedBy::Stop(StopCause::OwnMeasure))),
                0,
                expect.generation,
            ),
            Want::Parked { by } => (Some(AttachState::Parked(ParkedBy::Mark(CellId(by)))), 0, 0),
        };
        // A mark's park names the marking cell (ADR-0227 D21 rule 1).
        if let (Some(AttachState::Parked(ParkedBy::Mark(by))), Want::Parked { by: marker }) =
            (phase, expect.want)
            && by.0 != marker
        {
            found
                .push(format!("park-cause: cell {cell} {label} names cell {}, not {marker}", by.0));
        } else if (spec.generation, phase, word, mark)
            != (expect.generation, want.0, want.1, want.2)
        {
            found.push(format!(
                "cell {cell} {label}: generation, state, word, mark {:?}, the model's {:?}",
                (spec.generation, phase, word, mark),
                (expect.generation, want.0, want.1, want.2)
            ));
        }
        // At a quiet point no request stands: the cell's own program ran
        // every asked one (ADR-0216 D6).
        let asked = ks.idx_rebuild_request(expect.ns, expect.id);
        if asked.is_some_and(|asked| asked != RebuildRequest::None) {
            found.push(format!("cell {cell} {label}: its request reads {asked:?}"));
        }
    }
}

fn create_argv<'a>(name: &'a [u8], ns: &'a [u8], path: &'a str) -> [&'a [u8]; 9] {
    [b"INF.IDX", b"CREATE", name, b"ON", ns, b"PATH", path.as_bytes(), b"TYPE", b"string"]
}

/// Creates a namespace and its corpus through cell 0's client.
fn corpus(
    run: &mut Run<'_>,
    node: &mut Node,
    client: &mut MiniClient,
    ns: &[u8],
    fsync: &[u8],
) -> Option<NsId> {
    let argv: [&[u8]; 7] = [b"INF.NS", b"CREATE", ns, b"MODE", b"durable", b"FSYNC", fsync];
    let created = run.call(node, client, &argv);
    run.expect_reply("setup: ns create", &created, b"+OK\r\n");
    let used = run.call(node, client, &[b"INF.NS", b"USE", ns]);
    run.expect_reply("setup: ns use", &used, b"+OK\r\n");
    for i in 0..run.scenario.docs {
        let (key, doc) = (key_of(i), doc_of(i));
        let reply = run.call(node, client, &[b"JSON.SET", &key, b"$", &doc]);
        if reply != b"+OK\r\n" {
            run.report
                .violations
                .push(Clause::here(), format!("setup: corpus write answered {reply:?}"));
            return None;
        }
    }
    ns_id(node, ns)
}

/// A life of a scenario: its rows, run on the node the setup booted.
type Life = fn(&mut Run<'_>, Node);

fn run_observed(
    scenario: &DdlScenario,
    observer: TraceObserver,
    life: impl FnOnce(&mut Run<'_>, Node),
) -> DdlReport {
    let mut run = Run {
        scenario,
        rng: SplitMix64::new(scenario.seed ^ 0x1D_D1),
        clock: Rc::new(VirtualClock::new(Nanos(1))),
        disk: build_disk(
            scenario.seed,
            base(&BackfillScenario {
                seed: scenario.seed,
                cells: scenario.cells,
                docs: 0,
                step_ns_max: scenario.step_ns_max,
            })
            .stall
            .as_ref(),
        ),
        observer,
        report: DdlReport::default(),
        model: Model::default(),
        router: SlotRouter::new_contiguous(scenario.cells),
        trace: scenario.seed.to_le_bytes().to_vec(),
        boot_shape: BootShape::default(),
    };
    if let Some(node) = run.reboot("setup") {
        life(&mut run, node);
    }
    fault::disarm_all();
    run.report.trace_hash = inf_foundation::hash64(&run.trace, 0x1DD1_0000);
    run.report
}

fn rows(run: &mut Run<'_>, mut node: Node) {
    let mut c0 = MiniClient::connect(&mut node, 0);
    let mut c1 = MiniClient::connect(&mut node, 1);
    let Some(ns) = corpus(run, &mut node, &mut c0, b"dd", b"always") else { return };
    let used = run.call(&mut node, &mut c1, &[b"INF.NS", b"USE", b"dd"]);
    run.expect_reply("setup: ns use on cell 1", &used, b"+OK\r\n");
    if let Some(catalog) = meta(&run.disk) {
        run.model.next_id = catalog.index.next_id;
        run.model.next_generation = catalog.index.next_generation;
    }
    operator_rows(run, &mut node, &mut c0, ns);
    if run.red() {
        return;
    }
    loss_on_ready(run, &mut node, &mut c1, ns);
    if run.red() {
        return;
    }
    // Before `tag` is declared: a loss asks every index it took part in, so
    // one index asked needs one index live.
    own_one(run, &mut node, &mut c1, ns);
    if run.red() {
        return;
    }
    stop_parks_every_copy(run, &mut node, &mut c0, ns);
    if run.red() {
        return;
    }
    own_programs(run, &mut node, &mut c1, ns);
    if run.red() {
        return;
    }
    // A DROP retires the record and reclaims every cell's tree.
    let reply = run.call(&mut node, &mut c0, &[b"INF.IDX", b"DROP", b"tag", b"ON", b"dd"]);
    run.expect_reply("drop", &reply, b"+OK\r\n");
    run.model.live.remove(b"tag".as_slice());
    let done =
        |node: &Node| (0..2).all(|c| node.plane(c).keyspace().idx_reclaim_backlog() == (0, 0));
    run.until(&mut node, "drop: reclaim", done);
    quiet(run, &mut node, "drop");
    run.report.rows.push("drop");
    if run.red() {
        return;
    }
    // Last before a cut: the test host's index is in no catalog, and the
    // boot that follows seeds every registry from `META`.
    fan_once(run, &mut node, ns);
    if run.red() {
        return;
    }
    drop((c0, c1));
    let Some(node) = log_behind_catalog(run, node) else { return };
    if run.red() {
        return;
    }
    restart_cut(run, node, ns);
}

/// The operator's first rows, on cell 0: a `CREATE` settles `Ready` on
/// every cell; a second, refused by a peer's validate leg, moves nothing; a
/// `REBUILD` moves one generation.
fn operator_rows(run: &mut Run<'_>, node: &mut Node, c0: &mut MiniClient, ns: NsId) {
    // A CREATE settles Ready on every cell.
    let reply = run.call(node, c0, &create_argv(b"first", b"dd", PATH));
    run.expect_reply("create", &reply, b"+OK\r\n");
    run.model.create(b"first", ns);
    quiet(run, node, "create");
    run.report.rows.push("create");
    if run.red() {
        return;
    }
    // A peer's validate leg refuses: the release fan, nothing moved.
    fault::arm(inf_store::fault::IDX_VALIDATE_REFUSE, FaultSpec::Nth(2));
    let reply = run.call(node, c0, &create_argv(b"tag", b"dd", PATH));
    fault::disarm(inf_store::fault::IDX_VALIDATE_REFUSE);
    run.expect_reply("refused-create", &reply, RESERVE);
    quiet(run, node, "refused-create");
    run.report.rows.push("refused-create");
    if run.red() {
        return;
    }
    // A REBUILD moves one generation.
    let reply = run.call(node, c0, &[b"INF.IDX", b"REBUILD", b"first", b"ON", b"dd"]);
    run.expect_reply("rebuild", &reply, b"+OK\r\n");
    run.model.rebuild(b"first");
    quiet(run, node, "rebuild");
    run.report.rows.push("rebuild");
}

/// A lost bracket on cell 1's `Ready` copy: closed there, its rebuild asked,
/// and cell 1's own program runs it (ADR-0216 D6): one generation, the
/// fleet `Ready` again with nothing asked. An operator's `REBUILD` then moves
/// one more.
fn loss_on_ready(run: &mut Run<'_>, node: &mut Node, c1: &mut MiniClient, ns: NsId) {
    let key = run.key_on(1);
    let lost = node.plane(1).keyspace().idx_counters_total().bracket_lost;
    // Read before the call: the call's own rounds run the cell's MAINTAIN.
    let attempts = node.plane(1).keyspace().idx_counters_total().rebuild_attempts;
    node.plane_mut(1).plant_index_bracket(BracketPlant::TokenLost);
    // The lost write moves the document's entry: the closed copy is stale
    // until the rebuild walks it.
    let reply = run.call(node, c1, &[b"JSON.SET", &key, b"$.tag", b"\"lost\""]);
    run.expect_reply("loss-on-ready: the lost write", &reply, b"+OK\r\n");
    if node.plane(1).keyspace().idx_counters_total().bracket_lost != lost + 1 {
        return run
            .report
            .violations
            .push(Clause::here(), "loss-on-ready VACUOUS: no bracket was lost".into());
    }
    let _ = ns;
    run.model.rebuild(b"first");
    quiet(run, node, "loss-on-ready: the cell's own rebuild");
    let started = node.plane(1).keyspace().idx_counters_total().rebuild_attempts - attempts;
    if started != 1 {
        let what = format!("loss-on-ready: cell 1 started {started} programs of its own, not 1");
        run.report.violations.push(Clause::here(), what);
    }
    let reply = run.call(node, c1, &[b"INF.IDX", b"REBUILD", b"first", b"ON", b"dd"]);
    run.expect_reply("loss-on-ready: rebuild", &reply, b"+OK\r\n");
    run.model.rebuild(b"first");
    quiet(run, node, "loss-on-ready: rebuilt");
    run.report.rows.push("loss-on-ready");
}

/// A first walk's stop on one cell (`idx_backfill_trip`, its own measure):
/// its mark parks every copy of that generation that never read `Ready`,
/// each naming the marking cell; a `REBUILD` then settles the fleet.
fn stop_parks_every_copy(run: &mut Run<'_>, node: &mut Node, c0: &mut MiniClient, ns: NsId) {
    fault::arm(inf_store::fault::IDX_BACKFILL_TRIP, FaultSpec::Nth(1));
    let reply = run.call(node, c0, &create_argv(b"tag", b"dd", PATH));
    run.expect_reply("stop", &reply, b"+OK\r\n");
    let expect = run.model.create(b"tag", ns);
    let own = |node: &Node, cell: u16| {
        let phase = node.plane(usize::from(cell)).keyspace().idx_phase(ns, expect.id);
        phase == Some(AttachState::Parked(ParkedBy::Stop(StopCause::OwnMeasure)))
    };
    if !run.until(node, "stop", |node| own(node, 0) || own(node, 1)) {
        return fault::disarm(inf_store::fault::IDX_BACKFILL_TRIP);
    }
    fault::disarm(inf_store::fault::IDX_BACKFILL_TRIP);
    let by = u16::from(!own(node, 0));
    if let Some(expect) = run.model.live.get_mut(b"tag".as_slice()) {
        expect.want = Want::Parked { by };
    }
    quiet(run, node, "stop");
    let reply = run.call(node, c0, &[b"INF.IDX", b"REBUILD", b"tag", b"ON", b"dd"]);
    run.expect_reply("stop: rebuild", &reply, b"+OK\r\n");
    run.model.rebuild(b"tag");
    quiet(run, node, "stop: rebuilt");
    run.report.rows.push("stop");
}

/// Cell 1's own programs, one at a time (ADR-0216 D6; ADR-0233 D2): a loss
/// on its two `Ready` indexes asks both, and its one slot runs them in turn,
/// the next after the id it last started, wrapping, the second within one
/// tick of the first's end. Then the refused rounds on a busy cell, the
/// client's race from either side, the slot behind the ticket, a refused
/// round on a quiet cell and a refusal held on one of the two, each of the
/// last two at the shipped delay and at its floor.
fn own_programs(run: &mut Run<'_>, node: &mut Node, c1: &mut MiniClient, ns: NsId) {
    let id = |run: &Run<'_>, name: &[u8]| run.model.live.get(name).map(|e| e.id);
    let (Some(first), Some(tag)) = (id(run, b"first"), id(run, b"tag")) else {
        return run
            .report
            .violations
            .push(Clause::here(), "own-two VACUOUS: first and tag not both live".into());
    };
    let ids = [first, tag];
    // Cell 1 last started `first`'s program (own-one), so `tag` runs
    // first, then `first`: two generations, in that order, which the quiet
    // point reads off the catalog and every cell.
    let Some(trace) = own_round(run, node, c1, (ns, ids), ("own-two", false, Refusals::None))
    else {
        return;
    };
    if !trace.refusals.is_empty() {
        run.report.violations.push(Clause::here(), "own-two: a program was refused".into());
    }
    // R2: the second program starts within one tick of the first's end.
    match (trace.ends.first(), trace.starts.get(1)) {
        (Some(&end), Some(second)) if second.tick > end + 1 => {
            let what =
                format!("own-two: the second started at tick {}, the first ended", second.tick);
            run.report.violations.push(Clause::here(), format!("{what} at {end}"));
        }
        (Some(_), Some(_)) => {}
        _ => run
            .report
            .violations
            .push(Clause::here(), format!("own-two VACUOUS: ends {:?}", trace.ends)),
    }
    run.model.rebuild(b"tag");
    run.model.rebuild(b"first");
    quiet(run, node, "own-two");
    run.report.rows.push("own-two");
    if run.red() {
        return;
    }
    let shipped = inf_server::limits::IDX_REBUILD_RETRY;
    // `tag`'s program, next after `first`, is the one refused.
    refused_round(run, node, c1, (ns, ids, Some(tag)), ("own-refused", shipped, true));
    if run.red() {
        return;
    }
    client_first(run, node, c1, (ns, ids));
    if run.red() {
        return;
    }
    // R1's control leg: the same round with the delay at its floor.
    let floor = inf_server::limits::IDX_REBUILD_RETRY_MIN;
    // After own-race's `tag`, `first`'s program is the one refused.
    refused_round(run, node, c1, (ns, ids, Some(first)), ("own-refused-floor", floor, true));
    if run.red() {
        return;
    }
    cell_first(run, node, c1, (ns, ids));
    if run.red() {
        return;
    }
    slot_behind_ticket(run, node, c1, (ns, ids));
    if run.red() {
        return;
    }
    // R1's quiet leg: the shipped delay on a cell no client keeps busy, then
    // its control at the floor.
    refused_round(run, node, c1, (ns, ids, None), ("own-refused-quiet", shipped, false));
    if run.red() {
        return;
    }
    refused_round(run, node, c1, (ns, ids, None), ("own-refused-quiet-floor", floor, false));
    if run.red() {
        return;
    }
    // R1's held leg (I22), then its control at the floor.
    held_round(run, node, c1, (ns, ids), ("own-refused-held", shipped));
    if run.red() {
        return;
    }
    held_round(run, node, c1, (ns, ids), ("own-refused-held-floor", floor));
}

/// R2's control (ADR-0216 D6): one index asked on quiet cell 1, `first`
/// alone live, whose program starts within one tick of its ask, on the
/// trace `own-two` reads its bound from. The ask (the bracket's exit) and
/// step (2) share an iteration (EXECUTE, then MAINTAIN), so the start is
/// read at the ask's step or the next, never before it.
fn own_one(run: &mut Run<'_>, node: &mut Node, c1: &mut MiniClient, ns: NsId) {
    let Some(first) = run.model.live.get(b"first".as_slice()).map(|e| e.id) else {
        return run
            .report
            .violations
            .push(Clause::here(), "own-one VACUOUS: first not live".into());
    };
    if run.model.live.len() != 1 {
        let what = format!("own-one VACUOUS: {} indexes live, not 1", run.model.live.len());
        return run.report.violations.push(Clause::here(), what);
    }
    let Some(trace) = own_round(run, node, c1, (ns, [first]), ("own-one", false, Refusals::None))
    else {
        return;
    };
    match (trace.asked, trace.starts.as_slice()) {
        (Some(asked), [start]) if start.tick < asked || start.tick > asked + 1 => {
            let what = format!("own-one: the program started at tick {}, asked", start.tick);
            run.report.violations.push(Clause::here(), format!("{what} at {asked}"));
        }
        (Some(_), [_]) => {}
        _ => {
            let (asked, starts) = (trace.asked, &trace.starts);
            let what = format!("own-one VACUOUS: asked {asked:?}, starts {starts:?}");
            run.report.violations.push(Clause::here(), what);
        }
    }
    run.model.rebuild(b"first");
    quiet(run, node, "own-one");
    run.report.rows.push("own-one");
}

/// The name the model holds `id` under.
fn name_of(model: &Model, id: IndexId) -> Option<Vec<u8>> {
    model.live.iter().find(|(_, expect)| expect.id == id).map(|(name, _)| name.clone())
}

/// The next program's validate leg refused once (`idx_validate_refuse`), its
/// cell busy with its client or quiet: no program starts there until cell 1's
/// retry delay has passed on the loop's clock, however many MAINTAIN passes
/// ran, and one starts within one tick of it (R1); the other index's program
/// is the next, the rotation going on past the refused one (`expect`, or the
/// first started where the row leaves the rotation's place unnamed); the
/// refused index's follows. `retry` is the delay the round sets on cell 1;
/// the shipped delay stands again after it.
fn refused_round(
    run: &mut Run<'_>,
    node: &mut Node,
    c1: &mut MiniClient,
    (ns, ids, expect): (NsId, [IndexId; 2], Option<IndexId>),
    (row, retry, busy): (&'static str, Nanos, bool),
) {
    if let Err(floor) = node.plane_mut(1).set_idx_rebuild_retry(retry) {
        let what = format!("the delay {retry:?} refused below its floor {floor:?}");
        return run.report.violations.push_named(row, what);
    }
    let traced = own_round(run, node, c1, (ns, ids), (row, busy, Refusals::Once));
    let shipped = node.plane_mut(1).set_idx_rebuild_retry(inf_server::limits::IDX_REBUILD_RETRY);
    let (Some(trace), Ok(())) = (traced, shipped) else { return };
    let refused = trace.starts.first().map(|start| start.id);
    let (Some(next), Some(refused)) = (after_refusal(&trace, 0), refused) else {
        let starts: Vec<IndexId> = trace.starts.iter().map(|s| s.id).collect();
        let what = format!("{row} VACUOUS: refused {:?}, starts {starts:?}", trace.refusals);
        return run.report.violations.push(Clause::named(row), what);
    };
    let (next, bounds) = next;
    if expect.is_some_and(|expect| expect != refused) {
        run.report.violations.push_named(row, format!("{refused:?} refused, not {expect:?}"));
    }
    if next.id == refused {
        run.report.violations.push_named(row, format!("the refused {refused:?} started next"));
    }
    delay_bounds(run, row, bounds, next, retry);
    for id in [next.id, refused] {
        if let Some(name) = name_of(&run.model, id) {
            run.model.rebuild(&name);
        }
    }
    quiet(run, node, row);
    run.report.rows.push(row);
}

/// A refusal held on one of the two indexes asked on a quiet cell, `A` = 2
/// (ADR-0216 D6, I22): the held index's first attempt is
/// refused, the other's program is the next, at the first tick past the
/// cell's delay; the held index's next attempt, refused again, follows the
/// other's end within one tick, at most one refused attempt a delay, and
/// within two delays of its first refusal; its third starts within one tick
/// of the delay from its second. Two generations: the other's, the held one's.
/// `retry` is the delay the round sets on cell 1; the shipped delay stands
/// again after it.
fn held_round(
    run: &mut Run<'_>,
    node: &mut Node,
    c1: &mut MiniClient,
    (ns, ids): (NsId, [IndexId; 2]),
    (row, retry): (&'static str, Nanos),
) {
    if let Err(floor) = node.plane_mut(1).set_idx_rebuild_retry(retry) {
        let what = format!("the delay {retry:?} refused below its floor {floor:?}");
        return run.report.violations.push_named(row, what);
    }
    let traced = own_round(run, node, c1, (ns, ids), (row, false, Refusals::Held));
    let shipped = node.plane_mut(1).set_idx_rebuild_retry(inf_server::limits::IDX_REBUILD_RETRY);
    let (Some(trace), Ok(())) = (traced, shipped) else { return };
    let order: Vec<IndexId> = trace.starts.iter().map(|s| s.id).collect();
    let (Some(held), Some((other, first)), Some((third, second)), Some(&other_end)) = (
        trace.starts.first().map(|s| s.id),
        after_refusal(&trace, 0),
        after_refusal(&trace, 1),
        trace.ends.get(1),
    ) else {
        let what = format!("{row} VACUOUS: starts {order:?}, refusals {:?}", trace.refusals);
        return run.report.violations.push(Clause::named(row), what);
    };
    if order != [held, other.id, held, held] {
        run.report
            .violations
            .push_named(row, format!("starts {order:?}, not held, other, held, held"));
    }
    delay_bounds(run, row, first, other, retry);
    if let Some(next) = trace.starts.get(2) {
        if next.tick > other_end + 1 {
            let what = format!("the held index's next attempt {} ticks after", next.tick);
            run.report.violations.push_named(row, format!("{what} the other's end at {other_end}"));
        }
        if next.at.0 < first.0.0 + retry.0 {
            run.report
                .violations
                .push_named(row, "two refused attempts within one delay".to_owned());
        }
        if next.at.0 > first.1.0 + 2 * retry.0 {
            run.report
                .violations
                .push_named(row, "the held index waited past two delays".to_owned());
        }
    }
    delay_bounds(run, row, second, third, retry);
    for id in [other.id, held] {
        if let Some(name) = name_of(&run.model, id) {
            run.model.rebuild(&name);
        }
    }
    quiet(run, node, row);
    run.report.rows.push(row);
}

/// A client's `REBUILD` racing the cell's own (ADR-0216 D6): the lost write and the
/// client's `REBUILD first`, pipelined and delivered whole, run in one
/// iteration before cell 1's MAINTAIN, so the client's program takes the
/// ticket first; the cell's program for `first` then finds its request
/// gone and ends overtaken, nothing sent, and `tag`'s runs. Two generations:
/// the client's, then `tag`'s.
fn client_first(
    run: &mut Run<'_>,
    node: &mut Node,
    c1: &mut MiniClient,
    (ns, [first, tag]): (NsId, [IndexId; 2]),
) {
    let counters = |node: &Node| node.plane(1).keyspace().idx_counters_total();
    let before = counters(node);
    let sent_at = run.clock.now();
    let key = run.key_on(1);
    let delivery = node.nets[1].borrow_mut().deliver_whole();
    node.plane_mut(1).plant_index_bracket(BracketPlant::TokenLost);
    c1.send(node, &[b"JSON.SET", &key, b"$.tag", b"\"race\""]);
    c1.send(node, &[b"INF.IDX", b"REBUILD", b"first", b"ON", b"dd"]);
    let mut replies = Vec::new();
    let ended = |node: &Node| {
        let ks = node.plane(1).keyspace();
        node.control.ddl_holder().is_none()
            && ks.idx_counters_total().rebuild_attempts == before.rebuild_attempts + 2
            && [first, tag]
                .iter()
                .all(|id| ks.idx_rebuild_request(ns, *id) == Some(RebuildRequest::None))
    };
    for _ in 0..STEPS_MAX {
        while let Some(reply) = c1.recv(node) {
            replies.push(reply);
        }
        if (replies.len() == 2 && ended(node)) || !run.step(node) {
            break;
        }
    }
    node.nets[1].borrow_mut().restore_delivery(delivery);
    let ok = b"+OK\r\n".to_vec();
    if replies != [ok.clone(), ok] || !ended(node) {
        let what = format!("own-race: replies {replies:?}, the programs ended {}", ended(node));
        return run.report.violations.push(Clause::here(), what);
    }
    let after = counters(node);
    if after.bracket_lost != before.bracket_lost + 1 {
        return run
            .report
            .violations
            .push(Clause::here(), "own-race VACUOUS: no bracket was lost".into());
    }
    // An overtaken program delays nothing: only a refusal sets the cell's
    // delay, so `tag`'s program follows at once.
    let took = run.clock.now().0 - sent_at.0;
    if took >= inf_server::limits::IDX_REBUILD_RETRY.0 {
        run.report
            .violations
            .push(Clause::here(), format!("own-race: the programs took {took} ns, a delay"));
    }
    let overtaken = after.rebuild_request_overtaken - before.rebuild_request_overtaken;
    if overtaken != 1 {
        let what = format!("own-race: {overtaken} of cell 1's programs overtaken, not 1");
        run.report.violations.push(Clause::here(), what);
    }
    run.model.rebuild(b"first");
    run.model.rebuild(b"tag");
    quiet(run, node, "own-race");
    run.report.rows.push("own-race");
}

/// A loss on cell 1 over `ids` by a write of `value` the plane loses the
/// bracket of: both asked there. `false` with the row's violation.
fn lose_on_cell1(
    run: &mut Run<'_>,
    node: &mut Node,
    c1: &mut MiniClient,
    (row, value): (&'static str, &[u8]),
) -> bool {
    let lost = node.plane(1).keyspace().idx_counters_total().bracket_lost;
    node.plane_mut(1).plant_index_bracket(BracketPlant::TokenLost);
    let key = run.key_on(1);
    let reply = run.call(node, c1, &[b"JSON.SET", &key, b"$.tag", value]);
    run.expect_reply(row, &reply, b"+OK\r\n");
    let engaged = node.plane(1).keyspace().idx_counters_total().bracket_lost == lost + 1;
    if !engaged {
        run.report
            .violations
            .push(Clause::named(row), format!("{row} VACUOUS: no bracket was lost"));
    }
    engaged && !run.red()
}

/// The index of `ids` whose request on cell 1 reads `want`, the first.
fn reading(node: &Node, (ns, ids): (NsId, [IndexId; 2]), want: RebuildRequest) -> Option<IndexId> {
    let ks = node.plane(1).keyspace();
    ids.into_iter().find(|id| ks.idx_rebuild_request(ns, *id) == Some(want))
}

/// The cell's program first (ADR-0216 D6): a loss on cell 1 asks both, its
/// program for the next index takes the ticket, and only then a client of
/// cell 0 asks a `REBUILD` of that index. The cell's program applies; the
/// client's reads its pair under the ticket and moves a second generation,
/// `+OK`; nothing is overtaken, and the other index's program runs too.
fn cell_first(
    run: &mut Run<'_>,
    node: &mut Node,
    c1: &mut MiniClient,
    (ns, ids): (NsId, [IndexId; 2]),
) {
    let counters = |node: &Node| node.plane(1).keyspace().idx_counters_total();
    let before = counters(node);
    if !lose_on_cell1(run, node, c1, ("cell-first", b"\"cell-first\"")) {
        return;
    }
    let holds = |node: &Node| {
        node.control.ddl_holder() == Some(1)
            && reading(node, (ns, ids), RebuildRequest::InFlight).is_some()
    };
    if !run.until(node, "cell-first VACUOUS: cell 1's program never held the ticket", holds) {
        return;
    }
    let raced = reading(node, (ns, ids), RebuildRequest::InFlight).unwrap_or(ids[0]);
    let other = if raced == ids[0] { ids[1] } else { ids[0] };
    let (Some(name), Some(other_name)) = (name_of(&run.model, raced), name_of(&run.model, other))
    else {
        return run
            .report
            .violations
            .push(Clause::here(), "cell-first: an index the model lacks".into());
    };
    let mut c0 = MiniClient::connect(node, 0);
    let reply = run.call(node, &mut c0, &[b"INF.IDX", b"REBUILD", &name, b"ON", b"dd"]);
    run.expect_reply("cell-first: the client's rebuild", &reply, b"+OK\r\n");
    let ended = |node: &Node| {
        node.control.ddl_holder().is_none()
            && counters(node).rebuild_attempts == before.rebuild_attempts + 2
            && ids.iter().all(|id| {
                node.plane(1).keyspace().idx_rebuild_request(ns, *id) == Some(RebuildRequest::None)
            })
    };
    if !run.until(node, "cell-first: the programs", ended) {
        return;
    }
    let after = counters(node);
    let moved = [
        after.rebuild_request_overtaken - before.rebuild_request_overtaken,
        after.rebuild_request_refused - before.rebuild_request_refused,
    ];
    if moved != [0, 0] {
        let what = format!("cell-first: overtaken and refused moved {moved:?}, not [0, 0]");
        run.report.violations.push(Clause::here(), what);
    }
    // Three generations: the other index's program ran before the race,
    // between its two moves or after them, as the slot and the ticket's
    // waits served it.
    let ks = node.plane(1).keyspace();
    let other_at = ks.idx_registry().get_by_id(other).map(|s| s.generation);
    drop(ks);
    let order: [&[u8]; 3] = match other_at.map(|g| g.wrapping_sub(run.model.next_generation)) {
        Some(0) => [&other_name, &name, &name],
        Some(1) => [&name, &other_name, &name],
        _ => [&name, &name, &other_name],
    };
    for name in order {
        run.model.rebuild(name);
    }
    quiet(run, node, "cell-first");
    run.report.rows.push("cell-first");
}

/// The slot behind the ticket (ADR-0233 D2): a client of cell 0 `CREATE`s,
/// its program holding the ticket while the writer's answer is held; a loss
/// on cell 1 asks both indexes, cell 1's one program parks on the ticket and
/// the other request waits asked, and a write meeting them answers
/// `CapacityBusy(Index)`. Released, the `CREATE` applies, then both
/// programs in order; the index it made is dropped after.
fn slot_behind_ticket(
    run: &mut Run<'_>,
    node: &mut Node,
    c1: &mut MiniClient,
    (ns, ids): (NsId, [IndexId; 2]),
) {
    let attempts = node.plane(1).keyspace().idx_counters_total().rebuild_attempts;
    let mut c0 = MiniClient::connect(node, 0);
    node.hold_inbox = true;
    c0.send(node, &create_argv(b"slot", b"dd", PATH));
    let held = |node: &Node| node.control.ddl_holder() == Some(0);
    let behind = |node: &Node| {
        held(node)
            && reading(node, (ns, ids), RebuildRequest::InFlight).is_some()
            && reading(node, (ns, ids), RebuildRequest::Asked).is_some()
    };
    let parked = run.until(node, "slot VACUOUS: the CREATE never held the ticket", held)
        && lose_on_cell1(run, node, c1, ("slot", b"\"slot\""))
        && run.until(node, "slot VACUOUS: no program parked behind the ticket", behind);
    if parked {
        let key = run.key_on(1);
        let reply = run.call(node, c1, &[b"JSON.SET", &key, b"$.tag", b"\"waits\""]);
        run.expect_reply("slot: a write meeting the asked index", &reply, BUSY);
    }
    let order = [RebuildRequest::InFlight, RebuildRequest::Asked]
        .map(|want| reading(node, (ns, ids), want).and_then(|id| name_of(&run.model, id)));
    node.hold_inbox = false;
    if !parked || run.red() {
        return;
    }
    let mut created = None;
    for _ in 0..STEPS_MAX {
        created = c0.recv(node);
        if created.is_some() || !run.step(node) {
            break;
        }
    }
    run.expect_reply("slot: create", &created.unwrap_or_default(), b"+OK\r\n");
    let ended = |node: &Node| {
        node.control.ddl_holder().is_none()
            && node.plane(1).keyspace().idx_counters_total().rebuild_attempts == attempts + 2
    };
    if !run.until(node, "slot: the programs", ended) {
        return;
    }
    run.model.create(b"slot", ns);
    for name in order.into_iter().flatten() {
        run.model.rebuild(&name);
    }
    quiet(run, node, "slot");
    let reply = run.call(node, &mut c0, &[b"INF.IDX", b"DROP", b"slot", b"ON", b"dd"]);
    run.expect_reply("slot: drop", &reply, b"+OK\r\n");
    run.model.live.remove(b"slot".as_slice());
    let done =
        |node: &Node| (0..2).all(|c| node.plane(c).keyspace().idx_reclaim_backlog() == (0, 0));
    run.until(node, "slot: reclaim", done);
    quiet(run, node, "slot: dropped");
    run.report.rows.push("slot");
}

/// The refusals a round of cell 1's own programs plants on its validate legs
/// (`idx_validate_refuse`): none; the first program's; or held, the first
/// program's and the refused index's next attempt, the other index's program
/// running between them.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Refusals {
    None,
    Once,
    Held,
}

impl Refusals {
    fn count(self) -> u64 {
        match self {
            Refusals::None => 0,
            Refusals::Once => 1,
            Refusals::Held => 2,
        }
    }
}

/// One start of cell 1's programs: its index, the clock of the iteration that
/// started it and of the one before, and the step it was seen at. A step runs
/// one loop iteration of each cell, so a step is one of cell 1's ticks.
#[derive(Clone, Copy, Debug)]
struct Start {
    id: IndexId,
    at: Nanos,
    prev: Nanos,
    tick: u64,
}

/// What one round of cell 1's own programs showed, read at each step.
struct OwnTrace {
    /// The step the loss's ask was first seen at: `rebuild_requests` moved.
    asked: Option<u64>,
    starts: Vec<Start>,
    /// Each program's end: the step its request had left `InFlight` and the
    /// ticket was free, or the next program had started.
    ends: Vec<u64>,
    /// Each refusal: the starts seen before it, and the clock of the iteration
    /// it was seen after and the clock after it.
    refusals: Vec<(usize, Nanos, Nanos)>,
}

/// What [`round_steps`] carries from one step to the next: each request read
/// in flight, the program running, and cell 1's attempts counted.
struct Cursor<const N: usize> {
    was: [bool; N],
    running: Option<usize>,
    attempts: u64,
}

impl OwnTrace {
    /// One step's starts and ends. A start is a request newly in flight, or,
    /// where an attempt was counted and none is new, the one in flight again:
    /// a program started at the step its index's last attempt ended, which no
    /// edge shows. A program ends at the first step its request is out of
    /// flight and the ticket is free or the next has started.
    fn note_starts<const N: usize>(
        &mut self,
        cursor: &mut Cursor<N>,
        (ids, flying, attempts, free): ([IndexId; N], [bool; N], u64, bool),
        (tick, at, prev): (u64, Nanos, Nanos),
    ) {
        let begun = attempts > cursor.attempts;
        let started = (0..N)
            .find(|&i| flying[i] && !cursor.was[i])
            .or_else(|| (0..N).find(|&i| begun && flying[i]));
        let restarted = started.is_some() && started == cursor.running;
        if let Some(i) = cursor.running
            && (restarted || !flying[i] && (free || started.is_some()))
        {
            self.ends.push(tick);
            cursor.running = None;
        }
        if let Some(i) = started {
            self.starts.push(Start { id: ids[i], at, prev, tick });
            cursor.running = Some(i);
        }
        (cursor.was, cursor.attempts) = (flying, attempts);
    }
}

/// A loss on cell 1 over `ids`, then steps until every request there has
/// ended, `planted` refusals among its programs. `busy` keeps cell 1's client
/// sending, so its MAINTAIN runs beside a client. While a program holds the
/// cell's one slot, step (2) asks the class for no permit, so the
/// `idx-rebuild-tasks` census row counts no crossing.
fn own_round<const N: usize>(
    run: &mut Run<'_>,
    node: &mut Node,
    c1: &mut MiniClient,
    (ns, ids): (NsId, [IndexId; N]),
    (row, busy, planted): (&'static str, bool, Refusals),
) -> Option<OwnTrace> {
    let before = node.plane(1).keyspace().idx_counters_total();
    let crossed = slot_crossings(node);
    if planted != Refusals::None {
        fault::arm(inf_store::fault::IDX_VALIDATE_REFUSE, FaultSpec::Nth(1));
    }
    node.plane_mut(1).plant_index_bracket(BracketPlant::TokenLost);
    let key = run.key_on(1);
    let value = format!("\"{row}\"");
    // Sent, not called: the steps that run the lost write run cell 1's
    // MAINTAIN too, so the trace reads from the send.
    c1.send(node, &[b"JSON.SET", &key, b"$.tag", value.as_bytes()]);
    let attempts = before.rebuild_attempts + N as u64 + planted.count();
    let trace = round_steps(run, node, c1, (ns, ids), (row, busy, planted, attempts, &before));
    fault::disarm(inf_store::fault::IDX_VALIDATE_REFUSE);
    if node.plane(1).keyspace().idx_counters_total().bracket_lost != before.bracket_lost + 1 {
        run.report
            .violations
            .push(Clause::named(row), format!("{row} VACUOUS: no bracket was lost"));
        return None;
    }
    let crossings = slot_crossings(node) - crossed;
    if crossings != 0 {
        let what = format!("the idx-rebuild-tasks row crossed {crossings} times, not 0");
        run.report.violations.push_named(row, what);
    }
    trace
}

/// Cell 1's `idx-rebuild-tasks` census row's crossings: each a permit asked
/// while its one slot held a task.
fn slot_crossings(node: &Node) -> u64 {
    node.plane(1).cap_census().row("idx-rebuild-tasks").map_or(0, |row| row.crossings)
}

/// The steps of [`own_round`] until cell 1's `attempts` have run and every
/// request has ended: at every step at most one program in flight (I18), and
/// each start, end and refusal traced. A held refusal's plant moves at each
/// refusal ([`held_plant`]).
fn round_steps<const N: usize>(
    run: &mut Run<'_>,
    node: &mut Node,
    c1: &mut MiniClient,
    (ns, ids): (NsId, [IndexId; N]),
    (row, busy, planted, attempts, before): (&'static str, bool, Refusals, u64, &IdxCounters),
) -> Option<OwnTrace> {
    let mut trace =
        OwnTrace { asked: None, starts: Vec::new(), ends: Vec::new(), refusals: Vec::new() };
    let (mut then, mut prev) = (run.clock.now(), run.clock.now());
    let mut cursor = Cursor { was: [false; N], running: None, attempts: before.rebuild_attempts };
    // One command out at a time, each read before the row ends: the lost
    // write first, then a `PING` at a time on a busy cell.
    let mut pinging = true;
    let mut lost_write = true;
    for tick in 0..STEPS_MAX {
        let now = run.clock.now();
        let ks = node.plane(1).keyspace();
        let requests = ids.map(|id| ks.idx_rebuild_request(ns, id));
        let moved = ks.idx_counters_total();
        drop(ks);
        let flying = requests.map(|r| r == Some(RebuildRequest::InFlight));
        if flying.iter().filter(|f| **f).count() > 1 {
            run.report.violations.push_named(row, "two programs in flight on cell 1".to_owned());
            return None;
        }
        if trace.asked.is_none() && moved.rebuild_requests > before.rebuild_requests {
            trace.asked = Some(tick);
        }
        // A refusal first: a start seen at its step is the refused program's next.
        if moved.rebuild_request_refused - before.rebuild_request_refused
            > trace.refusals.len() as u64
        {
            trace.refusals.push((trace.starts.len(), then, now));
            held_plant(run, planted, trace.refusals.len());
        }
        let free = node.control.ddl_holder().is_none();
        let read = (ids, flying, moved.rebuild_attempts, free);
        trace.note_starts(&mut cursor, read, (tick, then, prev));
        let ended = node.control.ddl_holder().is_none()
            && moved.rebuild_attempts == attempts
            && requests.iter().all(|r| *r == Some(RebuildRequest::None));
        if pinging && let Some(reply) = c1.recv(node) {
            if lost_write {
                run.expect_reply(row, &reply, b"+OK\r\n");
            }
            (pinging, lost_write) = (false, false);
        }
        if ended && !pinging {
            return Some(trace);
        }
        if busy && !ended && !pinging {
            c1.send(node, &[b"PING"]);
            pinging = true;
        }
        (prev, then) = (then, now);
        if !run.step(node) {
            return None;
        }
    }
    run.report.violations.push_named(row, "stalled before its programs ended".to_owned());
    None
}

/// A held refusal's plant after its `refused`th refusal: after the first, the
/// next `cells` validate legs pass (the other index's program asks every
/// cell's) and the one after is refused, the held index's next attempt's own
/// leg; after the second, or for a single refusal, none.
fn held_plant(run: &Run<'_>, planted: Refusals, refused: usize) {
    if planted == Refusals::Held && refused == 1 {
        let next = FaultSpec::Nth(u64::from(run.scenario.cells) + 1);
        fault::arm(inf_store::fault::IDX_VALIDATE_REFUSE, next);
    } else {
        fault::disarm(inf_store::fault::IDX_VALIDATE_REFUSE);
    }
}

/// The start after refusal `n` and the refusal's clock bounds.
fn after_refusal(trace: &OwnTrace, n: usize) -> Option<(Start, (Nanos, Nanos))> {
    let &(seen, before, after) = trace.refusals.get(n)?;
    trace.starts.get(seen).map(|start| (*start, (before, after)))
}

/// R1's two bounds on the program a refusal held back (ADR-0216 D6): it
/// starts at an iteration whose clock is past the cell's delay from the
/// refusal's iteration, and no iteration before it reached the delay's end
/// from the refusal's later bound: it starts within one tick of the delay.
fn delay_bounds(
    run: &mut Run<'_>,
    row: &'static str,
    (before, after): (Nanos, Nanos),
    next: Start,
    retry: Nanos,
) {
    if next.at.0 < before.0 + retry.0 {
        let early = format!("{:?} started at {:?}, before {} ns", next.id, next.at, retry.0);
        run.report.violations.push_named(row, early);
    }
    if next.prev.0 >= after.0 + retry.0 {
        let late = format!(
            "{:?} started at {:?}, an iteration at {:?} past the delay's end before it",
            next.id, next.at, next.prev
        );
        run.report.violations.push_named(row, late);
    }
}

/// The stop races the apply fan (ADR-0227 D21 rule 1): cell 1's
/// copy walks and stops, its mark stands, and cell 0 reads the board while it
/// holds no copy; cell 0's copy, installed after, is parked by cell 1's mark
/// at its next read, never walked. The test host applies on each cell alone.
fn fan_once(run: &mut Run<'_>, node: &mut Node, ns: NsId) {
    let program = compile(PATH.as_bytes()).expect("a path").as_bytes().to_vec();
    let generation = run.model.next_generation + 1_000;
    let spec = IndexSpec {
        id: HOST_INDEX,
        generation,
        ns,
        name: b"host".to_vec(),
        program,
        key_type: IndexKeyType::Utf8,
        state: IndexState::Declared,
    };
    fault::arm(inf_store::fault::IDX_BACKFILL_TRIP, FaultSpec::Nth(1));
    if let Err(refused) = node.plane_mut(1).idx_declare_here(spec.clone()) {
        fault::disarm(inf_store::fault::IDX_BACKFILL_TRIP);
        return run
            .report
            .violations
            .push(Clause::here(), format!("fan-once: cell 1 refused {refused:?}"));
    }
    let marked = |node: &Node| {
        let ks = node.plane(1).keyspace();
        let slot = ks.idx_slot_ranks().slot(HOST_INDEX);
        slot.is_some_and(|slot| node.control.index_board().stop_generation(1, slot) == generation)
    };
    let stood = run.until(node, "fan-once VACUOUS: cell 1 never marked", marked);
    fault::disarm(inf_store::fault::IDX_BACKFILL_TRIP);
    if !stood {
        return;
    }
    // Cell 0's ticks read the board with no copy of the index.
    for _ in 0..64 {
        run.step(node);
    }
    if let Err(refused) = node.plane_mut(0).idx_declare_here(spec) {
        return run
            .report
            .violations
            .push(Clause::here(), format!("fan-once: cell 0 refused {refused:?}"));
    }
    for _ in 0..256 {
        run.step(node);
    }
    // Parked by a mark, it names the marking cell (ADR-0227 D21 rule 1).
    let phase = node.plane(0).keyspace().idx_phase(ns, HOST_INDEX);
    match phase {
        Some(AttachState::Parked(ParkedBy::Mark(CellId(1)))) => {}
        Some(AttachState::Parked(ParkedBy::Mark(by))) => {
            let text =
                format!("park-cause: cell 0's copy parked by cell 1's mark names cell {}", by.0);
            run.report.violations.push(Clause::here(), text);
        }
        _ => {
            let text = format!(
                "fan-once: cell 0's copy, installed after its read of cell 1's mark, reads \
                 {phase:?}, not parked by it"
            );
            run.report.violations.push(Clause::here(), text);
        }
    }
    run.trace.extend_from_slice(b"fan-once");
    run.report.rows.push("fan-once");
}

/// The log behind the catalog (ADR-0227 D21 rules 5, 6): under `everysec`,
/// documents deleted while a first walk runs, and the walk's end before its
/// log's sync. While the word waits there is no word,
/// no flip and no durable `Ready`; a cut there boots with the index not kept
/// (`was_ready`), walked again over the documents the cut restored. A cut
/// after the sync boots with its `Ready` durable.
fn log_behind_catalog(run: &mut Run<'_>, mut node: Node) -> Option<Node> {
    let mut c0 = MiniClient::connect(&mut node, 0);
    let ns = corpus(run, &mut node, &mut c0, b"lb", b"everysec")?;
    let mut c1 = MiniClient::connect(&mut node, 1);
    let used = run.call(&mut node, &mut c1, &[b"INF.NS", b"USE", b"lb"]);
    run.expect_reply("log: ns use", &used, b"+OK\r\n");
    let reply = run.call(&mut node, &mut c0, &create_argv(b"ltag", b"lb", PATH));
    run.expect_reply("log: create", &reply, b"+OK\r\n");
    let expect = run.model.create(b"ltag", ns);
    let (mut waited, mut gone) = (None, BTreeSet::new());
    for round in 0..STEPS_MAX {
        let waiting = (0..2u16)
            .find(|&c| node.plane(usize::from(c)).keyspace().idx_word_waits_log(ns, expect.id));
        if let Some(cell) = waiting {
            waited = Some(cell);
            break;
        }
        if settled(&node, 2, &expect) {
            break;
        }
        if round % 8 == 0 {
            let i = run.rng.next_u64() % run.scenario.docs;
            let client = if run.router.is_local(&key_of(i), CellId(0)) { &mut c0 } else { &mut c1 };
            let key = key_of(i);
            let reply = run.call(&mut node, client, &[b"DEL", &key]);
            let had = u8::from(gone.insert(i));
            run.expect_reply("log: del", &reply, format!(":{had}\r\n").as_bytes());
        }
        if !run.step(&mut node) {
            return None;
        }
    }
    let Some(cell) = waited else {
        run.report
            .violations
            .push(Clause::here(), "log-behind-catalog VACUOUS: no word waited for its log".into());
        return Some(node);
    };
    {
        let ks = node.plane(usize::from(cell)).keyspace();
        let slot = ks.idx_slot_ranks().slot(expect.id).unwrap_or(0);
        let word = node.control.index_board().cell_ready_generation(cell, slot);
        let state = ks.idx_registry().get_by_id(expect.id).map(|s| s.state);
        if word != 0 || state == Some(IndexState::Ready) {
            run.report.violations.push(
                Clause::here(),
                format!(
                    "log-behind-catalog: cell {cell}'s word {word}, state {state:?} before the sync"
                ),
            );
        }
    }
    let durable = meta(&run.disk)
        .and_then(|c| c.index.entries.iter().find(|s| s.id == expect.id).map(|s| s.state));
    if durable == Some(IndexState::Ready) {
        run.report
            .violations
            .push(Clause::here(), "log-behind-catalog: a durable Ready before the sync".into());
    }
    drop((c0, c1));
    let mut node = run.cut(node, "walk-end-before-sync")?;
    after_boot(run, &mut node, "walk-end-before-sync", expect, false);
    quiet(run, &mut node, "walk-end-before-sync");
    // The sync made the `Ready` durable: the next boot reads it.
    let node = run.cut(node, "after-sync")?;
    let mut node = node;
    after_boot(run, &mut node, "after-sync", expect, true);
    quiet(run, &mut node, "after-sync");
    run.report.rows.push("log-behind-catalog");
    Some(node)
}

/// At the boot: every cell agrees with `META` on the index, and its copy is
/// kept over its documents (`was_ready`) only where the `Ready` was durable.
fn after_boot(
    run: &mut Run<'_>,
    node: &mut Node,
    what: &'static str,
    expect: Expect,
    durable: bool,
) {
    let in_meta = meta(&run.disk)
        .and_then(|c| c.index.entries.iter().find(|s| s.id == expect.id).map(|s| s.state));
    if (in_meta == Some(IndexState::Ready)) != durable {
        run.report.violations.push_named(what, format!("META reads {in_meta:?} at the boot"));
    }
    for cell in 0..2usize {
        let kept = node.plane(cell).keyspace().idx_registry().was_ready(expect.id);
        if kept != Some(durable) {
            run.report.violations.push_named(what, format!("cell {cell} boots was_ready {kept:?}"));
        }
    }
}

/// A loss during a first walk on cell 0, cut while its restart is owed or
/// walking: the boot walks every index again, and the fleet agrees with the
/// model.
fn restart_cut(run: &mut Run<'_>, mut node: Node, ns: NsId) {
    let mut c0 = MiniClient::connect(&mut node, 0);
    let used = run.call(&mut node, &mut c0, &[b"INF.NS", b"USE", b"dd"]);
    run.expect_reply("restart: ns use", &used, b"+OK\r\n");
    // Cell 1 is the origin, so cell 0's apply is its fan's last and its walk
    // has not ended when the reply comes.
    let mut c1 = MiniClient::connect(&mut node, 1);
    let used = run.call(&mut node, &mut c1, &[b"INF.NS", b"USE", b"dd"]);
    run.expect_reply("restart: ns use on cell 1", &used, b"+OK\r\n");
    // Sent, not awaited: the reply follows the apply fan, by which a walk
    // of a few slices may have ended.
    c1.send(&mut node, &create_argv(b"rtag", b"dd", PATH));
    let expect = run.model.create(b"rtag", ns);
    let building = |node: &Node| {
        matches!(node.plane(0).keyspace().idx_phase(ns, expect.id), Some(AttachState::Building(_)))
    };
    if !run.until(&mut node, "restart VACUOUS: cell 0's walk never began", building) {
        let ks = node.plane(0).keyspace();
        let at =
            (ks.idx_phase(ns, expect.id), ks.idx_registry().get_by_id(expect.id).map(|s| s.state));
        return run
            .report
            .violations
            .push(Clause::here(), format!("restart: cell 0's {:?} reads {at:?}", expect.id));
    }
    // Delivered whole, the write runs in cell 0's next iteration, before its
    // MAINTAIN: the walk is still walking.
    let key = run.key_on(0);
    // The loss closes every index its bracket takes part in: `rtag`, whose
    // walk restarts, and each `Ready` index of `dd` on the same path, whose
    // replica is `Ready`, so cell 0's own program rebuilds it once the
    // create's program frees the ticket (ADR-0216 D5, D6).
    let ready = ready_in(&run.model, ns, expect.id);
    let attempts = node.plane(0).keyspace().idx_counters_total().rebuild_attempts;
    let delivery = node.nets[0].borrow_mut().deliver_whole();
    node.plane_mut(0).plant_index_bracket(BracketPlant::TokenLost);
    let set = run.call(&mut node, &mut c0, &[b"JSON.SET", &key, b"$.tag", b"\"x\""]);
    run.expect_reply("restart: the write that loses its token", &set, b"+OK\r\n");
    node.nets[0].borrow_mut().restore_delivery(delivery);
    let owed = |node: &Node| {
        let ks = node.plane(0).keyspace();
        ks.idx_rebuild_request(ns, expect.id) == Some(RebuildRequest::Restart)
            || ks.idx_counters_total().cell_restarts > 0
    };
    if !run.until(&mut node, "restart VACUOUS: the loss owed no restart", owed) {
        return;
    }
    let mut created = None;
    for _ in 0..STEPS_MAX {
        created = c1.recv(&mut node);
        if created.is_some() || !run.step(&mut node) {
            break;
        }
    }
    run.expect_reply("restart: create", &created.unwrap_or_default(), b"+OK\r\n");
    if !own_rebuilds_end(run, &mut node, (ns, &ready), attempts) {
        return;
    }
    drop((c0, c1));
    let Some(mut node) = run.cut(node, "restart-owed") else { return };
    quiet(run, &mut node, "restart-owed");
    run.report.rows.push("restart-owed");
    if run.red() {
        return;
    }
    stop_starts_none(run, &mut node);
}

/// The `Ready` indexes of `ns` besides `except`, in ascending id: a loss on
/// their path closes each, and its replica `Ready` asks its rebuild.
fn ready_in(model: &Model, ns: NsId, except: IndexId) -> Vec<(IndexId, Vec<u8>)> {
    let mut ready: Vec<(IndexId, Vec<u8>)> = model
        .live
        .iter()
        .filter(|(_, e)| e.ns == ns && e.id != except && e.want == Want::Ready)
        .map(|(name, e)| (e.id, name.clone()))
        .collect();
    ready.sort();
    ready
}

/// Cell 0's own programs for `ready` end before the cut, so the catalog the
/// boot reads holds each of their generations, after `rtag`'s, in ascending
/// id: the cut inside a program is `m45-ddl-cut`'s. `false` on a stall.
fn own_rebuilds_end(
    run: &mut Run<'_>,
    node: &mut Node,
    (ns, ready): (NsId, &[(IndexId, Vec<u8>)]),
    attempts: u64,
) -> bool {
    let count = ready.len() as u64;
    let ended = |node: &Node| {
        let ks = node.plane(0).keyspace();
        node.control.ddl_holder().is_none()
            && ks.idx_counters_total().rebuild_attempts == attempts + count
            && ready
                .iter()
                .all(|(id, _)| ks.idx_rebuild_request(ns, *id) == Some(RebuildRequest::None))
    };
    if !run.until(node, "restart: cell 0's own rebuilds never ended", ended) {
        return false;
    }
    for (_, name) in ready {
        run.model.rebuild(name);
    }
    true
}

/// A cell past `Serving` starts no program of its own (ADR-0233 OD-5 (a)):
/// cell 1's requests asked, its first program refused so its delay holds
/// the next, and the stop asked before the delay ends; past the delay, by
/// as much again, no program has started. Its control is `own-refused`,
/// where the same delay's end starts the next program. The node stops, so
/// the row is the run's last.
fn stop_starts_none(run: &mut Run<'_>, node: &mut Node) {
    let mut c1 = MiniClient::connect(node, 1);
    let used = run.call(node, &mut c1, &[b"INF.NS", b"USE", b"dd"]);
    run.expect_reply("stop-starts-none: ns use", &used, b"+OK\r\n");
    let counters = |node: &Node| node.plane(1).keyspace().idx_counters_total();
    let before = counters(node);
    fault::arm(inf_store::fault::IDX_VALIDATE_REFUSE, FaultSpec::Nth(1));
    node.plane_mut(1).plant_index_bracket(BracketPlant::TokenLost);
    let key = run.key_on(1);
    let reply = run.call(node, &mut c1, &[b"JSON.SET", &key, b"$.tag", b"\"stop\""]);
    run.expect_reply("stop-starts-none: write", &reply, b"+OK\r\n");
    let refused = |node: &Node| {
        counters(node).rebuild_request_refused > before.rebuild_request_refused
            && node.control.ddl_holder().is_none()
    };
    let engaged = run.until(node, "stop-starts-none VACUOUS: no program was refused", refused);
    fault::disarm(inf_store::fault::IDX_VALIDATE_REFUSE);
    if !engaged {
        return;
    }
    let (_, asked) = node.plane(1).keyspace().idx_rebuild_gauges();
    if asked == 0 {
        let none = "stop-starts-none VACUOUS: nothing asked at the stop";
        return run.report.violations.push(Clause::here(), none.into());
    }
    let attempts = counters(node).rebuild_attempts;
    node.plane_mut(1).request_stop();
    let retry = inf_server::limits::IDX_REBUILD_RETRY.0;
    let until = run.clock.now().0 + 2 * retry;
    while run.clock.now().0 < until {
        if !run.step(node) {
            return;
        }
    }
    if node.plane(1).stop_phase() == inf_server::StopPhase::Serving {
        let serving = "stop-starts-none VACUOUS: cell 1 still serves";
        return run.report.violations.push(Clause::here(), serving.into());
    }
    let started = counters(node).rebuild_attempts - attempts;
    if started != 0 {
        let what = format!("stop-starts-none: cell 1 started {started} programs after its stop");
        run.report.violations.push(Clause::here(), what);
    }
    run.report.rows.push("stop-starts-none");
}

/// Documents a cell of a wide life's corpus: enough that each cell owns some.
const WIDE_DOCS: u64 = 32;

/// A wide life (ADR-0216 D6; ADR-0233 D2): `INDEXES` indexes declared on one
/// path, then a loss on the last cell over all of them in one write. Its one
/// slot runs the programs one at a time, never two in flight, a start each,
/// none refused or overtaken, until every index is `Ready` again on every
/// cell at the generations the programs applied in. At one cell the programs
/// send no leg; at `N` cells each fan sends `N − 1`, one at a time.
fn wide<const INDEXES: usize>(run: &mut Run<'_>, mut node: Node) {
    let cell = run.scenario.cells - 1;
    let row = match run.scenario.cells {
        1 => "own-wide-one-cell",
        2 => "own-wide",
        _ => "own-wide-many-cells",
    };
    let mut client = MiniClient::connect(&mut node, usize::from(cell));
    let Some(ns) = corpus(run, &mut node, &mut client, b"wd", b"always") else { return };
    if let Some(catalog) = meta(&run.disk) {
        run.model.next_id = catalog.index.next_id;
        run.model.next_generation = catalog.index.next_generation;
    }
    let names: Vec<Vec<u8>> = (0..INDEXES).map(|n| format!("w{n}").into_bytes()).collect();
    for name in &names {
        let reply = run.call(&mut node, &mut client, &create_argv(name, b"wd", PATH));
        run.expect_reply(row, &reply, b"+OK\r\n");
        run.model.create(name, ns);
        if run.red() {
            return;
        }
    }
    quiet(run, &mut node, row);
    let ids: Vec<IndexId> =
        names.iter().filter_map(|n| run.model.live.get(n)).map(|e| e.id).collect();
    let Some(order) = wide_round(run, &mut node, &mut client, (ns, &ids), row) else { return };
    for id in order {
        if let Some(name) = name_of(&run.model, id) {
            run.model.rebuild(&name);
        }
    }
    quiet(run, &mut node, row);
    run.report.rows.push(row);
}

/// The wide life's loss on its last cell, then steps until every request
/// there has ended, never two in flight at a step, a program started for
/// each: the indexes in the order their programs applied, read off their
/// generations (one program a generation, each above the loss's).
fn wide_round(
    run: &mut Run<'_>,
    node: &mut Node,
    client: &mut MiniClient,
    (ns, ids): (NsId, &[IndexId]),
    row: &'static str,
) -> Option<Vec<IndexId>> {
    let cell = usize::from(run.scenario.cells - 1);
    let counters = |node: &Node| node.plane(cell).keyspace().idx_counters_total();
    let before = counters(node);
    node.plane_mut(cell).plant_index_bracket(BracketPlant::TokenLost);
    let key = run.key_on(run.scenario.cells - 1);
    let reply = run.call(node, client, &[b"JSON.SET", &key, b"$.tag", b"\"wide\""]);
    run.expect_reply(row, &reply, b"+OK\r\n");
    if counters(node).bracket_lost != before.bracket_lost + 1 {
        run.report
            .violations
            .push(Clause::named(row), format!("{row} VACUOUS: no bracket was lost"));
        return None;
    }
    for _ in 0..STEPS_MAX {
        let ks = node.plane(cell).keyspace();
        let requests: Vec<_> = ids.iter().map(|id| ks.idx_rebuild_request(ns, *id)).collect();
        drop(ks);
        let flying = requests.iter().filter(|r| **r == Some(RebuildRequest::InFlight)).count();
        if flying > 1 {
            run.report.violations.push_named(row, format!("{flying} programs in flight"));
            return None;
        }
        let attempts = counters(node).rebuild_attempts - before.rebuild_attempts;
        let none = requests.iter().all(|r| *r == Some(RebuildRequest::None));
        if none && node.control.ddl_holder().is_none() && attempts == ids.len() as u64 {
            let after = counters(node);
            let moved = [
                after.rebuild_request_refused - before.rebuild_request_refused,
                after.rebuild_request_overtaken - before.rebuild_request_overtaken,
            ];
            if moved != [0, 0] {
                let what = format!("refused and overtaken moved {moved:?}, not [0, 0]");
                run.report.violations.push_named(row, what);
            }
            return wide_order(run, node, ids, row);
        }
        if !run.step(node) {
            return None;
        }
    }
    run.report.violations.push_named(row, "stalled before its programs ended".to_owned());
    None
}

/// The indexes in the order their programs applied: by generation, each
/// past the model's last, or the row's violation.
fn wide_order(
    run: &mut Run<'_>,
    node: &Node,
    ids: &[IndexId],
    row: &'static str,
) -> Option<Vec<IndexId>> {
    let ks = node.plane(usize::from(run.scenario.cells - 1)).keyspace();
    let mut moved: Vec<(u64, IndexId)> = ids
        .iter()
        .filter_map(|id| ks.idx_registry().get_by_id(*id).map(|s| (s.generation, *id)))
        .filter(|(generation, _)| *generation >= run.model.next_generation)
        .collect();
    drop(ks);
    if moved.len() != ids.len() {
        let what = format!("{} of {} indexes moved a generation", moved.len(), ids.len());
        run.report.violations.push_named(row, what);
        return None;
    }
    moved.sort_unstable();
    Some(moved.into_iter().map(|(_, id)| id).collect())
}

#[must_use]
pub fn run_ddl_scenario(scenario: &DdlScenario) -> DdlReport {
    let observer = TraceObserver::default();
    let mut report = run_observed(scenario, observer.clone(), rows);
    report.state_hash = observer.seal().state_hash;
    // The wide lives: one cell, whose programs send no leg, and two, each
    // with every index a node holds; 64 cells, one index, whose program's
    // fans each send 63 legs, one at a time.
    let lives: [(u16, Life); 3] = [
        (1, wide::<{ inf_store::INDEXES_PER_NODE_MAX }>),
        (2, wide::<{ inf_store::INDEXES_PER_NODE_MAX }>),
        (64, wide::<1>),
    ];
    for (cells, life_of) in lives {
        let life = DdlScenario { cells, docs: WIDE_DOCS * u64::from(cells), ..*scenario };
        let part = run_observed(&life, TraceObserver::default(), life_of);
        report.violations.extend(part.violations);
        report.rows.extend(part.rows);
        report.quiet_checks += part.quiet_checks;
        report.trees_compared += part.trees_compared;
        report.boots += part.boots;
        report.scheduler_steps += part.scheduler_steps;
        report.trace_hash =
            inf_foundation::hash64(&part.trace_hash.to_le_bytes(), report.trace_hash);
    }
    report
}
