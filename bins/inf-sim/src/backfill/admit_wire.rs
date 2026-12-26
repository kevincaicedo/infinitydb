//! The admit's wire leg (ADR-0139 A1.4): each of the six refusals an index
//! bracket answers, reached from a client of cell 0 on the converged fleet,
//! over RESP2 and over RESP3, its reply byte for byte, with cell 0's db 0
//! unchanged by it. A flood is the client's own input; the two `Reserve`
//! classes are their fault points (`idx_reserve_refuse`, `idx_heap_full`);
//! `NoBracket` and the lost bracket whose window the last two meet are the
//! plane's planted defects ([`BracketPlant`]); the stopped window is the lost
//! bracket's request stuck, the node's generation counter at its last value
//! when cell 0's own program asks it for one (ADR-0216 D6); the walking
//! window is the rebuild's apply on cell 0 ([`ServerPlane::idx_rebuild`]),
//! which clears the stuck request, and its walk's
//! end reopens the index. Every row asserts its own engagement, and `INFO`'s
//! counters on cell 0 move by the leg's refusals.
//!
//! [`ServerPlane::idx_rebuild`]: inf_server::ServerPlane::idx_rebuild

use crate::driver::Clause;
use crate::index_truth::{Row, tree_rows, truth_rows};
use inf_foundation::fault::{self, FaultSpec};
use inf_foundation::time::Clock;
use inf_server::BracketPlant;
use inf_store::{IdxCounters, RebuildRequest};

use super::{
    BackfillReport, BackfillScenario, CellId, MiniClient, Node, Rc, SimDisk, SlotRouter,
    SplitMix64, TRIM_INDEX, VirtualClock, db0_against_truth,
};

/// `EntryFlood`, `ReserveIds` and the stopped window: `LimitReached(Index)`.
const LIMIT: &[u8] = b"-ERR index limit reached\r\n";
/// `ReserveMemory`: `ResourceRefused(Index)`.
const MEMORY: &[u8] = b"-OOM index reservation refused\r\n";
/// `NoBracket`: `LimitReached(IndexBracket)`.
const BRACKET: &[u8] = b"-ERR index bracket limit reached\r\n";
/// The walking window: `CapacityBusy(Index)`.
const BUSY: &[u8] = b"-TRYAGAIN index capacity in use\r\n";

/// The leg's clients, both of cell 0: one speaks RESP2, one RESP3.
const PROTOCOLS: [&str; 2] = ["RESP2", "RESP3"];

/// Steps a wait of the leg may take: a hang bound, never a verdict.
const STEPS_MAX: u64 = 400_000;

/// The leg's driver: its two clients and the node's effects.
struct Wire<'a> {
    cells: u16,
    router: SlotRouter,
    clients: [MiniClient; 2],
    rng: &'a mut SplitMix64,
    clock: &'a Rc<VirtualClock>,
    disk: &'a SimDisk,
    step_ns_max: u64,
}

/// Cell 0's db 0 as a refusal must leave it: its keys and its tree.
#[derive(PartialEq, Eq)]
struct Db0 {
    keys: usize,
    tree: Vec<Row>,
}

