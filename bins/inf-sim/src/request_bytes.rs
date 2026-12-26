//! `m45-request-bytes`: request bytes under ADR-0212 D7's adversarial loads.
//!
//! One node of [`CELLS`] cells runs five schedules in turn, each to its end:
//!
//! 0. **Mark.** One client pipelines `SET`s of [`MARK_VALUE_BYTES`] values to a key a held owner
//!    holds, so its pump holds its window's front and every later frame defers past the queue's
//!    byte mark. It runs first, so no larger frame has raised a cell's queue high water. The net
//!    delivers one more buffer after each disarm, in this schedule and every later one.
//! 1. **Flood.** Every origin pipelines maximum-value `SET`s to keys one owner holds, and one
//!    client of each origin [`QUEUE_MAX_SETS`] of them and then small ones, past its queue's byte
//!    mark. Once every frame is parsed, while the origins' pairs still hold or wait on them,
//!    `proto-max-bulk-len` is lowered to 1mb from the owner.
//! 2. **Rename.** Under 1mb, read at the origin, two clients of one origin build a maximum string
//!    by `APPEND`s of 1 MiB, give it a deadline and `RENAME` it to a key of `MAX_KEY_LEN` bytes
//!    the owner holds: two program frames of the largest shape, past every frame the parser now
//!    admits, sent with the owner held until the origin's pair toward it holds both or a waiter.
//! 3. **Publish.** Under 16mb again, two cells publish maximum messages to each other's
//!    channels, a pattern subscriber on every cell, and the key is lowered to 1mb from the third
//!    cell while the publishes are parked.
//! 4. **Grant.** Under 16mb again, with the owner held, two maximum `SET`s of one origin fill its
//!    pair toward the owner, a third waits, and `SET`s of 1 B and of 1 MiB follow it, each sent
//!    once the pair moved for the last; then the owner runs.
//!
//! The seed draws the owner, the origin of the rename, the publishes, the grant and the mark, the
//! flood's clients and the stalls of every cell while the flood and the publishes send. A held
//! cell is the schedule's stall, not the seed's: the scheduler does not step it, and steps every
//! other cell each step, until the window's reading.
//!
//! The oracles. F1: after every iteration, each directed pair's request bytes, both lanes, stand
//! at most 3 × Fmax (ADR-0212 D7), Fmax computed here from `limits` at the largest
//! `proto-max-bulk-len` the run sets: the larger of the parser's frame bound and the largest
//! program frame, plus the codec's per-op overhead; and every cell's queue high water at most its
//! byte mark less one and the largest frame sent so far (ADR-0229 D7), computed here from the
//! bytes each client sent.
//! F4: a schedule ends when every client holds every reply and every subscriber every message;
//! cells that make no progress for
//! [`QUIET_STEPS`] steps while any is owed are quiescent with a client that reads all it is sent
//! still waiting: red, read at each end and at each wait for a schedule's frames to be parsed.
//! Every reply that is an error is red.
//! ADR-0212 A2's rows: F9, in the rename schedule alone, a waiter on the origin's pair while it
//! holds less than two maximum values; F10, a grant client reading its reply at an earlier step
//! than an older waiter's; F11, a fan leg any cell refused (ADR-0192 D3: a leg never waits).
//! Engagement, read once a run is green: a pair at two maximum frames, a waiter in a pair's FIFO,
//! the queue at its mark, a buffer delivered after a disarm and kept, a stop and its resume, each
//! lowering under parked frames, the rename's program frame on its
//! pair, both puts on the held pair under a 1mb origin, each later grant frame sent behind a
//! waiter, and a fan leg in flight beside a general lane past `k × Fmax`; a clause no schedule
//! reached is `VACUOUS`.

use std::os::fd::RawFd;
use std::rc::Rc;

use inf_alloc::BufferPool;
use inf_fabric::{Mesh, MeshConfig};
use inf_foundation::rng::{Entropy, SplitMix64};
use inf_foundation::time::{Clock as _, Nanos, VirtualClock};
use inf_foundation::{CellId, hash64};
use inf_runtime::{CellLoop, LoopConfig};
use inf_server::limits::CONN_QUEUE_BYTES_HIGH_WATER;
use inf_server::{NodeInfo, NoopObserver, ServerPlane, StdSegmentFs};
use inf_store::{KeyspaceSeed, SlotRouter, StoreConfig};

