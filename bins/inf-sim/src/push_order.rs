//! `m45-push-order`: the subscribe family under a delayed fabric (ADR-0248 D1).
//!
//! One node of [`CELLS`] cells runs [`EPISODES`] episodes. In each, subscribers pipeline the
//! family beside a `GET`, a `PUBLISH` or each other, and one publisher publishes to two names of
//! one owner, in order, all through. One more subscriber half-closes behind a `GET` of a peer's
//! key, so its slot flushes with its stream ended while the answer waits, one in the window of its
//! own `SUBSCRIBE`, one more quits or is killed, with no end of stream. Two connections subscribe
//! two patterns that match no name and end them, all through, and one asker sends `PUBSUB NUMSUB`
//! of both names, `CHANNELS` and `NUMPAT`, in turn.
//! The seed stalls cells: a stalled cell runs no iteration, so what its peers sent it waits in its
//! rings and is drained at once.
//!
//! After them, [`CROWD`] subscribers of [`CROWD_NAMES`] names each are reset in one step, more than
//! one turn may uncount, so some count on through later steps, and the lists' numbers are read
//! after each as after any other (ADR-0196 A2).
//!
//! The oracle is the eight properties of the push-order model, read from each subscriber's wire,
//! its commands and the steps the publisher's commands were sent. Of the node it reads the
//! registries' bytes once every connection is closed, and the engagement clauses read its counters,
//! reserved sets and delivery lists.
//!
//! A NUMSUB's count stands between two sums over the subscribers' wires (`Episode::bounds`), and
//! after each iteration of a cell its lists' numbers stand as its connections do. `CHANNELS` lists
//! a name whose lower sum is above 0, never one whose upper sum is 0, and ascends; `NUMPAT` stands
//! between the patterns so listed and those that could be (ADR-0248 D4, D5).
//!
//! A subscription whose window overlaps another's of the name on its cell may be
//! confirmed before the owner knows the cell (ADR-0185 C4.6), so the properties that take a publish
//! as reaching it do not judge a publish sent before the other window's confirmation is read:
//! `excluded_c46` counts those publishes. The overlap is taken from the send of the command, not
//! its dispatch, so it covers every such window and some that are none.

use std::os::fd::RawFd;
use std::rc::Rc;

use inf_alloc::BufferPool;
use inf_fabric::{Mesh, MeshConfig};
use inf_foundation::rng::{Entropy, SplitMix64};
use inf_foundation::time::{Clock as _, Nanos, VirtualClock};
use inf_foundation::{CellId, hash64};
use inf_runtime::{CellLoop, LoopConfig};
use inf_server::{NodeInfo, NoopObserver, ServerPlane, StdSegmentFs};
use inf_store::{KeyspaceSeed, SlotRouter, StoreConfig};

use crate::driver::{Clause, Fold, Violations};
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
/// The subscribers reset in one step, and the names of each: two fall as the resets are read and
/// two in that turn's lap, so the step ends with two that count still.
const CROWD: usize = 6;
const CROWD_NAMES: usize = 8_192;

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
    Quit,
}

use Command::{Get, Publish, Quit, Subscribe, Unsubscribe};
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

/// The one whose connection publishes to itself: a run's first subscriber has it, so every seed
/// reads an own frame. Drawn alone, 1 seed in 5,000 has none: (6/7)^60 over its 60 subscribers.
const OWN_PUBLISH: &Program = &PROGRAMS[4];

/// The half-closed subscriber's: its `GET` and its end of stream leave together.
const HALF_CLOSED: Program =
    Program { resp3_only: true, fillers: 0, first: &[Subscribe(N)], second: &[Get] };

/// The quitting subscriber's, and the killed one's, whose kill follows its first pipeline. Their
/// name is `m`: a window of `n` excludes the publishes of `n` it overlaps on its cell.
const QUITS: Program =
    Program { resp3_only: true, fillers: 0, first: &[Subscribe(M)], second: &[Quit] };
const KILLED: Program =
    Program { resp3_only: true, fillers: 0, first: &[Subscribe(M)], second: &[] };

/// The subscriber that half-closes in its own window: its fillers hold the window open, and `m`,
/// which the quitting or the killed one of its cell may hold, is reserved behind them.
const IN_ITS_WINDOW: Program =
    Program { resp3_only: true, fillers: 40, first: &[Subscribe(M)], second: &[] };

