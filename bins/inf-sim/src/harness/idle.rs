//! The idle-phase driver (F-L11-04/N17 regimes): idle clients, park
//! deadlines, and the idle timeout oracle; and clients whose reply is past
//! what their socket holds, which `timeout` judges by what the head of
//! their pipeline waits for (ADR-0229 D10).

use inf_store::SlotRouter;

use super::*;
use crate::driver::{Clause, Violations};

// ---- admission + idle phase (ADR-0123, ADR-0193) ------------------------------

/// Redis's reply past `maxclients` (networking.c; the plane's constant).
pub(super) const REFUSAL_FRAME: &[u8] = b"-ERR max number of clients reached\r\n";

#[derive(Copy, Clone, PartialEq, Eq, Debug)]
enum IdleKind {
    /// `PING`, then silence: must be closed at the deadline.
    Plain,
    /// `SUBSCRIBE`, then silence: exempt, must survive the deadline.
    Subscriber,
}

#[derive(Copy, Clone, PartialEq, Eq, Debug)]
enum IdleState {
    /// Sent its one command, awaiting the reply.
    Fresh,
    /// Replied at `since`: idle from here.
    Active { since: Nanos },
    /// Refused at accept (the cell was full) — outside the timeout oracle.
    Refused,
    /// Server-closed at `at` (plain) or client-closed at the end (subscriber).
    Closed { at: Nanos },
}

struct IdleClient {
    cell: usize,
    fd: RawFd,
    kind: IdleKind,
    state: IdleState,
    rx: Vec<u8>,
}

// ---- clients whose reply is past what their socket holds (ADR-0229 D10) -------

/// What a reader's socket holds unread, and the text it asks for: three
/// chunks and more, so it stops inside the second and the reply's last chunk
/// is never the one that waits.
const READ_WINDOW_BYTES: usize = 100_000;
const TEXT_BYTES: usize = 220_000;

/// What the client that reads slowly takes at once: its reply lasts about
/// four sips.
const SIP_BYTES: usize = 40_000;

#[derive(Copy, Clone, PartialEq, Eq, Debug)]
enum Reads {
    /// Nothing: must be closed at the deadline after its last send.
    Nothing,
    /// A sip each half timeout: must be kept to its reply's end.
    Sips,
}

#[derive(Copy, Clone, PartialEq, Eq, Debug)]
enum ReaderState {
    /// Storing its document.
    Storing,
    /// Asked for it at `at`: no send held yet.
    Asked { at: Nanos },
    /// A send of its reply waits on its read since `since`; its next sip is
    /// due at `sip`.
    Unread { since: Nanos, sip: Nanos },
    /// Closed by the server, or by itself once its reply was whole.
    Closed,
}

/// A client that asks for a document past [`READ_WINDOW_BYTES`].
struct Reader {
    /// Its kind, as a violation names it.
    name: &'static str,
    /// The clause of one kept past its deadline.
    kept: &'static str,
    cell: usize,
    fd: RawFd,
    /// The cell that owns its document: another's reply is a stream.
    owner: usize,
    reads: Reads,
    /// A `PING` is queued behind the document's reply.
    behind: bool,
    state: ReaderState,
    key: Vec<u8>,
    rx: Vec<u8>,
}

/// The document's text.
fn text() -> Vec<u8> {
    [b"\"".as_slice(), &vec![b'x'; TEXT_BYTES], b"\""].concat()
}

impl Reader {
    /// The readers of a scenario of `cells` cells, each connected and its
    /// document's `JSON.SET` sent: the three streams' owners are three cells
    /// at three cells, so each owner's count of open streams is one reader's.
    fn all(cells: u16, nets: &[Rc<RefCell<CellNet>>]) -> Vec<Reader> {
        let remote = |n: usize| (n % usize::from(cells), (n + 1) % usize::from(cells));
        let (stream, queue) = ("unread-kept", "unread-queue-kept");
        [
            ("a client that reads nothing", stream, remote(0), Reads::Nothing, false),
            ("one with a PING behind", queue, remote(1), Reads::Nothing, true),
            ("one that reads slowly", stream, remote(2), Reads::Sips, true),
            ("one of its own cell's reply", stream, (0, 0), Reads::Nothing, false),
        ]
        .into_iter()
        .map(|(name, kept, (cell, owner), reads, behind)| {
            let router = SlotRouter::new_contiguous(cells);
            let key = (0u32..)
                .map(|n| format!("unread:{cell}:{owner}:{n}").into_bytes())
                .find(|key| usize::from(router.cell_of(SlotRouter::slot_of(key)).0) == owner)
                .expect("every cell owns a key");
            let mut net = nets[cell].borrow_mut();
            let fd = net.connect();
            net.client_send(
                fd,
                &encode(&[b"JSON.SET".to_vec(), key.clone(), b"$".to_vec(), text()]),
            );
            let state = ReaderState::Storing;
            Reader { name, kept, cell, fd, owner, reads, behind, state, key, rx: Vec::new() }
        })
        .collect()
    }

