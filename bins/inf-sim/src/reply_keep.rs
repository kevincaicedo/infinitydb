//! `m45-reply-keep`: the Keep (ADR-0249 D9): an open at a full producer ends no stream whose
//! client reads, and is not refused by one whose client fell silent.
//!
//! One node of two cells: cell 1 owns the documents, cell 0 holds the clients. A step is 10 ms, so
//! with every slot held a Keep's way there and back is about 1.3 s of credits. Twice in ten
//! seconds, at steps the seed draws, the whole process pauses for 3 s, of which the stall clock
//! counts one. The harness keeps that clock itself. Each run has two schedules:
//!
//! 1. **Count.** 32 clients each ask for 32 documents that stream, S in all, and each takes one
//!    send every 9.9 s of the stall clock, at a phase the seed draws; so each head's chunk stands
//!    in `out` and 31 streams behind it wait, none pulled again for the whole schedule. An open a
//!    second meets the count's clause and must be refused, 40 s long. Then one client, drawn,
//!    falls silent, and 16 s and a Keep's way later an open must be served.
//! 2. **Bytes.** One client, as slow, waits behind its own head for a document that is then set
//!    again, so its streams hold the old version, charged to the retained account, whose cap is
//!    that charge; an open a second whose options are bytes of its own fits only in that
//!    version's place and must be refused, 40 s long. The client then reads its replies whole. The
//!    same open is served first over an empty account.
//!
//! The oracles read the sockets and nothing of the design: `stream.live_reader_kept`, no
//! connection whose client took a send within 10 s is closed, no open is served over it, and its
//! bytes are the documents; `stream.silent_reader_ends`, no open is refused once a client was
//! silent for 16 s and a Keep's way. The references' clause needs a read of many keys that
//! streams, which no command is yet. Engagement: Keeps were sent, and an open was refused while
//! each stream's last chunk was over 10 s old.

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
use inf_wire::{Domain, Refusal};

use crate::driver::{Clause, Violations};
use crate::net::{CellNet, Plant, SimDriver, listener_fd};
use crate::reply_account::wire;

const CELLS: u16 = 2;
const OWNER: usize = 1;
const STEP_MS: u64 = 10;
const PAUSE_MS: u64 = 3_000;
/// What a pause adds to the stall clock.
const PAUSE_COUNTED_MS: u64 = 1_000;
const BUFFER_BYTES: usize = 4_096;
const BUFFERS: usize = 256;
/// S, and how the readers fill it.
const READERS: usize = 32;
const PIPELINE: usize = 32;
/// The stalled threshold, the silence past which no Keep is sent, and a slow client's gap.
const STALLED_MS: u64 = 10_000;
const SILENT_MS: u64 = 16_000;
const GAP_MS: u64 = 9_900;
/// A Keep's way there and its answer's back with every slot held, and one pause in each.
const WAY_MS: u64 = 4_000;
const HELD_MS: u64 = 40_000;
type Plane = ServerPlane<NoopObserver, StdSegmentFs>;

/// What the schedules reached.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct KeepReached {
    /// `reply_stream_keeps` of the clients' cell.
    pub keeps: u64,
    /// Opens refused with every stream's last chunk over 10 s old: count, bytes.
    pub refused_late: [u64; 2],
    /// Stall milliseconds from the silent client's last take to the one open asked after it: a
    /// bound on when its stream was given up, not the time.
    pub gave_way_ms: u64,
    pub pauses: u64,
}

#[derive(Debug)]
pub struct ReplyKeepReport {
    pub violations: Violations,
    pub reached: KeepReached,
    pub scheduler_steps: u64,
    pub trace_hash: u64,
    pub state_hash: u64,
}

impl ReplyKeepReport {
    #[must_use]
    pub fn ok(&self) -> bool {
        self.violations.is_empty()
    }
}

impl std::fmt::Display for ReplyKeepReport {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let KeepReached { keeps, refused_late, gave_way_ms, pauses } = self.reached;
        let (steps, hash) = (self.scheduler_steps, self.trace_hash);
        write!(
            f,
            "{keeps} Keeps, opens refused late {refused_late:?}, a silent client's stream given up \
             by {gave_way_ms} ms, {pauses} pauses, {steps} steps, hash {hash:#018x}"
        )
    }
}

struct Cell {
    reactor: CellLoop<SimDriver, Rc<VirtualClock>>,
    plane: Plane,
    net: Rc<std::cell::RefCell<CellNet>>,
    node: Rc<NodeInfo>,
}

