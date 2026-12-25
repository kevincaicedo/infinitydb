//! `m45-scan-pace`: a parked `.SCAN` leg waits on its cell's clock alone (ADR-0241 D6), holding
//! no gate unit while it waits.
//!
//! One node of [`CELLS`] cells, `maxclients` [`PER_CELL`] a cell. The owner, cell 1, holds the
//! `docs` namespace's documents and [`PER_CELL`] connections, every slot of its `conn` class,
//! each a task with its units: the `conn` class's 32 a slot and the `ns-apply` pump's. The
//! scenario holds every unit the owner's gate has not issued (the `idx-rebuild` class's, as no
//! rebuild runs) from before the second pages to the window's end, so every gate unit of the
//! owner is held while its legs park and walk. The origins, cells 0 and 2, each run the seed's
//! count of `.SCAN` statements, 4 to 7, so a slot of each stays free and its units with it; each
//! statement's first page is cell 0's empty table, its cursor cell 1's start. Every statement
//! then sends its second page at once, within the seed's jitter, inside one token: one leg
//! walks, the rest park.
//!
//! The window: the origins are held, so the fabric toward them is stalled, and the owner alone
//! runs while the simulator steps the clock, by the seed's step, past a token for every parked
//! leg and two more, each token an interval and one step, since the tokens sit on the timer
//! set's grid and a fire lands at the first read at or after its token. The oracle,
//! `pace.unit`: at the window's end no byte is parked on the owner and each parked leg walked
//! once in it, though every gate unit of the owner stayed held and no origin read a reply. Then
//! the units go back, the origins run, and each statement drains: `scan.contents`, its pages
//! hold each document once; an error reply is red.
//!
//! The plant `inf_canary_scan_pace_unit_before_park` takes a gate unit as a leg arrives, held
//! while it parks: with every unit held, the first finds none and never starts, so its bytes
//! stay parked past every token, red on `pace.unit`.
//!
//! Engagement, read once a run is green: legs parked while every gate unit of the owner was
//! held, the gate read at none free from the window's start to its end, and legs that walked in
//! the window; zero is `VACUOUS` (ADR-0117).

use std::collections::BTreeSet;
use std::os::fd::RawFd;
use std::rc::Rc;

use inf_alloc::BufferPool;
use inf_fabric::{Mesh, MeshConfig};
use inf_foundation::rng::{Entropy, SplitMix64};
use inf_foundation::time::{Clock, Nanos, VirtualClock};
use inf_foundation::{CellId, KeyHasher, hash64};
use inf_runtime::{CellLoop, LoopConfig};
use inf_server::{BootCapacity, ConfigStore, NodeInfo, NoopObserver, ServerPlane, StdSegmentFs};
use inf_store::{KeyspaceSeed, NsId, NsMode, NsSpec, SlotRouter, StoreConfig};

use crate::driver::{Clause, Violations};
use crate::net::{CellNet, Plant, SimDriver, listener_fd};
use crate::resp::reply_len;

const CELLS: u16 = 3;
/// The owner of every document: a statement's second page is its leg.
const OWNER: usize = 1;
const ORIGINS: [usize; 2] = [0, 2];
/// Connection slots a cell, every one of the owner's held.
const PER_CELL: usize = 8;
const STEP_NS: u64 = 10_000;
/// Steps the second pages' legs take to reach the owner, well inside one token (200 steps).
const ARRIVAL_STEPS: u64 = 64;
/// A phase's hang bound, in steps: past it the run is red.
const PHASE_STEPS_MAX: u64 = 200_000;
const STATEMENT: &[u8] = b"SELECT * FROM docs.SCAN";

type Plane = ServerPlane<NoopObserver, StdSegmentFs>;

/// What the run reached: the engagement clauses and its shape.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct Reached {
    /// The documents, and the statements across both origins.
    pub docs: usize,
    pub statements: usize,
    /// Legs parked on the owner while every gate unit of it was held.
    pub parked_held: u64,
    /// Whether the owner's gate read no unit free at the window's start and end.
    pub units_held: bool,
    /// Legs the owner walked in the window, the origins held.
    pub walked_window: u64,
    /// The window's virtual length, in milliseconds.
    pub window_ms: u64,
    /// Pages read after the window.
    pub pages: u64,
}