    /// The bytes it is owed once it asked.
    fn expected(&self) -> Vec<u8> {
        let text = text();
        let mut whole = format!("${}\r\n", text.len()).into_bytes();
        whole.extend_from_slice(&text);
        whole.extend_from_slice(b"\r\n");
        if self.behind {
            whole.extend_from_slice(b"+PONG\r\n");
        }
        whole
    }

    /// Asks for the document once it is stored, its window set first.
    fn ask(&mut self, net: &mut CellNet, now: Nanos, violations: &mut Violations) {
        self.rx.extend_from_slice(&net.client_recv(self.fd));
        if self.rx.len() < b"+OK\r\n".len() {
            return;
        }
        if self.rx != b"+OK\r\n" {
            let read = String::from_utf8_lossy(&self.rx);
            let name = self.name;
            violations.push(Clause::here(), format!("unread-unstored: {name} read {read:?}"));
        }
        self.rx.clear();
        net.set_read_window(self.fd, READ_WINDOW_BYTES);
        let mut request = encode(&[b"JSON.GET".to_vec(), self.key.clone()]);
        if self.behind {
            request.extend_from_slice(&encode(&[b"PING".to_vec()]));
        }
        net.client_send(self.fd, &request);
        self.state = ReaderState::Asked { at: now };
    }

    /// One step's reading, `streams` the streams its document's owner has
    /// open. A close or a deadline is judged on the injected clock.
    fn step(&mut self, net: &mut CellNet, at: &ReaderAt, streams: u32, out: &mut Judged<'_>) {
        match self.state {
            ReaderState::Storing => self.ask(net, at.now, out.violations),
            ReaderState::Asked { at: asked } => self.engage(net, at, asked, streams, out),
            ReaderState::Unread { since, sip } => match self.reads {
                Reads::Nothing => self.judge_unread(net, at, since, out),
                Reads::Sips => self.sip(net, at, since, sip, out),
            },
            ReaderState::Closed => {}
        }
    }

    /// Its engagement: a send of its reply waits on its read, and a reply of
    /// another cell is a stream its owner holds open.
    fn engage(
        &mut self,
        net: &mut CellNet,
        at: &ReaderAt,
        asked: Nanos,
        streams: u32,
        out: &mut Judged<'_>,
    ) {
        let closed = net.closed(self.fd);
        let streamed = self.owner == self.cell || streams > 0;
        if net.send_held(self.fd) && streamed {
            self.state = ReaderState::Unread { since: at.now, sip: at.next_sip() };
        } else if closed || at.after(asked) > at.upper {
            let name = self.name;
            let violation = format!(
                "VACUOUS unread-unheld: no send of {name} waited on its read with its stream \
                 open, closed {closed}, {streams} streams"
            );
            self.end(net, out, violation);
        }
    }

    /// The client that reads nothing is closed once idle for `timeout` since
    /// its last send, and no later.
    fn judge_unread(
        &mut self,
        net: &mut CellNet,
        at: &ReaderAt,
        since: Nanos,
        out: &mut Judged<'_>,
    ) {
        let (idle, name) = (at.after(since), self.name);
        if net.closed(self.fd) {
            self.state = ReaderState::Closed;
            out.report.unread_closed += 1;
            if idle < at.lower {
                let violation = format!(
                    "unread-early: {name} closed {} ns after its last send, before its {} ns \
                     deadline",
                    idle.0, at.timeout.0
                );
                out.violations.push(Clause::here(), violation);
            }
        } else if idle > at.upper {
            let violation = format!(
                "{}: {name} still open {} ns past its {} ns deadline",
                self.kept,
                idle.0 - at.timeout.0,
                at.timeout.0
            );
            self.end(net, out, violation);
        }
    }