/// How a subscriber's connection ends.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Ends {
    WithTheEpisode,
    /// Its end of stream leaves with its second pipeline.
    HalfCloses,
    /// Its end of stream leaves within four steps of its first pipeline.
    HalfClosesInItsWindow,
    /// Its second pipeline is a `QUIT`, and no end of stream follows.
    Quits,
    /// A connection of its cell kills it.
    IsKilled,
}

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
    /// The key of its `GET`.
    key: Vec<u8>,
    ends: Ends,
    /// What a kill names it by.
    client_id: Vec<u8>,
    rx: Vec<u8>,
    answered: usize,
    /// The step each pipeline was sent.
    first_sent: u64,
    subscribe_sent: bool,
    second_at: Option<u64>,
    second_sent: bool,
    /// The step each name's `subscribe` was read, and whether its `unsubscribe` was.
    confirmed: [Option<u64>; 2],
    left: [bool; 2],
    /// Whether the server's close was seen.
    closed: bool,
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
    fn reply(&mut self, frame: &Frame, names: &[Vec<u8>; 2], step: u64, reds: &mut Violations) {
        let wanted = self.commands().nth(self.answered);
        let named = |name: Name, want: &str| match frame {
            Frame::Confirmed { verb, name: got } => verb == want && *got == names[at(name)],
            Frame::Nil | Frame::Count | Frame::Message { .. } | Frame::Other(_) => false,
        };
        if self.fillers_owed > 0 && matches!(wanted, Some(Subscribe(_))) && filler(frame) {
            self.fillers_owed -= 1;
            return;
        }
        let answers = self.fillers_owed == 0
            && match wanted {
                Some(Get) => *frame == Frame::Nil,
                Some(Publish) => *frame == Frame::Count,
                Some(Subscribe(name)) => named(name, "subscribe"),
                Some(Unsubscribe(name)) => named(name, "unsubscribe"),
                Some(Quit) => *frame == Frame::Other("+OK\r\n".to_string()),
                None => false,
            };
        if !answers {
            let label = &self.label;
            reds.push(
                Clause::here(),
                format!("{label}: wire.reply_order: {frame:?} where {wanted:?} is answered"),
            );
            return;
        }
        self.answered += 1;
        match wanted {
            Some(Subscribe(name)) => self.confirmed[at(name)] = Some(step),
            Some(Unsubscribe(name)) => {
                self.left[at(name)] = true;
                self.received_before_left = self.received.len();
            }
            Some(Get | Publish | Quit) | None => {}
        }
    }

    /// A push read for `name`, judged by what the wire showed before it: each property's red is
    /// its own check's, so a run prints the first of each.
    fn message(&mut self, name: Name, payload: &str, reds: &mut Violations) {
        let label = &self.label;
        let Some(place) = self.place(Subscribe(name)) else {
            reds.push(Clause::here(), format!("{label}: a push for no subscription"));
            return;
        };
        if self.answered < place {
            reds.push(
                Clause::here(),
                format!("{label}: order.after_earlier: {payload} ahead of an owed reply"),
            );
            return;
        }
        if self.confirmed[at(name)].is_none() || self.left[at(name)] {
            reds.push(
                Clause::here(),
                format!("{label}: order.confirm_first: {payload} and no standing confirmation"),
            );
            return;
        }
        if let Ok(id) = payload.parse::<usize>() {
            self.received.push(id);
            return;
        }
        if payload != self.own_payload {
            return;
        }
        // A push of its payload with no `PUBLISH` of its own is the same red.
        let answered = self.place(Publish).filter(|publish| *publish >= place);
        if answered.is_none_or(|publish| self.answered <= publish) {
            reds.push(
                Clause::here(),
                format!("{label}: order.self_after_reply: {payload} ahead of its reply"),
            );
            return;
        }
        self.own_frames += 1;
    }

    /// Every whole frame read since the last call, judged in wire order.
    fn read(&mut self, bytes: &[u8], names: &[Vec<u8>; 2], step: u64, reds: &mut Violations) {
        self.rx.extend_from_slice(bytes);
        while let Some(length) = frame_len(&self.rx) {
            let frame = classify(&self.rx[..length]);
            match &frame {
                Frame::Message { name, payload } => {
                    self.message(if *name == names[0] { N } else { M }, payload, reds);
                }
                Frame::Nil | Frame::Count | Frame::Confirmed { .. } | Frame::Other(_) => {
                    self.reply(&frame, names, step, reds);
                }
            }
            self.rx.drain(..length);
        }
    }

    /// Whether its end of stream was sent before its subscription's confirmation was read.
    fn ended_in_its_window(&self) -> bool {
        let confirmed = self.confirmed[at(M)];
        self.ends == Ends::HalfClosesInItsWindow
            && confirmed.is_some_and(|read| self.second_at.is_some_and(|sent| sent < read))
    }

    /// Whether what ends its subscription to `name`, or its connection, was sent.
    fn leave_sent(&self, name: Name) -> bool {
        let leaves =
            self.ends != Ends::WithTheEpisode || self.program.second.contains(&Unsubscribe(name));
        self.second_sent && leaves
    }

    /// Whether a publish of `name` sent at `sent` is one this subscriber is judged to receive: its
    /// confirmation was read before, and it does not leave the name.
    fn reached_by(&self, published: &Published) -> bool {
        let leaves =
            self.ends != Ends::WithTheEpisode || self.place(Unsubscribe(published.name)).is_some();
        !leaves && self.confirmed[at(published.name)].is_some_and(|read| read < published.sent)
    }
}

/// What the asker sends, in turn.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Question {
    Numsub,
    Channels,
    Numpat,
}

/// A question out, and what the wires had shown when it was sent.
struct Asked {
    question: Question,
    /// The subscribers, by number, whose confirmation of a name was read.
    confirmed: [Vec<usize>; 2],
    /// Those whose `unsubscribe` of a name was read, or whose close was seen.
    gone: [Vec<usize>; 2],
    /// Each pattern of each holder, and the commands sent for it.
    patterns: Vec<[(Shown, u64); 2]>,
}

/// The connection that asks `PUBSUB`'s three questions, one command at a time.
struct Asker {
    cell: usize,
    fd: RawFd,
    rx: Vec<u8>,
    sent: usize,
    asked: Option<Asked>,
}

/// What a holder's wire has shown of one of its patterns.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Shown {
    /// Its last command's confirmation: subscribed.
    Held,
    /// No command yet, or its last one's confirmation: ended.
    Gone,
    /// A command whose confirmation is owed.
    OnItsWay,
}

/// A connection that subscribes the episode's two patterns and ends them, one command at a time.
struct PatternHolder {
    cell: usize,
    fd: RawFd,
    rx: Vec<u8>,
    shown: [Shown; 2],
    /// The commands sent for each pattern: a subscription a reading saw stands while this does.
    sent: [u64; 2],
    /// The pattern whose confirmation is owed, and what it will show.
    owed: Option<(usize, Shown)>,
}