/// A client of cell 0 and its socket's log: what it read, and when it last took a send.
struct Client {
    fd: RawFd,
    read: Vec<u8>,
    /// The stall instant it next takes a send; `None` for one that is silent.
    next_ms: Option<u64>,
    took_ms: u64,
}

struct Run {
    cells: Vec<Cell>,
    clock: Rc<VirtualClock>,
    rng: SplitMix64,
    step: u64,
    /// The harness's own count of the time the cells ran.
    stall_ms: u64,
    next_pause_ms: u64,
    trace: u64,
    clients: Vec<Client>,
    violations: Violations,
    reached: KeepReached,
}

fn boot(seed: u64) -> Run {
    let clock = Rc::new(VirtualClock::default());
    clock.advance(Nanos(1));
    // The shipped mesh: 16 progress credits a pair.
    let mesh = MeshConfig { ring_capacity: 4_096, data_credits: 1_024, progress_credits: 16 };
    let built = Mesh::new(CELLS, mesh).into_iter().enumerate().map(|(index, fabric)| {
        let cell = u16::try_from(index).expect("a u16 cell");
        let net = CellNet::new(cell, seed, Plant::None);
        // A pump at its head's stream reads no further: a pipeline cut in two asks for its rest
        // only once its head is sent.
        let _ = net.borrow_mut().deliver_whole();
        let (node, admission) = NodeInfo::try_default().expect("fixture cache allocation");
        let node = Rc::new(node);
        node.rng_state.set(seed ^ (0x4EE9_0000 + u64::from(cell)));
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
            BufferPool::new(BUFFERS, BUFFER_BYTES),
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
        rng: SplitMix64::new(seed ^ 0x4EE9_0000),
        step: 0,
        stall_ms: 0,
        next_pause_ms: u64::MAX,
        trace: 0,
        clients: Vec::new(),
        violations: Violations::new(),
        reached: KeepReached::default(),
    }
}

/// A flat document whose text is over one chunk and under two, and its reply.
fn document(letter: char) -> (Vec<u8>, Vec<u8>) {
    let doc = format!("\"{}\"", letter.to_string().repeat(90 << 10)).into_bytes();
    let reply = [format!("${}\r\n", doc.len()).as_bytes(), &doc, b"\r\n"].concat();
    (doc, reply)
}

fn refusal() -> Vec<u8> {
    format!("-{}\r\n", Refusal::CapacityBusy(Domain::Reply).render()).into_bytes()
}

impl Run {
    fn step(&mut self) {
        self.step += 1;
        for cell in &mut self.cells {
            cell.reactor.run_iteration(&mut cell.plane).expect("sim iteration");
        }
        self.clock.advance(Nanos::from_millis(STEP_MS));
        self.stall_ms += STEP_MS;
        if self.stall_ms >= self.next_pause_ms {
            self.clock.advance(Nanos::from_millis(PAUSE_MS));
            self.stall_ms += PAUSE_COUNTED_MS - STEP_MS;
            self.next_pause_ms = self.stall_ms + 3_000 + self.rng.next_u64() % 4_000;
            self.reached.pauses += 1;
        }
        self.read_clients();
    }

    /// Each client whose instant came takes one send and logs it.
    fn read_clients(&mut self) {
        for client in &mut self.clients {
            let Some(next_ms) = client.next_ms else { continue };
            if self.stall_ms < next_ms {
                continue;
            }
            let mut net = self.cells[0].net.borrow_mut();
            let got = net.client_recv_some(client.fd, BUFFER_BYTES);
            if got.is_empty() {
                continue;
            }
            client.took_ms = self.stall_ms;
            client.next_ms = Some(self.stall_ms + GAP_MS);
            let folded = [self.step, client.fd as u64, got.len() as u64, hash64(&got, 0x4EE9)];
            let folded: Vec<u8> = folded.iter().flat_map(|word| word.to_le_bytes()).collect();
            self.trace = hash64(&folded, self.trace);
            client.read.extend_from_slice(&got);
        }
    }

    fn connect(&mut self, cell: usize) -> RawFd {
        let mut net = self.cells[cell].net.borrow_mut();
        let fd = net.connect();
        net.set_read_window(fd, BUFFER_BYTES);
        fd
    }

    /// One request of a client that reads all it is sent, and its answer: `len` bytes, or a line.
    fn ask(&mut self, cell: usize, fd: RawFd, argv: &[&[u8]], len: usize) -> Vec<u8> {
        self.cells[cell].net.borrow_mut().client_send(fd, &wire(argv));
        let mut got = Vec::new();
        for _ in 0..200 {
            self.step();
            for _ in 0..8 {
                got.extend(self.cells[cell].net.borrow_mut().client_recv_some(fd, usize::MAX));
            }
            if got.len() >= len || (got.first() == Some(&b'-') && got.ends_with(b"\r\n")) {
                break;
            }
        }
        got
    }

    /// `len` slow clients, each with `pipeline` replies of `key` asked for, taking at drawn phases.
    fn slow_clients(&mut self, len: usize, pipeline: usize, key: &[u8]) {
        for _ in 0..len {
            let fd = self.connect(0);
            let request = wire(&[b"JSON.GET", key]).repeat(pipeline);
            self.cells[0].net.borrow_mut().client_send(fd, &request);
            let next = self.stall_ms + self.rng.next_u64() % GAP_MS;
            let took_ms = self.stall_ms;
            self.clients.push(Client { fd, read: Vec::new(), next_ms: Some(next), took_ms });
        }
        for _ in 0..200 {
            self.step();
        }
    }

    fn red(&mut self, property: &str, text: String) {
        let step = self.step;
        self.violations.push(Clause::here(), format!("{property}: {text}, step {step}"));
    }

    /// Every client that took a send within 10 s of its last is open, and what it read is its
    /// replies' bytes.
    fn judge_live(&mut self, reply: &[u8]) {
        for at in 0..self.clients.len() {
            let Client { fd, ref read, next_ms, .. } = self.clients[at];
            if next_ms.is_none() {
                continue;
            }
            let other = read.iter().zip(reply.iter().cycle()).position(|(got, want)| got != want);
            let text = other.map(|at| {
                let got = String::from_utf8_lossy(&read[at..read.len().min(at + 48)]).into_owned();
                format!("{got:?} at its byte {at} of {}", read.len())
            });
            if self.cells[0].net.borrow().closed(fd) {
                self.red(
                    "stream.live_reader_kept",
                    format!("client {at}, which reads, was closed"),
                );
            } else if let Some(text) = text {
                self.red("stream.live_reader_kept", format!("client {at} read {text}"));
            }
        }
    }

    /// An open a second for `for_ms`, each of `argv`, each refused, no client closed meanwhile.
    fn refused_for(&mut self, opener: RawFd, argv: &[&[u8]], reply: &[u8], clause: usize) {
        let (began, until) = (self.stall_ms, self.stall_ms + HELD_MS);
        while self.stall_ms < until && self.violations.is_empty() {
            let answer = self.ask(0, opener, argv, reply.len());
            if answer != refusal() {
                let text = format!(
                    "clause {clause}: an open took {} bytes over live streams",
                    answer.len()
                );
                self.red("stream.live_reader_kept", text);
            }
            self.reached.refused_late[clause] += u64::from(self.stall_ms > began + STALLED_MS);
            self.judge_live(reply);
            for _ in 0..1_000 / STEP_MS {
                self.step();
            }
        }
    }
}

/// The count's clause, S live streams of 32 clients, then one client silent.
fn count(run: &mut Run, key: &[u8], reply: &[u8], opener: RawFd) {
    run.slow_clients(READERS, PIPELINE, key);
    let in_use = run.cells[OWNER].node.reply_streams_in_use.get();
    if in_use != (READERS * PIPELINE) as u64 {
        return run.red("VACUOUS slots-not-full", format!("{in_use} streams"));
    }
    run.next_pause_ms = run.stall_ms + run.rng.next_u64() % 4_000;
    let get: [&[u8]; 2] = [b"JSON.GET", key];
    run.refused_for(opener, &get, reply, 0);
    if !run.violations.is_empty() {
        return;
    }
    let silent = (run.rng.next_u64() % READERS as u64) as usize;
    run.clients[silent].next_ms = None;
    let took = run.clients[silent].took_ms;
    while run.stall_ms < took + SILENT_MS + WAY_MS {
        run.step();
    }
    let answer = run.ask(0, opener, &get, reply.len());
    run.reached.gave_way_ms = run.stall_ms - took;
    if answer != reply {
        let text = format!("an open is refused by a client silent for {} ms", run.stall_ms - took);
        run.red("stream.silent_reader_ends", text);
    }
    run.judge_live(reply);
}

/// Two replies of `key`, whose version is `old`, asked for by one slow client, and the document set
/// to `new` under them; the bytes the owner charges for the version they hold.
fn held(run: &mut Run, key: &[u8], new: &[u8], writer: RawFd) -> u64 {
    run.slow_clients(1, 2, key);
    let in_use = run.cells[OWNER].node.reply_streams_in_use.get();
    if in_use != 2 {
        run.red("VACUOUS one-stream-held", format!("{in_use} streams"));
    }
    let set = run.ask(OWNER, writer, &[b"JSON.SET", key, b"$", new], 5);
    if set != b"+OK\r\n" {
        run.red("VACUOUS not-set", String::from_utf8_lossy(&set).into_owned());
    }
    run.cells[OWNER].plane.reply_retained_for_sim().charge_bytes
}

/// Every client reads all it is sent, each its two replies of `reply`, until the owner holds
/// nothing.
fn read_whole(run: &mut Run, reply: &[u8]) {
    for _ in 0..1_000 {
        for client in &mut run.clients {
            client.next_ms = client.next_ms.map(|_| 0);
        }
        run.step();
    }
    run.judge_live(reply);
    let charged = run.cells[OWNER].plane.reply_retained_for_sim().charge_bytes;
    let read: usize = run.clients.iter().map(|client| client.read.len()).sum();
    if run.violations.is_empty() && (read, charged) != (2 * reply.len(), 0) {
        let text = format!("{read} bytes read of two replies, {charged} charged at their end");
        run.red("stream.live_reader_kept", text);
    }
    run.clients.clear();
}

/// The retained bytes' clause: a version set again under a client's waiting streams.
fn bytes(run: &mut Run, key: &[u8], docs: [&(Vec<u8>, Vec<u8>); 2], sockets: (RawFd, RawFd)) {
    let ([(old, reply), (new, _)], (writer, opener)) = (docs, sockets);
    let own: [&[u8]; 4] = [b"JSON.GET", key, b"INDENT", b"        "];
    let charge = held(run, key, new, writer);
    read_whole(run, reply);
    run.ask(OWNER, writer, &[b"JSON.SET", key, b"$", old], 5);
    if !run.violations.is_empty() {
        return;
    }
    if charge < old.len() as u64 {
        return run.red("VACUOUS nothing-held", format!("{charge} bytes charged"));
    }
    run.cells[OWNER].plane.set_reply_retained_cap_for_sim(charge);
    if run.ask(0, opener, &own, reply.len()) != *reply {
        return run.red("VACUOUS never-served", "the open is refused by an empty account".into());
    }
    while run.cells[OWNER].plane.reply_retained_for_sim().charge_bytes > 0 {
        run.step();
    }
    let charged = held(run, key, new, writer);
    if charged != charge {
        return run.red("VACUOUS room-left", format!("{charged} bytes charged of {charge}"));
    }
    run.next_pause_ms = run.stall_ms + run.rng.next_u64() % 4_000;
    run.refused_for(opener, &own, reply, 1);
    if run.violations.is_empty() {
        read_whole(run, reply);
    }
}

/// `m45-reply-keep`.
#[must_use]
pub fn run_reply_keep_scenario(seed: u64) -> ReplyKeepReport {
    let mut run = boot(seed);
    let router = SlotRouter::new_contiguous(CELLS);
    let mut keys = (0..).map(|i| format!("kept-{i}").into_bytes());
    let key =
        keys.find(|key| router.cell_of(SlotRouter::slot_of(key)) == CellId(1)).expect("a key");
    let (old, new) = (document('o'), document('n'));
    let (writer, opener) = (run.connect(OWNER), run.connect(0));
    for fd in [writer, opener] {
        let cell = if fd == writer { OWNER } else { 0 };
        run.cells[cell].net.borrow_mut().set_read_window(fd, usize::MAX);
    }
    let set = run.ask(OWNER, writer, &[b"JSON.SET", &key, b"$", &old.0], 5);
    if set != b"+OK\r\n" {
        run.red("VACUOUS not-stored", String::from_utf8_lossy(&set).into_owned());
    }
    // The bytes' schedule first: the count's leaves S streams open.
    bytes(&mut run, &key, [&old, &new], (writer, opener));
    if run.violations.is_empty() {
        run.next_pause_ms = u64::MAX;
        count(&mut run, &key, &new.1, opener);
    }
    run.reached.keeps = run.cells[0].node.reply_stream_keeps.get();
    let KeepReached { keeps, refused_late, pauses, .. } = run.reached;
    if run.violations.is_empty() && (keeps == 0 || refused_late.contains(&0) || pauses == 0) {
        let text = format!("{:?}", run.reached);
        run.red("VACUOUS keep-unreached", text);
    }
    let state = format!("{:?} {}", run.reached, run.step);
    ReplyKeepReport {
        trace_hash: run.trace,
        state_hash: hash64(state.as_bytes(), 0x4EE9),
        violations: run.violations,
        reached: run.reached,
        scheduler_steps: run.step,
    }
}
