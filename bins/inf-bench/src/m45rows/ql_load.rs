//! The indexed rows' own driver: `load.rs`'s commands are the string and
//! document verbs over one value, and these rows move four fields of a
//! seeded document and follow a statement's cursor.
//!
//! A leg's connections are placed over the cells before its clock starts. A
//! connection then runs one of two loops over what it has to say
//! ([`Talk`]): closed, a full pipeline kept full, or open, a request at each
//! slot of an offered schedule, its latency read from the slot. Legs that run
//! together share one [`Window`]. A completed op is a right answer that
//! arrived inside it; anything else a server answers is an error, never an
//! operation.

use std::collections::VecDeque;
use std::io::{ErrorKind, Read as _, Write as _};
use std::net::TcpStream;
use std::num::{NonZeroU64, NonZeroUsize};
use std::time::{Duration, Instant};

use inf_foundation::rng::{Entropy, SplitMix64};

use crate::blobset::generator_cpu_ticks;
use crate::finehist::FineHistogram;
use crate::gaterun::CLOCK_TICKS_PER_S;
use crate::index_corpus::{INDEXED, WriteClass, WriteMix, WriteStream, Written};
use crate::load::SentAt;
use crate::load::split::{CellSplit, Placement, Split, connect_split};
use crate::resp::{reply_len, request_bounded};

use super::ql_talk::{Ask, QueryTalk, Stored, Tally, Touched};
use super::scan_storm::HANG;

/// Requests in flight on one connection.
pub(super) const PIPELINE: usize = 16;
/// Connections of a fill.
const FILL_CONNECTIONS: usize = 32;
/// The ops of one slot of the write stream. A leg owns its slot, so no leg
/// stores what its namespace already holds; one that would run past the slot
/// stops there and is refused.
pub(super) const SLOT_OPS: u64 = 1 << 24;
/// The one reply of a write that stored its value.
const STORED: &[u8] = b"+OK\r\n";
/// The longest reply a leg reads; one past it breaks the leg.
const REPLY_BYTES_MAX: usize = 32 << 20;
/// What one read takes: a page of documents in a few of them.
const READ_BYTES: usize = 64 * 1_024;
/// How long before a slot its connection wakes, where the slot's instant is
/// read: a sleep ends about 55 microseconds late, as long as a point takes.
const SPIN: Duration = Duration::from_micros(80);
/// The longest a slot of a leg read for its rate alone waits for those after
/// it, to leave in one send with them: a wake a request costs the generator
/// more than the request does, and past half its CPUs it voids the row.
const HOLD: Duration = Duration::from_millis(1);
/// The slots a turn's order is shuffled within. A page connection has one page
/// in flight, so of two slots of its own side by side it would skip the second:
/// within these, `n` connections have theirs `n - 15` slots apart or more.
const ORDER_SLOTS: usize = 16;
/// The stream of the turns' orders, apart from the statements' own draws.
const ORDER_STREAM: u64 = 0x07DE_7000_0000_0000;

/// The instants a completed op counts between.
#[derive(Clone, Copy)]
pub(super) struct Window {
    /// Where every connection's schedule starts, the warm-up's too: a thread
    /// that starts late finds its slots due.
    began: Instant,
    pub(super) from: Instant,
    pub(super) to: Instant,
}

impl Window {
    /// The window that opens after `warmup` and stays so for `duration`.
    pub(super) fn after(warmup: Duration, duration: Duration) -> Window {
        let began = Instant::now();
        let from = began + warmup;
        Window { began, from, to: from + duration }
    }

    pub(super) fn holds(&self, instant: Instant) -> bool {
        instant >= self.from && instant < self.to
    }

    fn seconds(&self) -> f64 {
        self.to.duration_since(self.from).as_secs_f64()
    }
}

/// One connection's side of a leg: what it asks and how it reads an answer.
pub(super) trait Talk {
    /// What an answer is read against.
    type Asked;

    /// Appends the next request, or ends the sending.
    fn ask(&mut self, tx: &mut Vec<u8>) -> Option<Self::Asked>;

    /// Meets each reply in order. On a closed loop a request was due when it
    /// was sent.
    fn answered(&mut self, asked: Self::Asked, at: SentAt, done: Instant, reply: &[u8]);

    /// A slot that came due under a full pipeline, freed at `freed`: it is
    /// never sent, and what it would have waited is no less than that.
    fn skipped(&mut self, _intended: Instant, _freed: Instant) {}
}

/// One leg of the write stream.
pub(super) struct WriteLoad<'a> {
    pub(super) port: u16,
    pub(super) cells: NonZeroUsize,
    pub(super) namespace: &'a str,
    pub(super) connections: usize,
    pub(super) warmup: Duration,
    pub(super) duration: Duration,
    pub(super) stream: &'a WriteStream,
    pub(super) mix: WriteMix,
    /// The leg's slot of the op stream, [`SLOT_OPS`] ops long.
    pub(super) slot: u64,
    /// Ops a second offered over the connections; `None` closes the loop.
    pub(super) offered: Option<NonZeroU64>,
    /// Where each document is marked before its write is sent.
    pub(super) touched: Option<&'a Touched>,
}

/// The writes a leg had acknowledged, its warm-up's included: what the
/// node's counters are read against.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct Acked {
    pub(super) documents: u64,
    /// Path writes to an indexed field, by the field.
    pub(super) indexed: [u64; INDEXED],
    pub(super) unindexed: u64,
}

impl Acked {
    fn count(&mut self, written: Written) {
        match written.class {
            WriteClass::Document => self.documents += 1,
            WriteClass::IndexedPath => self.indexed[written.field] += 1,
            WriteClass::UnindexedPath => self.unindexed += 1,
        }
    }

    fn add(&mut self, other: &Acked) {
        self.documents += other.documents;
        self.unindexed += other.unindexed;
        for (sum, more) in self.indexed.iter_mut().zip(other.indexed) {
            *sum += more;
        }
    }
}

/// One histogram a class, reached by the class alone.
pub(super) struct ClassLatency([FineHistogram; WriteClass::ALL.len()]);

impl ClassLatency {
    pub(super) fn new() -> ClassLatency {
        ClassLatency(WriteClass::ALL.map(|_| FineHistogram::new()))
    }

    pub(super) fn of(&self, class: WriteClass) -> &FineHistogram {
        &self.0[class as usize]
    }

    fn of_mut(&mut self, class: WriteClass) -> &mut FineHistogram {
        &mut self.0[class as usize]
    }
}

/// What a leg read, on the client's side.
pub(super) struct WriteReport {
    pub(super) mix: WriteMix,
    pub(super) offered: Option<NonZeroU64>,
    /// Writes acknowledged inside the window, a second.
    pub(super) ops_per_s: f64,
    pub(super) acked: Acked,
    /// Send to reply, in microseconds, of the window's writes.
    pub(super) latency: ClassLatency,
    pub(super) errors: u64,
    pub(super) first_error: Option<String>,
    /// A connection reached the end of the leg's slot.
    pub(super) past_slot: bool,
    pub(super) split: Split,
    /// This process's CPU over the leg, in cores.
    pub(super) generator_cores: f64,
}