/// The names a `CHANNELS` reply lists, `None` for any other frame.
fn listed_names(raw: &[u8]) -> Option<Vec<&[u8]>> {
    let text = std::str::from_utf8(raw).ok()?;
    let (count, body) = text.strip_prefix('*')?.split_once("\r\n")?;
    let lines: Vec<&str> = body.split_terminator("\r\n").collect();
    let names: Vec<&[u8]> = lines.iter().skip(1).step_by(2).map(|name| name.as_bytes()).collect();
    (count.parse() == Ok(names.len()) && lines.len() == 2 * names.len()).then_some(names)
}

/// The counts of a NUMSUB's reply to `names`, `None` for any other frame.
fn numsub_counts(raw: &[u8], names: &[Vec<u8>; 2]) -> Option<[usize; 2]> {
    let text = std::str::from_utf8(raw).ok()?;
    let lines: Vec<&str> = text.split("\r\n").collect();
    let ["*4", _, first, n, _, second, m, ""] = lines.as_slice() else { return None };
    let named = [first, second].into_iter().zip(names).all(|(got, name)| got.as_bytes() == name);
    let count = |line: &str| line.strip_prefix(':')?.parse().ok();
    if named { Some([count(n)?, count(m)?]) } else { None }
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
    /// NUMSUB's counts whose two bounds differ; those whose bounds are one number past 0; those of
    /// a name with two subscribers of one cell under its lower bound.
    pub numsub_spread: u64,
    pub numsub_exact: u64,
    pub numsub_pair: u64,
    /// Names `CHANNELS` must list, may, and must not, by their two sums.
    pub channels_standing: u64,
    pub channels_spread: u64,
    pub channels_ended: u64,
    /// `NUMPAT`s whose two bounds differ; those whose bounds are one number past 0; those with a
    /// pattern both holders hold under the lower bound.
    pub numpat_spread: u64,
    pub numpat_exact: u64,
    pub numpat_pair: u64,
    /// Iterations that left an uncounted member in a list; those that took one out of a list
    /// where another member stands.
    pub uncounted_held: u64,
    pub uncounted_left: u64,
    /// Subscribers whose `QUIT`, and whose kill, closed them; those whose end of stream was sent
    /// in their window.
    pub quit: u64,
    pub killed: u64,
    pub ended_in_window: u64,
    /// Falls the crowd's reset left to a lap; steps that ended with one still owed.
    pub falls_deferred: u64,
    pub falls_owed_steps: u64,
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
    /// Each name's delivery list here after the last iteration: its members, and those no
    /// `PUBLISH` counts.
    lists: [(usize, u32); 2],
    /// Whether a drift was seen: the first is the red.
    drifted: bool,
}

impl Cell {
    /// The delivery lists after an iteration: how far they stand from the connections, and what
    /// of `names`' the engagement clauses count.
    fn read_lists(&mut self, names: &[Vec<u8>; 2], reached: &mut Reached) -> usize {
        for (name, before) in names.iter().zip(&mut self.lists) {
            let (members, uncounted) = self.plane.pubsub_list_for_sim(name);
            reached.uncounted_held += u64::from(uncounted > 0);
            reached.uncounted_left += u64::from(uncounted < before.1 && members > 0);
            *before = (members, uncounted);
        }
        self.plane.pubsub_receiver_drift_for_sim()
    }
}

/// The node, the seed's schedule and what the run saw.
struct Run {
    cells: Vec<Cell>,
    clock: Rc<VirtualClock>,
    rng: SplitMix64,
    /// The episode's names and their owner.
    names: [Vec<u8>; 2],
    owner: usize,
    step: u64,
    /// Whether each iteration's lists are read: not while the crowd's names come and go, whose
    /// walks would be most of a seed's time.
    lists_read: bool,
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
            BufferPool::new(64, 1024),
            LoopConfig { spin_iters: 4, ..LoopConfig::default() },
            serve_mark,
            timers,
            executor,
        );
        let lists = [(0, 0); 2];
        Cell { reactor, plane, net, node, stalled: 0, iterations: 0, lists, drifted: false }
    });
    Run {
        cells: built.collect(),
        clock,
        rng: SplitMix64::new(seed ^ 0x9054_0000),
        names: [Vec::new(), Vec::new()],
        owner: 0,
        step: 0,
        lists_read: true,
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
    subscribers: Vec<Subscriber>,
    asker: Asker,
    patterns: [Vec<u8>; 2],
    holders: Vec<PatternHolder>,
    killer: Option<(usize, RawFd)>,
    publisher: (usize, RawFd),
    publisher_rx: Vec<u8>,
    published: Vec<Published>,
    counted: usize,
    /// (subscriber, publish, its cell's iteration the push is due by).
    due: Vec<(usize, usize, u64)>,
    started: u64,
}