impl Wire<'_> {
    /// `argv` from client `proto`; the reply, or `None` with a violation.
    fn call(
        &mut self,
        node: &mut Node,
        report: &mut BackfillReport,
        proto: usize,
        argv: &[&[u8]],
    ) -> Option<Vec<u8>> {
        let client = &mut self.clients[proto];
        match client.call(node, self.rng, self.clock, self.disk, self.step_ns_max, argv) {
            Ok(Some(reply)) => Some(reply),
            other => {
                let command = String::from_utf8_lossy(argv[0]);
                let which = PROTOCOLS[proto];
                report.violations.push(
                    Clause::here(),
                    format!("admit wire leg: {command} over {which} got no reply: {other:?}"),
                );
                None
            }
        }
    }

    /// A key cell 0 owns, named for its row and protocol.
    fn key(&self, row: &str, proto: usize) -> Vec<u8> {
        owned_key(&self.router, row, proto)
    }

    /// One row over each protocol: `arm` before each write, `document` the
    /// write's value, `want` its reply. The write is refused, so cell 0's db
    /// 0 is as before it; `engaged` reads, after each write and with cell
    /// 0's index counters from before it, whether the row's cause was the
    /// one that answered.
    fn refused(
        &mut self,
        node: &mut Node,
        report: &mut BackfillReport,
        (row, want): (&'static str, &[u8]),
        document: &[u8],
        mut arm: impl FnMut(&mut Node),
        mut engaged: impl FnMut(&Node, &IdxCounters) -> Option<String>,
    ) {
        for (proto, which) in PROTOCOLS.into_iter().enumerate() {
            let key = self.key(row, proto);
            let before = db0(node);
            let counted = counters(node);
            arm(node);
            let Some(reply) = self.call(node, report, proto, &[b"JSON.SET", &key, b"$", document])
            else {
                return;
            };
            judge(report, row, proto, &reply, want);
            if let Some(clause) = engaged(node, &counted) {
                report.violations.push(
                    Clause::named(row),
                    format!("admit wire leg VACUOUS {row}: {which}: {clause}"),
                );
            }
            if db0(node) != before {
                report.violations.push(
                    Clause::named(row),
                    format!(
                        "admit wire leg {row}: {which}: the refused write changed cell 0's db 0"
                    ),
                );
            }
        }
    }
}

/// A key cell 0 owns, named for its row and protocol.
fn owned_key(router: &SlotRouter, row: &str, proto: usize) -> Vec<u8> {
    (0u32..)
        .map(|n| format!("admit:{row}:{}:{n}", PROTOCOLS[proto]).into_bytes())
        .find(|key| router.is_local(key, CellId(0)))
        .expect("cell 0 owns some key")
}

/// The reply against the row's exact bytes.
fn judge(report: &mut BackfillReport, row: &'static str, proto: usize, reply: &[u8], want: &[u8]) {
    if reply != want {
        let (got, want) = (String::from_utf8_lossy(reply), String::from_utf8_lossy(want));
        let which = PROTOCOLS[proto];
        report.violations.push(
            Clause::named(row),
            format!("admit wire leg {row}: {which} answered {got:?}, not {want:?}"),
        );
    }
}

/// Cell 0's db 0: its key count and its index tree.
fn db0(node: &Node) -> Db0 {
    let ks = node.plane(0).keyspace();
    let keys = ks.db(0).map_or(0, |store| store.len());
    let tree = tree_rows(&ks, inf_store::NsId(0), TRIM_INDEX, inf_store::IndexKeyType::Utf8);
    Db0 { keys, tree }
}

/// `point` fired once since it was armed, or the clause that says otherwise;
/// disarms it.
fn fired_once(point: &'static str) -> Option<String> {
    let fired = fault::fired(point);
    fault::disarm(point);
    (fired != 1).then(|| format!("{point} fired {fired} times, not once"))
}

/// The plant was taken by the row's write, or the clause that says not.
fn plant_taken(node: &Node) -> Option<String> {
    node.plane(0).index_bracket_planted().then(|| "no write took the plant".to_owned())
}

/// Cell 0's index counters, over every store.
fn counters(node: &Node) -> IdxCounters {
    node.plane(0).keyspace().idx_counters_total()
}

/// How far a write moved cell 0's admits, `Reserve` refusals and window
/// refusals, from `before`.
fn moved(node: &Node, before: &IdxCounters) -> [u64; 3] {
    let after = counters(node);
    [
        after.admit_calls.wrapping_sub(before.admit_calls),
        after.reserve_refused.wrapping_sub(before.reserve_refused),
        after.window_refused.wrapping_sub(before.window_refused),
    ]
}

