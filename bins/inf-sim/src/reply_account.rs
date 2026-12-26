//! `m45-reply-account`: a connection's reply account under clients that do not read (ADR-0249
//! D8, D10).
//!
//! One node of [`CELLS`] cells, or of `--cells`, runs its schedules in turn, the first four each
//! on a cell of its own, since the gauge it reads is the most any connection of a cell was charged
//! since boot, and the others on the second's. A node of one cell runs those that ask no other
//! cell: 0, 2, 5, 6 and 7.
//!
//! 0. **Paced.** Three clients of one cell write a pipeline each before one byte is read: `GET`s
//!    of replies of [`REPLY_BYTES`], of keys on every cell, then small ones past the queue's count
//!    mark. The first of them are its own cell's, more than the account has receivers, so PARSE's
//!    stage promises them in runs and spends each one. One reads nothing until its cell holds a
//!    command and stands still, one reads in draws, one reads all it is sent. Every cell stalls as
//!    the seed draws.
//! 1. **Pushed.** A RESP3 subscriber asks for a document of another cell that streams and reads
//!    nothing, and with its frame open in the output messages arrive that wait behind it, more of
//!    them than the account holds.
//! 2. **Timeout.** Two clients pipeline as in the first schedule, one reading nothing and one a
//!    little every 100 ms, a send of each waiting on its read; then `timeout 2`, and ten seconds.
//! 3. **Gathered.** Three clients of one cell write pipelines of gathers, each a leg at every cell,
//!    its own included, whose parts stand until the reply's header: `JSON.MGET`, `KEYS` and
//!    `PUBSUB NUMPAT`, behind replies that fill the column and ahead of more commands than it has
//!    receivers. One reads nothing until its first gather waits with room for one receiver and not
//!    for a leg a cell, one reads in draws, one reads all it is sent. A fourth writes one gather
//!    among small `GET`s, so the commands behind it are all that holds its account. Every cell
//!    stalls as the seed draws.
//! 4. **Streams**, on the same cell. Three clients pipeline more `JSON.GET`s than a connection may
//!    have streams open, of documents of two other cells, one a cell that streams and one that a
//!    chunk holds whole, and a small `GET`: one reads in draws, one reads nothing until the others
//!    end, and one is reset with its streams open, at a step the seed draws. Then three more ask
//!    for a document that streams and for others behind it, and `FLUSHALL` takes the streams'
//!    sources back, at a step the seed draws past the first chunk of the one that reads nothing.
//!    Every cell stalls as the seed draws.
//! 5. **Bare.** A subscriber of [`BARE_NAMES`] names reads nothing and ends them all with one bare
//!    `UNSUBSCRIBE`: its slices fill the account and a later one waits for room. Then it reads in
//!    draws under the late feed of the next schedule, its channel the last name that ends, and a
//!    `PING` and a `QUIT` are answered behind it.
//! 6. **Subscribed**, once a protocol. A subscriber reads nothing: its messages pass the account's
//!    bound, a `PING` behind them is answered, then `PING`s of [`REPLY_BYTES`] fill the account's
//!    other column, one is held, and an `UNSUBSCRIBE`, a command no table has and a `QUIT` wait
//!    behind it. Then it reads in draws, a message published every [`LATE_STEPS`] steps meanwhile.
//!    Every cell stalls as the seed draws.
//! 7. **Own.** A client hears its own channel, another cell's, by eight names, reads nothing and
//!    publishes [`OWN_PUBLISHES`] messages, each eight frames of its own: they close it at its
//!    class's limit.
//!
//! The oracles, after every iteration. F1: each connection's buffers are walked (`plane.
//! conn_replies_for_sim`: bytes and capacities, never the account's sums), a block of a client that
//! hears messages read for the header of one, which no reply here holds, and what its replies and
//! its messages hold there is what the account says they do, term by term; the replies' part is at
//! most the gauge the account raised, and the gauge at most the account's bound, computed here.
//! No receiver is promised on a connection whose client read all it was owed. What its client has
//! not been sent, by the same walk, is what the output limit reads, and a subscriber's is at most
//! its limit, one frame and the account's bound. F18: a command waits for
//! room only while its connection owes a reply, a receiver is promised or a reply's byte stands in
//! the output, never for a message; and it runs before its client read more than what stood unread
//! as it was held, a chunk and one frame. F4: cells that make no progress for [`QUIET_STEPS`] steps
//! while a client that reads is owed a byte are quiescent: red. Every client holds the bytes it is
//! owed, in order, and no other: a message never lands inside a frame, and none follows the
//! confirmation that ends it. F6: ten seconds after `timeout 2` the client that reads nothing is
//! closed and the slow reader is not. Engagement: a command was held on the paced cell and on the
//! timeout's, the client that read nothing had a send waiting on its read, the paced cell staged
//! more commands than one run promises, a subscriber's messages passed the bound at an answer and
//! at a hold, a slice of a bare form waited for room, and a gather with a leg at every cell was
//! held where one receiver was free.
//!
//! The streams' oracles (ADR-0249 D5). A connection has at most a stream for each entry it was
//! admitted with, 32 on an even seed and the one it ships with on an odd one; the owners' streams
//! in use are at most the entries out at the connections, each read where it stands, so no stream
//! is open that no budget covers; and once every client was answered or is gone, no stream and no
//! entry is in use and no pair holds a request's bytes. A client whose documents were flushed
//! reads each reply whole, nil, or the one refusal of a stream lost unserved, in order, up to its
//! `QUIT`'s; or, of a stream lost behind a chunk, a prefix, and then the close: no byte follows
//! that chunk (D4). Engagement: a document came whole in one chunk, and a stream was cut.

use std::os::fd::RawFd;
use std::rc::Rc;

use inf_alloc::BufferPool;
use inf_fabric::{Mesh, MeshConfig};
use inf_foundation::rng::{Entropy, SplitMix64};
use inf_foundation::time::{Clock as _, Nanos, VirtualClock};
use inf_foundation::{CellId, hash64};
use inf_runtime::{CellLoop, LoopConfig};
use inf_server::{ConnReplies, NodeInfo, NoopObserver, ReplyBuffers, ServerPlane, StdSegmentFs};
use inf_store::{KeyspaceSeed, SlotRouter, StoreConfig};
use inf_wire::{Domain, Refusal};

use crate::driver::{Clause, Violations};
use crate::net::{CellNet, Plant, SimDriver, listener_fd};

/// The node's cells where `--cells` names none.
pub const CELLS: u16 = 4;
/// Four schedules, a cell each; or one cell, and the schedules that ask no other.
pub const CELLS_MIN: u16 = 4;
const STEP_NS: u64 = 10_000;
/// The timeout schedule's step: ten seconds are 10,000 of them.
const TIMEOUT_STEP_NS: u64 = 1_000_000;
const BUFFER_BYTES: usize = 4_096;
const BUFFERS: usize = 256;
/// Steps with no progress while a reader is owed: quiescence (F4).
const QUIET_STEPS: u64 = 4_000;
/// A schedule's hang bound, in steps: past it the run is red, never green.
const SCHEDULE_STEPS_MAX: u64 = 400_000;
const STALL_STEPS_MAX: u64 = 32;
/// A reply under the account's whole receiver, its frame included.
const REPLY_BYTES: usize = 60 << 10;
/// The account's bound (ADR-0249 D8): 32 chunks of 64 KiB, or one for every cell above 32.
/// Written here and not read from the server's limits.
const CHUNK_BYTES: u64 = 65_536;
const RECEIVERS_MIN: u64 = 32;
/// The `GET`s of a pipeline: large ones past the account, small ones past the queue's count mark.
const LARGE_GETS: usize = 240;
const SMALL_GETS: usize = 1_100;
/// The large ones that lead a pipeline at its own cell, past a run of the widest account the
/// smokes read (`--cells 33`).
const OWN_GETS: usize = 48;
/// What a client's socket holds unread before a send to it waits.
const WINDOW_BYTES: usize = 8_192;
/// The document past one chunk, and the messages that arrive behind its open frame, 4 MB.
const DOC_TEXT_BYTES: usize = 1 << 20;
const MESSAGES: usize = 40;
const MESSAGE_BYTES: usize = 100_000;
/// A gather's document of each cell, whose leg answers it under a chunk, and the gathers of a
/// pipeline.
const LEG_TEXT_BYTES: usize = 40 << 10;
const GATHERS: usize = 6;
/// The large `PING`s of the subscribed schedule, past the widest account the smokes read, and the
/// steps between two messages while its client reads: a message holds a hundred times what a
/// client reads in a step, so they come faster than it reads them.
const LARGE_PINGS: usize = 40;
const LATE_STEPS: u64 = 16;
/// The own schedule's names of one channel, its messages, and their payload: three publishes and a
/// half reach the limit, and eight frames past it, less one, pass what the oracle allows.
const OWN_NAMES: usize = 8;
const OWN_PUBLISHES: usize = 6;
const OWN_BYTES: usize = 1_200_000;
/// The hard limit of the `pubsub` class the node boots with.
const LIMIT_BYTES: u64 = 32 << 20;
/// The names a bare form ends, and the bytes of each: their confirmations pass the widest account
/// the smokes read, in slices of nine receivers.
const BARE_NAMES: usize = 5_000;
const BARE_NAME_BYTES: usize = 500;
/// What left the output unread at most: a client's window and the send behind it.
const IN_FLIGHT_BYTES: usize = WINDOW_BYTES + BUFFER_BYTES;
/// A document of two chunks, the stream entries an even seed's connections have, a gate unit each
/// whatever the node's cells (ADR-0177 D4), where an odd seed's have the one they ship with, and
/// the `JSON.GET`s a client pipelines: past them by more than a first read of its request may leave
/// behind, since a pump at its head's stream reads no further.
const WIDE_TEXT_BYTES: usize = 90 << 10;
const STREAMS_OPEN: usize = 32;
const STREAMS_ASKED: usize = STREAMS_OPEN + 16;
/// A document whose reply one chunk holds, so its owner answers it whole.
const NARROW_TEXT_BYTES: usize = 9 << 10;
/// What a client asks behind the document whose stream is lost, and the most steps drawn between
/// that stream's first chunk and the flush.
const LOST_BEHIND: usize = 12;
const LOST_STEPS_MAX: u64 = 64;
/// F6's bar in steps of 1 ms, and the slow reader's period.
const TIMEOUT_STEPS: u64 = 10_000;
const SLOW_READ_STEPS: u64 = 100;