impl Episode {
    /// The subscriptions of `name` a question's answer counts, at least, on each cell, and at most:
    /// those confirmed before its send whose end was not sent before this read, and those sent
    /// before this read whose end was not read before the send.
    fn bounds(&self, asked: &Asked, name: Name) -> ([usize; CELLS as usize], usize) {
        let (mut lower, mut upper) = ([0usize; CELLS as usize], 0);
        for (number, subscriber) in self.subscribers.iter().enumerate() {
            let stands = asked.confirmed[at(name)].contains(&number);
            lower[subscriber.cell] += usize::from(stands && !subscriber.leave_sent(name));
            let sent = subscriber.subscribe_sent && subscriber.place(Subscribe(name)).is_some();
            upper += usize::from(sent && !asked.gone[at(name)].contains(&number));
        }
        (lower, upper)
    }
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
        for (index, (cell, skipped)) in self.cells.iter_mut().zip(&mut skipped).enumerate() {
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
            if !self.lists_read {
                continue;
            }
            let drift = cell.read_lists(&self.names, &mut self.reached);
            if drift > 0 && !cell.drifted {
                cell.drifted = true;
                let step = self.step;
                self.violations.push(
                    Clause::here(),
                    format!("cell {index} step {step}: numsub.drift: {drift} at rest"),
                );
            }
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
            self.violations
                .push(Clause::here(), format!("connection {fd}: HELLO read {} bytes", hello.len()));
        }
        fd
    }

    /// One subscriber, connected: its protocol and its cell are the episode's draws.
    fn subscriber(&mut self, label: String, cell: usize, resp3: bool) -> Subscriber {
        Subscriber {
            cell,
            fd: self.connect(cell, resp3),
            label,
            own_payload: String::new(),
            fillers_owed: 0,
            program: &HALF_CLOSED,
            key: Vec::new(),
            ends: Ends::WithTheEpisode,
            client_id: Vec::new(),
            rx: Vec::new(),
            answered: 0,
            first_sent: 0,
            subscribe_sent: false,
            second_at: None,
            second_sent: false,
            confirmed: [None; 2],
            left: [false; 2],
            closed: false,
            received: Vec::new(),
            received_before_left: 0,
            own_frames: 0,
        }
    }

    fn open(&mut self, index: u64) -> Episode {
        let owner = self.draw(u64::from(CELLS)) as u16;
        self.owner = usize::from(owner);
        let key_owner = self.draw(u64::from(CELLS)) as u16;
        let names = [owned_by(owner, &format!("n{index}")), owned_by(owner, &format!("m{index}"))];
        self.names.clone_from(&names);
        for cell in &mut self.cells {
            cell.lists = [(0, 0); 2];
        }
        let mut subscribers = Vec::new();
        for number in 0..1 + self.draw(4) {
            let drawn = &PROGRAMS[self.draw(PROGRAMS.len() as u64) as usize];
            let program = if (index, number) == (0, 0) { OWN_PUBLISH } else { drawn };
            let resp3 = program.resp3_only || self.draw(2) == 1;
            let cell = self.draw(u64::from(CELLS)) as usize;
            let label = format!("episode {index} subscriber {number} {:?}", program.first);
            subscribers.push(Subscriber {
                own_payload: own_payload(number as usize),
                fillers_owed: program.fillers,
                program,
                key: owned_by(key_owner, &format!("k{index}")),
                ..self.subscriber(label, cell, resp3)
            });
        }
        subscribers.push(self.half_closed(index, subscribers[0].cell));
        let (leaver, killer) = self.leaver(index, subscribers[0].cell);
        let in_its_window = self.in_its_window(index, leaver.cell);
        subscribers.extend([leaver, in_its_window]);
        let cell = self.draw(u64::from(CELLS)) as usize;
        let fd = self.connect(cell, false);
        let asker = Asker { cell, fd, rx: Vec::new(), sent: 0, asked: None };
        let holders = (0..2).map(|_| self.pattern_holder()).collect();
        let cell = self.draw(u64::from(CELLS)) as usize;
        let publisher = (cell, self.connect(cell, false));
        Episode {
            names,
            fillers: (0..40).map(|n| owned_by(owner, &format!("f{index}-{n}"))).collect(),
            subscribers,
            asker,
            patterns: ["p", "q"].map(|stem| format!("{stem}{index}?").into_bytes()),
            holders,
            killer,
            publisher,
            publisher_rx: Vec::new(),
            published: Vec::new(),
            counted: 0,
            due: Vec::new(),
            started: self.step,
        }
    }

    fn pattern_holder(&mut self) -> PatternHolder {
        let cell = self.draw(u64::from(CELLS)) as usize;
        PatternHolder {
            cell,
            fd: self.connect(cell, false),
            rx: Vec::new(),
            shown: [Shown::Gone; 2],
            sent: [0; 2],
            owed: None,
        }
    }

    /// The subscriber that half-closes, beside the first one or anywhere: a peer of its cell owns
    /// its key.
    fn half_closed(&mut self, index: u64, beside: usize) -> Subscriber {
        let anywhere = self.draw(u64::from(CELLS)) as usize;
        let cell = if self.draw(2) == 0 { beside } else { anywhere };
        let peer = (cell as u64 + 1 + self.draw(u64::from(CELLS) - 1)) % u64::from(CELLS);
        let subscriber = self.subscriber(format!("episode {index} half-closed"), cell, true);
        let key = owned_by(peer as u16, &format!("h{index}"));
        Subscriber { key, ends: Ends::HalfCloses, ..subscriber }
    }

    /// The subscriber that quits, or that a connection of its cell kills, beside the first one or
    /// anywhere: none of them sends an end of stream.
    fn leaver(&mut self, index: u64, beside: usize) -> (Subscriber, Option<(usize, RawFd)>) {
        let anywhere = self.draw(u64::from(CELLS)) as usize;
        let cell = if self.draw(2) == 0 { beside } else { anywhere };
        if self.draw(2) == 0 {
            let subscriber = self.subscriber(format!("episode {index} quits"), cell, true);
            return (Subscriber { program: &QUITS, ends: Ends::Quits, ..subscriber }, None);
        }
        let subscriber = self.subscriber(format!("episode {index} is killed"), cell, true);
        self.send(cell, subscriber.fd, &[wire(&[b"CLIENT", b"ID"])]);
        (0..SETTLE_ROUNDS).for_each(|_| self.step(false));
        let id = self.recv(cell, subscriber.fd);
        let client_id = id.strip_prefix(b":").and_then(|id| id.strip_suffix(b"\r\n"));
        let client_id = client_id.unwrap_or_default().to_vec();
        let killer = (cell, self.connect(cell, false));
        let killed = Subscriber { program: &KILLED, ends: Ends::IsKilled, client_id, ..subscriber };
        (killed, Some(killer))
    }

    /// The subscriber that half-closes in its window, on the cell of the one that quits or is
    /// killed, which holds `m` too.
    fn in_its_window(&mut self, index: u64, cell: usize) -> Subscriber {
        let label = format!("episode {index} half-closes in its window");
        Subscriber {
            program: &IN_ITS_WINDOW,
            fillers_owed: IN_ITS_WINDOW.fillers,
            ends: Ends::HalfClosesInItsWindow,
            ..self.subscriber(label, cell, true)
        }
    }

    /// What leaves with a subscriber's second pipeline.
    fn end(&mut self, episode: &Episode, number: usize) {
        let Subscriber { cell, fd, ends, ref client_id, .. } = episode.subscribers[number];
        match ends {
            Ends::WithTheEpisode | Ends::Quits => {}
            Ends::HalfCloses | Ends::HalfClosesInItsWindow => {
                self.cells[cell].net.borrow_mut().client_close(fd);
            }
            Ends::IsKilled => {
                let (cell, fd) = episode.killer.expect("the killed subscriber's");
                self.send(cell, fd, &[wire(&[b"CLIENT", b"KILL", b"ID", client_id])]);
            }
        }
    }

    /// The subscribers' second pipelines that are due, and the publisher's next pair.
    fn drive(&mut self, episode: &mut Episode, publish: bool) {
        for number in 0..episode.subscribers.len() {
            let delay = self.draw(16);
            let subscriber = &mut episode.subscribers[number];
            let answered = subscriber.answered >= subscriber.program.first.len();
            let (ready, delay) = match subscriber.ends {
                Ends::HalfClosesInItsWindow => (subscriber.subscribe_sent, delay / 4),
                Ends::WithTheEpisode | Ends::HalfCloses | Ends::Quits | Ends::IsKilled => {
                    (answered, delay)
                }
            };
            if !ready || subscriber.second_sent {
                continue;
            }
            let due = *subscriber.second_at.get_or_insert(self.step + delay);
            if self.step >= due {
                subscriber.second_sent = true;
                let pipeline = pipeline(subscriber.program.second, episode, number);
                let Subscriber { cell, fd, .. } = episode.subscribers[number];
                self.send(cell, fd, &pipeline);
                self.end(episode, number);
            }
        }
        if publish && episode.asker.asked.is_none() && self.draw(2) == 0 {
            self.ask(episode);
        }
        for holder in 0..episode.holders.len() {
            if publish && episode.holders[holder].owed.is_none() && self.draw(16) == 0 {
                self.turn_pattern(episode, holder);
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

    /// The holder's next command: one of its patterns subscribed, or ended if it holds it.
    fn turn_pattern(&mut self, episode: &mut Episode, holder: usize) {
        let pattern = self.draw(2) as usize;
        let holder = &mut episode.holders[holder];
        let (verb, shows): (&[u8], Shown) = match holder.shown[pattern] {
            Shown::Held => (b"PUNSUBSCRIBE", Shown::Gone),
            Shown::Gone => (b"PSUBSCRIBE", Shown::Held),
            Shown::OnItsWay => unreachable!("a command at a time"),
        };
        holder.shown[pattern] = Shown::OnItsWay;
        holder.sent[pattern] += 1;
        holder.owed = Some((pattern, shows));
        let (cell, fd) = (holder.cell, holder.fd);
        self.send(cell, fd, &[wire(&[verb, &episode.patterns[pattern]])]);
    }

    /// The holders' confirmations, if they are read.
    fn read_patterns(&mut self, episode: &mut Episode) {
        for holder in &mut episode.holders {
            let bytes = self.recv(holder.cell, holder.fd);
            holder.rx.extend_from_slice(&bytes);
            let Some(length) = frame_len(&holder.rx) else { continue };
            let raw: Vec<u8> = holder.rx.drain(..length).collect();
            let owed = holder.owed.take();
            let verb: &[u8] = match owed {
                Some((_, Shown::Held)) => b"*3\r\n$10\r\npsubscribe\r\n",
                Some(_) | None => b"*3\r\n$12\r\npunsubscribe\r\n",
            };
            if let Some((pattern, shows)) = owed.filter(|_| raw.starts_with(verb)) {
                holder.shown[pattern] = shows;
            } else {
                let text = String::from_utf8_lossy(&raw).into_owned();
                let text = format!("a pattern's holder: wire.reply_order: {text:?} is not owed");
                self.violations.push(Clause::here(), text);
            }
        }
    }

    /// The asker's next question, sent with what the subscribers' and the holders' wires have
    /// shown.
    fn ask(&mut self, episode: &mut Episode) {
        let (mut confirmed, mut gone) = ([Vec::new(), Vec::new()], [Vec::new(), Vec::new()]);
        for (number, subscriber) in episode.subscribers.iter().enumerate() {
            for name in [N, M] {
                if subscriber.confirmed[at(name)].is_some() {
                    confirmed[at(name)].push(number);
                }
                if subscriber.left[at(name)] || subscriber.closed {
                    gone[at(name)].push(number);
                }
            }
        }
        let shown = |holder: &PatternHolder| [0, 1].map(|at| (holder.shown[at], holder.sent[at]));
        let patterns = episode.holders.iter().map(shown).collect();
        let [n, m] = &episode.names;
        let (question, command) = match episode.asker.sent % 3 {
            0 => (Question::Numsub, wire(&[b"PUBSUB", b"NUMSUB", n, m])),
            1 => (Question::Channels, wire(&[b"PUBSUB", b"CHANNELS"])),
            _ => (Question::Numpat, wire(&[b"PUBSUB", b"NUMPAT"])),
        };
        episode.asker.sent += 1;
        episode.asker.asked = Some(Asked { question, confirmed, gone, patterns });
        self.send(episode.asker.cell, episode.asker.fd, &[command]);
    }

    /// The asker's reply, if it is read.
    fn answered(&mut self, episode: &mut Episode) {
        let bytes = self.recv(episode.asker.cell, episode.asker.fd);
        episode.asker.rx.extend_from_slice(&bytes);
        let Some(length) = frame_len(&episode.asker.rx) else { return };
        let raw: Vec<u8> = episode.asker.rx.drain(..length).collect();
        let asked = episode.asker.asked.take();
        let question = asked.as_ref().map(|asked| asked.question);
        let judged = asked.and_then(|asked| match asked.question {
            Question::Numsub => self.judge_counts(episode, &asked, &raw),
            Question::Channels => self.judge_list(episode, &asked, &raw),
            Question::Numpat => self.judge_patterns(episode, &asked, &raw),
        });
        if judged.is_none() {
            let text = String::from_utf8_lossy(&raw).into_owned();
            let text = format!("asker: wire.reply_order: {text:?} answers no {question:?}");
            self.violations.push(Clause::here(), text);
        }
    }

    /// A `NUMSUB`'s counts stand between their bounds. `None` for a frame that is none.
    fn judge_counts(&mut self, episode: &Episode, asked: &Asked, raw: &[u8]) -> Option<()> {
        for (name, count) in [N, M].into_iter().zip(numsub_counts(raw, &episode.names)?) {
            let (lower, upper) = episode.bounds(asked, name);
            let pair = lower.iter().any(|cell| *cell > 1);
            let lower: usize = lower.iter().sum();
            if !(lower..=upper).contains(&count) {
                let step = self.step;
                self.violations.push(Clause::here(), format!(
                    "asker step {step}: numsub.bounds: {name:?} is {count}, not {lower} to {upper}"
                ));
            }
            self.reached.numsub_spread += u64::from(lower < upper);
            self.reached.numsub_exact += u64::from(lower == upper && lower > 0);
            self.reached.numsub_pair += u64::from(pair);
        }
        Some(())
    }

    /// `CHANNELS` lists a name that one subscription holds the whole command, never one that none
    /// holds at any step of it, and each once in the order of the bytes.
    fn judge_list(&mut self, episode: &Episode, asked: &Asked, raw: &[u8]) -> Option<()> {
        let listed = listed_names(raw)?;
        let step = self.step;
        if !listed.is_sorted_by(|a, b| a < b) {
            let text = format!("asker step {step}: channels.order: {} names", listed.len());
            self.violations.push(Clause::here(), text);
        }
        for name in [N, M] {
            let (lower, upper) = episode.bounds(asked, name);
            let lower: usize = lower.iter().sum();
            let found = listed.contains(&&episode.names[at(name)][..]);
            if (lower > 0 && !found) || (upper == 0 && found) {
                self.violations.push(Clause::here(), format!(
                    "asker step {step}: channels.bounds: {name:?} is listed: {found}, at {lower} \
                     to {upper}"
                ));
            }
            self.reached.channels_standing += u64::from(lower > 0);
            self.reached.channels_spread += u64::from(lower == 0 && upper > 0);
            self.reached.channels_ended +=
                u64::from(upper == 0 && !asked.gone[at(name)].is_empty());
        }
        Some(())
    }

    /// `NUMPAT` counts each pattern that one holder holds the whole command once, and none that no
    /// holder holds at any step of it.
    fn judge_patterns(&mut self, episode: &Episode, asked: &Asked, raw: &[u8]) -> Option<()> {
        let count: usize =
            std::str::from_utf8(raw).ok()?.strip_prefix(':')?.trim_end().parse().ok()?;
        let (mut lower, mut upper, mut pair) = (0, 0, false);
        for pattern in 0..episode.patterns.len() {
            let (mut held, mut gone) = (0, 0);
            for (holder, asked) in episode.holders.iter().zip(&asked.patterns) {
                let (shown, sent) = asked[pattern];
                let stands = holder.sent[pattern] == sent;
                held += usize::from(stands && shown == Shown::Held);
                gone += usize::from(stands && shown == Shown::Gone);
            }
            lower += usize::from(held > 0);
            upper += usize::from(gone < episode.holders.len());
            pair |= held > 1;
        }
        if !(lower..=upper).contains(&count) {
            let step = self.step;
            self.violations.push(
                Clause::here(),
                format!("asker step {step}: numpat.bounds: {count}, not {lower} to {upper}"),
            );
        }
        self.reached.numpat_spread += u64::from(lower < upper);
        self.reached.numpat_exact += u64::from(lower == upper && lower > 0);
        self.reached.numpat_pair += u64::from(pair);
        Some(())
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
            subscriber.closed = self.cells[cell].net.borrow().closed(fd);
        }
        self.read_patterns(episode);
        self.answered(episode);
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
                violations.push(
                    Clause::here(),
                    format!(
                        "{}: order.no_hold: publish {publish} is counted and not on the wire",
                        subscriber.label
                    ),
                );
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
            episode.subscribers[number].subscribe_sent = true;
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
        if episode.asker.asked.is_some() {
            self.violations
                .push(Clause::here(), "asker: wire.complete: a question is unanswered".to_string());
        }
        for (number, subscriber) in episode.subscribers.iter().enumerate() {
            let Subscriber { label, .. } = subscriber;
            if !subscriber.done() || episode.counted != episode.published.len() {
                self.violations.push(
                    Clause::here(),
                    format!("{label}: wire.complete: a command is unanswered"),
                );
                continue;
            }
            self.reached.own_frames += subscriber.own_frames;
            self.reached.quit += u64::from(subscriber.ends == Ends::Quits && subscriber.closed);
            self.reached.killed +=
                u64::from(subscriber.ends == Ends::IsKilled && subscriber.closed);
            self.reached.ended_in_window += u64::from(subscriber.ended_in_its_window());
            let mut missed = None;
            for (publish, published) in episode.published.iter().enumerate() {
                let got = subscriber.received.iter().filter(|id| **id == publish).count();
                let reached = subscriber.reached_by(published);
                let judged = !excluded(&episode.subscribers, number, published);
                if got > 1 || (got == 0 && judged && reached) {
                    self.violations.push(Clause::here(), format!(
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
                    self.violations.push(Clause::here(), format!(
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
        let asker = (episode.asker.cell, episode.asker.fd);
        let holders = episode.holders.iter().map(|holder| (holder.cell, holder.fd));
        let others = [asker, episode.publisher].into_iter().chain(episode.killer).chain(holders);
        for (cell, fd) in subscribers.chain(others) {
            self.cells[cell].net.borrow_mut().client_close(fd);
        }
        (0..SETTLE_ROUNDS).for_each(|_| self.step(false));
        for (index, cell) in self.cells.iter().enumerate() {
            let (_, _, bytes) = cell.plane.pubsub_gauges();
            if bytes != 0 {
                self.violations
                    .push(Clause::here(), format!("cell {index}: {bytes} pub/sub bytes at rest"));
            }
        }
    }

    /// The crowd: subscribed on a drawn cell, every confirmation read, then reset in one step.
    fn crowd(&mut self) {
        let index = self.draw(u64::from(CELLS)) as usize;
        let fds: Vec<RawFd> = (0..CROWD).map(|_| self.connect(index, false)).collect();
        for (number, &fd) in fds.iter().enumerate() {
            let names: Vec<Vec<u8>> = (0..CROWD_NAMES)
                .map(|name| format!("crowd:{number}:{name}").into_bytes())
                .collect();
            for some in names.chunks(1_000) {
                let mut argv: Vec<&[u8]> = vec![b"SUBSCRIBE"];
                argv.extend(some.iter().map(Vec::as_slice));
                self.send(index, fd, &[wire(&argv)]);
            }
        }
        // A client's confirmations end with the count of its last name.
        let last = format!(":{CROWD_NAMES}\r\n");
        let mut read: [Vec<u8>; CROWD] = Default::default();
        let confirmed =
            |read: &[Vec<u8>]| read.iter().filter(|rx| rx.ends_with(last.as_bytes())).count();
        self.lists_read = false;
        let started = self.step;
        while confirmed(&read) < CROWD && self.step - started < EPISODE_STEPS_MAX {
            self.step(false);
            for (&fd, rx) in fds.iter().zip(&mut read) {
                rx.extend(self.recv(index, fd));
            }
        }
        if confirmed(&read) < CROWD {
            let bytes = read.each_ref().map(Vec::len);
            let tail = &read[0][read[0].len().saturating_sub(80)..];
            let text = format!(
                "crowd: wire.complete: {bytes:?} bytes of confirmations read, the first's last {}",
                tail.escape_ascii()
            );
            self.violations.push(Clause::here(), text);
        }
        for &fd in &fds {
            self.cells[index].net.borrow_mut().client_reset(fd);
        }
        self.lists_read = true;
        let started = self.step;
        let mut falls_made = false;
        while !falls_made && self.step - started < EPISODE_STEPS_MAX {
            self.step(true);
            let node = &self.cells[index].node;
            let owed = node.close_falls_owed.get();
            self.reached.falls_owed_steps += u64::from(owed > 0);
            falls_made = owed == 0 && node.close_falls_deferred.get() > 0;
        }
        if !falls_made {
            self.violations
                .push(Clause::here(), "crowd: falls.made: none was, or one waits".into());
        }
        self.lists_read = false;
        // Each slot vacates once its names are ended, a slice a turn; the last slice's deltas are
        // still on their way to the owners then.
        let started = self.step;
        while self.cells[index].plane.connections() > 0 && self.step - started < EPISODE_STEPS_MAX {
            self.step(false);
        }
        (0..SETTLE_ROUNDS).for_each(|_| self.step(false));
        self.lists_read = true;
        self.step(false);
        for (index, cell) in self.cells.iter().enumerate() {
            let (_, _, bytes) = cell.plane.pubsub_gauges();
            if bytes != 0 {
                let text = format!("crowd: cell {index}: {bytes} pub/sub bytes at rest");
                self.violations.push(Clause::here(), text);
            }
            self.reached.falls_deferred += cell.node.close_falls_deferred.get();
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
            ("numsub-spread", reached.numsub_spread),
            ("numsub-exact", reached.numsub_exact),
            ("numsub-pair", reached.numsub_pair),
            ("channels-standing", reached.channels_standing),
            ("channels-spread", reached.channels_spread),
            ("channels-ended", reached.channels_ended),
            ("numpat-spread", reached.numpat_spread),
            ("numpat-exact", reached.numpat_exact),
            ("numpat-pair", reached.numpat_pair),
            ("uncounted-held", reached.uncounted_held),
            ("uncounted-left", reached.uncounted_left),
            ("quit", reached.quit),
            ("killed", reached.killed),
            ("ended-in-window", reached.ended_in_window),
            ("falls-deferred", reached.falls_deferred),
            ("falls-owed-steps", reached.falls_owed_steps),
        ] {
            if count == 0 {
                let text = format!("VACUOUS push-order: {clause} — reached by no episode");
                self.violations.push(Clause::named(clause), text);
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
        Get => wire(&[b"GET", &episode.subscribers[number].key]),
        Publish => wire(&[b"PUBLISH", name(N), payload.as_bytes()]),
        Subscribe(subscribed) => {
            let fillers = &episode.fillers[..episode.subscribers[number].fillers_owed];
            let mut argv: Vec<&[u8]> = vec![b"SUBSCRIBE"];
            argv.extend(fillers.iter().map(Vec::as_slice));
            argv.push(name(subscribed));
            wire(&argv)
        }
        Unsubscribe(left) => wire(&[b"UNSUBSCRIBE", name(left)]),
        Quit => wire(&[b"QUIT"]),
    };
    commands.iter().map(encode).collect()
}

#[must_use]
pub fn run_push_order_scenario(seed: u64) -> PushOrderReport {
    let mut run = boot(seed);
    (0..EPISODES).for_each(|index| run.episode(index));
    run.crowd();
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

/// `m45-push-order`'s shard: what its episodes reached, each clause a seed's own.
#[derive(Default)]
pub struct PushOrderFold {
    holds: u64,
    skips: u64,
    reach: u64,
    ahead: u64,
    own: u64,
    missed: u64,
    excluded: u64,
    stalled: u64,
    spread: u64,
    exact: u64,
    pair: u64,
    /// `CHANNELS`' names that had to be listed, could be, and could not.
    listed: [u64; 3],
    /// `NUMPAT`s between two bounds, exact, and over a pattern held twice.
    patterns: [u64; 3],
    uncounted: u64,
    uncounted_left: u64,
    quit: u64,
    killed: u64,
    ended_in_window: u64,
    falls_deferred: u64,
    falls_owed_steps: u64,
}

impl Fold for PushOrderFold {
    type Report = PushOrderReport;

    fn absorb(&mut self, report: &Self::Report) {
        self.holds += report.reached.barrier_holds;
        self.skips += report.reached.reserved_skips;
        self.reach += report.reached.reach_judged;
        self.ahead += report.reached.pushes_ahead_of_reply;
        self.own += report.reached.own_frames;
        self.missed += report.reached.unsub_missed;
        self.excluded += report.reached.excluded_c46;
        self.stalled += report.reached.deltas_stalled;
        self.spread += report.reached.numsub_spread;
        self.exact += report.reached.numsub_exact;
        self.pair += report.reached.numsub_pair;
        let reached = &report.reached;
        let listed = [reached.channels_standing, reached.channels_spread, reached.channels_ended];
        let patterns = [reached.numpat_spread, reached.numpat_exact, reached.numpat_pair];
        for (sums, read) in [(&mut self.listed, listed), (&mut self.patterns, patterns)] {
            sums.iter_mut().zip(read).for_each(|(sum, read)| *sum += read);
        }
        self.uncounted += report.reached.uncounted_held;
        self.uncounted_left += report.reached.uncounted_left;
        self.quit += report.reached.quit;
        self.killed += report.reached.killed;
        self.ended_in_window += report.reached.ended_in_window;
        self.falls_deferred += report.reached.falls_deferred;
        self.falls_owed_steps += report.reached.falls_owed_steps;
    }

    fn coverage(&self) -> String {
        let Self { holds, skips, reach, ahead, own, missed, excluded, stalled, .. } = self;
        let Self { spread, exact, pair, uncounted, uncounted_left, .. } = self;
        let Self { quit, killed, ended_in_window, falls_deferred, falls_owed_steps, .. } = self;
        let Self { listed: [standing, either, ended], .. } = self;
        let Self { patterns: [between, counted, twice], .. } = self;
        format!(
            "{holds} barrier holds, {skips} reserved skips, {reach} publishes judged to reach, \
             {ahead} pushes ahead of a reply, {own} own frames, {missed} unsubscriptions missed, \
             {stalled} delta steps stalled, {excluded} publishes excluded_c46; NUMSUB counts: \
             {spread} between two bounds, {exact} exact, {pair} over a cell's pair; CHANNELS' \
             names: {standing} standing, {either} between, {ended} ended; NUMPAT's counts: \
             {between} between two bounds, {counted} exact, {twice} over a pattern held twice; an \
             uncounted member held in {uncounted} iterations, {uncounted_left} left another; \
             {quit} subscribers quit, {killed} killed, {ended_in_window} ended in their window; \
             {falls_deferred} falls left to a lap, {falls_owed_steps} steps ended with one owed"
        )
    }

    fn manifest_tail(&self) -> String {
        let Self { holds, skips, reach, ahead, own, missed, excluded, stalled, .. } = self;
        let Self { spread, exact, pair, uncounted, uncounted_left, .. } = self;
        let Self { quit, killed, ended_in_window, falls_deferred, falls_owed_steps, .. } = self;
        format!(
            "holds={holds} skips={skips} reach_judged={reach} ahead={ahead} own={own} \
             unsub_missed={missed} deltas_stalled={stalled} excluded_c46={excluded} \
             numsub_spread={spread} numsub_exact={exact} numsub_pair={pair} \
             uncounted_held={uncounted} uncounted_left={uncounted_left} quit={quit} \
             killed={killed} ended_in_window={ended_in_window} falls_deferred={falls_deferred} \
             falls_owed_steps={falls_owed_steps}"
        )
    }

    fn shard_end_clauses(&self) -> Vec<String> {
        Vec::new()
    }
}