    /// The client that reads slowly takes a sip once one is due, and is kept
    /// to its reply's end.
    fn sip(
        &mut self,
        net: &mut CellNet,
        at: &ReaderAt,
        since: Nanos,
        due: Nanos,
        out: &mut Judged<'_>,
    ) {
        if net.closed(self.fd) {
            let violation = format!(
                "unread-sipper-closed: {} closed {} ns after its first held send, {} B read",
                self.name,
                at.after(since).0,
                self.rx.len()
            );
            self.end(net, out, violation);
        } else if at.now >= due {
            // With no send held its socket has the rest, and no later read of
            // it is one the server sees.
            let bytes = if net.send_held(self.fd) { SIP_BYTES } else { usize::MAX };
            self.rx.extend_from_slice(&net.client_recv_some(self.fd, bytes));
            self.state = ReaderState::Unread { since, sip: at.next_sip() };
            self.judge_sipped(net, at, since, out);
        }
    }

    /// The slow client's bytes once its reply is whole: the document's text
    /// and the `PING`'s answer, read over longer than `timeout`.
    fn judge_sipped(
        &mut self,
        net: &mut CellNet,
        at: &ReaderAt,
        since: Nanos,
        out: &mut Judged<'_>,
    ) {
        let (held_for, expected) = (at.after(since), self.expected());
        if self.rx.len() < expected.len() {
            return;
        }
        if self.rx != expected {
            self.end(net, out, format!("unread-bytes: {} read another reply", self.name));
        } else if held_for <= at.timeout {
            self.end(
                net,
                out,
                format!(
                    "VACUOUS unread-sipped-fast: {} read its reply in {} ns, under the timeout",
                    self.name, held_for.0
                ),
            );
        } else {
            net.client_close(self.fd);
            self.state = ReaderState::Closed;
            out.report.unread_sipped += 1;
        }
    }

    /// Its end by a violation: it leaves, so the run ends.
    fn end(&mut self, net: &mut CellNet, out: &mut Judged<'_>, violation: String) {
        out.violations.push(Clause::here(), violation);
        net.client_reset(self.fd);
        self.state = ReaderState::Closed;
    }

    /// Monotone, for the stall detector: its state and the bytes it read.
    fn progress(&self) -> u64 {
        let state = match self.state {
            ReaderState::Storing => 0,
            ReaderState::Asked { .. } => 1,
            ReaderState::Unread { .. } => 2,
            ReaderState::Closed => 3,
        };
        state + if state > 0 { self.rx.len() as u64 } else { 0 }
    }
}

/// A step's instant and the window a close falls in.
struct ReaderAt {
    now: Nanos,
    timeout: Nanos,
    lower: Nanos,
    upper: Nanos,
}

impl ReaderAt {
    /// The time since `then`.
    fn after(&self, then: Nanos) -> Nanos {
        Nanos(self.now.0.saturating_sub(then.0))
    }

    /// The slow client's next sip, half a timeout on.
    fn next_sip(&self) -> Nanos {
        Nanos(self.now.0 + self.timeout.0 / 2)
    }
}

/// Where a reader's step writes what it judged.
struct Judged<'a> {
    report: &'a mut SimReport,
    violations: &'a mut Violations,
}

pub(super) struct IdlePhase {
    wanted: usize,
    clients: Vec<IdleClient>,
    readers: Vec<Reader>,
    /// The hot raise past the boot capacity, on a scenario that boots one.
    raise: Option<HotRaise>,
    started: bool,
    done: bool,
}

/// `CONFIG SET maxclients <B + 1> maxmemory 100mb` from one client of cell
/// 0 (ADR-0123 A1): its slots are fixed at boot, so the raise is refused
/// whole with A1's bytes, and `CONFIG GET` then reads both keys unchanged.
/// The bytes are written here from the decision's text, not read from the
/// server, so the probe shares the wire format alone with the plane.
struct HotRaise {
    fd: RawFd,
    rx: Vec<u8>,
    /// The exchanges still to read, each the bytes its request must answer,
    /// in order; the first is the raise's.
    expected: Vec<(Vec<u8>, Vec<u8>)>,
    answered: usize,
}

/// A raise past the boot capacity's answer, ADR-0123 A1's bytes.
const BOOT_CAPACITY_REFUSAL: &[u8] =
    b"-ERR maxclients exceeds boot capacity; restart with --maxclients\r\n";