use crate::driver::{Clause, Violations};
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
/// The queue client's maximum `SET`s, then its small ones, some 104 MB.
const QUEUE_MAX_SETS: usize = 6;
const SMALL_SETS: usize = 48;
const SMALL_VALUE_BYTES: usize = 64 << 10;
/// The pipelines each publishing cell sends, each of two publishes.
const PUBLISHERS_PER_CELL: usize = 4;
const PUBLISHES_PER_PIPELINE: usize = 2;
/// The mark schedule: its client's `SET`s, their values' size, and the steps the owner is held.
/// A receive buffer completes some 255 of them, sixteen reach the byte mark, and the pipeline is
/// more than two buffers, so its end arrives only after the receive re-armed.
const MARK_SETS: usize = 640;
const MARK_VALUE_BYTES: usize = 64 << 10;
const MARK_HELD_STEPS: usize = 64;
/// Buffers of a connection the net delivers after its receive disarms.
const LATE_BUFFERS: u32 = 1;
const LOWERED: &[u8] = b"1mb";
/// `LOWERED` as `CONFIG GET` answers it, in bytes.
const LOWERED_BULK_BYTES: &[u8] = b"1048576";
const DEFAULT_KEY: &[u8] = b"16mb";
/// The rename source's deadline: one virtual hour, past any schedule's hang bound, so the put
/// carries it and the key lives through the run.
const DEADLINE_MS: &[u8] = b"3600000";
/// F9's bar and F10's first window: two maximum values. A put or a `SET` carries its whole value,
/// so two are above it and one below; the simulator's own, never the server's `Fmax`.
const TWO_VALUES: u64 = 2 * VALUE_MAX as u64;
/// The grant schedule's clients, oldest first, and their `SET`s' values: two maximum frames, the
/// waiter behind them, and two later frames of different sizes.
const GRANT_LABELS: [&str; 5] =
    ["grant.full.0", "grant.full.1", "grant.waiter", "grant.later.0", "grant.later.1"];
const GRANT_VALUE_BYTES: [usize; 5] = [VALUE_MAX, VALUE_MAX, VALUE_MAX, 1, 1 << 20];
/// F10's pairs, a later frame and an older waiter of its pair, as indices of [`GRANT_LABELS`].
const GRANT_ORDER: [(usize, usize); 3] = [(3, 2), (4, 2), (4, 3)];

/// `Fmax` (ADR-0212 D7) at the largest key this run sets, 16mb: the larger of the parser's frame
/// bound and the largest program frame, plus the codec's per-op overhead. Computed here from the
/// limits, not by the server's function: its plants are the server's.
const fn frame_bytes_max_at_default() -> u64 {
    let frame = inf_wire::ParserLimits::for_bulk_cap(inf_wire::DEFAULT_MAX_BULK_BYTES);
    let program = inf_server::limits::PROGRAM_FRAME_BYTES_MAX;
    let largest = if frame.max_frame_bytes > program { frame.max_frame_bytes } else { program };
    (largest + inf_fabric::limits::APPLY_FRAME_OVERHEAD_BYTES_MAX) as u64
}

/// A pair's capacity at 16mb, `k × Fmax` with `k` = 2 (ADR-0212 D7): a general lane holds no
/// more, so a pair past it holds a fan leg its general lane would not fit (F11's engagement).
const PAIR_CAPACITY_AT_DEFAULT: u64 = 2 * frame_bytes_max_at_default();
/// F1's pair bound: `k × Fmax` and the one frame an empty account admits past it.
const PAIR_BYTES_BOUND: u64 = PAIR_CAPACITY_AT_DEFAULT + frame_bytes_max_at_default();
/// The flat bytes a queue is charged for one frame `wire` (ADR-0229 D7): an argument count, an
/// end offset an argument, and the arguments. Read from the bytes a client sends, so the bound
/// shares no code with the queue's account.
fn flat_bytes(wire: &[u8]) -> u64 {
    let line = |at: usize| {
        let end = at + wire[at..].iter().position(|&b| b == b'\r').expect("a header line");
        let digits = std::str::from_utf8(&wire[at + 1..end]).expect("digits");
        (digits.parse::<usize>().expect("a length"), end + 2)
    };
    let (argc, mut at) = line(0);
    let mut bytes = 4 + 4 * argc;
    for _ in 0..argc {
        let (length, start) = line(at);
        bytes += length;
        at = start + length + 2;
    }
    bytes as u64
}

type Plane = ServerPlane<NoopObserver, StdSegmentFs>;

/// The schedules, and the index of the one that runs first, beside the four its arrays name.
const SCHEDULES: usize = 5;
const MARK: usize = 4;