/// One connection's share of a leg.
struct Share {
    acked: Acked,
    completed: u64,
    latency: ClassLatency,
    errors: u64,
    first_error: Option<String>,
    past_slot: bool,
}

/// Connections placed for a leg, before its clock starts.
pub(super) struct Placed {
    streams: Vec<TcpStream>,
    split: Split,
}

/// Whose slot is whose in the turns of a leg's schedule, a turn being one slot
/// of every connection.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Turns {
    /// The connections in their own order, each turn alike.
    Alike,
    /// An order drawn anew each turn. Which cell coordinates which slot is the
    /// kernel's draw, made once a leg: an order kept puts the same neighbours
    /// in one cell's queue for the whole leg, and two legs of one binary then
    /// read two draws, however long each is.
    Drawn,
}

/// What the orders of a leg's turns came to, on one connection or on all.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct TurnsRead {
    /// What the orders were drawn from.
    pub(super) seed: Option<u64>,
    pub(super) turns: u64,
    /// Turns whose order is not the one before's.
    pub(super) drawn: u64,
    /// The fewest slots between two of one connection.
    pub(super) apart_least: usize,
}

impl TurnsRead {
    /// Both connections' orders are the leg's one: what they differ in is how
    /// close their own slots came, and how many turns they lived through.
    fn merge(self, other: TurnsRead) -> TurnsRead {
        TurnsRead {
            seed: self.seed,
            turns: self.turns.min(other.turns),
            drawn: self.drawn.min(other.drawn),
            apart_least: self.apart_least.min(other.apart_least),
        }
    }
}

/// One connection's place in each turn. Every connection draws the whole order
/// from the leg's one seed, so in a turn each place is had once.
struct Places {
    at: usize,
    /// The connection at each place of the turn.
    order: Vec<usize>,
    draws: Option<SplitMix64>,
    /// The turn's place, once it is drawn.
    place: Option<usize>,
    read: TurnsRead,
}

impl Places {
    fn of(at: usize, connections: usize, seed: Option<u64>) -> Places {
        let read = TurnsRead { seed, turns: 0, drawn: 0, apart_least: connections };
        let order = (0..connections).collect();
        Places { at, order, draws: seed.map(SplitMix64::new), place: None, read }
    }

    /// The place of the next turn.
    fn next(&mut self) -> usize {
        let turn = self.read.turns;
        let drawn = self.draws.as_mut().is_some_and(|draws| redraw(&mut self.order, turn, draws));
        let place = self.order.iter().position(|&at| at == self.at).expect("a place of its own");
        if let Some(before) = self.place.replace(place) {
            self.read.apart_least = self.read.apart_least.min(self.order.len() + place - before);
        }
        self.read.turns += 1;
        self.read.drawn += u64::from(drawn);
        place
    }
}

/// Shuffles `order` inside windows of [`ORDER_SLOTS`], which every other turn
/// stand half a window earlier, so a place is not kept to one of them; none
/// wraps. Whether anything moved.
fn redraw(order: &mut [usize], turn: u64, draws: &mut SplitMix64) -> bool {
    let first = if turn.is_multiple_of(2) { 0 } else { (ORDER_SLOTS / 2).min(order.len()) };
    let (head, tail) = order.split_at_mut(first);
    let mut moved = false;
    for window in std::iter::once(head).chain(tail.chunks_mut(ORDER_SLOTS)) {
        for last in (1..window.len()).rev() {
            let with = draws.next_below(last as u64 + 1) as usize;
            window.swap(last, with);
            moved |= with != last;
        }
    }
    moved
}

/// The slots of one connection, each at its own instant: the turn's start and
/// its place in the turn.
struct Schedule {
    interval: Duration,
    turn_began: Instant,
    slot: Instant,
    places: Places,
}

impl Schedule {
    fn new(began: Instant, interval: Duration, places: Places) -> Schedule {
        let mut schedule = Schedule { interval, turn_began: began, slot: began, places };
        schedule.take_place();
        schedule
    }

    fn take_place(&mut self) {
        let of = self.places.order.len() as u32;
        self.slot = self.turn_began + self.interval * self.places.next() as u32 / of;
    }

    /// Goes to the slot of the next turn.
    fn advance(&mut self) {
        self.turn_began += self.interval;
        self.take_place();
    }
}

/// A leg's share of the offered schedule on each connection.
#[derive(Clone, Copy)]
struct Offer {
    interval: Duration,
    /// Requests in flight before a slot is skipped.
    depth: usize,
    /// Whether the last microseconds to a slot are spun, not slept.
    spin: bool,
    /// How long a slot waits for the ones after it. Each keeps its own instant,
    /// so a latency read from it has the wait in it.
    hold: Duration,
}

/// What a schedule came to on one connection, by the slots in the window.
struct Paced {
    sent: u64,
    skipped: u64,
    /// How late a request left after its slot, in nanoseconds: the
    /// generator's own share of a latency.
    late: FineHistogram,
    turns: TurnsRead,
}

/// `run` on every connection at once, and this process's CPU over the leg in
/// cores.
fn on_each<T: Send>(
    streams: &mut [TcpStream],
    run: impl Fn(usize, &mut TcpStream) -> Result<T, String> + Sync,
) -> Result<(Vec<T>, f64), String> {
    let (ticks_before, began) = (generator_cpu_ticks()?, Instant::now());
    let run = &run;
    let ends: Vec<Result<T, String>> = std::thread::scope(|scope| {
        let threads: Vec<_> = streams
            .iter_mut()
            .enumerate()
            .map(|(at, stream)| scope.spawn(move || run(at, stream)))
            .collect();
        threads.into_iter().map(|thread| thread.join().expect("a leg's connection")).collect()
    });
    let ticks = generator_cpu_ticks()?.saturating_sub(ticks_before);
    let cores = ticks as f64 / CLOCK_TICKS_PER_S as f64 / began.elapsed().as_secs_f64();
    Ok((ends.into_iter().collect::<Result<_, _>>()?, cores))
}