type Plane = ServerPlane<NoopObserver, StdSegmentFs>;

/// What the schedules reached.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct Reached {
    /// The gauge of each schedule's cell at its end: paced, pushed, timeout.
    pub charged: [u64; 3],
    /// The highest walk of each schedule's cell.
    pub walked: [u64; 3],
    /// Commands held for room on the paced cell and on the timeout's.
    pub holds: [u64; 2],
    /// Commands PARSE's stage executed on the paced cell.
    pub staged: u64,
    /// Whether the client that reads nothing had a send waiting on its read.
    pub send_waited: [bool; 2],
    /// Virtual milliseconds from `timeout` to the silent client's close.
    pub closed_after_ms: u64,
    /// The most stream entries a connection of the streams' cell had out, and the owners' streams
    /// in use as its client was reset.
    pub streams: [u64; 2],
    /// The legs of a gather that was held where one receiver was free, once its client read it.
    pub legs: u64,
    /// The documents read whole from one chunk, and the streams lost behind their first.
    pub narrow: u64,
    pub cut: u64,
    /// Whether a subscriber's messages stood past the bound as a reply was written behind them,
    /// and as a command of its waited for its replies.
    pub messages_past_the_bound: [bool; 2],
    /// Whether a client's own messages closed it at its limit.
    pub own_closed: bool,
    /// The most bytes a subscriber read while a command of its was held: with no message unread,
    /// and with some.
    pub hold_read: [u64; 2],
    /// The slices of a bare form that waited for room.
    pub slices_held: u64,
}

#[derive(Debug)]
pub struct ReplyAccountReport {
    pub violations: Violations,
    pub reached: Reached,
    pub scheduler_steps: u64,
    pub trace_hash: u64,
    pub state_hash: u64,
}

impl std::fmt::Display for ReplyAccountReport {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let reached = &self.reached;
        write!(
            f,
            "charged at the most {:?} B, walked {:?} B, commands held {:?}, {} staged, closed {} \
             ms after timeout, {} legs a gather, streams {:?}, {} documents whole, {} streams cut, \
             {:?} B read in a subscriber's hold, {} steps, hash {:#018x}",
            reached.charged,
            reached.walked,
            reached.holds,
            reached.staged,
            reached.closed_after_ms,
            reached.legs,
            reached.streams,
            reached.narrow,
            reached.cut,
            reached.hold_read,
            self.scheduler_steps,
            self.trace_hash
        )
    }
}

impl ReplyAccountReport {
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

/// How a client reads.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Reads {
    All,
    /// Up to a drawn count of bytes, at odds of one step in two.
    Draws,
    /// One window every [`SLOW_READ_STEPS`].
    Slowly,
    Nothing,
}

/// One client: the bytes it is owed, and how many of them it holds.
struct Client {
    label: &'static str,
    cell: usize,
    fd: RawFd,
    reads: Reads,
    owed: Vec<u8>,
    held: usize,
    /// Its documents are flushed under it, or its subscriber leaves as it publishes: `owed` is what
    /// it read, judged at its end.
    flushed: bool,
    /// The messages beside its replies, for a client that subscribed.
    hears: Option<Hears>,
    /// The hold its connection waits in, as it was first seen.
    hold: Option<Hold>,
    /// The reply bytes the last walk found in its connection's blocks.
    unread: usize,
}

/// What a subscriber reads beside each other: its replies and its messages, each in its order.
struct Hears {
    proto: u8,
    /// Its own channel: what is published to one subscriber reaches no other.
    channel: &'static str,
    replies: Vec<Vec<u8>>,
    messages: Vec<Vec<u8>>,
    /// Those read whole.
    read: [usize; 2],
    /// The messages it is owed; the rest may or may not reach it.
    messages_owed: usize,
    /// The reply behind which no message may come.
    ends: Option<usize>,
    /// The frame it reads.
    partial: Vec<u8>,
    /// The payload of its largest message.
    payload: usize,
}

impl Hears {
    fn new(proto: u8, channel: &'static str) -> Hears {
        let (replies, messages, partial) = (Vec::new(), Vec::new(), Vec::new());
        Hears {
            proto,
            channel,
            replies,
            messages,
            read: [0; 2],
            messages_owed: 0,
            ends: None,
            partial,
            payload: MESSAGE_BYTES,
        }
    }

    /// A push of `verb` for its channel, up to its last element.
    fn push(&self, verb: &str) -> Vec<u8> {
        self.push_of(verb, self.channel.as_bytes())
    }

    fn push_of(&self, verb: &str, name: &[u8]) -> Vec<u8> {
        let mark = if self.proto == 3 { '>' } else { '*' };
        let head = format!("{mark}3\r\n");
        [head.as_bytes(), &bulk(verb.as_bytes()), &bulk(name)].concat()
    }

    /// It is owed the confirmation of `verb` over `name`, which leaves it `count` names.
    fn confirmed(&mut self, verb: &str, name: &[u8], count: usize) {
        let frame = [self.push_of(verb, name), format!(":{count}\r\n").into_bytes()].concat();
        self.replies.push(frame);
    }

    /// One message of [`MESSAGE_BYTES`] of its channel, which it may be owed.
    fn message(&mut self) -> Vec<u8> {
        let payload = [b'm'; MESSAGE_BYTES];
        self.messages.push([self.push("message"), bulk(&payload)].concat());
        wire(&[b"PUBLISH", self.channel.as_bytes(), &payload])
    }

    /// The bytes read next, or where they stop being a reply's or a message's.
    fn take(&mut self, got: &[u8]) -> Result<(), String> {
        self.partial.extend_from_slice(got);
        while !self.partial.is_empty() {
            let ended = self.ends.is_some_and(|ends| self.read[0] > ends);
            let message = self.messages.get(self.read[1]).filter(|_| !ended);
            let next = [self.replies.get(self.read[0]), message];
            let read = |frame: &&Vec<u8>| {
                let length = frame.len().min(self.partial.len());
                frame[..length] == self.partial[..length]
            };
            let Some(kind) = next.iter().position(|frame| frame.as_ref().is_some_and(read)) else {
                let text = &self.partial[..self.partial.len().min(48)];
                let [replies, messages] = self.read;
                return Err(format!(
                    "{:?} behind {replies} replies and {messages} messages",
                    String::from_utf8_lossy(text)
                ));
            };
            let length = next[kind].map_or(0, Vec::len);
            if self.partial.len() < length {
                break;
            }
            self.partial.drain(..length);
            self.read[kind] += 1;
        }
        Ok(())
    }

    fn owed_bytes(&self) -> usize {
        let messages = &self.messages[self.read[1].min(self.messages_owed)..self.messages_owed];
        let frames = self.replies[self.read[0]..].iter().chain(messages);
        frames.map(Vec::len).sum::<usize>().saturating_sub(self.partial.len())
    }
}

/// A command that waits for room: which hold of its cell's count it is, what its client had read
/// as it was first seen, and the most it may read before the command runs.
#[derive(Clone, Copy)]
struct Hold {
    nth: u64,
    read: usize,
    most: usize,
    /// Whether messages stood unread at the hold.
    fed: bool,
}