/// What a schedule reached: the engagement clauses and F1's readings.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct Reached {
    /// The highest pair reading of each schedule, in bytes.
    pub pair_peak: [u64; SCHEDULES],
    /// Steps a pair's FIFO held a waiter, each schedule's: the flood's is where its waiters' head
    /// is woken, the reading the wake plant takes away.
    pub fifo_waits: [u64; SCHEDULES],
    /// The highest queue high water of any cell.
    pub queue_peak: u64,
    /// The mark schedule's queue high water, and the buffers the net delivered after a disarm.
    pub mark_peak: u64,
    pub late_buffers: u64,
    /// The mark schedule's reader stops, the most bytes one kept, and the resume passes, its cells
    /// summed (the most, the highest).
    pub stops: u64,
    pub stash_peak: u64,
    pub resume_passes: u64,
    /// Lowerings sent while a pair held or waited on frames: the flood's and the publish's.
    pub lowered_parked: [bool; 2],
    /// Steps the schedules took, each.
    pub steps: [u64; SCHEDULES],
    /// Fan legs the cells' reserves refused, summed at the run's end: derived never.
    pub legs_refused: u64,
    /// Whether the rename's origin answered `CONFIG GET proto-max-bulk-len` with 1mb before its
    /// window: the one key under which a floor short of two program frames reads apart.
    pub origin_lowered: bool,
    /// Iterations at which the rename's pair held two maximum values, its owner held.
    pub floor_stalled: u64,
    /// Whether the grant's pair read a waiter when each later frame was sent.
    pub later_behind_waiter: [bool; 2],
    /// Whether every grant client read its reply.
    pub grant_replied: bool,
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
    /// The scheduler step at which it read its last whole frame (F10's reading).
    replied_at: u64,
    /// The replies of 64 bytes or fewer, in order.
    small: Vec<Vec<u8>>,
}

/// Which cells a scheduler step runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Stalls {
    /// Every cell unless the seed stalls it, up to [`STALL_STEPS_MAX`] steps at a time.
    Seeded,
    /// Every cell.
    Off,
    /// Every cell but this one, which the schedule holds (ADR-0212 A2.1): no frame it holds is
    /// answered while the window lasts, and the others run every step, so the window's reading
    /// never waits on the seed's stalls.
    Held(usize),
}

/// A directed pair, origin to owner, that F9 reads after every iteration of its schedule.
#[derive(Debug, Clone, Copy)]
struct Floor {
    origin: usize,
    owner: usize,
}

/// F4's reading: the counters [`Run::progress`] reads, unchanged for [`QUIET_STEPS`] steps in a
/// row, are quiescence.
struct Quiet {
    last: [u64; 4],
    steps: u64,
}

impl Quiet {
    fn new(run: &Run) -> Quiet {
        Quiet { last: run.progress(), steps: 0 }
    }

    /// Reads the counters after a step: whether they have stood for [`QUIET_STEPS`] steps.
    fn still(&mut self, run: &Run) -> bool {
        let now = run.progress();
        self.steps = if now == self.last { self.steps + 1 } else { 0 };
        self.last = now;
        self.steps >= QUIET_STEPS
    }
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
    /// The flat bytes of the largest frame any client sent so far: the queue bound's frame.
    frame_max: u64,
    /// The pair F9 reads, set for the rename schedule alone: elsewhere a clean pair shows a
    /// waiter below the bar between a settle and its head's restage.
    floor: Option<Floor>,
    floor_red: bool,
}