impl WriteLoad<'_> {
    pub(super) fn place(&self) -> Result<Placed, String> {
        placed(self.port, self.connections, (self.cells, Placement::Balance), self.namespace)
    }

    pub(super) fn run(&self) -> Result<WriteReport, String> {
        let placed = self.place()?;
        self.run_in(placed, Window::after(self.warmup, self.duration))
    }

    pub(super) fn run_in(&self, placed: Placed, window: Window) -> Result<WriteReport, String> {
        let Placed { mut streams, split } = placed;
        let (shares, generator_cores) =
            on_each(&mut streams, |at, stream| self.share(at as u64, stream, window))?;
        let mut report = WriteReport {
            mix: self.mix,
            offered: self.offered,
            ops_per_s: 0.0,
            acked: Acked::default(),
            latency: ClassLatency::new(),
            errors: 0,
            first_error: None,
            past_slot: false,
            split,
            generator_cores,
        };
        let mut completed = 0;
        for share in shares {
            completed += share.completed;
            report.acked.add(&share.acked);
            for class in WriteClass::ALL {
                report.latency.of_mut(class).merge(share.latency.of(class));
            }
            report.errors += share.errors;
            report.first_error = report.first_error.or(share.first_error);
            report.past_slot |= share.past_slot;
        }
        report.ops_per_s = completed as f64 / window.seconds();
        Ok(report)
    }

    /// Connection `at` of the leg: every `connections`-th op of the slot.
    fn share(&self, at: u64, stream: &mut TcpStream, window: Window) -> Result<Share, String> {
        let share = Share {
            acked: Acked::default(),
            completed: 0,
            latency: ClassLatency::new(),
            errors: 0,
            first_error: None,
            past_slot: false,
        };
        let mut talk = WriteTalk { load: self, op: at, window, scratch: Vec::new(), share };
        match self.offered {
            None => closed_loop(stream, &mut talk)?,
            Some(rate) => {
                let offer = Offer::of(rate, self.connections, PIPELINE, false);
                let places = Places::of(at as usize, self.connections, None);
                open_loop(stream, places, offer, window, &mut talk)?;
            }
        }
        Ok(talk.share)
    }
}

/// One connection's ops of a write leg.
struct WriteTalk<'a> {
    load: &'a WriteLoad<'a>,
    op: u64,
    window: Window,
    scratch: Vec<u8>,
    share: Share,
}

impl Talk for WriteTalk<'_> {
    type Asked = Written;

    fn ask(&mut self, tx: &mut Vec<u8>) -> Option<Written> {
        let WriteLoad { stream, mix, slot, connections, touched, .. } = self.load;
        if Instant::now() >= self.window.to {
            return None;
        }
        if self.op >= SLOT_OPS {
            self.share.past_slot = true;
            return None;
        }
        let position = slot * SLOT_OPS + self.op;
        self.op += *connections as u64;
        let written = stream.push_write(mix, position, &mut self.scratch, tx);
        if let Some(touched) = touched {
            touched.mark(written.document);
        }
        Some(written)
    }

    fn answered(&mut self, written: Written, at: SentAt, done: Instant, reply: &[u8]) {
        let share = &mut self.share;
        if reply != STORED {
            share.errors += 1;
            share.first_error.get_or_insert_with(|| quoted(reply));
            return;
        }
        share.acked.count(written);
        if self.window.holds(done) {
            share.completed += 1;
            let micros = done.duration_since(at.intended).as_micros() as u64;
            share.latency.of_mut(written.class).record(micros);
        }
    }
}

/// One leg of statements, or of their `JSON.GET` measure, over `docs`.
pub(super) struct QueryLoad<'a> {
    pub(super) port: u16,
    pub(super) cells: NonZeroUsize,
    pub(super) placement: Placement,
    pub(super) connections: usize,
    pub(super) ask: Ask,
    /// Requests a second offered over the connections; `None` closes the loop.
    pub(super) offered: Option<NonZeroU64>,
    /// Whether the leg's latencies are read: its slots are then met by a spin.
    pub(super) timed: bool,
    pub(super) turns: Turns,
    pub(super) stored: Stored<'a>,
    /// The leg's own stream of draws: no two legs ask the same, nor in one
    /// order.
    pub(super) stream: u64,
}

/// What a query leg read, on the client's side.
pub(super) struct QueryReport {
    pub(super) ask: Ask,
    pub(super) offered: Option<NonZeroU64>,
    pub(super) tally: Tally,
    /// The window's length, and its slots sent and skipped.
    pub(super) seconds: f64,
    pub(super) sent: u64,
    pub(super) skipped: u64,
    pub(super) late: FineHistogram,
    /// The orders of its turns, where a schedule was offered.
    pub(super) turns: Option<TurnsRead>,
    pub(super) split: Split,
    pub(super) generator_cores: f64,
}

impl QueryLoad<'_> {
    pub(super) fn place(&self) -> Result<Placed, String> {
        placed(self.port, self.connections, (self.cells, self.placement), "docs")
    }

    /// The schedule of one of the leg's connections. A statement of pages asks
    /// for the next by the cursor of the last, so it has one in flight; slots
    /// wait for one another only where no latency is read.
    fn offer(&self, rate: NonZeroU64) -> Offer {
        let depth = if self.ask.follows_cursors() { 1 } else { PIPELINE };
        let offer = Offer::of(rate, self.connections, depth, self.timed);
        if self.timed { offer } else { offer.grouped() }
    }

    fn places(&self, at: u64) -> Places {
        let seed = match self.turns {
            Turns::Alike => None,
            Turns::Drawn => Some(ORDER_STREAM ^ self.stream),
        };
        Places::of(at as usize, self.connections, seed)
    }

    pub(super) fn run_in(&self, placed: Placed, window: Window) -> Result<QueryReport, String> {
        let Placed { mut streams, split } = placed;
        let (shares, generator_cores) = on_each(&mut streams, |at, stream| {
            let at = at as u64;
            let mut talk = QueryTalk::new(self.stored, self.ask, window, self.stream << 16 | at);
            let paced = match self.offered {
                None => {
                    closed_loop(stream, &mut UntilClosed(&mut talk, window))?;
                    None
                }
                Some(rate) => {
                    let offer = self.offer(rate);
                    Some(open_loop(stream, self.places(at), offer, window, &mut talk)?)
                }
            };
            Ok((talk.tally, paced))
        })?;
        let mut report = QueryReport {
            ask: self.ask,
            offered: self.offered,
            tally: Tally::new(),
            seconds: window.seconds(),
            sent: 0,
            skipped: 0,
            late: FineHistogram::new(),
            turns: None,
            split,
            generator_cores,
        };
        for (tally, paced) in shares {
            report.tally.merge(tally);
            let Some(paced) = paced else { continue };
            report.sent += paced.sent;
            report.skipped += paced.skipped;
            report.late.merge(&paced.late);
            let merged = report.turns.map_or(paced.turns, |read| read.merge(paced.turns));
            report.turns = Some(merged);
        }
        Ok(report)
    }
}

/// A conversation with no end of its own, ended with the window.
struct UntilClosed<'t, T>(&'t mut T, Window);

impl<T: Talk> Talk for UntilClosed<'_, T> {
    type Asked = T::Asked;

    fn ask(&mut self, tx: &mut Vec<u8>) -> Option<T::Asked> {
        if Instant::now() >= self.1.to { None } else { self.0.ask(tx) }
    }

    fn answered(&mut self, asked: T::Asked, at: SentAt, done: Instant, reply: &[u8]) {
        self.0.answered(asked, at, done, reply);
    }
}

/// Runs a query leg beside its write load, on one window that opens once both
/// legs' connections are placed.
pub(super) fn run_beside(
    queries: &QueryLoad<'_>,
    writes: Option<&WriteLoad<'_>>,
    (warmup, duration): (Duration, Duration),
) -> Result<(QueryReport, Option<WriteReport>), String> {
    let placed = queries.place()?;
    let writers = writes.map(WriteLoad::place).transpose()?;
    let window = Window::after(warmup, duration);
    std::thread::scope(|scope| {
        let writing = writes
            .zip(writers)
            .map(|(load, placed)| scope.spawn(move || load.run_in(placed, window)));
        let read = queries.run_in(placed, window)?;
        let written = writing.map(|leg| leg.join().expect("the write load")).transpose()?;
        Ok((read, written))
    })
}