impl Client {
    /// The bytes it is owed and has not read.
    fn owes(&self) -> usize {
        self.hears.as_ref().map_or_else(|| self.owed.len() - self.held, Hears::owed_bytes)
    }
}

/// What a connection's blocks hold by the walk: the capacities of the blocks of replies alone, the
/// reply bytes of the others, the messages' part, and every reply byte.
#[derive(Default)]
struct Walk {
    columns: [usize; 3],
    replies: usize,
    /// The bytes not sent, in the blocks and waiting.
    unsent: usize,
}

fn walk(buffers: &ReplyBuffers<'_>, hears: bool) -> Walk {
    let mut walk = Walk::default();
    for (length, capacity) in &buffers.waiting {
        walk.columns[2] += capacity;
        walk.unsent += length;
    }
    for (bytes, capacity) in &buffers.blocks {
        walk.unsent += bytes.len();
        let messages = if hears { message_bytes(bytes) } else { 0 };
        let replies = bytes.len() - messages;
        walk.replies += replies;
        if messages == 0 {
            walk.columns[0] += capacity;
        } else {
            walk.columns[1] += replies;
            walk.columns[2] += capacity - replies;
        }
    }
    walk.unsent -= buffers.sent;
    walk
}

/// The bytes of a block that delivered messages are, by their own headers and lengths.
fn message_bytes(block: &[u8]) -> usize {
    /// What a message's push begins with past its first byte, and the bulks behind that.
    const HEADERS: [(&[u8], usize); 2] =
        [(b"3\r\n$7\r\nmessage\r\n", 2), (b"4\r\n$8\r\npmessage\r\n", 3)];
    let begins = |rest: &[u8]| {
        HEADERS.into_iter().find(|(header, _)| rest.get(1..).is_some_and(|b| b.starts_with(header)))
    };
    let (mut at, mut sum) = (0, 0);
    while at < block.len() {
        let rest = &block[at..];
        if let Some((header, bulks)) = begins(rest) {
            let length = (0..bulks).fold(1 + header.len(), |length, _| {
                length + bulk_len(&rest[length..]).expect("a message's channel or payload")
            });
            sum += length;
            at += length;
            continue;
        }
        if let Some(length) = confirmation_len(rest) {
            at += length;
            continue;
        }
        // A whole `PING`'s answer is stepped over; past anything else, a piece of a streamed
        // document among it, the next header is looked for.
        let pong = rest.strip_prefix(b"*2\r\n$4\r\npong\r\n").map(|bulk| (14, bulk));
        let (lead, bulk) = pong.unwrap_or((0, rest));
        at += match bulk_len(bulk).filter(|length| lead + length <= rest.len()) {
            Some(length) => lead + length,
            None => {
                let next = (1..rest.len()).find(|&next| begins(&rest[next..]).is_some());
                next.unwrap_or(rest.len())
            }
        };
    }
    sum
}

/// The length of the confirmation `bytes` begin with, its name stepped over unread.
fn confirmation_len(bytes: &[u8]) -> Option<usize> {
    let frame = bytes.get(1..)?.strip_prefix(b"3\r\n")?;
    let verb = bulk_len(frame).filter(|&verb| frame[..verb].ends_with(b"subscribe\r\n"))?;
    let name = verb + bulk_len(&frame[verb..])?;
    let count = frame.get(name..)?.strip_prefix(b":")?;
    let count = count.iter().take(22).position(|&byte| byte == b'\n')?;
    Some(4 + name + 1 + count + 1)
}

/// The length of the bulk string `bytes` begin with, its frame included.
fn bulk_len(bytes: &[u8]) -> Option<usize> {
    let line = bytes.strip_prefix(b"$")?;
    let digits = line.iter().take(20).position(|&byte| byte == b'\r')?;
    let length: usize = std::str::from_utf8(&line[..digits]).ok()?.parse().ok()?;
    Some(1 + digits + 2 + length + 2)
}

struct Run {
    cells: Vec<Cell>,
    clock: Rc<VirtualClock>,
    rng: SplitMix64,
    step: u64,
    step_ns: u64,
    stalls: bool,
    trace: u64,
    clients: Vec<Client>,
    violations: Violations,
    reached: Reached,
    /// The pushed schedule's cell.
    pushed: usize,
    streams_red: bool,
    /// The stream entries of a connection, by the seed.
    entries: u64,
}