fn boot(seed: u64) -> Run {
    let clock = Rc::new(VirtualClock::default());
    clock.advance(Nanos(1));
    let cells = Mesh::new(CELLS, MeshConfig::default()).into_iter().enumerate();
    let built = cells.map(|(index, fabric)| {
        let cell = u16::try_from(index).expect("a u16 cell");
        let net = CellNet::new(cell, seed, Plant::None);
        net.borrow_mut().deliver_whole();
        net.borrow_mut().deliver_after_disarm(LATE_BUFFERS);
        let (node, admission) = NodeInfo::try_default().expect("fixture cache allocation");
        let node = Rc::new(node);
        node.rng_state.set(seed ^ (0x5EB1_0000 + u64::from(cell)));
        let (mut plane, serve_mark, timers, executor) = Plane::new(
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
        crate::dispatch_path::arm(&mut plane, seed, clock.now(), cell);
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
        frame_max: 0,
        floor: None,
        floor_red: false,
    }
}

fn cell_id(cell: usize) -> CellId {
    CellId(u16::try_from(cell).expect("a u16 cell"))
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
    let mut names = (0u32..).map(|n| format!("{stem}:{n}").into_bytes());
    names.find(|name| router.cell_of(SlotRouter::slot_of(name)) == cell_id(owner)).expect("a name")
}

/// A key of `MAX_KEY_LEN` bytes `owner` holds, named from `stem`: the longest a put carries.
fn longest_owned_by(owner: usize, stem: &str) -> Vec<u8> {
    let router = SlotRouter::new_contiguous(CELLS);
    let mut names = (0u32..).map(|n| {
        let mut name = format!("{stem}:{n}:").into_bytes();
        name.resize(inf_store::MAX_KEY_LEN, b'k');
        name
    });
    names.find(|name| router.cell_of(SlotRouter::slot_of(name)) == cell_id(owner)).expect("a name")
}

impl Run {
    /// One scheduler step: each cell `stalls` lets run takes one iteration; then the clients
    /// read, F1 reads every pair and queue, and F9 its pair.
    fn step(&mut self, stalls: Stalls) {
        self.step += 1;
        self.reached.steps[self.schedule] += 1;
        let Run { cells, rng, .. } = self;
        for (index, cell) in cells.iter_mut().enumerate() {
            let runs = match stalls {
                Stalls::Seeded => {
                    if cell.stalled == 0 && rng.next_u64().is_multiple_of(16) {
                        cell.stalled = 1 + rng.next_u64() % STALL_STEPS_MAX;
                    }
                    let runs = cell.stalled == 0;
                    cell.stalled = cell.stalled.saturating_sub(1);
                    runs
                }
                Stalls::Off => {
                    cell.stalled = 0;
                    true
                }
                Stalls::Held(held) => {
                    cell.stalled = 0;
                    index != held
                }
            };
            if runs {
                cell.reactor.run_iteration(&mut cell.plane).expect("sim iteration");
            }
        }
        self.clock.advance(Nanos(STEP_NS));
        self.read_clients();
        self.read_accounts();
        self.read_floor(stalls);
    }

    /// The origin's pair toward `owner`: its bytes, both lanes, and its FIFO's waiters.
    fn pair(&self, origin: usize, owner: usize) -> (u64, u32) {
        self.cells[origin].plane.pair_bytes_for_sim(cell_id(owner))
    }

    /// F9 (ADR-0212 A2.1) after an iteration of the rename schedule: a program frame waits on its
    /// pair while the pair holds less than two maximum values, red once. Engagement: the
    /// iterations at which the pair held two, its owner held.
    fn read_floor(&mut self, stalls: Stalls) {
        let Some(Floor { origin, owner }) = self.floor else {
            return;
        };
        let (bytes, waiters) = self.pair(origin, owner);
        if stalls == Stalls::Held(owner) && bytes >= TWO_VALUES {
            self.reached.floor_stalled += 1;
        }
        if waiters > 0 && bytes < TWO_VALUES && !self.floor_red {
            self.floor_red = true;
            let step = self.step;
            self.violations.push(
                Clause::here(),
                format!(
                    "pair.floor: cell {origin} -> {owner} holds {bytes} B and {waiters} waiting at \
                 step {step}, below two maximum values = {TWO_VALUES} B"
                ),
            );
        }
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
                    self.violations
                        .push(Clause::here(), format!("{label} step {step}: error reply {text:?}"));
                }
                if length <= 64 {
                    client.small.push(frame.to_vec());
                }
                client.received += 1;
                client.replied_at = self.step;
                client.rx.drain(..length);
            }
        }
    }

    /// F1 after an iteration: each directed pair's bytes and each cell's queue high water against
    /// their bounds, each red once a run; and the engagement readings.
    fn read_accounts(&mut self) {
        let step = self.step;
        // F1's queue bound: a frame is queued only below the mark, so at most the mark less one
        // and that frame.
        let queue_bound = CONN_QUEUE_BYTES_HIGH_WATER - 1 + self.frame_max;
        for (origin, cell) in self.cells.iter().enumerate() {
            for peer in (0..CELLS).filter(|&peer| usize::from(peer) != origin) {
                let (bytes, waiters) = cell.plane.pair_bytes_for_sim(CellId(peer));
                let peak = &mut self.reached.pair_peak[self.schedule];
                *peak = (*peak).max(bytes);
                self.reached.fifo_waits[self.schedule] += u64::from(waiters > 0);
                if bytes > PAIR_BYTES_BOUND && !self.pair_red {
                    self.pair_red = true;
                    self.violations.push(
                        Clause::here(),
                        format!(
                            "pair.bound: cell {origin} -> {peer} holds {bytes} B at step {step}, \
                         past 3 x Fmax = {PAIR_BYTES_BOUND} B"
                        ),
                    );
                }
            }
            let queue = cell.node.conn_queue_bytes_max.get();
            self.reached.queue_peak = self.reached.queue_peak.max(queue);
            if queue > queue_bound && !self.queue_red {
                self.queue_red = true;
                self.violations.push(
                    Clause::here(),
                    format!(
                        "queue.bound: cell {origin}'s queue high water {queue} B at step {step}, \
                     past the mark less one and the largest frame sent = {queue_bound} B"
                    ),
                );
            }
        }
    }

    /// A client on `cell`, accepted: the steps run unstalled.
    fn connect(&mut self, cell: usize, label: String) -> usize {
        let fd = self.cells[cell].net.borrow_mut().connect();
        let (rx, small) = (Vec::new(), Vec::new());
        let client = Client { label, cell, fd, rx, owed: 0, received: 0, replied_at: 0, small };
        self.clients.push(client);
        self.clients.len() - 1
    }

    /// Sends `commands` on `client` as one pipeline, each owed one reply.
    fn send(&mut self, client: usize, commands: &[Vec<u8>]) {
        let Client { cell, fd, owed, .. } = &mut self.clients[client];
        *owed += commands.len();
        let largest = commands.iter().map(|command| flat_bytes(command)).max();
        self.frame_max = self.frame_max.max(largest.unwrap_or(0));
        let mut net = self.cells[*cell].net.borrow_mut();
        commands.iter().for_each(|command| net.client_send(*fd, command));
    }

    fn owed(&self) -> usize {
        self.clients.iter().map(|client| client.owed.saturating_sub(client.received)).sum()
    }

    /// Whether every client's bytes on `cells` reached their server and none waits in a stopped
    /// reader: every frame parsed.
    fn parsed(&self, cells: &[usize]) -> bool {
        cells.iter().all(|&cell| self.unparsed(cell) == 0)
    }

    /// The bytes sent to `cell` that it has not parsed: undelivered, or kept by its readers.
    fn unparsed(&self, cell: usize) -> usize {
        let Cell { net, plane, .. } = &self.cells[cell];
        net.borrow().pending_bytes() + plane.kept_bytes_for_sim()
    }

    /// Whether a pair from one of `origins` toward one of `owners` holds or waits on frames.
    fn parked(&self, origins: &[usize], owners: &[usize]) -> bool {
        origins.iter().any(|&origin| {
            owners.iter().filter(|&&owner| owner != origin).any(|&owner| {
                let (bytes, waiters) = self.pair(origin, owner);
                bytes > 0 || waiters > 0
            })
        })
    }

    /// What moves while any is owed: bytes clients read and hold, bytes not yet parsed, pair
    /// bytes and suspended work.
    fn progress(&self) -> [u64; 4] {
        let read = self.clients.iter().map(|c| (c.received + c.rx.len()) as u64).sum();
        let pending = (0..self.cells.len()).map(|cell| self.unparsed(cell) as u64).sum();
        let suspended = self.cells.iter().map(|c| c.plane.suspended() as u64).sum();
        let mut pairs = 0;
        for (origin, cell) in self.cells.iter().enumerate() {
            for peer in (0..CELLS).filter(|&peer| usize::from(peer) != origin) {
                pairs += cell.plane.pair_bytes_for_sim(CellId(peer)).0;
            }
        }
        [read, pending, pairs, suspended]
    }

    /// Steps under `stalls` until `done`, within the hang bound; false, red, if it never is.
    /// Under the seed's stalls the wait reads F4's quiescence as [`Run::settle`] does: a stall
    /// lasts at most [`STALL_STEPS_MAX`] steps and a fresh one starts at odds of 1 in 16 a step,
    /// so [`QUIET_STEPS`] still steps give every cell thousands of iterations. A held cell has
    /// steps enabled, so a window that holds one reads the hang bound alone.
    fn drive_until(&mut self, what: &str, stalls: Stalls, done: impl Fn(&Run) -> bool) -> bool {
        let (start, mut quiet) = (self.step, Quiet::new(self));
        while !done(self) {
            if self.step - start >= SCHEDULE_STEPS_MAX {
                self.violations
                    .push(Clause::here(), format!("hang.{what}: not reached past the bound"));
                return false;
            }
            self.step(stalls);
            let still = quiet.still(self);
            if still && stalls == Stalls::Seeded && self.owed() > 0 {
                self.quiescent(what);
                return false;
            }
        }
        true
    }

    /// F4: unstalled steps until nothing is owed. Cells that make no progress for
    /// [`QUIET_STEPS`] while a client waits are quiescent: red, with the client named.
    fn settle(&mut self, what: &str) {
        let (start, mut quiet) = (self.step, Quiet::new(self));
        while self.owed() > 0 {
            if self.step - start >= SCHEDULE_STEPS_MAX {
                self.violations.push(
                    Clause::here(),
                    format!("hang.{what}: {} frames owed past the bound", self.owed()),
                );
                return;
            }
            self.step(Stalls::Off);
            if quiet.still(self) {
                self.quiescent(what);
                return;
            }
        }
    }

    /// F4's red: no step enabled while a client waits, the first waiting client named.
    fn quiescent(&mut self, what: &str) {
        let waiting = self.clients.iter().find(|c| c.owed > c.received);
        let label = waiting.map_or("none", |client| client.label.as_str());
        let (owed, step) = (self.owed(), self.step);
        self.violations.push(
            Clause::here(),
            format!(
                "quiescence.{what}: at step {step} no step enabled for {QUIET_STEPS} steps, \
             {owed} frames owed, {label} still waiting"
            ),
        );
    }

    /// Connects `labels` clients, then runs the steps that accept them.
    fn accept(&mut self, wanted: &[(usize, String)]) -> Vec<usize> {
        let clients: Vec<usize> =
            wanted.iter().map(|(cell, label)| self.connect(*cell, label.clone())).collect();
        (0..64).for_each(|_| self.step(Stalls::Off));
        clients
    }

    /// `CONFIG SET proto-max-bulk-len <key>` from `client`.
    fn set_key(&mut self, client: usize, key: &[u8]) {
        self.send(client, &[wire(&[b"CONFIG", b"SET", b"proto-max-bulk-len", key])]);
    }

    /// Whether `client`'s cell answers `CONFIG GET proto-max-bulk-len` with `bytes`, settled.
    fn key_reads(&mut self, client: usize, bytes: &[u8]) -> bool {
        self.send(client, &[wire(&[b"CONFIG", b"GET", b"proto-max-bulk-len"])]);
        self.settle("key-read");
        self.clients[client].small.last() == Some(&wire(&[b"proto-max-bulk-len", bytes]))
    }
}

