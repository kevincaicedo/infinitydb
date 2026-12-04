//! `m45-request-bytes`: request bytes under ADR-0212 D7's adversarial loads.
//!
//! One node of [`CELLS`] cells runs three schedules in turn, each to its end:
//!
//! 1. **Flood.** Every origin pipelines maximum-value `SET`s to keys one owner holds, and one
//!    client of each origin a maximum `SET` and then small ones past its queue's byte mark. Once
//!    every frame is parsed, while the origins' pairs still hold or wait on them,
//!    `proto-max-bulk-len` is lowered to 1mb from the owner.
//! 2. **Rename.** Under 1mb, two clients of one origin build a maximum string by `APPEND`s of
//!    1 MiB and `RENAME` it to a key the owner holds: a program frame of a maximum value, past
//!    every frame the parser now admits.
//! 3. **Publish.** Under 16mb again, two cells publish maximum messages to each other's
//!    channels, a pattern subscriber on every cell, and the key is lowered to 1mb from the third
//!    cell while the publishes are parked.
//!
//! The seed draws the owner, the origin of the rename and of the publishes, the flood's clients
//! and the stalls of every cell while a schedule sends.
//!
//! The oracles. F1: after every iteration, each directed pair's request bytes, both lanes, stand
//! at most 3 × Fmax, Fmax computed here from the largest `proto-max-bulk-len` the run sets by the
//! record's formula over `limits`; and every cell's queue high water at most its byte mark plus
//! one frame. F4: a schedule ends when every client holds every reply and every subscriber every
//! message; unstalled cells that make no progress for [`QUIET_STEPS`] steps while any is owed are
//! quiescent with a client that reads all it is sent still waiting: red. Every reply that is an
//! error is red, and so is a fan leg any cell refused (ADR-0192 D3: a leg never waits).
//! Engagement, read once a run is green: a pair at two maximum frames, a waiter in a pair's FIFO,
//! the queue past its mark, each lowering under parked frames and the rename's program frame on
//! its pair; a clause no schedule reached is `VACUOUS`.

use std::os::fd::RawFd;
use std::rc::Rc;

use inf_alloc::BufferPool;
use inf_fabric::{Mesh, MeshConfig};
use inf_foundation::rng::{Entropy, SplitMix64};
use inf_foundation::time::{Nanos, VirtualClock};
use inf_foundation::{CellId, hash64};
use inf_runtime::{CellLoop, LoopConfig};
use inf_server::{NodeInfo, NoopObserver, ServerPlane, StdSegmentFs};
use inf_store::{KeyspaceSeed, SlotRouter, StoreConfig};

use crate::driver::Violations;
use crate::net::{CellNet, Plant, SimDriver, listener_fd};
use crate::resp::reply_len;

const CELLS: u16 = 3;
const STEP_NS: u64 = 10_000;
/// A receive buffer holds a maximum frame, so each client's frames reach their cell's pumps at
/// the rate the cell reaps, a frame a reap: the pairs fill, and their FIFOs hold waiters, before
/// the owners answer. Eight a cell.
const RECV_BUFFER_BYTES: usize = inf_wire::DEFAULT_MAX_BULK_BYTES + inf_wire::FRAME_HEADROOM_BYTES;
const RECV_BUFFERS: usize = 8;
/// Steps of unstalled cells with no progress, every reply not in: quiescence (F4).
const QUIET_STEPS: u64 = 20_000;
/// A schedule's hang bound, in steps: past it the run is red, never green.
const SCHEDULE_STEPS_MAX: u64 = 400_000;
const STALL_STEPS_MAX: u64 = 64;
/// The largest value the store keeps: a flood's frame and a rename's program frame.
const VALUE_MAX: usize = inf_store::MAX_VAL_LEN;
/// A maximum publish's message, under the 16mb key with room for its channel.
const MESSAGE_BYTES: usize = inf_wire::DEFAULT_MAX_BULK_BYTES - 1024;
/// The queue client's small `SET`s after its maximum one: 1.5 MiB, past the mark.
const SMALL_SETS: usize = 24;
const SMALL_VALUE_BYTES: usize = 64 << 10;
/// The pipelines each publishing cell sends, each of two publishes.
const PUBLISHERS_PER_CELL: usize = 4;
const PUBLISHES_PER_PIPELINE: usize = 2;
const LOWERED: &[u8] = b"1mb";
const DEFAULT_KEY: &[u8] = b"16mb";