impl HotRaise {
    /// The probe of a node booted at `maxclients`, its requests sent.
    fn start(nets: &[Rc<RefCell<CellNet>>], maxclients: u32) -> HotRaise {
        let boot = maxclients.to_string();
        let above = (u64::from(maxclients) + 1).to_string();
        let get_maxclients = format!("*2\r\n$10\r\nmaxclients\r\n${}\r\n{boot}\r\n", boot.len());
        let expected = vec![
            (
                encode(&[
                    b"CONFIG".to_vec(),
                    b"SET".to_vec(),
                    b"maxclients".to_vec(),
                    above.into_bytes(),
                    b"maxmemory".to_vec(),
                    b"100mb".to_vec(),
                ]),
                BOOT_CAPACITY_REFUSAL.to_vec(),
            ),
            (
                encode(&[b"CONFIG".to_vec(), b"GET".to_vec(), b"maxclients".to_vec()]),
                get_maxclients.into_bytes(),
            ),
            (
                encode(&[b"CONFIG".to_vec(), b"GET".to_vec(), b"maxmemory".to_vec()]),
                b"*2\r\n$9\r\nmaxmemory\r\n$1\r\n0\r\n".to_vec(),
            ),
        ];
        let mut net = nets[0].borrow_mut();
        let fd = net.connect();
        for (request, _) in &expected {
            net.client_send(fd, request);
        }
        HotRaise { fd, rx: Vec::new(), expected, answered: 0 }
    }

    fn done(&self) -> bool {
        self.answered == self.expected.len()
    }

    /// Reads what reached the probe; each framed reply is held to its
    /// expected bytes, and the client closes after the last.
    fn step(&mut self, nets: &[Rc<RefCell<CellNet>>], violations: &mut Violations) {
        if self.done() {
            return;
        }
        let mut net = nets[0].borrow_mut();
        self.rx.extend_from_slice(&net.client_recv(self.fd));
        while !self.done()
            && let Some(n) = reply_len(&self.rx)
        {
            let reply: Vec<u8> = self.rx.drain(..n).collect();
            let want = &self.expected[self.answered].1;
            if &reply != want {
                violations.push(Clause::here(), format!(
                    "hot-raise: reply {} to a raise past the boot capacity read {:?}, want {:?}",
                    self.answered,
                    String::from_utf8_lossy(&reply),
                    String::from_utf8_lossy(want)
                ));
            }
            self.answered += 1;
        }
        if self.done() {
            net.client_close(self.fd);
        }
    }
}

impl IdlePhase {
    /// Pushes the idle clients, and the hot-raise probe, that have read a
    /// reply (a frame other than the refusal), as their cells and fds.
    pub(super) fn admitted(&self, out: &mut Vec<(usize, RawFd)>) {
        let replied = |c: &&IdleClient| {
            matches!(c.state, IdleState::Active { .. } | IdleState::Closed { .. })
        };
        out.extend(self.clients.iter().filter(replied).map(|c| (c.cell, c.fd)));
        let stored = self.readers.iter().filter(|r| r.state != ReaderState::Storing);
        out.extend(stored.map(|r| (r.cell, r.fd)));
        if let Some(raise) = &self.raise
            && raise.answered > 0
        {
            out.push((0, raise.fd));
        }
    }

    pub(super) fn new(wanted: usize) -> IdlePhase {
        IdlePhase {
            wanted,
            clients: Vec::new(),
            readers: Vec::new(),
            raise: None,
            started: false,
            done: wanted == 0,
        }
    }

    /// A monotone step counter for the stall detector: state transitions
    /// plus one per client waiting inside its deadline window, and the hot
    /// raise's replies.
    pub(super) fn progress(&self) -> u64 {
        let raise = self.raise.as_ref().map_or(0, |raise| raise.answered as u64);
        raise
            + self.readers.iter().map(Reader::progress).sum::<u64>()
            + self
                .clients
                .iter()
                .map(|c| match c.state {
                    IdleState::Fresh => 0,
                    IdleState::Active { .. } => 1,
                    IdleState::Refused | IdleState::Closed { .. } => 2,
                })
                .sum::<u64>()
    }

    pub(super) fn refused_per_cell(&self) -> Vec<(usize, u64)> {
        self.clients.iter().filter(|c| c.state == IdleState::Refused).map(|c| (c.cell, 1)).collect()
    }
}