/// Stores `documents` documents in `namespace`, each once: `push` appends the
/// command that stores one, over a scratch buffer.
pub(super) fn fill(
    port: u16,
    cells: NonZeroUsize,
    namespace: &str,
    documents: u64,
    push: impl Fn(u64, &mut Vec<u8>, &mut Vec<u8>) + Sync,
) -> Result<(), String> {
    let placed = placed(port, FILL_CONNECTIONS, (cells, Placement::Balance), namespace)?;
    let mut streams = placed.streams;
    let push = &push;
    on_each(&mut streams, |at, stream| {
        let indexes = (at as u64..documents).step_by(FILL_CONNECTIONS);
        let mut talk = FillTalk { indexes, push, scratch: Vec::new(), refused: None };
        closed_loop(stream, &mut talk)?;
        talk.refused.map_or(Ok(()), |reply| Err(format!("{namespace}'s fill: {reply}")))
    })
    .map(|_| ())
}

struct FillTalk<I, P> {
    indexes: I,
    push: P,
    scratch: Vec<u8>,
    refused: Option<String>,
}

impl<I, P> Talk for FillTalk<I, P>
where
    I: Iterator<Item = u64>,
    P: Fn(u64, &mut Vec<u8>, &mut Vec<u8>),
{
    type Asked = ();

    fn ask(&mut self, tx: &mut Vec<u8>) -> Option<()> {
        self.indexes.next().map(|index| (self.push)(index, &mut self.scratch, tx))
    }

    fn answered(&mut self, (): (), _: SentAt, _: Instant, reply: &[u8]) {
        if reply != STORED {
            self.refused.get_or_insert_with(|| quoted(reply));
        }
    }
}

/// `connections` connections over the cells, all in `namespace`.
fn placed(
    port: u16,
    connections: usize,
    (cells, placement): (NonZeroUsize, Placement),
    namespace: &str,
) -> Result<Placed, String> {
    let split = CellSplit { cells, placement };
    let mut placed = connect_split("127.0.0.1", port, connections, split)
        .map_err(|e| format!("placing the connections over the cells: {e}"))?;
    for stream in &mut placed.streams {
        stream
            .set_read_timeout(Some(HANG))
            .and_then(|()| stream.set_write_timeout(Some(HANG)))
            .map_err(|e| format!("a connection's hang bound: {e}"))?;
        let reply = request_bounded(stream, &[b"INF.NS", b"USE", namespace.as_bytes()], 1_024)?;
        if reply != STORED {
            return Err(format!("INF.NS USE {namespace}: {}", quoted(&reply)));
        }
    }
    Ok(Placed { streams: placed.streams, split: placed.split })
}

/// Requests in flight and the bytes that answer them.
struct Exchange<A> {
    in_flight: VecDeque<(A, SentAt)>,
    tx: Vec<u8>,
    rx: Vec<u8>,
    chunk: Vec<u8>,
}

/// What one read brought.
enum Received {
    Replies,
    /// The read's own timeout passed.
    Nothing,
}

impl<A> Exchange<A> {
    fn new(depth: usize) -> Exchange<A> {
        Exchange {
            in_flight: VecDeque::with_capacity(depth),
            tx: Vec::with_capacity(32 * 1_024),
            rx: Vec::with_capacity(READ_BYTES),
            chunk: vec![0; READ_BYTES],
        }
    }

    fn send(&mut self, stream: &mut TcpStream) -> Result<(), String> {
        if !self.tx.is_empty() {
            stream.write_all(&self.tx).map_err(|e| format!("write: {e}"))?;
            self.tx.clear();
        }
        Ok(())
    }

    /// Reads once and hands over every whole reply. A timeout is no failure
    /// where the caller set one short of the hang bound, `timed`.
    fn receive(
        &mut self,
        stream: &mut TcpStream,
        timed: bool,
        talk: &mut impl Talk<Asked = A>,
    ) -> Result<Received, String> {
        let received = match stream.read(&mut self.chunk) {
            Ok(0) => return Err("the server closed a connection under load".into()),
            Ok(received) => received,
            Err(e) if timed && matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {
                return Ok(Received::Nothing);
            }
            Err(e) => return Err(format!("read: {e}")),
        };
        let done = Instant::now();
        self.rx.extend_from_slice(&self.chunk[..received]);
        let mut at = 0;
        while let Some(length) = reply_len(&self.rx[at..]) {
            let (asked, sent) = self.in_flight.pop_front().ok_or("a reply without a request")?;
            talk.answered(asked, sent, done, &self.rx[at..at + length]);
            at += length;
        }
        self.rx.drain(..at);
        if self.rx.len() > REPLY_BYTES_MAX {
            return Err(format!("a reply past {REPLY_BYTES_MAX} bytes"));
        }
        Ok(Received::Replies)
    }
}

/// Drives one connection with [`PIPELINE`] requests in flight until its talk
/// ends the sending and every reply is in.
fn closed_loop<T: Talk>(stream: &mut TcpStream, talk: &mut T) -> Result<(), String> {
    let mut exchange = Exchange::new(PIPELINE);
    let mut batch: Vec<T::Asked> = Vec::with_capacity(PIPELINE);
    let mut sending = true;
    loop {
        while sending && exchange.in_flight.len() + batch.len() < PIPELINE {
            match talk.ask(&mut exchange.tx) {
                Some(request) => batch.push(request),
                None => sending = false,
            }
        }
        if !batch.is_empty() {
            let sent = Instant::now();
            exchange.send(stream)?;
            let at = SentAt { intended: sent, sent };
            exchange.in_flight.extend(batch.drain(..).map(|request| (request, at)));
        }
        if exchange.in_flight.is_empty() {
            return Ok(());
        }
        exchange.receive(stream, false, talk)?;
    }
}

impl Offer {
    /// A connection's share of `rate` requests a second.
    fn of(rate: NonZeroU64, connections: usize, depth: usize, spin: bool) -> Offer {
        let interval = Duration::from_secs_f64(connections as f64 / rate.get() as f64);
        Offer { interval, depth, spin, hold: Duration::ZERO }
    }

    /// Slots sent together, half a pipeline of them at the most: the other half
    /// is there for the replies the group before still waits for.
    fn grouped(self) -> Offer {
        let half = self.interval * (self.depth / 2).saturating_sub(1) as u32;
        Offer { hold: HOLD.min(half), ..self }
    }
}