#[derive(Debug)]
pub struct ScanPaceReport {
    pub violations: Violations,
    pub reached: Reached,
    pub scheduler_steps: u64,
    pub trace_hash: u64,
    pub state_hash: u64,
}

impl ScanPaceReport {
    #[must_use]
    pub fn ok(&self) -> bool {
        self.violations.is_empty()
    }
}

struct Cell {
    reactor: CellLoop<SimDriver, Rc<VirtualClock>>,
    plane: Plane,
    net: Rc<std::cell::RefCell<CellNet>>,
    node: Rc<NodeInfo>,
}

/// One client: its cell, its fd, its whole frames not yet read by the schedule.
struct Client {
    cell: usize,
    fd: RawFd,
    rx: Vec<u8>,
    frames: Vec<Vec<u8>>,
    owed: usize,
}

struct Run {
    cells: Vec<Cell>,
    clock: Rc<VirtualClock>,
    rng: SplitMix64,
    step: u64,
    step_ns: u64,
    trace: u64,
    clients: Vec<Client>,
    violations: Violations,
    reached: Reached,
}

fn boot(seed: u64) -> Run {
    let clock = Rc::new(VirtualClock::default());
    clock.advance(Nanos(1));
    let fabrics = Mesh::new(CELLS, MeshConfig::default()).into_iter().enumerate();
    let built = fabrics.map(|(index, fabric)| {
        let cell = u16::try_from(index).expect("a u16 cell");
        let net = CellNet::new(cell, seed, Plant::None);
        net.borrow_mut().deliver_whole();
        let cells = inf_foundation::CellCount::new(CELLS).expect("cells");
        let capacity =
            BootCapacity::new(PER_CELL as u32 * u32::from(CELLS), cells).expect("a capacity");
        let config = ConfigStore::default().with_boot_capacity(capacity);
        let (node, admission) =
            NodeInfo::try_new(config, KeyHasher::default()).expect("fixture cache allocation");
        let node = Rc::new(node);
        node.rng_state.set(seed ^ (0x5CA0_0000 + u64::from(cell)));
        let (mut plane, serve_mark, timers, executor) = Plane::new(
            CellId(cell),
            CELLS,
            listener_fd(cell),
            KeyspaceSeed::Uncataloged { cfg: StoreConfig::default(), specs: vec![docs()] },
            fabric,
            Rc::clone(&node),
            admission,
            NoopObserver,
            false,
        )
        .unwrap_or_else(|refused| panic!("cell {cell}'s assembly refused: {refused}"));
        crate::dispatch_path::arm(&mut plane, seed, clock.now(), cell);
        let reactor = CellLoop::new(
            SimDriver::new(Rc::clone(&net)),
            Rc::clone(&clock),
            BufferPool::new(64, 16 << 10),
            LoopConfig { spin_iters: 4, ..LoopConfig::default() },
            serve_mark,
            timers,
            executor,
        );
        Cell { reactor, plane, net, node }
    });
    Run {
        cells: built.collect(),
        clock,
        rng: SplitMix64::new(seed ^ 0x5CA0_0000),
        step: 0,
        step_ns: STEP_NS,
        trace: 0,
        clients: Vec::new(),
        violations: Violations::new(),
        reached: Reached::default(),
    }
}

/// The `docs` namespace, in memory, on every cell from its boot.
fn docs() -> NsSpec {
    let name = b"docs".to_vec();
    let (fsync, policy, maxmemory, tier) = (None, None, None, None);
    NsSpec {
        id: NsId(21),
        name,
        mode: NsMode::Memory,
        fsync,
        policy,
        maxmemory,
        tier,
        path_entries_max: None,
    }
}

fn wire(argv: &[&[u8]]) -> Vec<u8> {
    let mut out = format!("*{}\r\n", argv.len()).into_bytes();
    for arg in argv {
        out.extend_from_slice(format!("${}\r\n", arg.len()).as_bytes());
        out.extend_from_slice(arg);
        out.extend_from_slice(b"\r\n");
    }
    out
}