fn boot(seed: u64, cells: u16) -> Run {
    let clock = Rc::new(VirtualClock::default());
    clock.advance(Nanos(1));
    let mesh = Mesh::new(cells, MeshConfig::default()).into_iter().enumerate();
    let built = mesh.map(|(index, fabric)| {
        let cell = u16::try_from(index).expect("a u16 cell");
        let net = CellNet::new(cell, seed, Plant::None);
        let (node, admission) = NodeInfo::try_default().expect("fixture cache allocation");
        let node = Rc::new(node);
        node.rng_state.set(seed ^ (0xACC0_0000 + u64::from(cell)));
        let (mut plane, serve_mark, timers, executor) = Plane::new(
            CellId(cell),
            cells,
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
        if seed.is_multiple_of(2) {
            plane.set_conn_streams_for_sim(STREAMS_OPEN as u32);
        }
        // As `infinityd` ships it: a run's receivers are promised and spent by the stage alone.
        plane.set_parse_batch_prefetch(true);
        let reactor = CellLoop::new(
            SimDriver::new(Rc::clone(&net)),
            Rc::clone(&clock),
            BufferPool::new(BUFFERS, BUFFER_BYTES),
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
        rng: SplitMix64::new(seed ^ 0xACC0_0000),
        step: 0,
        step_ns: STEP_NS,
        stalls: false,
        trace: 0,
        clients: Vec::new(),
        violations: Violations::new(),
        reached: Reached::default(),
        pushed: usize::MAX,
        streams_red: false,
        entries: if seed.is_multiple_of(2) {
            STREAMS_OPEN as u64
        } else {
            RECEIVERS_MIN.max(u64::from(cells))
        },
    }
}

pub(crate) fn wire(argv: &[&[u8]]) -> Vec<u8> {
    let mut out = format!("*{}\r\n", argv.len()).into_bytes();
    argv.iter().for_each(|arg| out.extend_from_slice(&bulk(arg)));
    out
}

fn bulk(text: &[u8]) -> Vec<u8> {
    [format!("${}\r\n", text.len()).as_bytes(), text, b"\r\n"].concat()
}

/// The value of [`REPLY_BYTES`] less its frame that `owner`'s large key holds, and its small one.
fn values(owner: usize) -> [Vec<u8>; 2] {
    let fill = b'a' + u8::try_from(owner % 26).expect("a letter");
    let text = REPLY_BYTES - "$61430\r\n\r\n".len();
    [vec![fill; text], format!("small-{owner}").into_bytes()]
}

impl Run {
    fn cells(&self) -> usize {
        self.cells.len()
    }

    /// A key `owner` holds, named from `stem`.
    fn key(&self, owner: usize, stem: &str) -> Vec<u8> {
        let router = SlotRouter::new_contiguous(u16::try_from(self.cells()).expect("a u16"));
        let mut names = (0u32..).map(|n| format!("{stem}:{n}").into_bytes());
        let owner = CellId(u16::try_from(owner).expect("a u16 cell"));
        names.find(|name| router.cell_of(SlotRouter::slot_of(name)) == owner).expect("a name")
    }

    /// The account's bound of this node, in bytes.
    fn bound(&self) -> u64 {
        RECEIVERS_MIN.max(self.cells() as u64) * CHUNK_BYTES
    }

    /// One iteration of each cell the seed does not stall; then the clients read, and the walk is
    /// read against the gauge and the gauge against the bound.
    fn step(&mut self) {
        self.step += 1;
        let Run { cells, rng, stalls, .. } = self;
        for cell in cells.iter_mut() {
            if *stalls && cell.stalled == 0 && rng.next_u64().is_multiple_of(16) {
                cell.stalled = 1 + rng.next_u64() % STALL_STEPS_MAX;
            }
            if cell.stalled == 0 || !*stalls {
                cell.reactor.run_iteration(&mut cell.plane).expect("sim iteration");
            }
            cell.stalled = cell.stalled.saturating_sub(1);
        }
        self.clock.advance(Nanos(self.step_ns));
        self.read_clients();
        self.read_accounts();
        self.read_streams();
    }

    /// Each client's read of this step, compared with the bytes it is owed next.
    fn read_clients(&mut self) {
        let Run { cells, rng, clients, violations, trace, step, .. } = self;
        for client in clients {
            let bytes = match client.reads {
                Reads::All => usize::MAX,
                Reads::Draws if rng.next_u64().is_multiple_of(2) => {
                    1 + (rng.next_u64() % (2 * WINDOW_BYTES as u64)) as usize
                }
                Reads::Slowly if step.is_multiple_of(SLOW_READ_STEPS) => WINDOW_BYTES,
                Reads::Draws | Reads::Slowly | Reads::Nothing => 0,
            };
            let got = cells[client.cell].net.borrow_mut().client_recv_some(client.fd, bytes);
            if got.is_empty() {
                continue;
            }
            let folded = [*step, client.fd as u64, got.len() as u64, hash64(&got, 0xACC0)];
            let folded: Vec<u8> = folded.iter().flat_map(|word| word.to_le_bytes()).collect();
            *trace = hash64(&folded, *trace);
            if let Some(hears) = &mut client.hears {
                client.held += got.len();
                if let Err(text) = hears.take(&got) {
                    let label = client.label;
                    violations.push(
                        Clause::here(),
                        format!("reply.order: {label} read {text}, step {step}"),
                    );
                    client.reads = Reads::Nothing;
                }
                continue;
            }
            if client.flushed {
                client.owed.extend_from_slice(&got);
                client.held = client.owed.len();
                continue;
            }
            let next = &client.owed[client.held..];
            if !next.starts_with(&got) {
                let same = next.iter().zip(&got).take_while(|(want, got)| want == got).count();
                let text = String::from_utf8_lossy(&got[same..got.len().min(same + 48)]);
                let (label, at) = (client.label, client.held + same);
                violations.push(
                    Clause::here(),
                    format!("reply.order: {label} read {text:?} at its byte {at}, step {step}"),
                );
                client.reads = Reads::Nothing;
                continue;
            }
            client.held += got.len();
        }
    }

    /// F1 and F18, over each connection's own buffers; one clause a cell a step.
    fn read_accounts(&mut self) {
        let (bound, step) = (self.bound(), self.step);
        for index in 0..self.cells() {
            let mut red = None;
            let (mut walked, mut unread) = (0, 0);
            let Run { cells, clients, reached, .. } = self;
            let cell = &cells[index];
            let (charged, holds) =
                (cell.node.conn_reply_bytes_max.get(), cell.node.conn_reply_holds.get());
            cell.plane.conn_replies_for_sim(|conn| {
                let mut client =
                    clients.iter_mut().find(|client| client.cell == index && client.fd == conn.fd);
                let hears = client.as_ref().is_some_and(|client| client.hears.is_some());
                let walk = walk(&conn.buffers, hears);
                let [whole, mixed, messages] = walk.columns;
                walked = walked.max((whole + mixed + conn.receivers) as u64);
                if walk.columns != conn.columns {
                    red.get_or_insert(format!(
                        "reply.columns: {:?} B held of replies alone, of replies beside messages \
                         and of messages, and the account says {:?} B",
                        walk.columns, conn.columns
                    ));
                }
                if walk.unsent != conn.unsent {
                    let (walked, read) = (walk.unsent, conn.unsent);
                    red.get_or_insert(format!(
                        "reply.unsent: {walked} B unread, and the output limit reads {read} B"
                    ));
                }
                unread = unread.max(walk.unsent as u64);
                if let Some(text) = read_promise(conn, client.as_deref()) {
                    red.get_or_insert(text);
                }
                let past = messages as u64 > bound;
                if let Some(client) = client.as_deref_mut() {
                    let answered = past && walk.replies > client.unread;
                    reached.messages_past_the_bound[0] |= answered;
                    client.unread = walk.replies;
                }
                reached.messages_past_the_bound[1] |= past && conn.held_for_room;
                if let Some(text) = read_hold(conn, &walk, holds, client, &mut reached.hold_read) {
                    red.get_or_insert(text);
                }
            });
            if walked > charged {
                red.get_or_insert(format!(
                    "reply.uncharged: {walked} B of replies held, and the most charged is \
                     {charged} B"
                ));
            }
            // The walk reads a client no judge read; the gauge, one closed since it was judged.
            let unread = unread.max(cell.node.conn_output_unsent_bytes_max.get());
            let heard = clients.iter().filter(|client| client.cell == index);
            let heard = heard.filter_map(|client| client.hears.as_ref());
            let frame = heard.map(|hears| hears.payload + BUFFER_BYTES).max().unwrap_or(0);
            let most = LIMIT_BYTES + frame as u64 + bound;
            if unread > most {
                red.get_or_insert(format!(
                    "reply.past-the-limit: a client is owed {unread} B, past {most} B"
                ));
            }
            if charged > bound {
                red.get_or_insert(format!("reply.bound: {charged} B charged, past {bound} B"));
            }
            if let Some(text) = red {
                let text = format!("{text}, a connection of cell {index} at step {step}");
                self.violations.push(Clause::here(), text);
            }
            self.read_entries(index, walked, charged);
        }
    }

    /// What a cell's schedule reached, and a connection's streams within its entries.
    fn read_entries(&mut self, index: usize, walked: u64, charged: u64) {
        if let Some(schedule) = self.reached_of(index) {
            self.reached.walked[schedule] = self.reached.walked[schedule].max(walked);
            self.reached.charged[schedule] = charged;
        }
        let streams = self.cells[index].node.conn_streams_max.get();
        if streams > self.entries && !self.streams_red {
            self.streams_red = true;
            let step = self.step;
            let text = format!(
                "reply.streams: a connection of cell {index} had {streams} streams out at step \
                 {step}"
            );
            self.violations.push(Clause::here(), text);
        }
    }

    /// The owners' streams in use, and the entries out at the connections.
    fn streams(&self) -> (u64, u64) {
        let cells = self.cells.iter();
        cells.fold((0, 0), |(in_use, out), Cell { plane, .. }| {
            (
                in_use + u64::from(plane.reply_streams_for_sim().0),
                out + plane.conn_streams_for_sim(),
            )
        })
    }

    /// No stream is open that no connection's budget covers.
    fn read_streams(&mut self) {
        let (in_use, out) = self.streams();
        if in_use > out && !self.streams_red {
            self.streams_red = true;
            let step = self.step;
            let text = format!(
                "reply.unbudgeted: {in_use} streams in use at their owners at step {step}, and \
                 {out} entries out"
            );
            self.violations.push(Clause::here(), text);
        }
    }

    /// The schedule whose cell `index` is: the pushed one is its first's next, and so on.
    fn reached_of(&self, index: usize) -> Option<usize> {
        let cells = self.cells();
        (self.pushed != usize::MAX)
            .then(|| (index + cells + 1 - self.pushed) % cells)
            .filter(|&schedule| schedule < 3)
    }

    fn connect(&mut self, cell: usize, label: &'static str, reads: Reads) -> usize {
        let fd = {
            let mut net = self.cells[cell].net.borrow_mut();
            let fd = net.connect();
            net.set_read_window(fd, WINDOW_BYTES);
            fd
        };
        self.clients.push(Client {
            label,
            cell,
            fd,
            reads,
            owed: Vec::new(),
            held: 0,
            flushed: false,
            hears: None,
            hold: None,
            unread: 0,
        });
        self.clients.len() - 1
    }

    /// Sends `request` on `client`, which is owed `reply` for it.
    fn send(&mut self, client: usize, request: &[u8], reply: &[u8]) {
        let Client { cell, fd, owed, hears, .. } = &mut self.clients[client];
        match hears {
            Some(hears) if !reply.is_empty() => hears.replies.push(reply.to_vec()),
            Some(_) => {}
            None => owed.extend_from_slice(reply),
        }
        self.cells[*cell].net.borrow_mut().client_send(*fd, request);
    }

    /// The bytes owed to clients that read.
    fn owed(&self) -> usize {
        let reading = self.clients.iter().filter(|client| client.reads != Reads::Nothing);
        reading.map(Client::owes).sum()
    }

    /// What moves while a client is owed: bytes read, bytes not parsed, replies held and work
    /// suspended.
    fn progress(&self) -> [u64; 4] {
        let held = self.clients.iter().map(|client| client.held as u64).sum();
        let unparsed = |cell: &Cell| cell.net.borrow().pending_bytes() as u64;
        [
            held,
            self.cells.iter().map(unparsed).sum(),
            self.cells.iter().map(|cell| cell.plane.conn_reply_bytes_for_sim()).sum(),
            self.cells.iter().map(|cell| cell.plane.suspended() as u64).sum(),
        ]
    }

    /// Steps until `done`, or the cells stood still for `quiet` steps; whether it was done. Red
    /// past the hang bound.
    fn drive(&mut self, what: &str, quiet: u64, done: impl Fn(&Run) -> bool) -> bool {
        let (start, mut last, mut still) = (self.step, self.progress(), 0);
        while !done(self) {
            if !self.violations.is_empty() || still >= quiet {
                return false;
            }
            if self.step - start >= SCHEDULE_STEPS_MAX {
                self.violations.push(Clause::here(), format!("hang.{what}: not reached"));
                return false;
            }
            self.step();
            let now = self.progress();
            still = if now == last { still + 1 } else { 0 };
            last = now;
        }
        true
    }

    /// F4: steps until every client that reads holds what it is owed.
    fn settle(&mut self, what: &str) {
        if self.drive(what, QUIET_STEPS, |run| run.owed() == 0) || !self.violations.is_empty() {
            return;
        }
        let waits = |client: &&Client| client.reads != Reads::Nothing && client.owes() > 0;
        let label = self.clients.iter().find(waits).map_or("none", |client| client.label);
        let (owed, step) = (self.owed(), self.step);
        self.violations.push(
            Clause::here(),
            format!("quiescence.{what}: at step {step} {owed} B are owed, {label} still waiting"),
        );
    }

    /// The pipeline of [`LARGE_GETS`] and [`SMALL_GETS`] on `client`: [`OWN_GETS`] of its own
    /// cell's keys, then each key's owner drawn, its own cell's half of them.
    fn pipeline(&mut self, client: usize) {
        let (own, cells) = (self.clients[client].cell, self.cells());
        let (mut request, mut reply) = (Vec::new(), Vec::new());
        for at in 0..LARGE_GETS + SMALL_GETS {
            let draw = self.rng.next_u64();
            let here = at < OWN_GETS || draw.is_multiple_of(2);
            let owner = if here { own } else { (draw >> 8) as usize % cells };
            let [large, small] = values(owner);
            let (stem, value) = if at < LARGE_GETS { ("large", large) } else { ("small", small) };
            request.extend(wire(&[b"GET", &self.key(owner, stem)]));
            reply.extend(bulk(&value));
        }
        self.send(client, &request, &reply);
    }

    fn closed(&self, client: usize) -> bool {
        let Client { cell, fd, .. } = self.clients[client];
        self.cells[cell].net.borrow().closed(fd)
    }

    /// Whether `client`'s connection holds a command that waits for more than one receiver: one
    /// is free beside its buffers, and it waits on.
    fn held_beside_room(&self, client: usize) -> bool {
        let Client { cell, fd, .. } = self.clients[client];
        let receivers = self.bound() / CHUNK_BYTES;
        let mut held = false;
        self.cells[cell].plane.conn_replies_for_sim(|conn| {
            let [whole, mixed, _] = walk(&conn.buffers, false).columns;
            let chunks =
                (whole as u64).div_ceil(CHUNK_BYTES) + (mixed as u64).div_ceil(CHUNK_BYTES);
            let taken = u64::from(conn.promised) + chunks;
            held |= conn.fd == fd && conn.held_for_room && taken < receivers;
        });
        held
    }

    fn send_waits(&self, client: usize) -> bool {
        let Client { cell, fd, .. } = self.clients[client];
        self.cells[cell].net.borrow().send_held(fd)
    }
}

/// Each cell's two keys, set through one client.
fn fill(run: &mut Run) {
    let setter = run.connect(0, "setter", Reads::All);
    for owner in 0..run.cells() {
        let [large, small] = values(owner);
        for (stem, value) in [("large", large), ("small", small)] {
            let request = wire(&[b"SET", &run.key(owner, stem), &value]);
            run.send(setter, &request, b"+OK\r\n");
        }
    }
    run.settle("fill");
}

/// F1: a client that read all it was owed has no receiver promised, for each of its commands spent
/// its own or gave them back.
fn read_promise(conn: &ConnReplies<'_>, client: Option<&Client>) -> Option<String> {
    let read_whole = client.is_some_and(|client| !client.flushed && client.owes() == 0);
    let promised = conn.promised;
    (read_whole && promised > 0).then(|| {
        format!("reply.promise-kept: {promised} receivers are promised to a client owed nothing")
    })
}

/// F18: a command that waits for room waits for a reply, never for a message, and runs once its
/// client read what stood unread as it was held.
fn read_hold(
    conn: &ConnReplies<'_>,
    walk: &Walk,
    holds: u64,
    client: Option<&mut Client>,
    hold_read: &mut [u64; 2],
) -> Option<String> {
    let owed = conn.promised > 0 || conn.entries_full || walk.replies > 0;
    if conn.held_for_room && !owed {
        return Some(match walk.columns[2] {
            0 => "reply.held-by-nothing: a command waits for room with nothing in its way"
                .to_string(),
            messages => format!(
                "reply.held-by-messages: a command waits for room, no receiver is promised, and \
                 {messages} B of messages stand in its way"
            ),
        });
    }
    let client = client?;
    let same = |hold: &Hold| conn.held_for_room && hold.nth == holds;
    if let Some(hold) = client.hold.filter(|hold| !same(hold)) {
        client.hold = None;
        let read = client.held - hold.read;
        if client.hears.is_some() {
            let most = &mut hold_read[usize::from(hold.fed)];
            *most = (*most).max(read as u64);
        }
        if read > hold.most {
            let (label, most) = (client.label, hold.most);
            return Some(format!(
                "reply.held-long: {label} read {read} B before its command ran, past {most} B"
            ));
        }
    }
    if conn.held_for_room && client.hold.is_none() {
        let frame = MESSAGE_BYTES + BUFFER_BYTES;
        let most = conn.unsent + IN_FLIGHT_BYTES + CHUNK_BYTES as usize + frame;
        let fed = walk.columns[2] > 0;
        client.hold = Some(Hold { nth: holds, read: client.held, most, fed });
    }
    None
}

fn paced(run: &mut Run, cell: usize) {
    run.stalls = true;
    let silent = run.connect(cell, "paced.silent", Reads::Nothing);
    let draws = run.connect(cell, "paced.draws", Reads::Draws);
    let reader = run.connect(cell, "paced.reader", Reads::All);
    [silent, draws, reader].into_iter().for_each(|client| run.pipeline(client));
    // The two that read end; the silent one's bytes stand where its account stops them.
    run.settle("paced");
    run.stalls = false;
    let _ = run.drive("paced-still", 64, |_| false);
    run.reached.holds[0] = run.cells[cell].node.conn_reply_holds.get();
    run.reached.staged = run.cells[cell].plane.parse_stage_commands();
    run.reached.send_waited[0] = run.send_waits(silent);
    run.clients[silent].reads = Reads::Draws;
    run.settle("paced-read");
}

fn pushed(run: &mut Run, cell: usize) {
    let document = run.key((cell + 1) % run.cells(), "doc");
    let text = [&b"\""[..], &vec![b'd'; DOC_TEXT_BYTES], b"\""].concat();
    let publisher = run.connect((cell + 2) % run.cells(), "pushed.publisher", Reads::All);
    run.send(publisher, &wire(&[b"JSON.SET", &document, b"$", &text]), b"+OK\r\n");
    run.settle("pushed-set");
    let subscriber = subscribe(run, cell, "pushed.subscriber", (3, "news"));
    run.send(subscriber, &wire(&[b"JSON.GET", &document]), &bulk(&text));
    let opened = |run: &Run| run.cells[cell].plane.conn_reply_bytes_for_sim() >= CHUNK_BYTES;
    if !run.drive("pushed-open", QUIET_STEPS, opened) {
        run.violations.push(Clause::here(), "VACUOUS reply-account: no stream opened".to_owned());
        return;
    }
    (0..MESSAGES).for_each(|_| publish(run, publisher, subscriber));
    run.settle("pushed");
    run.clients[subscriber].reads = Reads::Draws;
    run.settle("pushed-read");
}

/// A client of `cell` that subscribed `channel` on RESP`proto` and reads nothing from there on.
fn subscribe(
    run: &mut Run,
    cell: usize,
    label: &'static str,
    (proto, channel): (u8, &'static str),
) -> usize {
    let subscriber = run.connect(cell, label, Reads::Nothing);
    if proto == 3 {
        // `HELLO`'s reply names the build, so its bytes are read here and not compared.
        let fd = run.clients[subscriber].fd;
        run.send(subscriber, &wire(&[b"HELLO", b"3"]), b"");
        let _ = run.drive("hello", 64, |_| false);
        let hello = run.cells[cell].net.borrow_mut().client_recv(fd);
        assert!(hello.starts_with(b"%"), "HELLO 3 answers a map");
    }
    let hears = Hears::new(proto, channel);
    let confirmed = [hears.push("subscribe"), b":1\r\n".to_vec()].concat();
    run.clients[subscriber].hears = Some(hears);
    run.send(subscriber, &wire(&[b"SUBSCRIBE", channel.as_bytes()]), &confirmed);
    let _ = run.drive("subscribe", 64, |_| false);
    subscriber
}

/// One message published by `publisher` to `subscriber`, which is owed it.
fn publish(run: &mut Run, publisher: usize, subscriber: usize) {
    let hears = run.clients[subscriber].hears.as_mut().expect("a subscriber");
    hears.messages_owed += 1;
    let request = hears.message();
    run.send(publisher, &request, b":1\r\n");
}

/// F18: a subscriber on RESP`proto` that reads nothing, then in draws, under a feed where `fed`;
/// the control is the same schedule with nothing published.
fn subscribed(run: &mut Run, cell: usize, proto: u8, fed: bool) {
    let (label, channel) = match (fed, proto) {
        (true, 3) => ("subscribed.resp3", "feed3"),
        (true, _) => ("subscribed.resp2", "feed2"),
        (false, _) => ("subscribed.quiet", "quiet"),
    };
    let from = (cell + 2) % run.cells();
    let publisher = run.connect(from, "subscribed.publisher", Reads::All);
    let subscriber = subscribe(run, cell, label, (proto, channel));
    let messages = if fed { MESSAGES } else { 0 };
    (0..messages).for_each(|_| publish(run, publisher, subscriber));
    run.settle("subscribed-published");
    run.stalls = true;
    let answer = |argument: &[u8]| match proto {
        3 => bulk(argument),
        _ => [&b"*2\r\n$4\r\npong\r\n"[..], &bulk(argument)].concat(),
    };
    run.send(subscriber, &wire(&[b"PING", b"behind"]), &answer(b"behind"));
    let _ = run.drive("subscribed-answered", 64, |_| false);
    let large = vec![b'q'; REPLY_BYTES - 32];
    for _ in 0..LARGE_PINGS {
        run.send(subscriber, &wire(&[b"PING", &large]), &answer(&large));
    }
    let hears = run.clients[subscriber].hears.as_mut().expect("a subscriber");
    let ended = [hears.push("unsubscribe"), b":0\r\n".to_vec()].concat();
    hears.ends = Some(hears.replies.len());
    run.send(subscriber, &wire(&[b"UNSUBSCRIBE", channel.as_bytes()]), &ended);
    let unknown = b"-ERR unknown command 'NOSUCH', with args beginning with: 'k' \r\n";
    run.send(subscriber, &wire(&[b"NOSUCH", b"k"]), unknown);
    run.send(subscriber, &wire(&[b"QUIT"]), b"+OK\r\n");
    let holds = run.cells[cell].node.conn_reply_holds.get();
    let held = |run: &Run| run.cells[cell].node.conn_reply_holds.get() > holds;
    let _ = run.drive("subscribed-held", QUIET_STEPS, held);
    read_under_a_feed(run, from, (subscriber, label), fed);
    run.stalls = false;
}

/// The subscriber reads in draws up to its `QUIT`'s answer and the close behind it, a message
/// published every [`LATE_STEPS`] steps meanwhile where `fed`, from cell `from`.
fn read_under_a_feed(
    run: &mut Run,
    from: usize,
    (subscriber, label): (usize, &'static str),
    fed: bool,
) {
    // Whether a late message is delivered turns on the step its `UNSUBSCRIBE` runs at, so its
    // publisher's counts are read and not compared.
    let feed = run.connect(from, "subscribed.feed", Reads::All);
    run.clients[feed].flushed = true;
    run.clients[subscriber].reads = Reads::Draws;
    let mut published = 0;
    while run.clients[subscriber].owes() > 0 && run.violations.is_empty() {
        if fed {
            let hears = run.clients[subscriber].hears.as_mut().expect("a subscriber");
            let request = hears.message();
            run.send(feed, &request, b"");
        }
        published += 1;
        (0..LATE_STEPS).for_each(|_| run.step());
        if published > 4_000 {
            let text = format!("quiescence.subscribed: {label} is unanswered under its messages");
            run.violations.push(Clause::here(), text);
        }
    }
    let counts = if fed { 4 * published } else { 0 };
    let told = |run: &Run| run.clients[feed].held == counts && run.closed(subscriber);
    if !run.drive("subscribed-end", QUIET_STEPS, told) && run.violations.is_empty() {
        let text = format!("quiescence.subscribed: {label} is open behind its QUIT");
        run.violations.push(Clause::here(), text);
    }
}

/// A bare `UNSUBSCRIBE` of [`BARE_NAMES`] names and the channel of the feed, from a subscriber on
/// either protocol that reads nothing until a slice of it waits for room.
fn bare(run: &mut Run, cell: usize) {
    let (label, channel) = ("bare", "zfeed");
    let proto = 2 + u8::from(run.rng.next_u64().is_multiple_of(2));
    let from = (cell + 2) % run.cells();
    let publisher = run.connect(from, "bare.publisher", Reads::All);
    let subscriber = subscribe(run, cell, label, (proto, channel));
    let names: Vec<Vec<u8>> = (0..BARE_NAMES)
        .map(|at| [format!("n{at:06}").as_bytes(), &[b'n'; BARE_NAME_BYTES - 7]].concat())
        .collect();
    run.clients[subscriber].reads = Reads::All;
    for (at, part) in names.chunks(1_000).enumerate() {
        let hears = run.clients[subscriber].hears.as_mut().expect("a subscriber");
        for (nth, name) in part.iter().enumerate() {
            hears.confirmed("subscribe", name, at * 1_000 + nth + 2);
        }
        let argv = [&b"SUBSCRIBE"[..]].into_iter().chain(part.iter().map(Vec::as_slice));
        run.send(subscriber, &wire(&argv.collect::<Vec<_>>()), b"");
        run.settle("bare-gained");
    }
    run.clients[subscriber].reads = Reads::Nothing;
    publish(run, publisher, subscriber);
    run.settle("bare-published");
    run.stalls = true;
    let hears = run.clients[subscriber].hears.as_mut().expect("a subscriber");
    for (name, left) in names.iter().zip((1..=BARE_NAMES).rev()) {
        hears.confirmed("unsubscribe", name, left);
    }
    hears.ends = Some(hears.replies.len());
    hears.confirmed("unsubscribe", channel.as_bytes(), 0);
    let holds = run.cells[cell].node.conn_reply_holds.get();
    run.send(subscriber, &wire(&[b"UNSUBSCRIBE"]), b"");
    let held = |run: &Run| run.cells[cell].node.conn_reply_holds.get() > holds;
    let _ = run.drive("bare-held", QUIET_STEPS, held);
    run.reached.slices_held += run.cells[cell].node.conn_reply_holds.get() - holds;
    run.send(subscriber, &wire(&[b"PING"]), b"+PONG\r\n");
    run.send(subscriber, &wire(&[b"QUIT"]), b"+OK\r\n");
    read_under_a_feed(run, from, (subscriber, label), true);
    run.stalls = false;
}

fn own(run: &mut Run, cell: usize) {
    let client = subscribe(run, cell, "own.publisher", (3, "own"));
    let names: Vec<String> =
        (1..OWN_NAMES).map(|stars| "own".to_owned() + &"*".repeat(stars)).collect();
    let words = std::iter::once("PSUBSCRIBE").chain(names.iter().map(String::as_str));
    run.send(client, &wire(&words.map(str::as_bytes).collect::<Vec<_>>()), b"");
    run.clients[client].hears.as_mut().expect("a subscriber").payload = OWN_BYTES;
    let publish = wire(&[b"PUBLISH", b"own", &vec![b'o'; OWN_BYTES]]);
    let closed = run.cells[cell].node.cob_disconnections.get();
    (0..OWN_PUBLISHES).for_each(|_| run.send(client, &publish, b""));
    if !run.drive("own", QUIET_STEPS, |run| run.closed(client)) && run.violations.is_empty() {
        let text =
            "quiescence.own: a client its own messages passed the limit of is open".to_owned();
        run.violations.push(Clause::here(), text);
    }
    run.reached.own_closed = run.cells[cell].node.cob_disconnections.get() > closed;
}

fn timed(run: &mut Run, cell: usize) {
    let holds = run.cells[cell].node.conn_reply_holds.get();
    let silent = run.connect(cell, "timeout.silent", Reads::Nothing);
    let slow = run.connect(cell, "timeout.slow", Reads::Slowly);
    [silent, slow].into_iter().for_each(|client| run.pipeline(client));
    let held = |run: &Run| run.cells[cell].node.conn_reply_holds.get() - holds;
    let _ = run
        .drive("timeout-still", 2 * SLOW_READ_STEPS, |run| held(run) > 1 && run.send_waits(silent));
    run.reached.holds[1] = held(run);
    run.reached.send_waited[1] = run.send_waits(silent);
    let admin = run.connect(cell, "timeout.admin", Reads::All);
    run.send(admin, &wire(&[b"CONFIG", b"SET", b"timeout", b"2"]), b"+OK\r\n");
    let at = |run: &Run| run.clients[admin].held == run.clients[admin].owed.len();
    let _ = run.drive("timeout-set", QUIET_STEPS, at);
    run.step_ns = TIMEOUT_STEP_NS;
    for ms in 0..TIMEOUT_STEPS {
        run.step();
        if run.reached.closed_after_ms == 0 && run.closed(silent) {
            run.reached.closed_after_ms = ms + 1;
        }
    }
    if !run.closed(silent) {
        let text = "timeout.kept: a client that read nothing of its pipeline is open 10 s after \
                    timeout 2"
            .to_owned();
        run.violations.push(Clause::here(), text);
    }
    if run.closed(slow) {
        let text = "timeout.closed: a client that reads its pipeline every 100 ms was closed";
        run.violations.push(Clause::here(), text.to_owned());
        return;
    }
    run.step_ns = STEP_NS;
    run.clients[slow].reads = Reads::All;
    run.settle("timeout-read");
}

/// A gather with a leg at every cell behind a full column, and more commands behind it than the
/// account has receivers: whatever its legs wait for, none of those may hold.
fn gathered(run: &mut Run, cell: usize) {
    let setter = run.connect(cell, "gathered.setter", Reads::All);
    let legs: Vec<_> = (0..run.cells())
        .map(|owner| (run.key(owner, "leg"), placed_text(owner, LEG_TEXT_BYTES)))
        .collect();
    for (document, text) in &legs {
        run.send(setter, &wire(&[b"JSON.SET", document, b"$", text]), b"+OK\r\n");
    }
    run.settle("gathered-set");
    run.stalls = true;
    let silent = run.connect(cell, "gathered.silent", Reads::Nothing);
    let draws = run.connect(cell, "gathered.draws", Reads::Draws);
    let reader = run.connect(cell, "gathered.reader", Reads::All);
    [silent, draws, reader].into_iter().for_each(|client| gathers(run, client, &legs));
    let windowed = run.connect(cell, "gathered.windowed", Reads::All);
    gather_among_small_replies(run, windowed, &legs);
    run.settle("gathered");
    run.stalls = false;
    let _ = run.drive("gathered-still", 64, |_| false);
    let held = run.held_beside_room(silent);
    run.clients[silent].reads = Reads::Draws;
    run.stalls = true;
    run.settle("gathered-read");
    run.stalls = false;
    if held {
        run.reached.legs = legs.len() as u64;
    }
}

/// The pipeline of [`GATHERS`] on `client`. The first waits behind two replies less than its
/// account has receivers, the rest behind a drawn count of them; behind each are more small `GET`s
/// than it has.
fn gathers(run: &mut Run, client: usize, legs: &[(Vec<u8>, Vec<u8>)]) {
    let own = run.clients[client].cell;
    let receivers = run.bound() / CHUNK_BYTES;
    let mut pipeline = Vec::new();
    for nth in 0..GATHERS {
        let ahead = if nth == 0 { receivers - 2 } else { run.rng.next_u64() % receivers };
        let large = (wire(&[b"GET", &run.key(own, "large")]), bulk(&values(own)[0]));
        pipeline.extend((0..ahead).map(|_| large.clone()));
        pipeline.push(gather(own, nth, legs));
        pipeline.extend(small_gets(run));
    }
    send_all(run, client, pipeline);
}

/// One `JSON.MGET` on `client`, whose other replies are all small: at its turn no reply before it
/// is in the way of its receivers, only the commands behind it, which wait for it.
fn gather_among_small_replies(run: &mut Run, client: usize, legs: &[(Vec<u8>, Vec<u8>)]) {
    let mut pipeline = small_gets(run);
    pipeline.push(gather(run.clients[client].cell, 0, legs));
    pipeline.extend(small_gets(run));
    send_all(run, client, pipeline);
}

/// More `GET`s of a small value than an account has receivers, each of a drawn cell's, and their
/// replies.
fn small_gets(run: &mut Run) -> Vec<(Vec<u8>, Vec<u8>)> {
    let count = run.bound() / CHUNK_BYTES + 8;
    let get = |_| {
        let owner = run.rng.next_u64() as usize % run.cells();
        (wire(&[b"GET", &run.key(owner, "small")]), bulk(&values(owner)[1]))
    };
    (0..count).map(get).collect()
}

/// `pipeline`'s requests in one write of `client`, whose replies it then waits for.
fn send_all(run: &mut Run, client: usize, pipeline: Vec<(Vec<u8>, Vec<u8>)>) {
    let (requests, replies): (Vec<_>, Vec<_>) = pipeline.into_iter().unzip();
    run.send(client, &requests.concat(), &replies.concat());
}

/// The `nth` gather of a pipeline at `own`, by turns the three that need no schema, and its reply:
/// `KEYS` answers its own cell's keys and then its peers' in the cells' order.
fn gather(own: usize, nth: usize, legs: &[(Vec<u8>, Vec<u8>)]) -> (Vec<u8>, Vec<u8>) {
    let count = format!("*{}\r\n", legs.len()).into_bytes();
    match nth % 3 {
        0 => {
            let documents = legs.iter().map(|(document, _)| &document[..]);
            let argv: Vec<&[u8]> =
                [&b"JSON.MGET"[..]].into_iter().chain(documents).chain([&b"$"[..]]).collect();
            let parts = legs.iter().map(|(_, text)| bulk(&[b"[", &text[..], b"]"].concat()));
            (wire(&argv), core::iter::once(count).chain(parts).collect::<Vec<_>>().concat())
        }
        1 => {
            let peers = (0..legs.len()).filter(|&owner| owner != own);
            let keys = core::iter::once(own).chain(peers).map(|owner| bulk(&legs[owner].0));
            let reply = core::iter::once(count).chain(keys).collect::<Vec<_>>().concat();
            (wire(&[b"KEYS", b"leg:*"]), reply)
        }
        _ => (wire(&[b"PUBSUB", b"NUMPAT"]), b":0\r\n".to_vec()),
    }
}

/// A document of `owner` of `bytes` or a few more: its text names its cell and each place, so a
/// chunk of the other document, or one of its own out of its place, is another reply.
fn placed_text(owner: usize, bytes: usize) -> Vec<u8> {
    let mut text = vec![b'"'];
    for at in 0.. {
        if text.len() > bytes {
            break;
        }
        text.extend(format!("{owner}:{at:06} ").into_bytes());
    }
    text.push(b'"');
    text
}

fn streams(run: &mut Run, cell: usize) {
    let setter = run.connect(cell, "streams.setter", Reads::All);
    let owners = [1, 2].map(|past| (cell + past) % run.cells());
    let of = |stem, bytes| owners.map(|owner| (run.key(owner, stem), placed_text(owner, bytes)));
    let documents = [of("wide", WIDE_TEXT_BYTES), of("narrow", NARROW_TEXT_BYTES)].concat();
    for (document, text) in &documents {
        run.send(setter, &wire(&[b"JSON.SET", document, b"$", text]), b"+OK\r\n");
    }
    run.settle("streams-set");
    run.stalls = true;
    let small = run.key(cell, "small");
    let [_, value] = values(cell);
    let draws = run.connect(cell, "streams.draws", Reads::Draws);
    let silent = run.connect(cell, "streams.silent", Reads::Nothing);
    let gone = run.connect(cell, "streams.gone", Reads::Nothing);
    for client in [draws, silent, gone] {
        let (mut request, mut reply) = (Vec::new(), Vec::new());
        for _ in 0..STREAMS_ASKED {
            // One that streams, and for the client that reads, behind one in four of them one
            // that comes whole: its entry returns at once, so the others' budgets stay full.
            let draw = run.rng.next_u64() as usize;
            let narrow = client == draws && (draw >> 8).is_multiple_of(4);
            let narrow = narrow.then_some(&documents[2 + draw % 2]);
            run.reached.narrow += u64::from(narrow.is_some());
            for (document, text) in [Some(&documents[draw % 2]), narrow].into_iter().flatten() {
                request.extend(wire(&[b"JSON.GET", document]));
                reply.extend(bulk(text));
            }
        }
        request.extend(wire(&[b"GET", &small]));
        reply.extend(bulk(&value));
        run.send(client, &request, &reply);
    }
    // The reset meets the streams wherever the draw leaves them: asked, open or landed.
    let steps = run.rng.next_u64() % 512;
    (0..steps).for_each(|_| run.step());
    run.reached.streams[1] = run.streams().0;
    let fd = run.clients[gone].fd;
    run.cells[cell].net.borrow_mut().client_reset(fd);
    run.settle("streams");
    run.clients[silent].reads = Reads::Draws;
    run.settle("streams-read");
    nothing_kept(run);
    lost(run, cell, &documents);
    run.reached.streams[0] = run.cells[cell].node.conn_streams_max.get();
}

/// Every client was answered or is gone: no stream, no entry and no request's bytes are out.
fn nothing_kept(run: &mut Run) {
    let whole = |run: &Run| run.streams() == (0, 0);
    if !run.drive("streams-end", QUIET_STEPS, whole) && run.violations.is_empty() {
        let (in_use, out) = run.streams();
        let text = format!(
            "reply.stream-kept: {in_use} streams in use and {out} entries out with no reply owed"
        );
        run.violations.push(Clause::here(), text);
    }
    let stalls = core::mem::replace(&mut run.stalls, false);
    let _ = run.drive("streams-still", 64, |_| false);
    let held: u64 = run.cells.iter().map(|cell| cell.node.fabric_request_bytes.get()).sum();
    if held > 0 && run.violations.is_empty() {
        let text = format!("reply.pair-kept: {held} request bytes in flight with no op out");
        run.violations.push(Clause::here(), text);
    }
    run.stalls = stalls;
}

/// `FLUSHALL` under three pipelines, each a document that streams at its head: a stream open then
/// is lost at its next step.
fn lost(run: &mut Run, cell: usize, documents: &[(Vec<u8>, Vec<u8>)]) {
    let [_, small] = values(cell);
    let mut asked: Vec<_> = documents
        .iter()
        .map(|(document, text)| (wire(&[b"JSON.GET", document]), bulk(text)))
        .collect();
    asked.push((wire(&[b"GET", &run.key(cell, "large")]), bulk(&values(cell)[0])));
    asked.push((wire(&[b"GET", &run.key(cell, "small")]), bulk(&small)));
    let mut pipelines = Vec::new();
    for (label, reads) in [
        ("lost.parked", Reads::Nothing),
        ("lost.silent", Reads::Nothing),
        ("lost.draws", Reads::Draws),
    ] {
        let client = run.connect(cell, label, reads);
        run.clients[client].flushed = true;
        // The two documents that stream are the first two.
        let head = run.rng.next_u64() as usize % 2;
        let behind = (0..LOST_BEHIND).map(|_| run.rng.next_u64() as usize % asked.len());
        let picked: Vec<usize> = core::iter::once(head).chain(behind).collect();
        let quit = (wire(&[b"QUIT"]), b"+OK\r\n".to_vec());
        let picked = picked.into_iter().map(|at| asked[at].clone()).chain([quit]);
        let (requests, replies): (Vec<_>, Vec<_>) = picked.unzip();
        run.send(client, &requests.concat(), b"");
        pipelines.push((client, replies));
    }
    let parked = pipelines[0].0;
    let _ = run.drive("lost-open", QUIET_STEPS, |run| run.send_waits(parked));
    let steps = run.rng.next_u64() % LOST_STEPS_MAX;
    (0..steps).for_each(|_| run.step());
    let admin = run.connect((cell + 3) % run.cells(), "lost.admin", Reads::All);
    run.send(admin, &wire(&[b"FLUSHALL"]), b"+OK\r\n");
    run.settle("lost-flush");
    pipelines.iter().for_each(|(client, _)| run.clients[*client].reads = Reads::Draws);
    let ended = |run: &Run| pipelines.iter().all(|(client, _)| run.closed(*client));
    if !run.drive("lost-read", QUIET_STEPS, ended) && run.violations.is_empty() {
        let text = "reply.lost-kept: a client whose documents were flushed was neither answered \
                    up to its QUIT nor closed";
        run.violations.push(Clause::here(), text.to_owned());
    }
    for (client, replies) in &pipelines {
        read_lost(run, *client, replies);
    }
    nothing_kept(run);
}

/// What a client whose documents were flushed read up to its close, against the replies it would
/// have had.
fn read_lost(run: &mut Run, client: usize, replies: &[Vec<u8>]) {
    let Client { label, cell, fd, .. } = run.clients[client];
    let left = run.cells[cell].net.borrow_mut().client_recv(fd);
    run.clients[client].owed.extend(left);
    run.clients[client].reads = Reads::Nothing;
    if !run.violations.is_empty() {
        return;
    }
    let refusal = Refusal::CapacityBusy(Domain::Reply).render();
    let refusal = format!("-{refusal}\r\n").into_bytes();
    let mut rest = &run.clients[client].owed[..];
    for (nth, reply) in replies.iter().enumerate() {
        let read = [&reply[..], b"$-1\r\n", &refusal];
        if let Some(next) = read.iter().find_map(|read| rest.strip_prefix(*read)) {
            rest = next;
            continue;
        }
        let own = reply.iter().zip(rest).take_while(|(reply, read)| reply == read).count();
        // A stream alone is cut, behind its first chunk: a reply that came whole is never short.
        let streamed = reply.len() as u64 > CHUNK_BYTES && own as u64 >= CHUNK_BYTES / 2;
        if streamed && own == rest.len() {
            run.reached.cut += 1;
            return;
        }
        let text = String::from_utf8_lossy(&rest[own..rest.len().min(own + 48)]);
        let text = format!(
            "reply.cut-followed: {label} read {own} B of its reply {nth}, then {text:?} and the \
             close"
        );
        run.violations.push(Clause::here(), text);
        return;
    }
    if !rest.is_empty() {
        let text = format!("reply.cut-followed: {label} read {} B past its QUIT", rest.len());
        run.violations.push(Clause::here(), text);
    }
}

fn vacuous(run: &mut Run) {
    if !run.violations.is_empty() {
        return;
    }
    let Reached { charged, holds, staged, send_waited, streams, narrow, cut, .. } = run.reached;
    let legs = run.reached.legs;
    let Reached { messages_past_the_bound, hold_read, .. } = run.reached;
    let (bound, alone) = (run.bound(), run.cells() == 1);
    for (clause, engaged) in [
        ("paced-command-held", holds[0] > 0),
        ("paced-runs-staged", staged * CHUNK_BYTES > bound),
        ("paced-send-waited", send_waited[0]),
        ("account-filled", charged[0] > bound - 2 * CHUNK_BYTES),
        ("messages-past-the-bound-at-an-answer", messages_past_the_bound[0]),
        ("messages-past-the-bound-at-a-hold", messages_past_the_bound[1]),
        ("own-closed-at-its-limit", run.reached.own_closed),
        ("subscriber-held-with-no-message", hold_read[0] > 0),
        ("subscriber-held-beside-messages", hold_read[1] > 0),
        ("slice-held-for-room", run.reached.slices_held > 0),
        ("timeout-command-held", holds[1] > 1),
        ("timeout-send-waited", send_waited[1]),
        ("gather-held-with-a-leg-at-every-cell", alone || legs == run.cells() as u64),
        ("streams-at-the-units", alone || streams[0] == STREAMS_OPEN as u64),
        ("document-whole-in-a-chunk", alone || narrow > 0),
        ("stream-cut-behind-a-chunk", alone || cut > 0),
    ] {
        if !engaged {
            let text = format!("VACUOUS reply-account: {clause}, reached by no step");
            run.violations.push(Clause::named(clause), text);
        }
    }
}

/// One schedule, on the cell it is given.
type Schedule = fn(&mut Run, usize);

/// Whether the scenario has a cell for each of the schedules it runs at `cells`.
#[must_use]
pub fn runs_at(cells: u16) -> bool {
    cells == 1 || cells >= CELLS_MIN
}

/// # Panics
/// At two cells or three.
#[must_use]
pub fn run_reply_account_scenario(seed: u64, cells: u16) -> ReplyAccountReport {
    assert!(runs_at(cells), "m45-reply-account runs one cell, or {CELLS_MIN} or more");
    let mut run = boot(seed, cells);
    let first = (run.rng.next_u64() % u64::from(cells)) as usize;
    let at = |schedule: usize| (first + schedule) % usize::from(cells);
    run.pushed = at(1);
    fill(&mut run);
    // A schedule's own cell, and whether it asks another for what a cell answers itself whole: a
    // stream, or a gather's legs.
    let schedules: [(Schedule, usize, bool); 10] = [
        (paced, at(0), false),
        (pushed, at(1), true),
        (timed, at(2), false),
        (gathered, at(3), true),
        (streams, at(3), true),
        (bare, at(1), false),
        (|run, cell| subscribed(run, cell, 2, true), at(1), false),
        (|run, cell| subscribed(run, cell, 3, true), at(1), false),
        (|run, cell| subscribed(run, cell, 2, false), at(1), false),
        (own, at(1), false),
    ];
    for (schedule, cell, _) in schedules.into_iter().filter(|&(_, _, asks)| cells > 1 || !asks) {
        if run.violations.is_empty() {
            schedule(&mut run, cell);
        }
    }
    vacuous(&mut run);
    let state = format!("{:?} {} {first}", run.reached, run.step);
    ReplyAccountReport {
        trace_hash: run.trace,
        state_hash: hash64(state.as_bytes(), 0xACC0),
        violations: run.violations,
        reached: run.reached,
        scheduler_steps: run.step,
    }
}