/// Drives the idle phase one step; true once it is over (or never wanted).
#[allow(clippy::too_many_arguments)] // the scheduler-step context, not an API surface
pub(super) fn drive_idle_phase(
    scenario: &Scenario,
    idle: &mut IdlePhase,
    nets: &[Rc<RefCell<CellNet>>],
    clock: &Rc<VirtualClock>,
    rng: &mut SplitMix64,
    regular_unwound: bool,
    streams_open: &dyn Fn(usize) -> u32,
    report: &mut SimReport,
    violations: &mut Violations,
) -> bool {
    if idle.done {
        return true;
    }
    if !idle.started {
        // Wait for every regular connection to unwind server-side so the
        // idle clients are admitted (the shares are free again).
        if !regular_unwound {
            return false;
        }
        idle.started = true;
        if scenario.maxclients != 0 {
            idle.raise = Some(HotRaise::start(nets, scenario.maxclients));
        }
        idle.readers = Reader::all(scenario.cells, nets);
        for i in 0..idle.wanted * 2 {
            let kind = if i % 2 == 0 { IdleKind::Plain } else { IdleKind::Subscriber };
            let cell = (rng.next_u64() % u64::from(scenario.cells)) as usize;
            let mut net = nets[cell].borrow_mut();
            let fd = net.connect();
            let wire = match kind {
                IdleKind::Plain => encode(&[b"PING".to_vec()]),
                IdleKind::Subscriber => {
                    encode(&[b"SUBSCRIBE".to_vec(), format!("idle:{i}").into_bytes()])
                }
            };
            net.client_send(fd, &wire);
            idle.clients.push(IdleClient {
                cell,
                fd,
                kind,
                state: IdleState::Fresh,
                rx: Vec::new(),
            });
        }
        return false;
    }
    let timeout = Nanos(u64::from(scenario.timeout_secs) * 1_000_000_000);
    // The plane restarts a client's clock at each buffer it takes, at its
    // reply's send and at the send's completion (ADR-0193 D2), each within a
    // step of the reply's observation, and compares whole milliseconds.
    let lower = Nanos(timeout.0.saturating_sub(scenario.step_ns_max + 1_000_000));
    let upper = Nanos(timeout.0 + 4 * scenario.step_ns_max + 1_000_000);
    let now = clock.now();
    for (i, c) in idle.clients.iter_mut().enumerate() {
        let mut net = nets[c.cell].borrow_mut();
        let rx = net.client_recv(c.fd);
        c.rx.extend_from_slice(&rx);
        match c.state {
            IdleState::Fresh => {
                if c.rx.starts_with(REFUSAL_FRAME) {
                    c.state = IdleState::Refused;
                    report.refused_clients += 1;
                    net.client_abandon(c.fd);
                    continue;
                }
                let replied = match c.kind {
                    IdleKind::Plain => c.rx == b"+PONG\r\n",
                    IdleKind::Subscriber => reply_len(&c.rx).is_some(),
                };
                if replied {
                    c.rx.clear();
                    c.state = IdleState::Active { since: now };
                }
            }
            IdleState::Active { since } => {
                let idle_for = Nanos(now.0.saturating_sub(since.0));
                let closed = net.closed(c.fd);
                match c.kind {
                    IdleKind::Plain if closed => {
                        if idle_for < lower {
                            violations.push(Clause::here(), format!(
                                "idle client {i}: reaped after {} ns, before its {} ns deadline",
                                idle_for.0, timeout.0
                            ));
                        }
                        c.state = IdleState::Closed { at: now };
                        report.idle_closed += 1;
                    }
                    IdleKind::Plain if idle_for > upper => {
                        violations.push(
                            Clause::here(),
                            format!(
                                "idle client {i}: still open {} ns past its {} ns deadline",
                                idle_for.0 - timeout.0,
                                timeout.0
                            ),
                        );
                        net.client_close(c.fd);
                        c.state = IdleState::Closed { at: now };
                    }
                    IdleKind::Subscriber if closed => {
                        violations.push(Clause::here(), format!(
                            "idle subscriber {i}: closed by the server after {} ns — subscribers \
                             are exempt from `timeout`",
                            idle_for.0
                        ));
                        c.state = IdleState::Closed { at: now };
                    }
                    IdleKind::Subscriber if idle_for > upper => {
                        // Outlived the deadline: leave, so the leak oracle
                        // sees the server unwind it.
                        net.client_close(c.fd);
                        c.state = IdleState::Closed { at: now };
                        report.idle_survived += 1;
                    }
                    IdleKind::Plain | IdleKind::Subscriber => {}
                }
            }
            IdleState::Refused | IdleState::Closed { .. } => {}
        }
    }
    let at = ReaderAt { now, timeout, lower, upper };
    for reader in &mut idle.readers {
        let mut net = nets[reader.cell].borrow_mut();
        let streams = streams_open(reader.owner);
        reader.step(&mut net, &at, streams, &mut Judged { report, violations });
    }
    if let Some(raise) = idle.raise.as_mut() {
        raise.step(nets, violations);
    }
    idle.done = idle.raise.as_ref().is_none_or(HotRaise::done)
        && idle.readers.iter().all(|r| r.state == ReaderState::Closed)
        && idle
            .clients
            .iter()
            .all(|c| matches!(c.state, IdleState::Refused | IdleState::Closed { .. }));
    idle.done
}