/// Schedule 0: one client's frames of one size cross its queue's byte mark while the owner of
/// their key is held; then the owner runs and every reply comes back.
fn mark(run: &mut Run, origin: usize, owner: usize) {
    run.schedule = MARK;
    let client = run.accept(&[(origin, "mark".to_string())])[0];
    let set = wire(&[b"SET", &owned_by(owner, "mark"), &vec![b'm'; MARK_VALUE_BYTES]]);
    run.send(client, &vec![set; MARK_SETS]);
    (0..MARK_HELD_STEPS).for_each(|_| run.step(Stalls::Held(owner)));
    run.reached.mark_peak = run.reached.queue_peak;
    run.reached.late_buffers =
        run.cells.iter().map(|cell| cell.net.borrow().late_delivered()).sum();
    run.settle("mark");
    let nodes = || run.cells.iter().map(|cell| &cell.node);
    let stops = nodes().map(|node| node.conn_stops.get()).sum();
    let stash_peak = nodes().map(|node| node.conn_stash_bytes_max.get()).max().unwrap_or(0);
    let resume_passes = nodes().map(|node| node.resume_passes.get()).sum();
    run.reached = Reached { stops, stash_peak, resume_passes, ..run.reached };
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
            pipeline.extend((1..QUEUE_MAX_SETS).map(|_| wire(&[b"SET", &key, &value])));
            for n in 0..SMALL_SETS {
                let small_key = owned_by(owner, &format!("{label}.{n}"));
                pipeline.push(wire(&[b"SET", &small_key, &small]));
            }
        } else {
            pipeline.push(wire(&[b"SET", &key, &value]));
        }
        run.send(client, &pipeline);
    }
    // F4 at the parse wait, as at the schedule's end: a head that no step wakes keeps its frame
    // charged to its connection's queue, past the byte mark, so its connection is never read
    // again and the wait is where no step is enabled.
    if !run.drive_until("flood-parse", Stalls::Seeded, |run| run.parsed(&origins)) {
        return;
    }
    run.reached.lowered_parked[0] = run.parked(&origins, &[owner]);
    run.set_key(clients[0], LOWERED);
    run.settle("flood");
}