/// `n` keys the owner holds.
fn owned_keys(n: usize) -> Vec<Vec<u8>> {
    let router = SlotRouter::new_contiguous(CELLS);
    let owner = CellId(OWNER as u16);
    let names = (0u32..).map(|i| format!("doc:{i}").into_bytes());
    names.filter(|name| router.cell_of(SlotRouter::slot_of(name)) == owner).take(n).collect()
}

impl Run {
    /// One scheduler step: each cell `runs` lets take one iteration, the clock steps, and the
    /// clients read their whole frames, an error red.
    fn step(&mut self, runs: &dyn Fn(usize) -> bool) {
        self.step += 1;
        for (index, cell) in self.cells.iter_mut().enumerate() {
            if runs(index) {
                cell.reactor.run_iteration(&mut cell.plane).expect("sim iteration");
            }
        }
        self.clock.advance(Nanos(self.step_ns));
        for client in &mut self.clients {
            let bytes = self.cells[client.cell].net.borrow_mut().client_recv(client.fd);
            client.rx.extend_from_slice(&bytes);
            while let Some(length) = reply_len(&client.rx) {
                let frame: Vec<u8> = client.rx.drain(..length).collect();
                let folded = [self.step, client.fd as u64, hash64(&frame, 0x5CA0)];
                let folded: Vec<u8> = folded.iter().flat_map(|word| word.to_le_bytes()).collect();
                self.trace = hash64(&folded, self.trace);
                if frame.first() == Some(&b'-') {
                    let text = String::from_utf8_lossy(&frame[..frame.len().min(96)]).into_owned();
                    let (cell, step) = (client.cell, self.step);
                    self.violations.push(
                        Clause::here(),
                        format!("reply.error: a client of cell {cell} at step {step}: {text:?}"),
                    );
                }
                client.frames.push(frame);
            }
        }
    }

    fn connect(&mut self, cell: usize) -> usize {
        let fd = self.cells[cell].net.borrow_mut().connect();
        self.clients.push(Client { cell, fd, rx: Vec::new(), frames: Vec::new(), owed: 0 });
        self.clients.len() - 1
    }

    fn send(&mut self, client: usize, command: &[u8]) {
        let Client { cell, fd, owed, .. } = &mut self.clients[client];
        *owed += 1;
        self.cells[*cell].net.borrow_mut().client_send(*fd, command);
    }

    fn owed(&self) -> usize {
        self.clients.iter().map(|c| c.owed.saturating_sub(c.frames.len())).sum()
    }

    /// Every cell runs until nothing is owed, within the hang bound.
    fn settle(&mut self, what: &str) -> bool {
        let start = self.step;
        while self.owed() > 0 {
            if self.step - start >= PHASE_STEPS_MAX {
                let owed = self.owed();
                self.violations.push(
                    Clause::here(),
                    format!("hang.{what}: {owed} replies owed past the bound"),
                );
                return false;
            }
            self.step(&|_| true);
        }
        true
    }

    /// `client`'s last frame.
    fn last(&self, client: usize) -> &[u8] {
        self.clients[client].frames.last().map_or(&[], Vec::as_slice)
    }

    /// The owner's parked bytes, its legs parked by the pace and its legs walked.
    fn owner_gauges(&self) -> [u64; 3] {
        let scan = self.cells[OWNER].node.scan.get();
        [scan.parked_bytes, scan.paced_waits, scan.legs]
    }
}

/// A page read: its cursor, `None` the null, and its keys in order.
type PageRead = (Option<Vec<u8>>, Vec<Vec<u8>>);

/// A page's cursor and its keys: `*2`, the cursor's bulk or the null, the body's pairs.
fn read_page(frame: &[u8]) -> Option<PageRead> {
    let mut at = frame.strip_prefix(b"*2\r\n")?;
    let cursor = match bulk(&mut at)? {
        Bulk::Null => None,
        Bulk::Bytes(token) => Some(token),
    };
    let line = at.iter().position(|&b| b == b'\n')?;
    let items: usize = std::str::from_utf8(at.get(1..line - 1)?).ok()?.parse().ok()?;
    at = &at[line + 1..];
    let mut keys = Vec::new();
    for item in 0..items {
        let Bulk::Bytes(bytes) = bulk(&mut at)? else { return None };
        if item % 2 == 0 {
            keys.push(bytes);
        }
    }
    at.is_empty().then_some((cursor, keys))
}