/// `Fmax` (ADR-0212 D7) at the largest key this run sets, 16mb: the larger of the parser's frame
/// bound and the largest program frame, plus the codec's per-op overhead. Computed here from the
/// limits, not by the server's function: its plants are the server's.
const fn frame_bytes_max_at_default() -> u64 {
    let frame = inf_wire::ParserLimits::for_bulk_cap(inf_wire::DEFAULT_MAX_BULK_BYTES);
    let program = inf_server::limits::PROGRAM_FRAME_BYTES_MAX;
    let largest = if frame.max_frame_bytes > program { frame.max_frame_bytes } else { program };
    (largest + inf_fabric::limits::APPLY_FRAME_OVERHEAD_BYTES_MAX) as u64
}

/// F1's pair bound: `k × Fmax` and the one frame an empty account admits past it.
const PAIR_BYTES_BOUND: u64 = 3 * frame_bytes_max_at_default();
/// F1's queue bound: the byte mark and the one frame the parser completed past it.
const QUEUE_BYTES_BOUND: u64 = inf_server::limits::CONN_QUEUE_BYTES_HIGH_WATER
    + inf_wire::ParserLimits::for_bulk_cap(inf_wire::DEFAULT_MAX_BULK_BYTES).max_frame_bytes as u64;

type Plane = ServerPlane<NoopObserver, StdSegmentFs>;

/// What a schedule reached: the engagement clauses and F1's readings.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct Reached {
    /// The highest pair reading of each schedule, in bytes.
    pub pair_peak: [u64; 3],
    /// Steps a pair's FIFO held a waiter.
    pub fifo_waits: u64,
    /// The highest queue high water of any cell.
    pub queue_peak: u64,
    /// Lowerings sent while a pair held or waited on frames: the flood's and the publish's.
    pub lowered_parked: [bool; 2],
    /// Steps the schedules took, each.
    pub steps: [u64; 3],
    /// Fan legs the cells' reserves refused, summed at the run's end: derived never.
    pub legs_refused: u64,
}

#[derive(Debug)]
pub struct RequestBytesReport {
    pub violations: Violations,
    pub reached: Reached,
    pub scheduler_steps: u64,
    pub trace_hash: u64,
    pub state_hash: u64,
}

impl RequestBytesReport {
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
    stalled: u64,
}

/// One client: what it sent and what came back.
struct Client {
    label: String,
    cell: usize,
    fd: RawFd,
    rx: Vec<u8>,
    /// Frames it is owed: one reply a command, one frame a subscription and each message.
    owed: usize,
    received: usize,
    /// The replies of 64 bytes or fewer, in order.
    small: Vec<Vec<u8>>,
}

struct Run {
    cells: Vec<Cell>,
    clock: Rc<VirtualClock>,
    rng: SplitMix64,
    step: u64,
    trace: u64,
    clients: Vec<Client>,
    violations: Violations,
    reached: Reached,
    /// The schedule under way, which F1's peak and F4's text name.
    schedule: usize,
    pair_red: bool,
    queue_red: bool,
}