/// A flood's refusal, or the clause that says otherwise. Three causes answer
/// `LimitReached(Index)`: a write whose admit ran (so no window refused its
/// begin) and that counted no `Reserve` refusal was refused by the flood.
fn flood_engaged(node: &Node, before: &IdxCounters) -> Option<String> {
    let [admits, reserve, window] = moved(node, before);
    (admits != 1 || reserve != 0 || window != 0).then(|| {
        format!(
            "admits {admits}, Reserve refusals {reserve}, window refusals {window}: not 1, 0, 0"
        )
    })
}

/// The stopped window's refusal, or the clause that says otherwise: its
/// begin is refused, so the write counts one window refusal and no admit.
fn stopped_engaged(node: &Node, before: &IdxCounters) -> Option<String> {
    let [admits, reserve, window] = moved(node, before);
    (admits != 0 || reserve != 0 || window != 1).then(|| {
        format!(
            "admits {admits}, Reserve refusals {reserve}, window refusals {window}: not 0, 0, 1"
        )
    })
}

/// The `INFO` counters the leg's refusals move, read on cell 0, in order:
/// `Reserve` refusals, window refusals, lost brackets, and the gauge of
/// indexes a lost bracket closed.
const COUNTERS: [&str; 4] = [
    "idx_reserve_refused",
    "idx_window_refused",
    "idx_bracket_lost",
    "idx_lost_bracket_rebuilding",
];

/// `INFO stats` from the RESP2 client: [`COUNTERS`], each `None` if absent.
/// Its `idx_attach_defects`, cell 0's count of calls on an index state their
/// edge does not leave, reads 0: a release build counts what a debug build
/// asserts, and this is where a client sees it.
fn info(wire: &mut Wire<'_>, node: &mut Node, report: &mut BackfillReport) -> [Option<u64>; 4] {
    let reply = wire.call(node, report, 0, &[b"INFO", b"stats"]).unwrap_or_default();
    let text = String::from_utf8_lossy(&reply);
    let read = |name: &str| -> Option<u64> {
        text.lines().find_map(|line| line.strip_prefix(name)?.strip_prefix(':')?.parse().ok())
    };
    let defects = read("idx_attach_defects");
    if defects != Some(0) {
        let defects = defects.map_or_else(|| "nothing".to_owned(), |count| count.to_string());
        let line = format!("admit wire leg: cell 0's INFO idx_attach_defects:{defects}");
        report.violations.push(Clause::here(), line);
    }
    COUNTERS.map(read)
}

/// The leg, after the trim leg on the final life (it leaves cell 0's index
/// at a generation the catalog does not know, so it runs last).
pub(super) fn admit_wire_leg(
    scenario: &BackfillScenario,
    node: &mut Node,
    rng: &mut SplitMix64,
    clock: &Rc<VirtualClock>,
    disk: &SimDisk,
    report: &mut BackfillReport,
) {
    let clients = [0, 0].map(|cell| MiniClient::connect(node, cell));
    let router = SlotRouter::new_contiguous(scenario.cells);
    let step_ns_max = scenario.step_ns_max;
    let cells = scenario.cells;
    let mut wire = Wire { cells, router, clients, rng, clock, disk, step_ns_max };
    let Some(hello) = wire.call(node, report, 1, &[b"HELLO", b"3"]) else { return };
    if hello.first() != Some(&b'%') {
        let hello = String::from_utf8_lossy(&hello);
        report
            .violations
            .push(Clause::here(), format!("admit wire leg: HELLO 3 answered {hello:?}"));
        return;
    }
    let before = info(&mut wire, node, report);
    reserve_rows(&mut wire, node, report);
    bracket_rows(&mut wire, node, report);
    if !walking_rows(&mut wire, node, report) {
        return;
    }
    let after = info(&mut wire, node, report);
    for (at, moved) in [4, 4, 1, 0].into_iter().enumerate() {
        let delta = after[at].zip(before[at]).map(|(after, before)| after.wrapping_sub(before));
        if delta != Some(moved) {
            let name = COUNTERS[at];
            report.violations.push(
                Clause::here(),
                format!("admit wire leg: INFO {name} on cell 0 moved {delta:?}, not by {moved}"),
            );
        }
    }
}