/// Drives one connection on its share of a schedule: a request at each slot of
/// `places`, a slot that comes due under a full pipeline skipped, never sent
/// late. The connections' slots are spread over one interval, a turn, and the
/// last slot is the last before the window closes, so what a leg offers is its
/// rate's alone.
fn open_loop<T: Talk>(
    stream: &mut TcpStream,
    places: Places,
    offer: Offer,
    window: Window,
    talk: &mut T,
) -> Result<Paced, String> {
    let Offer { interval, depth, spin, hold } = offer;
    let mut schedule = Schedule::new(window.began, interval, places);
    let mut exchange = Exchange::new(depth);
    let (mut sent, mut skipped, mut late) = (0, 0, FineHistogram::new());
    let (mut sending, mut full) = (true, false);
    let mut timeout = HANG;
    loop {
        let first = schedule.slot;
        let group = (first + hold).min(window.to.max(first));
        while sending && exchange.in_flight.len() < depth {
            let now = Instant::now();
            // Each slot by its own instant: two of a connection's stand no
            // fixed time apart where the order is drawn.
            while full && schedule.slot <= now && schedule.slot < window.to {
                skipped += u64::from(window.holds(schedule.slot));
                talk.skipped(schedule.slot, now);
                schedule.advance();
            }
            full = false;
            let slot = schedule.slot;
            if slot >= window.to {
                sending = false;
            } else if now < slot || (exchange.tx.is_empty() && now < group) {
                if !exchange.in_flight.is_empty() {
                    break; // replies first: the slot is still ahead
                }
                wait_until(group.max(slot), spin);
            } else {
                let Some(asked) = talk.ask(&mut exchange.tx) else {
                    sending = false;
                    continue;
                };
                exchange.in_flight.push_back((asked, SentAt { intended: slot, sent: now }));
                if window.holds(slot) {
                    sent += 1;
                    late.record(now.duration_since(slot).as_nanos() as u64);
                }
                schedule.advance();
            }
        }
        exchange.send(stream)?;
        if exchange.in_flight.is_empty() {
            return Ok(Paced { sent, skipped, late, turns: schedule.places.read });
        }
        full = sending && exchange.in_flight.len() >= depth;
        let timed = sending && !full;
        let wait = if timed { read_timeout(schedule.slot + hold) } else { HANG };
        if wait != timeout {
            stream.set_read_timeout(Some(wait)).map_err(|e| format!("a read's timeout: {e}"))?;
            timeout = wait;
        }
        exchange.receive(stream, timed, talk)?;
    }
}

/// The kernel rounds a read's timeout up to its tick, a millisecond here, so
/// a wait under one is asked for whole and the option is set once.
fn read_timeout(slot: Instant) -> Duration {
    let millis = slot.saturating_duration_since(Instant::now()).as_millis() as u64;
    Duration::from_millis(millis.max(1))
}

fn wait_until(slot: Instant, spin: bool) {
    let ahead = if spin { SPIN } else { Duration::ZERO };
    let nap = slot.saturating_duration_since(Instant::now()).saturating_sub(ahead);
    if !nap.is_zero() {
        std::thread::sleep(nap);
    }
    while Instant::now() < slot {
        std::hint::spin_loop();
    }
}

