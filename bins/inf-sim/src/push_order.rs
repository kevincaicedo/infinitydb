//! `m45-push-order`: the subscribe family under a delayed fabric (ADR-0218 D1).
//!
//! One node of [`CELLS`] cells runs [`EPISODES`] episodes. In each, subscribers pipeline the
//! family beside a `GET`, a `PUBLISH` or each other, and one publisher publishes to two names of
//! one owner, in order, all through. The seed stalls cells: a stalled cell runs no iteration, so
//! what its peers sent it waits in its rings and is drained at once.
//!
//! The oracle is the eight properties of the push-order model, read from each subscriber's wire,
//! its commands and the steps the publisher's commands were sent. Of the node it reads the
//! registries' bytes once every connection is closed, and the engagement clauses read its counters
//! and reserved sets. A subscription whose window overlaps another's of the name on its cell may be
//! confirmed before the owner knows the cell (ADR-0185 C4.6), so the properties that take a publish
//! as reaching it do not judge a publish sent before the other window's confirmation is read:
//! `excluded_c46` counts those publishes. The overlap is taken from the send of the command, not
//! its dispatch, so it covers every such window and some that are none.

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

const CELLS: u16 = 3;
const EPISODES: u64 = 24;
const STEP_NS: u64 = 10_000;
/// Steps after which an episode's unanswered commands are a red.
const EPISODE_STEPS_MAX: u64 = 4_000;
/// Rounds of every cell in which nothing the node owes is left unsent.
const SETTLE_ROUNDS: usize = 64;
/// Iterations of a subscriber's cell after a publish's count in which its push is on the wire.
const PUSH_ITERATIONS: u64 = 4;
/// A stall's longest, in steps.
const STALL_STEPS_MAX: u64 = 64;
/// Publishes sent and not yet counted, at most: they overlap every step of a window.
const PUBLISHES_IN_FLIGHT_MAX: usize = 24;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Name {
    N,
    M,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Command {
    Get,
    Subscribe(Name),
    Unsubscribe(Name),
    Publish,
}

use Command::{Get, Publish, Subscribe, Unsubscribe};
use Name::{M, N};

/// One subscriber's two pipelines, the second sent once the first is answered; a RESP2 connection
/// that is subscribed runs no `GET` and no `PUBLISH`.
struct Program {
    resp3_only: bool,
    /// Names of the same owner ahead of `n` in its `SUBSCRIBE`: past a connection's window of 32
    /// deltas, the last leaves once the first are acknowledged.
    fillers: usize,
    first: &'static [Command],
    second: &'static [Command],
}

const PROGRAMS: [Program; 7] = [
    Program { resp3_only: false, fillers: 40, first: &[Subscribe(N)], second: &[] },
    Program { resp3_only: false, fillers: 0, first: &[Get, Subscribe(N)], second: &[] },
    Program {
        resp3_only: false,
        fillers: 0,
        first: &[Subscribe(M), Subscribe(N)],
        second: &[Unsubscribe(N)],
    },
    Program { resp3_only: false, fillers: 0, first: &[Publish, Subscribe(N)], second: &[] },
    Program { resp3_only: true, fillers: 0, first: &[Subscribe(N)], second: &[Publish, Get] },
    Program { resp3_only: true, fillers: 0, first: &[Subscribe(N), Get], second: &[] },
    Program {
        resp3_only: true,
        fillers: 0,
        first: &[Subscribe(N)],
        second: &[Get, Unsubscribe(N)],
    },
];

/// What a connection's wire carries.
#[derive(PartialEq, Eq, Debug)]
enum Frame {
    Nil,
    Count,
    Confirmed { verb: String, name: Vec<u8> },
    Message { name: Vec<u8>, payload: String },
    Other(String),
}

/// The bytes of the first whole frame of `buf`: nested aggregates are a count of elements owed.
fn frame_len(buf: &[u8]) -> Option<usize> {
    let (mut at, mut owed) = (0usize, 1usize);
    while owed > 0 {
        let line = buf[at..].windows(2).position(|pair| pair == b"\r\n")?;
        let head = buf[at];
        let count = std::str::from_utf8(&buf[at + 1..at + line]).ok()?.parse::<i64>();
        let count = usize::try_from(count.unwrap_or(0)).unwrap_or(0);
        let nil = buf[at..].starts_with(b"$-1");
        at += line + 2;
        owed -= 1;
        match head {
            b'$' if !nil => at += count + 2,
            b'*' | b'>' => owed += count,
            b'%' => owed += 2 * count,
            _ => {}
        }
        if at > buf.len() || (owed > 0 && at == buf.len()) {
            return None;
        }
    }
    Some(at)
}

fn classify(raw: &[u8]) -> Frame {
    let text = String::from_utf8_lossy(raw);
    let lines: Vec<&str> = text.split("\r\n").collect();
    match (raw[0], lines.as_slice()) {
        (b'_', _) | (b'$', ["$-1", ..]) => Frame::Nil,
        (b':', _) => Frame::Count,
        (b'*' | b'>', [_, _, "message", _, name, _, payload, ..]) => {
            Frame::Message { name: name.as_bytes().to_vec(), payload: (*payload).to_string() }
        }
        (b'*' | b'>', [_, _, verb, _, name, ..]) => {
            Frame::Confirmed { verb: (*verb).to_string(), name: name.as_bytes().to_vec() }
        }
        _ => Frame::Other(text.into_owned()),
    }
}

/// Whether a frame confirms one of a wide `SUBSCRIBE`'s names ahead of `n`.
fn filler(frame: &Frame) -> bool {
    match frame {
        Frame::Confirmed { verb, name } => verb == "subscribe" && name.starts_with(b"f"),
        Frame::Nil | Frame::Count | Frame::Message { .. } | Frame::Other(_) => false,
    }
}

/// One publish of the outside publisher: its name, and the step its bytes were sent.
struct Published {
    name: Name,
    sent: u64,
}

/// One subscriber: its commands, and what its wire showed.
struct Subscriber {
    cell: usize,
    fd: RawFd,
    label: String,
    /// What its own `PUBLISH` carries; a peer's is another's publish.
    own_payload: String,
    /// Its fillers' confirmations not yet read.
    fillers_owed: usize,
    program: &'static Program,
    rx: Vec<u8>,
    answered: usize,
    /// The step each pipeline was sent.
    first_sent: u64,
    second_at: Option<u64>,
    second_sent: bool,
    /// The step each name's `subscribe` was read, and whether its `unsubscribe` was.
    confirmed: [Option<u64>; 2],
    left: [bool; 2],
    /// Outside publishes received, in wire order; those read before `unsubscribe n`.
    received: Vec<usize>,
    received_before_left: usize,
    own_frames: u64,
}

const fn at(name: Name) -> usize {
    match name {
        N => 0,
        M => 1,
    }
}

impl Subscriber {
    fn commands(&self) -> impl Iterator<Item = Command> + '_ {
        self.program.first.iter().chain(self.program.second).copied()
    }

    fn place(&self, wanted: Command) -> Option<usize> {
        self.commands().position(|command| command == wanted)
    }

    fn done(&self) -> bool {
        self.answered == self.commands().count()
    }

    /// A reply read: it answers the next command, or the order is broken.
    fn reply(&mut self, frame: &Frame, names: &[Vec<u8>; 2], step: u64) -> Result<(), String> {
        let wanted = self.commands().nth(self.answered);
        let named = |name: Name, want: &str| match frame {
            Frame::Confirmed { verb, name: got } => verb == want && *got == names[at(name)],
            Frame::Nil | Frame::Count | Frame::Message { .. } | Frame::Other(_) => false,
        };
        if self.fillers_owed > 0 && wanted == Some(Subscribe(N)) && filler(frame) {
            self.fillers_owed -= 1;
            return Ok(());
        }
        let answers = self.fillers_owed == 0
            && match wanted {
                Some(Get) => *frame == Frame::Nil,
                Some(Publish) => *frame == Frame::Count,
                Some(Subscribe(name)) => named(name, "subscribe"),
                Some(Unsubscribe(name)) => named(name, "unsubscribe"),
                None => false,
            };
        if !answers {
            return Err(format!("wire.reply_order: {frame:?} where {wanted:?} is answered"));
        }
        self.answered += 1;
        match wanted {
            Some(Subscribe(name)) => self.confirmed[at(name)] = Some(step),
            Some(Unsubscribe(name)) => {
                self.left[at(name)] = true;
                self.received_before_left = self.received.len();
            }
            Some(Get | Publish) | None => {}
        }
        Ok(())
    }

    /// A push read for `name`, judged by what the wire showed before it.
    fn message(&mut self, name: Name, payload: &str) -> Result<(), String> {
        let place = self.place(Subscribe(name)).ok_or("a push for no subscription")?;
        if self.answered < place {
            return Err(format!("order.after_earlier: {payload} ahead of an owed reply"));
        }
        if self.confirmed[at(name)].is_none() || self.left[at(name)] {
            return Err(format!("order.confirm_first: {payload} and no standing confirmation"));
        }
        if let Ok(id) = payload.parse::<usize>() {
            self.received.push(id);
            return Ok(());
        }
        if payload != self.own_payload {
            return Ok(());
        }
        let publish = self.place(Publish).ok_or("an own frame and no PUBLISH")?;
        if publish < place || self.answered <= publish {
            return Err(format!("order.self_after_reply: {payload} ahead of its reply"));
        }
        self.own_frames += 1;
        Ok(())
    }

    /// Every whole frame read since the last call, judged in wire order.
    fn read(&mut self, bytes: &[u8], names: &[Vec<u8>; 2], step: u64, reds: &mut Violations) {
        self.rx.extend_from_slice(bytes);
        while let Some(length) = frame_len(&self.rx) {
            let frame = classify(&self.rx[..length]);
            let judged = match &frame {
                Frame::Message { name, payload } => {
                    self.message(if *name == names[0] { N } else { M }, payload)
                }
                Frame::Nil | Frame::Count | Frame::Confirmed { .. } | Frame::Other(_) => {
                    self.reply(&frame, names, step)
                }
            };
            if let Err(red) = judged {
                reds.push(format!("{}: {red}", self.label));
            }
            self.rx.drain(..length);
        }
    }

    /// Whether a publish of `name` sent at `sent` is one this subscriber is judged to receive: its
    /// confirmation was read before, and its program does not leave the name.
    fn reached_by(&self, published: &Published) -> bool {
        let leaves = self.place(Unsubscribe(published.name)).is_some();
        !leaves && self.confirmed[at(published.name)].is_some_and(|read| read < published.sent)
    }
}