/// Strings of the heap ceiling's row: tier 1's internals for 64 inserts are
/// 64 × 16, past the one chunk of 64 a converged small tree owns free.
const WIDE: usize = 64;

/// A flood from the client, and the two `Reserve` classes by their points.
fn reserve_rows(wire: &mut Wire<'_>, node: &mut Node, report: &mut BackfillReport) {
    // One more match than an index may take from one document.
    let entries = inf_store::BRACKET_ENTRY_CAP + 1;
    let strings: Vec<String> = (0..entries).map(|n| format!("\"{n}\"")).collect();
    let flood = format!("{{\"t\":[{}]}}", strings.join(","));
    let row = ("entry-flood", LIMIT);
    wire.refused(node, report, row, flood.as_bytes(), |_| {}, flood_engaged);
    // The heap's ceiling stands in at a take, never at the skip (ADR-0227
    // D5): its row writes `WIDE` strings, whose need passes what the
    // converged tree owns, so the admit takes and the point fires.
    let strings: Vec<String> = (0..WIDE).map(|n| format!("\"reserve-{n}\"")).collect();
    let wide = format!("{{\"t\":[{}]}}", strings.join(","));
    for (row, want, point, document) in [
        (
            "reserve-memory",
            MEMORY,
            inf_store::fault::IDX_RESERVE_REFUSE,
            &br#"{"t":["reserve"]}"#[..],
        ),
        ("reserve-ids", LIMIT, inf_store::fault::IDX_HEAP_FULL, wide.as_bytes()),
    ] {
        let arm = |_: &mut Node| fault::arm(point, FaultSpec::Nth(1));
        wire.refused(node, report, (row, want), document, arm, |_, _| fired_once(point));
    }
}

/// `NoBracket` by a write the plane runs unbracketed; then a bracket whose
/// token the plane loses on the `Ready` index, and the stopped window: the
/// node's generation counter at its last value, cell 0's own program for the
/// rebuild the loss asks ends spent, and its request stuck (ADR-0216 D6).
fn bracket_rows(wire: &mut Wire<'_>, node: &mut Node, report: &mut BackfillReport) {
    let document = br#"{"t":["bracket"]}"#;
    let unbracketed =
        |node: &mut Node| node.plane_mut(0).plant_index_bracket(BracketPlant::Unbracketed);
    let taken = |node: &Node, _: &IdxCounters| plant_taken(node);
    wire.refused(node, report, ("no-bracket", BRACKET), document, unbracketed, taken);
    let spent = inf_store::limits::INDEX_GENERATIONS_EXHAUSTED;
    let counter = node.control.set_index_generation_counter(spent);
    lost_and_stuck(wire, node, report);
    node.control.set_index_generation_counter(counter);
}