pub(super) fn quoted(reply: &[u8]) -> String {
    String::from_utf8_lossy(&reply[..reply.len().min(120)]).trim_end().to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::index_corpus::Corpus;
    use crate::m45rows::ql_talk::QueryClass;
    use std::net::TcpListener;

    /// A server that answers each command with the next of `replies`, and
    /// `+OK` after them.
    fn answering(replies: &'static [&'static [u8]]) -> (TcpStream, std::thread::JoinHandle<usize>) {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        let address = listener.local_addr().expect("address");
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().expect("accept");
            let (mut rx, mut chunk, mut answered) = (Vec::new(), [0u8; 4_096], 0);
            loop {
                let received = stream.read(&mut chunk).expect("read");
                if received == 0 {
                    return answered;
                }
                rx.extend_from_slice(&chunk[..received]);
                let mut at = 0;
                while let Some(length) = reply_len(&rx[at..]) {
                    let reply = replies.get(answered).copied().unwrap_or(STORED);
                    stream.write_all(reply).expect("reply");
                    answered += 1;
                    at += length;
                }
                rx.drain(..at);
            }
        });
        (TcpStream::connect(address).expect("connect"), server)
    }

    fn load(stream: &WriteStream, slot: u64) -> WriteLoad<'_> {
        WriteLoad {
            port: 0,
            cells: NonZeroUsize::MIN,
            namespace: "docs",
            connections: 1 << 20,
            warmup: Duration::ZERO,
            duration: Duration::ZERO,
            stream,
            mix: WriteMix::DOCUMENTS,
            slot,
            offered: None,
            touched: None,
        }
    }

    /// A connection stops at its slot's end and says so: every op was sent
    /// once, a refusal and a nil are errors, and neither is an operation.
    #[test]
    fn a_leg_past_its_slot_and_a_refused_write_are_named() {
        let stream = WriteStream::new(crate::index_corpus::SEED, 10);
        let (mut connection, server) = answering(&[b"-BUSY retry\r\n", b"$-1\r\n"]);
        let window = Window::after(Duration::ZERO, HANG);
        let share = load(&stream, 3).share(0, &mut connection, window).expect("a leg");
        drop(connection);
        let ops = SLOT_OPS >> 20;
        assert_eq!(server.join().expect("server") as u64, ops);
        assert!(share.past_slot, "the slot ended under the leg");
        assert_eq!(share.errors, 2);
        assert_eq!(share.first_error.as_deref(), Some("-BUSY retry"));
        assert_eq!(share.acked, Acked { documents: ops - 2, ..Acked::default() });
        assert_eq!(share.completed, ops - 2);
        assert_eq!(share.latency.of(WriteClass::Document).count(), ops - 2);
        assert_eq!(share.latency.of(WriteClass::IndexedPath).count(), 0);
    }

    /// A warm-up's writes move the node's counters, so they are acknowledged
    /// ones; they are no part of the rate.
    #[test]
    fn a_write_before_the_window_is_acknowledged_and_not_counted() {
        let stream = WriteStream::new(crate::index_corpus::SEED, 10);
        let (mut connection, server) = answering(&[]);
        let window = Window::after(HANG, HANG);
        let share = load(&stream, 0).share(0, &mut connection, window).expect("a leg");
        drop(connection);
        assert_eq!(server.join().expect("server") as u64, share.acked.documents);
        assert_eq!((share.acked.documents, share.completed), (SLOT_OPS >> 20, 0));
        assert_eq!(share.latency.of(WriteClass::Document).count(), 0);
    }

    /// Every slot a schedule met: when it was due, and whether it was sent.
    /// It asks for `asks` requests at most.
    struct Slots {
        met: Vec<(Instant, bool)>,
        late: Vec<Duration>,
        asks: usize,
        in_flight: usize,
        in_flight_max: usize,
    }

    impl Slots {
        fn asking(asks: usize) -> Slots {
            Slots { met: Vec::new(), late: Vec::new(), asks, in_flight: 0, in_flight_max: 0 }
        }
    }

    impl Talk for Slots {
        type Asked = ();

        fn ask(&mut self, tx: &mut Vec<u8>) -> Option<()> {
            self.asks = self.asks.checked_sub(1)?;
            self.in_flight += 1;
            self.in_flight_max = self.in_flight_max.max(self.in_flight);
            tx.extend_from_slice(b"+PING\r\n");
            Some(())
        }

        fn answered(&mut self, (): (), at: SentAt, _: Instant, _: &[u8]) {
            assert!(at.sent >= at.intended, "a request left ahead of its slot");
            self.in_flight -= 1;
            self.met.push((at.intended, true));
            self.late.push(at.sent.duration_since(at.intended));
        }

        fn skipped(&mut self, intended: Instant, freed: Instant) {
            assert!(freed >= intended, "a slot is skipped once it came due");
            self.met.push((intended, false));
        }
    }

    /// A server that calls `before` with the requests it has read and the ones
    /// it has answered, until that returns true, ahead of each answer.
    fn holding(
        before: impl Fn(usize, usize) -> bool + Send + 'static,
    ) -> (TcpStream, std::thread::JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        let address = listener.local_addr().expect("address");
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().expect("accept");
            let (mut chunk, mut bytes, mut answered) = ([0u8; 4_096], 0, 0);
            loop {
                match stream.read(&mut chunk).expect("read") {
                    0 => return,
                    received => bytes += received,
                }
                let read = bytes / b"+PING\r\n".len();
                while answered < read && before(read, answered) {
                    stream.write_all(b"+PONG\r\n").expect("reply");
                    answered += 1;
                }
            }
        });
        let stream = TcpStream::connect(address).expect("connect");
        stream.set_read_timeout(Some(HANG)).expect("the hang bound a leg sets");
        (stream, server)
    }

    #[allow(clippy::disallowed_methods)] // the stub's own thread
    fn held_for(time: Duration) {
        std::thread::sleep(time);
    }

    /// Asserts what holds of every schedule at any speed of either side: its
    /// slots stand one interval apart to the window's end, each sent or
    /// skipped, and the window's alone are counted.
    fn whole(met: &mut [(Instant, bool)], paced: &Paced, interval: Duration, window: Window) {
        met.sort_unstable();
        assert!(met.windows(2).all(|two| two[1].0 - two[0].0 == interval), "one interval apart");
        let (last, _) = *met.last().expect("a slot");
        assert!(last < window.to && last + interval >= window.to, "to the window's end");
        let inside = |sent: bool| {
            met.iter().filter(|slot| slot.1 == sent && window.holds(slot.0)).count() as u64
        };
        assert_eq!((paced.sent, paced.skipped), (inside(true), inside(false)));
        assert_eq!(paced.late.count(), paced.sent);
    }

    /// Every third reply held for five slots, at two in flight. A latency is
    /// read from the slot, so what a request waited to leave is in it.
    #[test]
    fn an_open_loop_sends_or_skips_every_slot_of_its_schedule() {
        let interval = Duration::from_millis(2);
        let (mut stream, server) = holding(move |_, answered| {
            if answered % 3 == 0 {
                held_for(5 * interval);
            }
            true
        });
        let window = Window::after(10 * interval, 40 * interval);
        let offer = Offer { interval, depth: 2, spin: true, hold: Duration::ZERO };
        let mut slots = Slots::asking(usize::MAX);
        let paced = open_loop(&mut stream, Places::of(1, 2, None), offer, window, &mut slots)
            .expect("a schedule");
        drop(stream);
        server.join().expect("server");
        whole(&mut slots.met, &paced, interval, window);
        assert_eq!(slots.met[0].0, window.began + interval / 2, "the second of two connections");
        assert_eq!(paced.sent + paced.skipped, 40);
        assert!((paced.sent as usize) < slots.late.len(), "the warm-up's slots are sent too");
        assert!(slots.met.iter().any(|slot| !slot.1), "a held reply skips a slot");
        assert_eq!(slots.in_flight_max, 2, "its depth, and no more");
    }

    /// Slots held for one another leave together, each at its own instant and
    /// none skipped: the rate offered is the same, in fewer sends.
    #[test]
    fn held_slots_leave_together_and_keep_their_instants() {
        let interval = Duration::from_millis(2);
        let (mut stream, server) = holding(|_, _| true);
        let window = Window::after(10 * interval, 40 * interval);
        let offer = Offer { interval, depth: 16, spin: false, hold: 3 * interval };
        let mut slots = Slots::asking(usize::MAX);
        let paced = open_loop(&mut stream, Places::of(0, 1, None), offer, window, &mut slots)
            .expect("a schedule");
        drop(stream);
        server.join().expect("server");
        whole(&mut slots.met, &paced, interval, window);
        assert_eq!(paced.sent + paced.skipped, 40);
        assert!(slots.in_flight_max >= 4, "four slots a send, {}", slots.in_flight_max);
        // The first of each four waited for the last of them.
        let waited = slots.late.iter().filter(|late| **late >= 3 * interval).count();
        assert!(waited * 5 >= slots.late.len(), "{waited} of {}", slots.late.len());
    }

    /// No reply before the window has closed: what fills the pipeline is sent
    /// and every later slot of the window skipped, none past its end.
    #[test]
    fn a_pipeline_held_past_the_window_skips_to_its_end() {
        let interval = Duration::from_micros(10);
        let window = Window::after(Duration::ZERO, 2_000 * interval);
        let (mut stream, server) = holding(move |read, _| {
            if read < 2 {
                return false;
            }
            held_for((window.to + 100 * interval).saturating_duration_since(Instant::now()));
            true
        });
        let offer = Offer { interval, depth: 2, spin: false, hold: Duration::ZERO };
        let mut slots = Slots::asking(usize::MAX);
        let paced = open_loop(&mut stream, Places::of(0, 1, None), offer, window, &mut slots)
            .expect("a schedule");
        drop(stream);
        server.join().expect("server");
        whole(&mut slots.met, &paced, interval, window);
        assert_eq!(slots.met.iter().filter(|slot| slot.1).count(), 2);
        assert_eq!(slots.in_flight_max, 2, "its depth, however many slots are due");
    }

    /// A pipeline with room never waits for a reply: the server answers none
    /// before it has every request, and no slot is skipped. The talk ends the
    /// schedule before its window does.
    #[test]
    fn an_open_loop_with_room_waits_for_no_reply() {
        const ASKS: usize = 30;
        let interval = Duration::from_millis(1);
        let (mut stream, server) = holding(|read, _| read == ASKS);
        let window = Window::after(10 * interval, 60 * HANG);
        let offer = Offer { interval, depth: ASKS + 1, spin: false, hold: Duration::ZERO };
        let mut slots = Slots::asking(ASKS);
        let paced = open_loop(&mut stream, Places::of(0, 1, None), offer, window, &mut slots)
            .expect("a schedule");
        drop(stream);
        server.join().expect("server");
        assert_eq!((slots.met.len(), slots.in_flight_max), (ASKS, ASKS));
        let inside = slots.met.iter().filter(|slot| window.holds(slot.0)).count();
        assert!((1..ASKS).contains(&inside), "the window opens under the schedule");
        assert_eq!((paced.sent, paced.skipped), (inside as u64, 0));
    }

    /// A closed loop holds its pipeline full and ends with every reply in, or
    /// once its window has closed.
    #[test]
    fn a_closed_loop_fills_its_pipeline_and_no_more() {
        let (mut stream, server) = holding(|_, _| true);
        let mut slots = Slots::asking(10 * PIPELINE);
        let shut = Window::after(Duration::ZERO, Duration::ZERO);
        closed_loop(&mut stream, &mut UntilClosed(&mut slots, shut)).expect("a leg");
        assert_eq!((slots.met.len(), slots.in_flight_max), (0, 0), "past its window");
        let open = Window::after(Duration::ZERO, 60 * HANG);
        closed_loop(&mut stream, &mut UntilClosed(&mut slots, open)).expect("a leg");
        drop(stream);
        server.join().expect("server");
        let read = (slots.met.len(), slots.in_flight, slots.in_flight_max);
        assert_eq!(read, (10 * PIPELINE, 0, PIPELINE));
    }

    /// A node that stops answering ends a leg by its hang bound, whatever the
    /// loop, and one that never ends a reply by the reply's own.
    #[test]
    fn a_silent_or_endless_reply_ends_a_leg() {
        let (mut stream, server) = holding(|_, _| false);
        stream.set_read_timeout(Some(Duration::from_millis(20))).expect("a shorter bound");
        let said = closed_loop(&mut stream, &mut Slots::asking(1)).expect_err("no answer");
        assert!(said.starts_with("read: "), "{said}");
        drop(stream);
        server.join().expect("server");
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        let mut stream =
            TcpStream::connect(listener.local_addr().expect("address")).expect("connect");
        let server = std::thread::spawn(move || {
            let (mut peer, _) = listener.accept().expect("accept");
            peer.write_all(b"$999999999\r\n").expect("a header");
            while peer.write_all(&[b'x'; 1 << 16]).is_ok() {}
        });
        let said = closed_loop(&mut stream, &mut Slots::asking(1)).expect_err("no end");
        assert_eq!(said, format!("a reply past {REPLY_BYTES_MAX} bytes"));
        drop(stream);
        server.join().expect("server");
    }

    /// The rate is the leg's: its connections share it, and start apart.
    #[test]
    fn a_connection_offers_its_share_of_the_rate() {
        let rate = NonZeroU64::new(25_600).expect("a rate");
        let Offer { interval, depth, spin, hold } = Offer::of(rate, 64, 16, true);
        assert_eq!((interval, depth, spin), (Duration::from_micros(2_500), 16, true));
        assert_eq!(hold, Duration::ZERO, "a slot whose latency is read waits for none");
        let held = |rate, depth| {
            Offer::of(NonZeroU64::new(rate).expect("a rate"), 64, depth, false).grouped().hold
        };
        assert_eq!(held(640_000, 16), Duration::from_micros(700), "eight slots, half of sixteen");
        assert_eq!(held(64_000, 16), HOLD);
        assert_eq!(held(640_000, 1), Duration::ZERO, "one in flight has nothing to wait for");
    }

    /// A leg whose latency is read meets each slot at its instant; one read for
    /// its rate holds them. A page waits for the cursor of the page before.
    #[test]
    fn a_legs_schedule_is_its_latencys_or_its_rates() {
        let corpus = Corpus::new(1);
        let touched = Touched::none(1);
        let leg = |ask, timed| {
            let load = QueryLoad {
                port: 0,
                cells: NonZeroUsize::new(8).expect("cells"),
                stored: Stored { corpus: &corpus, documents: 1, touched: &touched, order: None },
                stream: 0,
                connections: 64,
                placement: Placement::Balance,
                ask,
                offered: None,
                timed,
                turns: Turns::Alike,
            };
            let Offer { depth, spin, hold, .. } =
                load.offer(NonZeroU64::new(640_000).expect("a rate"));
            (depth, spin, hold)
        };
        let (key, page) = (Ask::Only(QueryClass::Key), Ask::Only(QueryClass::Page));
        assert_eq!(leg(key, true), (PIPELINE, true, Duration::ZERO));
        assert_eq!(leg(key, false), (PIPELINE, false, Duration::from_micros(700)));
        assert_eq!(leg(page, true), (1, true, Duration::ZERO));
    }

    /// In every turn of a drawn order each connection has one place, and two
    /// of one connection's are never closer than a window lets them.
    #[test]
    fn each_turn_of_a_drawn_order_gives_every_connection_one_place() {
        for connections in [1, 2, 8, 16, 17, 64, 65] {
            for seed in 0..20 {
                let mut all: Vec<Places> =
                    (0..connections).map(|at| Places::of(at, connections, Some(seed))).collect();
                for _ in 0..100 {
                    let mut places: Vec<usize> = all.iter_mut().map(Places::next).collect();
                    places.sort_unstable();
                    assert!(places.iter().copied().eq(0..connections), "{places:?}");
                }
                let read = all.iter().map(|places| places.read).reduce(TurnsRead::merge);
                let TurnsRead { turns, apart_least, .. } = read.expect("a connection");
                assert_eq!(turns, 100);
                assert!(apart_least + ORDER_SLOTS > connections, "{apart_least}");
            }
        }
        let mut alone = Places::of(0, 1, Some(7));
        assert_eq!([alone.next(), alone.next()], [0, 0]);
        assert_eq!(alone.read.drawn, 0, "one connection has no order to draw");
    }

    /// A turn's draw is a whole one: of 64 connections four stay where they
    /// were, one a window, as in any order drawn at random. A draw that moved
    /// two a window would keep most of a cell's neighbours for many turns.
    #[test]
    fn a_turns_draw_leaves_few_where_they_were() {
        let mut all: Vec<Places> = (0..64).map(|at| Places::of(at, 64, Some(5))).collect();
        let mut turn = || all.iter_mut().map(Places::next).collect::<Vec<_>>();
        let (mut before, mut stayed) = (turn(), 0);
        for _ in 0..200 {
            let now = turn();
            stayed += now.iter().zip(&before).filter(|(now, before)| now == before).count();
            before = now;
        }
        assert!((200 * 3..200 * 6).contains(&stayed), "{stayed} in 200 turns");
    }

    /// A leg is told by its least connection, whichever it is merged by.
    #[test]
    fn a_legs_turns_are_its_least_connections() {
        let read =
            |turns, drawn, apart_least| TurnsRead { seed: Some(1), turns, drawn, apart_least };
        let (one, other) = (read(9, 2, 60), read(8, 3, 49));
        assert_eq!(one.merge(other), read(8, 2, 49));
        assert_eq!(other.merge(one), read(8, 2, 49));
    }

    /// The row's 64 connections: every turn is another order, a connection
    /// leaves the window it began in, and its slots come as close as 49 apart,
    /// 8.1 ms at the row's rate, which no page of it lasts.
    #[test]
    fn a_drawn_order_moves_each_turn_and_past_its_windows() {
        let reach = |seed| {
            let mut all: Vec<Places> = (0..64).map(|at| Places::of(at, 64, seed)).collect();
            let mut ends = [[64, 0]; 64];
            let mut first = Vec::new();
            for turn in 0..500 {
                for (places, [low, high]) in all.iter_mut().zip(&mut ends) {
                    let place = places.next();
                    (*low, *high) = (place.min(*low), place.max(*high));
                    if turn == 0 {
                        first.push(place);
                    }
                }
            }
            let read = all.iter().map(|places| places.read).reduce(TurnsRead::merge);
            (read.expect("64 connections"), ends, first)
        };
        let (read, ends, first) = reach(Some(3));
        assert_eq!(read, TurnsRead { seed: Some(3), turns: 500, drawn: 500, apart_least: 49 });
        assert!(ends.iter().all(|[low, high]| high - low > ORDER_SLOTS), "{ends:?}");
        assert_ne!(first, reach(Some(4)).2, "another seed, another order");
        let (kept, ends, first) = reach(None);
        assert_eq!(kept, TurnsRead { seed: None, turns: 500, drawn: 0, apart_least: 64 });
        assert!(ends.iter().all(|[low, high]| low == high), "one place, turn after turn");
        assert!(first.iter().copied().eq(0..64));
    }

    /// No two legs of a node draw their pages' turns alike, and a leg read in
    /// its connections' own order draws none.
    #[test]
    fn a_legs_turns_are_drawn_from_its_own_stream() {
        let corpus = Corpus::new(1);
        let touched = Touched::none(1);
        let seed = |turns, stream, at| {
            let load = QueryLoad {
                port: 0,
                cells: NonZeroUsize::new(8).expect("cells"),
                stored: Stored { corpus: &corpus, documents: 1, touched: &touched, order: None },
                stream,
                connections: 64,
                placement: Placement::Balance,
                ask: Ask::Only(QueryClass::Page),
                offered: None,
                timed: true,
                turns,
            };
            load.places(at).read.seed
        };
        assert_eq!(seed(Turns::Alike, 1, 5), None);
        assert!(seed(Turns::Drawn, 1, 5).is_some());
        assert_ne!(seed(Turns::Drawn, 1, 5), seed(Turns::Drawn, 2, 5));
        // An order a connection had alone would put two of them in one slot.
        assert!((0..64).all(|at| seed(Turns::Drawn, 1, at) == seed(Turns::Drawn, 1, 5)));
    }

    /// A page of a drawn order: what each slot came to, and when the answer
    /// before it was in.
    #[derive(Default)]
    struct Held {
        met: Vec<(Instant, bool)>,
        /// The slots skipped at each instant a reply freed the connection.
        freed: Vec<(Instant, usize)>,
        done: Vec<(Instant, Instant)>,
    }

    impl Talk for Held {
        type Asked = ();

        fn ask(&mut self, tx: &mut Vec<u8>) -> Option<()> {
            tx.extend_from_slice(b"+PING\r\n");
            Some(())
        }

        fn answered(&mut self, (): (), at: SentAt, done: Instant, _: &[u8]) {
            self.met.push((at.intended, true));
            self.done.push((at.intended, done));
        }

        fn skipped(&mut self, intended: Instant, freed: Instant) {
            self.met.push((intended, false));
            match self.freed.last_mut() {
                Some((at, slots)) if *at == freed => *slots += 1,
                Some(_) | None => self.freed.push((freed, 1)),
            }
        }
    }

    /// One page of five held for three turns, one in flight. The slots of a
    /// drawn order stand no fixed time apart, so those a held page cost are
    /// the ones whose own instants came, each once and none beside them.
    #[test]
    fn a_page_held_for_three_turns_skips_the_slots_that_came_due() {
        const CONNECTIONS: usize = 64;
        let turn = Duration::from_millis(8);
        let (mut stream, server) = holding(move |_, answered| {
            if answered % 5 == 4 {
                held_for(3 * turn);
            }
            true
        });
        let window = Window::after(4 * turn, 60 * turn);
        let offer = Offer { interval: turn, depth: 1, spin: true, hold: Duration::ZERO };
        let places = || Places::of(9, CONNECTIONS, Some(11));
        let mut held = Held::default();
        let paced = open_loop(&mut stream, places(), offer, window, &mut held).expect("a schedule");
        drop(stream);
        server.join().expect("server");
        let mut own = places();
        let slots: Vec<Instant> = (0..64)
            .map(|at| window.began + at * turn + turn * own.next() as u32 / CONNECTIONS as u32)
            .collect();
        held.met.sort_unstable();
        assert!(held.met.iter().map(|slot| slot.0).eq(slots.iter().copied()), "each turn's own");
        // What came due while a page was out was skipped, and nothing else.
        let due = |from: Instant, to: Instant| {
            slots.iter().filter(|slot| **slot > from && **slot <= to).count()
        };
        let mut skipped = 0;
        for (freed, count) in &held.freed {
            let (sent, _) = held.done.iter().rfind(|page| page.1 <= *freed).expect("the page out");
            assert_eq!(due(*sent, *freed), *count);
            skipped += count;
        }
        assert_eq!(skipped, held.met.iter().filter(|slot| !slot.1).count());
        assert!(held.freed.iter().any(|(_, count)| *count >= 2), "three turns hold two at least");
        let inside = |sent| {
            held.met.iter().filter(|slot| slot.1 == sent && window.holds(slot.0)).count() as u64
        };
        assert_eq!((paced.sent, paced.skipped), (inside(true), inside(false)));
        assert_eq!((paced.turns.drawn, paced.turns.turns), (65, 65), "and the one past the end");
    }

    /// A read's timeout is whole milliseconds, the kernel's tick, and never
    /// none: a socket takes none as no timeout at all.
    #[test]
    fn a_reads_timeout_is_never_none() {
        assert_eq!(read_timeout(Instant::now()), Duration::from_millis(1));
        let hour = read_timeout(Instant::now() + Duration::from_secs(3_600));
        assert_eq!(hour.subsec_micros() % 1_000, 0, "{hour:?}");
        assert!(hour > Duration::from_secs(1));
    }

    /// A write is offered at its rate under a page leg, and each document is
    /// marked before its write is sent.
    #[test]
    fn an_offered_write_leg_marks_what_it_writes() {
        let stream = WriteStream::new(crate::index_corpus::SEED, 10);
        let touched = Touched::none(10);
        let (mut connection, server) = answering(&[]);
        connection.set_read_timeout(Some(HANG)).expect("the hang bound a leg sets");
        let window = Window::after(Duration::ZERO, HANG);
        let leg = WriteLoad {
            offered: NonZeroU64::new(1 << 30),
            touched: Some(&touched),
            ..load(&stream, 0)
        };
        let share = leg.share(0, &mut connection, window).expect("a leg");
        drop(connection);
        assert_eq!(server.join().expect("server") as u64, SLOT_OPS >> 20);
        assert_eq!((share.acked.documents, share.errors), (SLOT_OPS >> 20, 0));
        assert!((0..10).any(|document| touched.holds(document)));
    }
}