enum Bulk {
    Null,
    Bytes(Vec<u8>),
}

/// One bulk string or the null at the head of `at`, `at` moved past it.
fn bulk(at: &mut &[u8]) -> Option<Bulk> {
    if let Some(rest) = at.strip_prefix(b"$-1\r\n") {
        *at = rest;
        return Some(Bulk::Null);
    }
    let line = at.iter().position(|&b| b == b'\n')?;
    let len: usize = std::str::from_utf8(at.get(1..line - 1)?).ok()?.parse().ok()?;
    let bytes = at.get(line + 1..line + 1 + len)?.to_vec();
    *at = at.get(line + 1 + len + 2..)?;
    Some(Bulk::Bytes(bytes))
}

/// The owner's holders, one of them writing `docs`; the origins' statements, each at its first
/// page's cursor. `None` once red.
fn seed_node(run: &mut Run, keys: &[Vec<u8>], statements: [usize; 2]) -> Option<Vec<usize>> {
    let holders: Vec<usize> = (0..PER_CELL).map(|_| run.connect(OWNER)).collect();
    run.send(holders[0], &wire(&[b"INF.NS", b"USE", b"docs"]));
    for (i, key) in keys.iter().enumerate() {
        let doc = format!(r#"{{"v":{i}}}"#);
        run.send(holders[0], &wire(&[b"JSON.SET", key, b"$", doc.as_bytes()]));
    }
    // Each holder answers: its connection is admitted, its task's units issued.
    holders.iter().for_each(|&holder| run.send(holder, &wire(&[b"PING"])));
    if !run.settle("seed") {
        return None;
    }
    let mut origin_clients = Vec::new();
    for (origin, count) in ORIGINS.into_iter().zip(statements) {
        origin_clients.extend((0..count).map(|_| run.connect(origin)));
    }
    for &client in &origin_clients {
        run.send(client, &wire(&[b"INF.QL", STATEMENT]));
    }
    run.settle("first-page").then_some(origin_clients)
}

/// The second pages, sent within the seed's jitter, and the window over their parked legs:
/// whether it held.
fn window(run: &mut Run, clients: &[usize]) -> bool {
    let mut sends = Vec::new();
    for &client in clients {
        // Cell 0's table is empty: its page is the cursor to cell 1's start.
        let Some((Some(cursor), _)) = read_page(run.last(client)).filter(|(_, k)| k.is_empty())
        else {
            let text = String::from_utf8_lossy(run.last(client)).into_owned();
            run.violations.push(Clause::here(), format!("scan.first: cell 0's page: {text:?}"));
            return false;
        };
        sends.push((client, run.rng.next_u64() % 4, cursor));
    }
    let [_, waits_before, _] = run.owner_gauges();
    // Every unit of the owner's gate held from the arrivals to the window's end.
    let hold = run.cells[OWNER].plane.hold_free_gate_units_for_sim();
    for jitter in 0..ARRIVAL_STEPS {
        for (client, at, cursor) in &sends {
            if *at == jitter {
                run.send(*client, &wire(&[b"INF.QL", STATEMENT, cursor]));
            }
        }
        run.step(&|_| true);
    }
    let [_, waits, legs_arrived] = run.owner_gauges();
    let parked = waits - waits_before;
    run.reached.parked_held = parked;
    let read_before: usize = clients.iter().map(|&c| run.clients[c].frames.len()).sum();
    let start = run.clock.now();
    let free_at_start = run.cells[OWNER].plane.gate_units_free_for_sim();
    run.step_ns = if run.rng.next_u64().is_multiple_of(2) { STEP_NS } else { 1_000_000 };
    // A token is an interval on the timer set's grid, its fire at the first step at or past it.
    let tokens = (parked + 2) * (inf_server::limits::QL_SCAN_TOKEN_INTERVAL.0 + run.step_ns);
    while run.clock.now().0 - start.0 < tokens {
        run.step(&|cell| cell == OWNER);
    }
    run.step_ns = STEP_NS;
    run.reached.window_ms = (run.clock.now().0 - start.0) / 1_000_000;
    let free_at_end = run.cells[OWNER].plane.gate_units_free_for_sim();
    run.reached.units_held = free_at_start == 0 && free_at_end == 0;
    drop(hold);
    let [held, _, legs] = run.owner_gauges();
    let walked = legs - legs_arrived;
    run.reached.walked_window = walked;
    let read_after: usize = clients.iter().map(|&c| run.clients[c].frames.len()).sum();
    if held > 0 || walked != parked || read_after != read_before {
        let read = read_after - read_before;
        let text = format!(
            "{held} B still parked on cell {OWNER} past {parked} + 2 tokens, {walked} of {parked} \
             parked legs walked, {read} replies read by held origins"
        );
        run.violations.push_named("pace.unit", text);
        return false;
    }
    true
}

/// The origins run: every statement drains, its pages holding each document once.
fn drain(run: &mut Run, clients: &[usize], keys: &[Vec<u8>]) {
    if !run.settle("second-page") {
        return;
    }
    let want: BTreeSet<Vec<u8>> = keys.iter().cloned().collect();
    let mut seen: Vec<Vec<Vec<u8>>> = vec![Vec::new(); clients.len()];
    let mut open: Vec<usize> = (0..clients.len()).collect();
    while !open.is_empty() {
        let mut next = Vec::new();
        for &i in &open {
            run.reached.pages += 1;
            let Some((cursor, page_keys)) = read_page(run.last(clients[i])) else {
                let text = String::from_utf8_lossy(run.last(clients[i])).into_owned();
                run.violations.push(Clause::here(), format!("scan.page: not a page: {text:?}"));
                return;
            };
            seen[i].extend(page_keys);
            if let Some(cursor) = cursor {
                run.send(clients[i], &wire(&[b"INF.QL", STATEMENT, &cursor]));
                next.push(i);
            }
        }
        if !run.settle("drain") {
            return;
        }
        open = next;
    }
    for (i, keys) in seen.iter().enumerate() {
        let set: BTreeSet<Vec<u8>> = keys.iter().cloned().collect();
        if set != want || keys.len() != want.len() {
            let (got, distinct, owed) = (keys.len(), set.len(), want.len());
            run.violations.push(
                Clause::named("scan.contents"),
                format!("scan.contents: statement {i}: {got} keys, {distinct} distinct, of {owed}"),
            );
        }
    }
}

impl Run {
    /// The engagement clauses, read once a run is green: a plant may take them away.
    fn vacuous(&mut self) {
        if !self.violations.is_empty() {
            return;
        }
        let reached = self.reached;
        for (clause, engaged) in [
            ("parked-under-held-units", reached.parked_held > 0),
            ("every-unit-held", reached.units_held),
            ("walked-in-window", reached.walked_window > 0),
        ] {
            if !engaged {
                let text = format!("VACUOUS scan-pace: {clause} — reached by no step");
                self.violations.push(Clause::named(clause), text);
            }
        }
    }
}

#[must_use]
pub fn run_scan_pace_scenario(seed: u64) -> ScanPaceReport {
    let mut run = boot(seed);
    let docs = 8 + (run.rng.next_u64() % 57) as usize;
    // Under every slot of an origin: its own legs' cell keeps a free unit, so only the owner's
    // window meets every unit held.
    let mut draw = || 4 + (run.rng.next_u64() % (PER_CELL as u64 - 4)) as usize;
    let statements = [draw(), draw()];
    run.reached.docs = docs;
    run.reached.statements = statements.iter().sum();
    let keys = owned_keys(docs);
    if let Some(clients) = seed_node(&mut run, &keys, statements)
        && window(&mut run, &clients)
    {
        drain(&mut run, &clients, &keys);
    }
    run.vacuous();
    let state = format!("{:?} {}", run.reached, run.step);
    ScanPaceReport {
        trace_hash: run.trace,
        state_hash: hash64(state.as_bytes(), 0x5CA0),
        violations: run.violations,
        reached: run.reached,
        scheduler_steps: run.step,
    }
}