fn boot(seed: u64) -> Run {
    let clock = Rc::new(VirtualClock::default());
    clock.advance(Nanos(1));
    let cells = Mesh::new(CELLS, MeshConfig::default()).into_iter().enumerate();
    let built = cells.map(|(index, fabric)| {
        let cell = u16::try_from(index).expect("a u16 cell");
        let net = CellNet::new(cell, seed, Plant::None);
        net.borrow_mut().deliver_whole();
        let (node, admission) = NodeInfo::try_default().expect("fixture cache allocation");
        let node = Rc::new(node);
        node.rng_state.set(seed ^ (0x5EB1_0000 + u64::from(cell)));
        let (plane, serve_mark, timers, executor) = Plane::new(
            CellId(cell),
            CELLS,
            listener_fd(cell),
            KeyspaceSeed::Uncataloged { cfg: StoreConfig::default(), specs: Vec::new() },
            fabric,
            Rc::clone(&node),
            admission,
            NoopObserver,
            false,
        )
        .unwrap_or_else(|refused| panic!("cell {cell}'s assembly refused: {refused}"));
        let reactor = CellLoop::new(
            SimDriver::new(Rc::clone(&net)),
            Rc::clone(&clock),
            BufferPool::new(RECV_BUFFERS, RECV_BUFFER_BYTES),
            LoopConfig { spin_iters: 4, ..LoopConfig::default() },
            serve_mark,
            timers,
            executor,
        );
        Cell { reactor, plane, net, node, stalled: 0 }
    });
    Run {
        cells: built.collect(),
        clock,
        rng: SplitMix64::new(seed ^ 0x5EB1_0000),
        step: 0,
        trace: 0,
        clients: Vec::new(),
        violations: Violations::new(),
        reached: Reached::default(),
        schedule: 0,
        pair_red: false,
        queue_red: false,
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

/// A key or channel `owner` holds, named from `stem`.
fn owned_by(owner: usize, stem: &str) -> Vec<u8> {
    let router = SlotRouter::new_contiguous(CELLS);
    let owner = CellId(u16::try_from(owner).expect("a u16 cell"));
    let mut names = (0u32..).map(|n| format!("{stem}:{n}").into_bytes());
    names.find(|name| router.cell_of(SlotRouter::slot_of(name)) == owner).expect("a name")
}

impl Run {
    /// One scheduler step: each cell runs one iteration unless `stalls` and the seed stall it;
    /// then the clients read and F1 reads every pair and queue.
    fn step(&mut self, stalls: bool) {
        self.step += 1;
        self.reached.steps[self.schedule] += 1;
        let Run { cells, rng, .. } = self;
        for cell in cells.iter_mut() {
            if !stalls {
                cell.stalled = 0;
            } else if cell.stalled == 0 && rng.next_u64().is_multiple_of(16) {
                cell.stalled = 1 + rng.next_u64() % STALL_STEPS_MAX;
            }
            if cell.stalled > 0 {
                cell.stalled -= 1;
                continue;
            }
            cell.reactor.run_iteration(&mut cell.plane).expect("sim iteration");
        }
        self.clock.advance(Nanos(STEP_NS));
        self.read_clients();
        self.read_accounts();
    }

    /// Every client's whole frames: errors are red, small replies kept, the trace folded.
    fn read_clients(&mut self) {
        for client in &mut self.clients {
            let bytes = self.cells[client.cell].net.borrow_mut().client_recv(client.fd);
            client.rx.extend_from_slice(&bytes);
            while let Some(length) = reply_len(&client.rx) {
                let frame = &client.rx[..length];
                let folded = [self.step, client.fd as u64, length as u64, hash64(frame, 0x5EB1)];
                let folded: Vec<u8> = folded.iter().flat_map(|word| word.to_le_bytes()).collect();
                self.trace = hash64(&folded, self.trace);
                if frame.first() == Some(&b'-') {
                    let text = String::from_utf8_lossy(&frame[..length.min(96)]);
                    let label = &client.label;
                    let step = self.step;
                    self.violations.push(format!("{label} step {step}: error reply {text:?}"));
                }
                if length <= 64 {
                    client.small.push(frame.to_vec());
                }
                client.received += 1;
                client.rx.drain(..length);
            }
        }
    }

    /// F1 after an iteration: each directed pair's bytes and each cell's queue high water against
    /// their bounds, each red once a run; and the engagement readings.
    fn read_accounts(&mut self) {
        let step = self.step;
        for (origin, cell) in self.cells.iter().enumerate() {
            for peer in (0..CELLS).filter(|&peer| usize::from(peer) != origin) {
                let (bytes, waiters) = cell.plane.pair_bytes_for_sim(CellId(peer));
                let peak = &mut self.reached.pair_peak[self.schedule];
                *peak = (*peak).max(bytes);
                self.reached.fifo_waits += u64::from(waiters > 0);
                if bytes > PAIR_BYTES_BOUND && !self.pair_red {
                    self.pair_red = true;
                    self.violations.push(format!(
                        "pair.bound: cell {origin} -> {peer} holds {bytes} B at step {step}, \
                         past 3 x Fmax = {PAIR_BYTES_BOUND} B"
                    ));
                }
            }
            let queue = cell.node.conn_queue_bytes_max.get();
            self.reached.queue_peak = self.reached.queue_peak.max(queue);
            if queue > QUEUE_BYTES_BOUND && !self.queue_red {
                self.queue_red = true;
                self.violations.push(format!(
                    "queue.bound: cell {origin}'s queue high water {queue} B at step {step}, \
                     past the mark plus one frame = {QUEUE_BYTES_BOUND} B"
                ));
            }
        }
    }

    /// A client on `cell`, accepted: the steps run unstalled.
    fn connect(&mut self, cell: usize, label: String) -> usize {
        let fd = self.cells[cell].net.borrow_mut().connect();
        let client =
            Client { label, cell, fd, rx: Vec::new(), owed: 0, received: 0, small: vec![] };
        self.clients.push(client);
        self.clients.len() - 1
    }

    /// Sends `commands` on `client` as one pipeline, each owed one reply.
    fn send(&mut self, client: usize, commands: &[Vec<u8>]) {
        let Client { cell, fd, owed, .. } = &mut self.clients[client];
        *owed += commands.len();
        let mut net = self.cells[*cell].net.borrow_mut();
        commands.iter().for_each(|command| net.client_send(*fd, command));
    }

    fn owed(&self) -> usize {
        self.clients.iter().map(|client| client.owed.saturating_sub(client.received)).sum()
    }

    /// Whether every client's bytes on `cells` reached their server: every frame parsed.
    fn delivered(&self, cells: &[usize]) -> bool {
        cells.iter().all(|&cell| self.cells[cell].net.borrow().pending_bytes() == 0)
    }

    /// Whether a pair from one of `origins` toward one of `owners` holds or waits on frames.
    fn parked(&self, origins: &[usize], owners: &[usize]) -> bool {
        origins.iter().any(|&origin| {
            owners.iter().filter(|&&owner| owner != origin).any(|&owner| {
                let peer = CellId(u16::try_from(owner).expect("a u16 cell"));
                let (bytes, waiters) = self.cells[origin].plane.pair_bytes_for_sim(peer);
                bytes > 0 || waiters > 0
            })
        })
    }

    /// What moves while any is owed: bytes clients read and hold, bytes not yet delivered, pair
    /// bytes and suspended work.
    fn progress(&self) -> [u64; 4] {
        let read = self.clients.iter().map(|c| (c.received + c.rx.len()) as u64).sum();
        let pending = self.cells.iter().map(|c| c.net.borrow().pending_bytes() as u64).sum();
        let suspended = self.cells.iter().map(|c| c.plane.suspended() as u64).sum();
        let mut pairs = 0;
        for (origin, cell) in self.cells.iter().enumerate() {
            for peer in (0..CELLS).filter(|&peer| usize::from(peer) != origin) {
                pairs += cell.plane.pair_bytes_for_sim(CellId(peer)).0;
            }
        }
        [read, pending, pairs, suspended]
    }

    /// Steps with the seed's stalls until `done`, within the hang bound.
    fn drive_until(&mut self, what: &str, done: impl Fn(&Run) -> bool) -> bool {
        let start = self.step;
        while !done(self) {
            if self.step - start >= SCHEDULE_STEPS_MAX {
                let schedule = self.schedule;
                self.violations.push(format!("hang: schedule {schedule} never {what}"));
                return false;
            }
            self.step(true);
        }
        true
    }

    /// F4: unstalled steps until nothing is owed. Cells that make no progress for
    /// [`QUIET_STEPS`] while a client waits are quiescent: red, with the client named.
    fn settle(&mut self, what: &str) {
        let (start, mut last, mut quiet) = (self.step, self.progress(), 0);
        while self.owed() > 0 {
            if self.step - start >= SCHEDULE_STEPS_MAX {
                self.violations
                    .push(format!("hang.{what}: {} frames owed past the bound", self.owed()));
                return;
            }
            self.step(false);
            let now = self.progress();
            quiet = if now == last { quiet + 1 } else { 0 };
            last = now;
            if quiet >= QUIET_STEPS {
                let waiting = self.clients.iter().find(|c| c.owed > c.received);
                let label = waiting.map_or("none", |client| client.label.as_str());
                let (owed, step) = (self.owed(), self.step);
                self.violations.push(format!(
                    "quiescence.{what}: at step {step} no step enabled for {QUIET_STEPS} steps, \
                     {owed} frames owed, {label} still waiting"
                ));
                return;
            }
        }
    }

    /// Connects `labels` clients, then runs the steps that accept them.
    fn accept(&mut self, wanted: &[(usize, String)]) -> Vec<usize> {
        let clients: Vec<usize> =
            wanted.iter().map(|(cell, label)| self.connect(*cell, label.clone())).collect();
        (0..64).for_each(|_| self.step(false));
        clients
    }

    /// `CONFIG SET proto-max-bulk-len <key>` from `client`.
    fn set_key(&mut self, client: usize, key: &[u8]) {
        self.send(client, &[wire(&[b"CONFIG", b"SET", b"proto-max-bulk-len", key])]);
    }
}

/// Schedule 1: every origin floods `owner`; the key is lowered under parked frames.
fn flood(run: &mut Run, owner: usize) {
    run.schedule = 0;
    let origins: Vec<usize> = (0..usize::from(CELLS)).filter(|&cell| cell != owner).collect();
    let mut wanted = vec![(owner, "flood.config".to_string())];
    for &origin in &origins {
        let floods = 2 + (run.rng.next_u64() % 2) as usize;
        wanted.extend((0..floods).map(|n| (origin, format!("flood.{origin}.{n}"))));
        wanted.push((origin, format!("flood.queue.{origin}")));
    }
    let clients = run.accept(&wanted);
    let value = vec![b'f'; VALUE_MAX];
    let small = vec![b's'; SMALL_VALUE_BYTES];
    for &client in &clients[1..] {
        let label = run.clients[client].label.clone();
        let key = owned_by(owner, &label);
        let mut pipeline = vec![wire(&[b"SET", &key, &value])];
        if label.starts_with("flood.queue") {
            for n in 0..SMALL_SETS {
                let small_key = owned_by(owner, &format!("{label}.{n}"));
                pipeline.push(wire(&[b"SET", &small_key, &small]));
            }
        } else {
            pipeline.push(wire(&[b"SET", &key, &value]));
        }
        run.send(client, &pipeline);
    }
    if !run.drive_until("parsed every flood frame", |run| run.delivered(&origins)) {
        return;
    }
    run.reached.lowered_parked[0] = run.parked(&origins, &[owner]);
    run.set_key(clients[0], LOWERED);
    run.settle("flood");
}

/// Schedule 2: under 1mb, two clients of `origin` build maximum strings and rename them to
/// keys `owner` holds; each reads its moved string's length back.
fn rename(run: &mut Run, origin: usize, owner: usize) {
    run.schedule = 1;
    let wanted: Vec<_> = (0..2).map(|n| (origin, format!("rename.{origin}.{n}"))).collect();
    let clients = run.accept(&wanted);
    let chunk = vec![b'r'; 1 << 20];
    for &client in &clients {
        let label = run.clients[client].label.clone();
        let source = owned_by(origin, &format!("{label}.source"));
        let target = owned_by(owner, &format!("{label}.target"));
        let mut pipeline = Vec::new();
        let mut built = 0;
        while built < VALUE_MAX {
            let length = chunk.len().min(VALUE_MAX - built);
            pipeline.push(wire(&[b"APPEND", &source, &chunk[..length]]));
            built += length;
        }
        pipeline.push(wire(&[b"RENAME", &source, &target]));
        pipeline.push(wire(&[b"STRLEN", &target]));
        run.send(client, &pipeline);
    }
    run.settle("rename");
    let moved = format!(":{VALUE_MAX}\r\n").into_bytes();
    for &client in &clients {
        let Client { label, small, .. } = &run.clients[client];
        if small.last() != Some(&moved) {
            let read = small.last().map(|reply| String::from_utf8_lossy(reply).into_owned());
            run.violations.push(format!("rename.moved: {label} read {read:?} for the length"));
        }
    }
}

/// Schedule 3: under 16mb, `left` and `right` publish maximum messages to each other's channels,
/// a pattern subscriber on every cell; the key is lowered to 1mb from the third cell while the
/// publishes are parked.
fn publish(run: &mut Run, left: usize, right: usize) {
    run.schedule = 2;
    let third = (0..usize::from(CELLS)).find(|&cell| cell != left && cell != right).expect("3");
    let config = run.accept(&[(third, "publish.config".to_string())])[0];
    let limit: &[u8] = b"client-output-buffer-limit";
    run.send(config, &[wire(&[b"CONFIG", b"SET", limit, b"pubsub 0 0 0"])]);
    run.set_key(config, DEFAULT_KEY);
    run.settle("publish-config");
    let wanted: Vec<_> = (0..usize::from(CELLS)).map(|c| (c, format!("subscriber.{c}"))).collect();
    let subscribers = run.accept(&wanted);
    let messages = 2 * PUBLISHERS_PER_CELL * PUBLISHES_PER_PIPELINE;
    for &subscriber in &subscribers {
        run.send(subscriber, &[wire(&[b"PSUBSCRIBE", b"chan*"])]);
    }
    run.settle("subscriptions");
    for &subscriber in &subscribers {
        run.clients[subscriber].owed += messages;
    }
    let message = vec![b'p'; MESSAGE_BYTES];
    let mut wanted = Vec::new();
    for (from, to) in [(left, right), (right, left)] {
        wanted.extend((0..PUBLISHERS_PER_CELL).map(|n| (from, format!("publish.{from}.{to}.{n}"))));
    }
    for client in run.accept(&wanted) {
        let to = if run.clients[client].cell == left { right } else { left };
        let channel = owned_by(to, "chan");
        let publish = wire(&[b"PUBLISH", &channel, &message]);
        run.send(client, &vec![publish; PUBLISHES_PER_PIPELINE]);
    }
    let cells = [left, right];
    if !run.drive_until("parsed every publish", |run| run.delivered(&cells)) {
        return;
    }
    run.reached.lowered_parked[1] = run.parked(&cells, &cells);
    run.set_key(config, LOWERED);
    run.settle("publish");
}

impl Run {
    /// The engagement clauses, read once a run is green: a plant may take them away.
    fn vacuous(&mut self) {
        if !self.violations.is_empty() {
            return;
        }
        let reached = self.reached;
        let two_frames = 2 * VALUE_MAX as u64;
        let mark = inf_server::limits::CONN_QUEUE_BYTES_HIGH_WATER;
        for (clause, engaged) in [
            ("pair-at-two-frames", reached.pair_peak[0] >= two_frames),
            ("fifo-waiter", reached.fifo_waits > 0),
            ("queue-past-mark", reached.queue_peak >= mark),
            ("lowered-under-parked-flood", reached.lowered_parked[0]),
            ("program-frame-on-pair", reached.pair_peak[1] >= VALUE_MAX as u64),
            ("lowered-under-parked-publish", reached.lowered_parked[1]),
        ] {
            if !engaged {
                let text = format!("VACUOUS request-bytes: {clause} — reached by no step");
                self.violations.push(text);
            }
        }
    }
}

#[must_use]
pub fn run_request_bytes_scenario(seed: u64) -> RequestBytesReport {
    let mut run = boot(seed);
    let owner = (run.rng.next_u64() % u64::from(CELLS)) as usize;
    let other = (owner + 1 + (run.rng.next_u64() % 2) as usize) % usize::from(CELLS);
    flood(&mut run, owner);
    if run.violations.is_empty() {
        rename(&mut run, other, owner);
    }
    if run.violations.is_empty() {
        publish(&mut run, other, owner);
    }
    // The publish fan's reserve (ADR-0192 D3, ADR-0212 D7): a leg never waits, on a credit or
    // on bytes a general op holds, so no cell's count of refused legs moves.
    let legs_refused = run.cells.iter().map(|c| c.node.fabric_reserve_refused_cell.get()).sum();
    run.reached.legs_refused = legs_refused;
    if legs_refused > 0 {
        run.violations.push(format!("fan.reserve: {legs_refused} fan legs found no room"));
    }
    run.vacuous();
    let state = format!("{:?} {} {owner} {other}", run.reached, run.step);
    RequestBytesReport {
        trace_hash: run.trace,
        state_hash: hash64(state.as_bytes(), 0x5EB1),
        violations: run.violations,
        reached: run.reached,
        scheduler_steps: run.step,
    }
}