/// One rename client's pipeline: a maximum string built at `origin` by `APPEND`s of 1 MiB, given
/// a deadline, renamed to a key of `MAX_KEY_LEN` bytes `owner` holds, and its length read there.
/// `RENAME` of a key the origin owns sends the owner one op, the put of the value, its deadline
/// and the target, the largest program frame; `RENAMENX` would first read the target's existence
/// from the held owner.
fn rename_pipeline(label: &str, origin: usize, owner: usize) -> Vec<Vec<u8>> {
    let source = owned_by(origin, &format!("{label}.source"));
    let target = longest_owned_by(owner, &format!("{label}.target"));
    let chunk = vec![b'r'; 1 << 20];
    let mut pipeline = Vec::new();
    let mut built = 0;
    while built < VALUE_MAX {
        let length = chunk.len().min(VALUE_MAX - built);
        pipeline.push(wire(&[b"APPEND", &source, &chunk[..length]]));
        built += length;
    }
    pipeline.push(wire(&[b"PEXPIRE", &source, DEADLINE_MS]));
    pipeline.push(wire(&[b"RENAME", &source, &target]));
    pipeline.push(wire(&[b"STRLEN", &target]));
    pipeline
}

/// Schedule 2: under 1mb, read at `origin` first, two clients of `origin` build maximum strings
/// and rename them to keys `owner` holds, the owner held from their first send until the origin's
/// pair toward it holds both puts or a waiter; then the schedule settles, and each client reads
/// its moved string's length back. F9 reads the pair after every iteration of the schedule.
fn rename(run: &mut Run, origin: usize, owner: usize) {
    run.schedule = 1;
    run.floor = Some(Floor { origin, owner });
    let probe = run.accept(&[(origin, format!("rename.probe.{origin}"))])[0];
    run.reached.origin_lowered = run.key_reads(probe, LOWERED_BULK_BYTES);
    let wanted: Vec<_> = (0..2).map(|n| (origin, format!("rename.{origin}.{n}"))).collect();
    let clients = run.accept(&wanted);
    for &client in &clients {
        let pipeline = rename_pipeline(&run.clients[client].label, origin, owner);
        run.send(client, &pipeline);
    }
    let window = |run: &Run| {
        let (bytes, waiters) = run.pair(origin, owner);
        bytes >= TWO_VALUES || waiters > 0
    };
    if run.drive_until("rename-window", Stalls::Held(owner), window) {
        run.settle("rename");
    }
    run.floor = None;
    let moved = format!(":{VALUE_MAX}\r\n").into_bytes();
    for &client in &clients {
        let Client { label, small, .. } = &run.clients[client];
        if small.last() != Some(&moved) {
            let read = small.last().map(|reply| String::from_utf8_lossy(reply).into_owned());
            run.violations.push(
                Clause::here(),
                format!("rename.moved: {label} read {read:?} for the length"),
            );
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
    // Every message twice: a class with no limit has the engine's own, which they pass (ADR-0249
    // D10).
    let messages = 2 * PUBLISHERS_PER_CELL * PUBLISHES_PER_PIPELINE;
    let class = format!("pubsub {} 0 0", 2 * messages * MESSAGE_BYTES);
    let limit: &[u8] = b"client-output-buffer-limit";
    run.send(config, &[wire(&[b"CONFIG", b"SET", limit, class.as_bytes()])]);
    run.set_key(config, DEFAULT_KEY);
    run.settle("publish-config");
    let wanted: Vec<_> = (0..usize::from(CELLS)).map(|c| (c, format!("subscriber.{c}"))).collect();
    let subscribers = run.accept(&wanted);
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
    if !run.drive_until("publish-parse", Stalls::Seeded, |run| run.parsed(&cells)) {
        return;
    }
    run.reached.lowered_parked[1] = run.parked(&cells, &cells);
    run.set_key(config, LOWERED);
    run.settle("publish");
}

/// Schedule 4, the grant: under 16mb, set and settled before the hold, since the publish
/// schedule's fan legs ride the same pairs, `origin`'s pair toward `owner` with the owner held.
/// Two maximum `SET`s fill the pair; once it holds both, a third, the waiter; once the pair reads
/// a waiter, a `SET` of 1 B, and once the pair's bytes or waiters rise, one of 1 MiB; once they
/// rise again, the owner runs and the schedule settles. Then F10 reads the replies' steps.
fn grant(run: &mut Run, origin: usize, owner: usize) {
    run.schedule = 3;
    let config = run.accept(&[(origin, "grant.config".to_string())])[0];
    run.set_key(config, DEFAULT_KEY);
    run.settle("grant-config");
    let clients = run.accept(&GRANT_LABELS.map(|label| (origin, label.to_string())));
    let send = |run: &mut Run, n: usize| {
        let (key, value) = (owned_by(owner, GRANT_LABELS[n]), vec![b'g'; GRANT_VALUE_BYTES[n]]);
        run.send(clients[n], &[wire(&[b"SET", &key, &value])]);
    };
    let held = Stalls::Held(owner);
    send(run, 0);
    send(run, 1);
    if !run.drive_until("grant-full", held, |run| run.pair(origin, owner).0 >= TWO_VALUES) {
        return;
    }
    send(run, 2);
    if !run.drive_until("grant-waiter", held, |run| run.pair(origin, owner).1 > 0) {
        return;
    }
    for later in 0..2 {
        let (bytes, waiters) = run.pair(origin, owner);
        run.reached.later_behind_waiter[later] = waiters > 0;
        send(run, 3 + later);
        let rose = |run: &Run| {
            let (now_bytes, now_waiters) = run.pair(origin, owner);
            now_bytes > bytes || now_waiters > waiters
        };
        if !run.drive_until(GRANT_LABELS[3 + later], held, rose) {
            return;
        }
    }
    run.settle("grant");
    run.read_grant(&clients);
}

impl Run {
    /// F10 (ADR-0212 A2.1) once the grant settled: a later frame's reply read at an earlier step
    /// than an older waiter's of its pair is red; equal steps are green. Reply order is staging
    /// order here: the owner answers memory-namespace `SET`s in the order it drains them, one
    /// pair's frames drain in send order, and none is deferred at the owner.
    fn read_grant(&mut self, clients: &[usize]) {
        let replied = clients.iter().all(|&client| {
            let Client { owed, received, .. } = self.clients[client];
            received >= owed
        });
        self.reached.grant_replied = replied;
        if !replied {
            return;
        }
        let at = clients.iter().map(|&client| self.clients[client].replied_at).collect::<Vec<_>>();
        for (later, older) in GRANT_ORDER {
            if at[later] < at[older] {
                let (later_label, older_label) = (GRANT_LABELS[later], GRANT_LABELS[older]);
                self.violations.push(
                    Clause::here(),
                    format!(
                        "pair.grant: {later_label} read its reply at step {}, before \
                     {older_label}, an older waiter of its pair, at step {}",
                        at[later], at[older]
                    ),
                );
            }
        }
    }

    /// The engagement clauses, read once a run is green: a plant may take them away.
    fn vacuous(&mut self) {
        if !self.violations.is_empty() {
            return;
        }
        let reached = self.reached;
        let mark = CONN_QUEUE_BYTES_HIGH_WATER;
        let floor = reached.origin_lowered && reached.floor_stalled > 0;
        let grant = reached.later_behind_waiter == [true; 2] && reached.grant_replied;
        for (clause, engaged) in [
            ("pair-at-two-frames", reached.pair_peak[0] >= TWO_VALUES),
            ("fifo-waiter", reached.fifo_waits[0] > 0),
            ("queue-at-mark", reached.mark_peak >= mark),
            ("buffer-after-disarm", reached.late_buffers > 0),
            ("reader-stopped-twice", reached.stops > 1),
            ("bytes-kept-past-the-stop", reached.stash_peak > 0),
            ("resume-pass", reached.resume_passes > 0),
            ("lowered-under-parked-flood", reached.lowered_parked[0]),
            ("program-frame-on-pair", reached.pair_peak[1] >= VALUE_MAX as u64),
            ("lowered-under-parked-publish", reached.lowered_parked[1]),
            ("two-program-frames-stalled", floor),
            ("later-behind-waiter", grant),
            ("fan-leg-beside-full-lane", reached.pair_peak[2] > PAIR_CAPACITY_AT_DEFAULT),
        ] {
            if !engaged {
                let text = format!("VACUOUS request-bytes: {clause} — reached by no step");
                self.violations.push(Clause::named(clause), text);
            }
        }
    }
}

#[must_use]
pub fn run_request_bytes_scenario(seed: u64) -> RequestBytesReport {
    let mut run = boot(seed);
    let owner = (run.rng.next_u64() % u64::from(CELLS)) as usize;
    let other = (owner + 1 + (run.rng.next_u64() % 2) as usize) % usize::from(CELLS);
    mark(&mut run, other, owner);
    if run.violations.is_empty() {
        flood(&mut run, owner);
    }
    if run.violations.is_empty() {
        rename(&mut run, other, owner);
    }
    if run.violations.is_empty() {
        publish(&mut run, other, owner);
    }
    if run.violations.is_empty() {
        grant(&mut run, other, owner);
    }
    // F11, the publish fan's reserve (ADR-0192 D3, ADR-0212 D7): a leg never waits, on a credit
    // or on bytes a general op holds, so no cell's count of refused legs moves.
    let legs_refused = run.cells.iter().map(|c| c.node.fabric_reserve_refused_cell.get()).sum();
    run.reached.legs_refused = legs_refused;
    if legs_refused > 0 {
        run.violations
            .push(Clause::here(), format!("fan.reserve: {legs_refused} fan legs found no room"));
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