/// What a run's episodes reached; a green run that reached none of one is `VACUOUS`.
#[derive(Debug, Default)]
pub struct Reached {
    pub barrier_holds: u64,
    pub reserved_skips: u64,
    /// Steps in which a subscription's delta was in flight and its cell or its owner stalled.
    pub deltas_stalled: u64,
    pub reach_judged: u64,
    pub pushes_ahead_of_reply: u64,
    pub own_frames: u64,
    pub unsub_missed: u64,
    pub excluded_c46: u64,
}

#[derive(Debug)]
pub struct PushOrderReport {
    pub violations: Violations,
    pub reached: Reached,
    pub scheduler_steps: u64,
    pub trace_hash: u64,
    pub state_hash: u64,
}

impl PushOrderReport {
    #[must_use]
    pub fn ok(&self) -> bool {
        self.violations.is_empty()
    }
}

type Plane = ServerPlane<NoopObserver, StdSegmentFs>;

struct Cell {
    reactor: CellLoop<SimDriver, Rc<VirtualClock>>,
    plane: Plane,
    net: Rc<std::cell::RefCell<CellNet>>,
    node: Rc<NodeInfo>,
    stalled: u64,
    iterations: u64,
}

/// The node, the seed's schedule and what the run saw.
struct Run {
    cells: Vec<Cell>,
    clock: Rc<VirtualClock>,
    rng: SplitMix64,
    /// The episode's names' owner.
    owner: usize,
    step: u64,
    trace: Vec<u8>,
    violations: Violations,
    reached: Reached,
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
        node.rng_state.set(seed ^ (0xA11D_0000 + u64::from(cell)));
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
            BufferPool::new(64, 1024),
            LoopConfig { spin_iters: 4, ..LoopConfig::default() },
            serve_mark,
            timers,
            executor,
        );
        Cell { reactor, plane, net, node, stalled: 0, iterations: 0 }
    });
    Run {
        cells: built.collect(),
        clock,
        rng: SplitMix64::new(seed ^ 0x9054_0000),
        owner: 0,
        step: 0,
        trace: Vec::new(),
        violations: Violations::new(),
        reached: Reached::default(),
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

/// A name or key `owner` holds, fresh to the episode.
fn owned_by(owner: u16, stem: &str) -> Vec<u8> {
    let router = SlotRouter::new_contiguous(CELLS);
    let mut names = (0u32..).map(|n| format!("{stem}:{n}").into_bytes());
    names.find(|name| router.cell_of(SlotRouter::slot_of(name)) == CellId(owner)).expect("a name")
}

/// One episode's clients and what the publisher has sent.
struct Episode {
    names: [Vec<u8>; 2],
    fillers: Vec<Vec<u8>>,
    key: Vec<u8>,
    subscribers: Vec<Subscriber>,
    publisher: (usize, RawFd),
    publisher_rx: Vec<u8>,
    published: Vec<Published>,
    counted: usize,
    /// (subscriber, publish, its cell's iteration the push is due by).
    due: Vec<(usize, usize, u64)>,
    started: u64,
}

impl Run {
    fn draw(&mut self, below: u64) -> u64 {
        self.rng.next_u64() % below
    }

    /// One scheduler step: each cell runs one iteration unless the seed stalls it.
    fn step(&mut self, stalls: bool) {
        self.step += 1;
        // Canary: the seed stalls no cell.
        let stalls = stalls && !cfg!(inf_canary_push_sim_never_stalls);
        let mut skipped = [false; CELLS as usize];
        for (cell, skipped) in self.cells.iter_mut().zip(&mut skipped) {
            if !stalls {
                cell.stalled = 0;
            } else if cell.stalled == 0 && self.rng.next_u64().is_multiple_of(12) {
                cell.stalled = 1 + self.rng.next_u64() % STALL_STEPS_MAX;
            }
            *skipped = cell.stalled > 0;
            if *skipped {
                cell.stalled -= 1;
                continue;
            }
            cell.iterations += 1;
            cell.reactor.run_iteration(&mut cell.plane).expect("sim iteration");
        }
        for (cell, stalled) in self.cells.iter().zip(skipped) {
            let stalled = stalled || skipped[self.owner];
            let in_flight = stalled && cell.plane.pubsub_reserved_names_for_sim() > 0;
            self.reached.deltas_stalled += u64::from(in_flight);
        }
        self.clock.advance(Nanos(STEP_NS));
    }

    fn send(&self, cell: usize, fd: RawFd, commands: &[Vec<u8>]) {
        self.cells[cell].net.borrow_mut().client_send(fd, &commands.concat());
    }

    fn recv(&mut self, cell: usize, fd: RawFd) -> Vec<u8> {
        let bytes = self.cells[cell].net.borrow_mut().client_recv(fd);
        if !bytes.is_empty() {
            self.trace.extend_from_slice(&self.step.to_le_bytes());
            self.trace.extend_from_slice(&fd.to_le_bytes());
            self.trace.extend_from_slice(&bytes);
        }
        bytes
    }

    fn connect(&mut self, cell: usize, resp3: bool) -> RawFd {
        let fd = self.cells[cell].net.borrow_mut().connect();
        if resp3 {
            self.send(cell, fd, &[wire(&[b"HELLO", b"3"])]);
        }
        (0..SETTLE_ROUNDS).for_each(|_| self.step(false));
        let hello = self.recv(cell, fd);
        if resp3 != (frame_len(&hello) == Some(hello.len())) {
            self.violations.push(format!("connection {fd}: HELLO read {} bytes", hello.len()));
        }
        fd
    }

    fn open(&mut self, index: u64) -> Episode {
        let owner = self.draw(u64::from(CELLS)) as u16;
        self.owner = usize::from(owner);
        let key_owner = self.draw(u64::from(CELLS)) as u16;
        let names = [owned_by(owner, &format!("n{index}")), owned_by(owner, &format!("m{index}"))];
        let mut subscribers = Vec::new();
        for number in 0..1 + self.draw(4) {
            let program = &PROGRAMS[self.draw(PROGRAMS.len() as u64) as usize];
            let resp3 = program.resp3_only || self.draw(2) == 1;
            let cell = self.draw(u64::from(CELLS)) as usize;
            let fd = self.connect(cell, resp3);
            subscribers.push(Subscriber {
                cell,
                fd,
                label: format!("episode {index} subscriber {number} {:?}", program.first),
                own_payload: own_payload(number as usize),
                fillers_owed: program.fillers,
                program,
                rx: Vec::new(),
                answered: 0,
                first_sent: 0,
                second_at: None,
                second_sent: false,
                confirmed: [None; 2],
                left: [false; 2],
                received: Vec::new(),
                received_before_left: 0,
                own_frames: 0,
            });
        }
        let cell = self.draw(u64::from(CELLS)) as usize;
        let publisher = (cell, self.connect(cell, false));
        Episode {
            names,
            fillers: (0..40).map(|n| owned_by(owner, &format!("f{index}-{n}"))).collect(),
            key: owned_by(key_owner, &format!("k{index}")),
            subscribers,
            publisher,
            publisher_rx: Vec::new(),
            published: Vec::new(),
            counted: 0,
            due: Vec::new(),
            started: self.step,
        }
    }

    /// The subscribers' second pipelines that are due, and the publisher's next pair.
    fn drive(&mut self, episode: &mut Episode, publish: bool) {
        for number in 0..episode.subscribers.len() {
            let delay = self.draw(16);
            let subscriber = &mut episode.subscribers[number];
            if subscriber.answered < subscriber.program.first.len() || subscriber.second_sent {
                continue;
            }
            let due = *subscriber.second_at.get_or_insert(self.step + delay);
            if self.step >= due {
                subscriber.second_sent = true;
                let pipeline = pipeline(subscriber.program.second, episode, number);
                let Subscriber { cell, fd, .. } = episode.subscribers[number];
                self.send(cell, fd, &pipeline);
            }
        }
        let in_flight = episode.published.len() - episode.counted;
        if publish && in_flight < PUBLISHES_IN_FLIGHT_MAX && self.draw(3) == 0 {
            let mut commands = Vec::new();
            for name in [N, M] {
                let payload = episode.published.len().to_string();
                commands.push(wire(&[b"PUBLISH", &episode.names[at(name)], payload.as_bytes()]));
                episode.published.push(Published { name, sent: self.step });
            }
            self.send(episode.publisher.0, episode.publisher.1, &commands);
        }
    }

    /// Reads every wire and judges what it shows.
    fn read(&mut self, episode: &mut Episode) {
        for number in 0..episode.subscribers.len() {
            let Subscriber { cell, fd, .. } = episode.subscribers[number];
            let bytes = self.recv(cell, fd);
            let subscriber = &mut episode.subscribers[number];
            let owed_before = subscriber.second_sent && !subscriber.done()
                || subscriber.answered < subscriber.program.first.len();
            let had = subscriber.received.len();
            subscriber.read(&bytes, &episode.names, self.step, &mut self.violations);
            let owed = owed_before && !subscriber.done();
            self.reached.pushes_ahead_of_reply +=
                u64::from(owed && subscriber.received.len() > had);
        }
        let (cell, fd) = episode.publisher;
        let bytes = self.recv(cell, fd);
        episode.publisher_rx.extend_from_slice(&bytes);
        while let Some(length) = frame_len(&episode.publisher_rx) {
            episode.publisher_rx.drain(..length);
            let publish = episode.counted;
            episode.counted += 1;
            for (number, subscriber) in episode.subscribers.iter().enumerate() {
                if subscriber.reached_by(&episode.published[publish]) {
                    let by = self.cells[subscriber.cell].iterations + PUSH_ITERATIONS;
                    episode.due.push((number, publish, by));
                }
            }
        }
        let (cells, violations) = (&self.cells, &mut self.violations);
        let Episode { subscribers, published, due, .. } = episode;
        due.retain(|&(number, publish, by)| {
            let subscriber = &subscribers[number];
            if cells[subscriber.cell].iterations < by {
                return true;
            }
            let judged = !excluded(subscribers, number, &published[publish]);
            if judged && !subscriber.received.contains(&publish) {
                violations.push(format!(
                    "{}: order.no_hold: publish {publish} is counted and not on the wire",
                    subscriber.label
                ));
            }
            false
        });
    }

    fn episode(&mut self, index: u64) {
        let mut episode = self.open(index);
        for number in 0..episode.subscribers.len() {
            (0..self.draw(8)).for_each(|_| self.step(true));
            let first = pipeline(episode.subscribers[number].program.first, &episode, number);
            let Subscriber { cell, fd, .. } = episode.subscribers[number];
            episode.subscribers[number].first_sent = self.step;
            self.send(cell, fd, &first);
            self.drive(&mut episode, true);
            self.read(&mut episode);
        }
        let done = |episode: &Episode| episode.subscribers.iter().all(Subscriber::done);
        while !done(&episode) && self.step - episode.started < EPISODE_STEPS_MAX {
            self.step(true);
            self.read(&mut episode);
            self.drive(&mut episode, true);
        }
        // The last pairs, sent after every confirmation, reach every subscription that stands.
        for publish in [true, false] {
            (0..SETTLE_ROUNDS).for_each(|_| {
                self.step(false);
                self.read(&mut episode);
                self.drive(&mut episode, publish);
            });
        }
        self.judge(&episode);
        self.close(&episode);
    }

    fn judge(&mut self, episode: &Episode) {
        for (number, subscriber) in episode.subscribers.iter().enumerate() {
            let Subscriber { label, .. } = subscriber;
            if !subscriber.done() || episode.counted != episode.published.len() {
                self.violations.push(format!("{label}: wire.complete: a command is unanswered"));
                continue;
            }
            self.reached.own_frames += subscriber.own_frames;
            let mut missed = None;
            for (publish, published) in episode.published.iter().enumerate() {
                let got = subscriber.received.iter().filter(|id| **id == publish).count();
                let reached = subscriber.reached_by(published);
                let judged = !excluded(&episode.subscribers, number, published);
                if got > 1 || (got == 0 && judged && reached) {
                    self.violations.push(format!(
                        "{label}: order.reach_after_confirm: publish {publish} received {got} times"
                    ));
                }
                self.reached.reach_judged += u64::from(reached && judged);
                self.reached.excluded_c46 += u64::from(reached && !judged);
                let after = subscriber.confirmed[0].is_some_and(|read| read < published.sent);
                let left = subscriber.place(Unsubscribe(N)).is_some() && published.name == N;
                if left && judged && after && got == 0 {
                    missed = missed.or(Some(publish));
                }
            }
            if let Some(missed) = missed {
                self.reached.unsub_missed += 1;
                let before = &subscriber.received[..subscriber.received_before_left];
                if before.iter().any(|id| *id > missed) {
                    self.violations.push(format!(
                        "{label}: order.unsub_point: publish {missed} missed it and a later one's \
                         push precedes its unsubscribe"
                    ));
                }
            }
        }
    }

    /// Every connection closed, the registries hold nothing of the episode.
    fn close(&mut self, episode: &Episode) {
        let subscribers =
            episode.subscribers.iter().map(|subscriber| (subscriber.cell, subscriber.fd));
        for (cell, fd) in subscribers.chain([episode.publisher]) {
            self.cells[cell].net.borrow_mut().client_close(fd);
        }
        (0..SETTLE_ROUNDS).for_each(|_| self.step(false));
        for (index, cell) in self.cells.iter().enumerate() {
            let (_, _, bytes) = cell.plane.pubsub_gauges();
            if bytes != 0 {
                self.violations.push(format!("cell {index}: {bytes} pub/sub bytes at rest"));
            }
        }
    }

    fn vacuous(&mut self) {
        for cell in &self.cells {
            self.reached.barrier_holds += cell.node.pubsub_barrier_holds_cell.get();
            self.reached.reserved_skips += cell.node.pubsub_reserved_skips_cell.get();
        }
        // A red run needs no engagement, and a plant can take it away.
        if !self.violations.is_empty() {
            return;
        }
        let reached = &self.reached;
        for (clause, count) in [
            ("barrier-holds", reached.barrier_holds),
            ("reserved-skips", reached.reserved_skips),
            ("deltas-stalled", reached.deltas_stalled),
            ("reach-judged", reached.reach_judged),
            ("pushes-ahead-of-reply", reached.pushes_ahead_of_reply),
            ("own-frames", reached.own_frames),
            ("unsub-missed", reached.unsub_missed),
        ] {
            if count == 0 {
                self.violations
                    .push(format!("VACUOUS push-order: {clause} — reached by no episode"));
            }
        }
    }
}

/// Whether another subscriber's window of the publish's name on the cell overlaps `number`'s, each
/// from the send of its pipeline to its confirmation's read, and still stood as the publish was
/// sent: the owner may not know the cell yet. Past the window's end it does.
fn excluded(subscribers: &[Subscriber], number: usize, published: &Published) -> bool {
    let window = |subscriber: &Subscriber| {
        subscriber.place(Subscribe(published.name))?;
        let confirmed = subscriber.confirmed[at(published.name)];
        Some((subscriber.first_sent, confirmed.unwrap_or(u64::MAX)))
    };
    let own = &subscribers[number];
    let Some((from, to)) = window(own) else { return false };
    subscribers.iter().enumerate().any(|(other, subscriber)| {
        other != number
            && subscriber.cell == own.cell
            && window(subscriber)
                .is_some_and(|(start, end)| start <= to && from <= end && published.sent <= end)
    })
}

fn own_payload(number: usize) -> String {
    format!("self{number}")
}

fn pipeline(commands: &[Command], episode: &Episode, number: usize) -> Vec<Vec<u8>> {
    let payload = own_payload(number);
    let name = |name: Name| episode.names[at(name)].as_slice();
    let encode = |command: &Command| match *command {
        Get => wire(&[b"GET", &episode.key]),
        Publish => wire(&[b"PUBLISH", name(N), payload.as_bytes()]),
        Subscribe(subscribed) => {
            let fillers = &episode.fillers[..episode.subscribers[number].fillers_owed];
            let mut argv: Vec<&[u8]> = vec![b"SUBSCRIBE"];
            argv.extend(fillers.iter().map(Vec::as_slice));
            argv.push(name(subscribed));
            wire(&argv)
        }
        Unsubscribe(left) => wire(&[b"UNSUBSCRIBE", name(left)]),
    };
    commands.iter().map(encode).collect()
}

#[must_use]
pub fn run_push_order_scenario(seed: u64) -> PushOrderReport {
    let mut run = boot(seed);
    (0..EPISODES).for_each(|index| run.episode(index));
    run.vacuous();
    let state = format!("{:?} {}", run.reached, run.step);
    PushOrderReport {
        trace_hash: hash64(&run.trace, 0x9054),
        state_hash: hash64(state.as_bytes(), 0x9054),
        violations: run.violations,
        reached: run.reached,
        scheduler_steps: run.step,
    }
}