/// The lost bracket, then the stopped window once cell 0's request is stuck.
fn lost_and_stuck(wire: &mut Wire<'_>, node: &mut Node, report: &mut BackfillReport) {
    let lost_before = node.plane(0).keyspace().idx_counters_total().bracket_lost;
    node.plane_mut(0).plant_index_bracket(BracketPlant::TokenLost);
    let key = wire.key("lost", 0);
    let Some(reply) = wire.call(node, report, 0, &[b"JSON.SET", &key, b"$", br#"{"t":["lost"]}"#])
    else {
        return;
    };
    judge(report, "lost-bracket", 0, &reply, b"+OK\r\n");
    let lost = node.plane(0).keyspace().idx_counters_total().bracket_lost - lost_before;
    if let Some(clause) = plant_taken(node) {
        report
            .violations
            .push(Clause::here(), format!("admit wire leg VACUOUS lost-bracket: {clause}"));
    }
    if lost != 1 {
        report.violations.push(
            Clause::here(),
            format!("admit wire leg VACUOUS lost-bracket: {lost} lost, not 1"),
        );
    }
    let request =
        |node: &Node| node.plane(0).keyspace().idx_rebuild_request(inf_store::NsId(0), TRIM_INDEX);
    let attempts = node.plane(0).keyspace().idx_counters_total().rebuild_attempts;
    for _ in 0..STEPS_MAX {
        if request(node) == Some(RebuildRequest::Stuck) || step(wire, node, report).is_none() {
            break;
        }
    }
    let started = node.plane(0).keyspace().idx_counters_total().rebuild_attempts - attempts;
    if request(node) != Some(RebuildRequest::Stuck) || started > 1 {
        let what = format!("{:?} after {started} programs", request(node));
        let line = format!("admit wire leg VACUOUS: the stopped window's request reads {what}");
        return report.violations.push(Clause::here(), line);
    }
    let document = br#"{"t":["stopped"]}"#;
    wire.refused(node, report, ("stopped-window", LIMIT), document, |_| {}, stopped_engaged);
}

/// The rebuild's apply on cell 0 with both clients' writes queued, so both
/// meet the window while its walk runs; then the walk's end reopens the
/// index, a write is admitted, and every cell's tree equals its truth.
/// `false` when a wait stalled.
fn walking_rows(wire: &mut Wire<'_>, node: &mut Node, report: &mut BackfillReport) -> bool {
    let before = db0(node).keys;
    // Both commands reach cell 0 whole at its next reap, so it runs them in
    // that iteration, before its MAINTAIN walks.
    if let Err(refused) = node.plane_mut(0).idx_rebuild(TRIM_INDEX) {
        report
            .violations
            .push(Clause::here(), format!("admit wire leg: cell 0's rebuild refused: {refused:?}"));
        return false;
    }
    let delivery = node.nets[0].borrow_mut().deliver_whole();
    let document = br#"{"t":["walking"]}"#;
    for (proto, client) in wire.clients.iter_mut().enumerate() {
        let key = owned_key(&wire.router, "walking-window", proto);
        client.send(node, &[b"JSON.SET", &key, b"$", document]);
    }
    let mut replies: [Option<Vec<u8>>; 2] = [None, None];
    for _ in 0..STEPS_MAX {
        if replies.iter().all(Option::is_some) {
            break;
        }
        if step(wire, node, report).is_none() {
            return false;
        }
        for (proto, reply) in replies.iter_mut().enumerate() {
            if reply.is_none() {
                *reply = wire.clients[proto].recv(node);
            }
        }
    }
    node.nets[0].borrow_mut().restore_delivery(delivery);
    for (proto, reply) in replies.iter().enumerate() {
        let Some(reply) = reply else {
            report
                .violations
                .push(Clause::here(), "admit wire leg walking-window: a write stalled".into());
            return false;
        };
        judge(report, "walking-window", proto, reply, BUSY);
    }
    if db0(node).keys != before {
        report
            .violations
            .push(Clause::here(), "admit wire leg walking-window: a refused write wrote".into());
    }
    reopened(wire, node, report)
}

/// Steps until cell 0's walk ends and its window closes, then a write that
/// meets the index is admitted and every cell's tree equals its truth.
fn reopened(wire: &mut Wire<'_>, node: &mut Node, report: &mut BackfillReport) -> bool {
    let open = |node: &Node| node.plane(0).keyspace().idx_counters_total().lost_rebuilding > 0;
    for _ in 0..STEPS_MAX {
        if !open(node) {
            break;
        }
        if step(wire, node, report).is_none() {
            return false;
        }
    }
    if open(node) {
        report
            .violations
            .push(Clause::here(), "admit wire leg: cell 0's walk never closed its window".into());
        return false;
    }
    let key = wire.key("reopened", 0);
    let Some(reply) = wire.call(node, report, 0, &[b"JSON.SET", &key, b"$", br#"{"t":["open"]}"#])
    else {
        return false;
    };
    judge(report, "reopened", 0, &reply, b"+OK\r\n");
    let (cells, now) = (wire.cells, wire.clock.now());
    db0_against_truth(node, cells, now, "admit wire leg", report);
    true
}

/// One scheduler step; `None` with a violation when it failed.
fn step(wire: &mut Wire<'_>, node: &mut Node, report: &mut BackfillReport) -> Option<()> {
    if let Err(err) = node.step(wire.rng, wire.clock, wire.disk, wire.step_ns_max) {
        report.violations.push(Clause::here(), format!("admit wire leg: a step failed: {err}"));
        return None;
    }
    report.scheduler_steps += 1;
    Some(())
}

/// A first walk's loss at the wire (ADR-0216 D5; ADR-0227 D13 step 3, D14's
/// restated rows): cell 0's walk of `$.price` is rebuilt there and,
/// half done, a bracket on it is lost. The lost write answers `+OK`; a write
/// that meets the index in the same iteration answers the walking window, the
/// document unchanged. The cell's next tick restarts the walk at its
/// generation, once, and a walk begun after the loss ends, reopens the index,
/// admits the write, and leaves its truth.
pub(super) fn first_backfill_leg(
    scenario: &BackfillScenario,
    node: &mut Node,
    (rng, clock, disk): (&mut SplitMix64, &Rc<VirtualClock>, &SimDisk),
    ns: inf_store::NsId,
    report: &mut BackfillReport,
) {
    let clients = [0, 0].map(|cell| MiniClient::connect(node, cell));
    let router = SlotRouter::new_contiguous(scenario.cells);
    let step_ns_max = scenario.step_ns_max;
    let cells = scenario.cells;
    let mut wire = Wire { cells, router, clients, rng, clock, disk, step_ns_max };
    let used = wire.call(node, report, 0, &[b"INF.NS", b"USE", b"bf"]);
    if used.as_deref() != Some(b"+OK\r\n".as_slice()) {
        report
            .violations
            .push(Clause::here(), format!("first-backfill: INF.NS USE bf answered {used:?}"));
        return;
    }
    let key = (0..scenario.docs).map(super::key_of).find(|k| wire.router.is_local(k, CellId(0)));
    let Some(key) = key else {
        return report.violations.push(Clause::here(), "first-backfill: no key".into());
    };
    let before = counters(node);
    if let Err(refused) = node.plane_mut(0).idx_rebuild(FIRST_BACKFILL) {
        return report
            .violations
            .push(Clause::here(), format!("first-backfill: rebuild refused: {refused:?}"));
    }
    let walking = |node: &Node| {
        let phase = node.plane(0).keyspace().idx_phase(ns, FIRST_BACKFILL);
        matches!(phase, Some(inf_store::AttachState::Building(_)))
    };
    for _ in 0..STEPS_MAX {
        if walking(node) || step(&mut wire, node, report).is_none() {
            break;
        }
    }
    if !walking(node) {
        return report
            .violations
            .push(Clause::here(), "first-backfill VACUOUS: cell 0's walk never began".into());
    }
    if lost_and_refused(&mut wire, node, &key, report) {
        restarted_and_admitted(&mut wire, node, (ns, &key), &before, report);
    }
}

/// The index the first-backfill leg rebuilds on cell 0: `$.price`, `bf`'s.
const FIRST_BACKFILL: inf_store::IndexId = inf_store::IndexId(1);

/// The lost write and the probe, pipelined on one connection and delivered
/// whole, so cell 0 runs both in one iteration before its MAINTAIN: `+OK`,
/// then the walking window, the document as the lost write left it. The
/// replies wait for the namespace's sync, by which the restart may have
/// walked: that the interrupted walk reports nothing is the store's row
/// (`index_prospect`). `false` on a stall.
fn lost_and_refused(
    wire: &mut Wire<'_>,
    node: &mut Node,
    key: &[u8],
    report: &mut BackfillReport,
) -> bool {
    let lost_before = counters(node).bracket_lost;
    let delivery = node.nets[0].borrow_mut().deliver_whole();
    node.plane_mut(0).plant_index_bracket(BracketPlant::TokenLost);
    wire.clients[0].send(node, &[b"JSON.SET", key, b"$.price", b"7"]);
    wire.clients[0].send(node, &[b"JSON.SET", key, b"$.price", b"8"]);
    let mut replies = Vec::new();
    for _ in 0..STEPS_MAX {
        while let Some(reply) = wire.clients[0].recv(node) {
            replies.push(reply);
        }
        if replies.len() == 2 || step(wire, node, report).is_none() {
            break;
        }
    }
    node.nets[0].borrow_mut().restore_delivery(delivery);
    let [lost, probe] = replies.as_slice() else {
        report.violations.push(Clause::here(), "first-backfill: a write stalled".into());
        return false;
    };
    judge(report, "first-backfill-lost", 0, lost, b"+OK\r\n");
    judge(report, "first-backfill-window", 0, probe, BUSY);
    if counters(node).bracket_lost != lost_before + 1 {
        report
            .violations
            .push(Clause::here(), "first-backfill VACUOUS: the write lost no bracket".into());
    }
    let price = wire.call(node, report, 0, &[b"JSON.GET", key, b"$.price"]);
    if price.as_deref() != Some(b"$3\r\n[7]\r\n".as_slice()) {
        report
            .violations
            .push(Clause::here(), format!("first-backfill: the refused write wrote: {price:?}"));
    }
    true
}

/// Steps until cell 0's window closes; then one restart was counted, the
/// cell reads `Ready`, a write that meets the index is admitted, and the tree
/// equals the derivation off the cell's own documents.
fn restarted_and_admitted(
    wire: &mut Wire<'_>,
    node: &mut Node,
    (ns, key): (inf_store::NsId, &[u8]),
    before: &IdxCounters,
    report: &mut BackfillReport,
) {
    let open = |node: &Node| node.plane(0).keyspace().idx_counters_total().lost_rebuilding > 0;
    for _ in 0..STEPS_MAX {
        if !open(node) || step(wire, node, report).is_none() {
            break;
        }
    }
    if open(node) {
        let never = "first-backfill-reopen: the restart never reopened the index";
        return report.violations.push(Clause::here(), never.into());
    }
    let restarts = counters(node).cell_restarts.wrapping_sub(before.cell_restarts);
    if restarts != 1 {
        report
            .violations
            .push(Clause::here(), format!("first-backfill VACUOUS: {restarts} restarts, not 1"));
    }
    let state = node.plane(0).keyspace().idx_registry().cell_state(FIRST_BACKFILL);
    if state != Some(inf_store::IndexState::Ready) {
        report
            .violations
            .push(Clause::here(), format!("first-backfill: the restarted walk left {state:?}"));
    }
    let Some(reply) = wire.call(node, report, 0, &[b"JSON.SET", key, b"$.price", b"8"]) else {
        return;
    };
    judge(report, "first-backfill-reopened", 0, &reply, b"+OK\r\n");
    let ks = node.plane(0).keyspace();
    let f64 = inf_store::IndexKeyType::F64;
    let truth = truth_rows(&ks, ns, "$.price", f64, wire.clock.now());
    if tree_rows(&ks, ns, FIRST_BACKFILL, f64) != truth {
        report.violations.push(
            Clause::here(),
            "first-backfill: the restarted walk's tree is not its truth".into(),
        );
    }
}
