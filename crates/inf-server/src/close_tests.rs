//! A connection's descriptor is closed once. A close pushed for a slot
//! already closing reaches `close(2)` again after the first has returned the
//! number, which the next accept or file open may already hold. The fixture
//! drives the real plane through the loop with a driver that records what it
//! is handed and completes nothing it is not told to: a `Close` stays in
//! flight until a test delivers its `Closed`.

use core::num::NonZeroU64;
use std::cell::RefCell;

use super::conn::StepAt;
use super::stream_budget::{At, Owes, StallMs};
use super::*;
use inf_alloc::{BufferPool, LeaseKind};
use inf_fabric::{Chunk, FabricToken, Mesh, MeshConfig, StreamId, StreamResult};
use inf_foundation::time::VirtualClock;
use inf_runtime::{BackendDriver, Capabilities, CellLoop, LoopConfig, SubmitStats, Wait};
use inf_store::StoreConfig;

/// The one accepted descriptor of every case.
const FD: RawFd = 41;

/// A completion the next reap delivers.
enum Delivery {
    Accepted(RawFd),
    /// A zero-length receive: the peer's EOF.
    Eof(CompletionToken),
}

#[derive(Default)]
struct Script {
    deliver: Vec<Delivery>,
    /// The receive arm the plane pushed for each descriptor.
    armed: Vec<(RawFd, CompletionToken)>,
    /// Every `Close` the plane pushed, in order.
    closes: Vec<RawFd>,
}

#[derive(Default)]
struct RecordingDriver {
    script: RefCell<Script>,
}

impl BackendDriver for RecordingDriver {
    fn push(&mut self, op: IoOp) {
        let script = self.script.get_mut();
        match op {
            IoOp::RecvArm { fd, token } => script.armed.push((fd, token)),
            IoOp::Close { fd, .. } => script.closes.push(fd),
            _ => {}
        }
    }

    fn submit_and_reap(
        &mut self,
        pool: &mut BufferPool,
        _: Wait,
        out: &mut Vec<Completion>,
    ) -> std::io::Result<usize> {
        for delivery in self.script.get_mut().deliver.drain(..) {
            out.push(match delivery {
                Delivery::Accepted(fd) => Completion {
                    token: CompletionToken::new(TokenClass::Accept, 0, 0),
                    result: CompletionResult::Accepted { fd },
                },
                Delivery::Eof(token) => Completion {
                    token,
                    result: CompletionResult::Recv {
                        buf: pool
                            .try_lease(LeaseKind::Recv)
                            .expect("the fixture pool has a buffer"),
                        len: 0,
                    },
                },
            });
        }
        Ok(out.len())
    }

    fn register_pool(&mut self, _: &mut BufferPool) -> std::io::Result<()> {
        Ok(())
    }

    fn capabilities(&self) -> Capabilities {
        Capabilities {
            backend: "recording",
            multishot_accept: true,
            multishot_recv: false,
            provided_buffers: false,
            fixed_buffers: false,
            single_issuer: true,
            defer_taskrun: false,
            performance_tier: false,
        }
    }

    fn submit_stats(&self) -> SubmitStats {
        SubmitStats::default()
    }
}

/// One cell with one admitted connection: its client id and its receive
/// token.
struct Rig {
    reactor: CellLoop<RecordingDriver, VirtualClock>,
    plane: ServerPlane,
    id: u64,
    recv: CompletionToken,
}

impl Rig {
    fn admitted() -> Rig {
        let fabric = Mesh::new(1, MeshConfig::default()).into_iter().next().expect("one cell");
        let (fixture_node, admission) = NodeInfo::try_default().expect("fixture cache allocation");
        let (mut plane, serve_mark, timer_set, executor) = ServerPlane::new(
            CellId(0),
            1,
            -1,
            KeyspaceSeed::Uncataloged { cfg: StoreConfig::default(), specs: Vec::new() },
            fabric,
            Rc::new(fixture_node),
            admission,
            NoopObserver,
            false,
        )
        .expect("the server's timer owners fit their cap");
        let mut reactor = CellLoop::new(
            RecordingDriver::default(),
            VirtualClock::default(),
            BufferPool::new(4, 4096),
            LoopConfig::default(),
            serve_mark,
            timer_set,
            executor,
        );
        reactor.driver().script.borrow_mut().deliver.push(Delivery::Accepted(FD));
        for _ in 0..2 {
            reactor.run_iteration(&mut plane).expect("the recording driver never fails");
        }
        let ids: Vec<u64> = plane.shared.node.clients.borrow().iter().map(|(id, _)| id).collect();
        assert_eq!(ids.len(), 1, "the accept registers one client");
        let armed = reactor.driver().script.borrow().armed.clone();
        assert_eq!(armed.len(), 1, "the accept arms one receive");
        assert_eq!(armed[0].0, FD);
        Rig { reactor, plane, id: ids[0], recv: armed[0].1 }
    }

    fn deliver(&self, delivery: Delivery) {
        self.reactor.driver().script.borrow_mut().deliver.push(delivery);
    }

    /// `CLIENT KILL ID`'s mark, which the next MAINTAIN sweeps.
    fn kill(&self) {
        let marked = self.plane.shared.node.clients.borrow_mut().request_kill(self.id);
        assert!(marked, "the id resolves until `Closed`");
    }

    /// Ops a plane pushes reach the driver at the next iteration's submit.
    fn run(&mut self, iterations: usize) {
        for _ in 0..iterations {
            self.reactor.run_iteration(&mut self.plane).expect("the recording driver never fails");
        }
    }

    fn closes(&self) -> Vec<RawFd> {
        self.reactor.driver().script.borrow().closes.clone()
    }
}

/// Control: two marks of one id before one sweep are one mark (the
/// registry's flag), so the sweep closes the connection once.
#[test]
fn two_kills_of_one_id_before_one_sweep_close_it_once() {
    let mut rig = Rig::admitted();
    rig.kill();
    rig.kill();
    rig.run(2);
    assert_eq!(rig.closes(), [FD], "one sweep closes a killed connection once");
}

/// A second kill of one id, swept while its first close is in flight, pushes
/// no second `Close`.
#[test]
fn a_kill_swept_while_its_close_is_in_flight_closes_nothing_again() {
    let mut rig = Rig::admitted();
    rig.kill();
    rig.run(2);
    assert_eq!(rig.closes(), [FD], "the first sweep closes the connection");
    rig.kill();
    rig.run(2);
    assert_eq!(rig.closes(), [FD], "a connection already closing was closed twice");
}

/// A kill swept after the peer's EOF closed the connection, before its
/// `Closed`, pushes no second `Close`.
#[test]
fn a_kill_after_the_eof_close_before_closed_closes_nothing_again() {
    let mut rig = Rig::admitted();
    rig.deliver(Delivery::Eof(rig.recv));
    rig.run(2);
    assert_eq!(rig.closes(), [FD], "the EOF closes the connection");
    rig.kill();
    rig.run(2);
    assert_eq!(rig.closes(), [FD], "a connection already closing was closed twice");
}

// ---- a close runs the bytes the client handed over (ADR-0196, ADR-0123 A2) ----

use super::wire_rig::{Rig as Node, frame};
use inf_foundation::time::Clock;

/// The client whose close each test drives, and a second client of the
/// same cell that reads the store back over the wire.
const CLIENT: RawFd = 60;
const READER: RawFd = 61;

/// `GET key` from the reader, run until its reply arrives.
fn read_back(node: &mut Node, cell: usize, key: &[u8]) -> Vec<u8> {
    let before = node.written(cell, READER).len();
    node.send(cell, READER, &frame(&[b"GET", key]));
    node.rounds(4);
    node.written(cell, READER)[before..].to_vec()
}

/// A client's `DEL` of 32 keys cell 1 owns fills its pump's window of
/// remote legs while cell 1 is frozen, so the `SET` and the `INCR` behind
/// it stay queued; then the client's socket is reset (the peer is gone)
/// and its `Closed` is reaped before cell 1 answers. Every queued command
/// still runs, unanswered (ADR-0123 A2): the key reads 2. A `Closed` that
/// dropped the connection with its queue would never write the key.
#[test]
fn a_reset_connection_runs_its_queued_commands() {
    let mut node = Node::new(2);
    node.accept(0, CLIENT);
    node.accept(0, READER);
    node.freeze(1, true);
    let held = node.keys_on(1, "held", crate::limits::GATE_UNITS_PER_CONN_TASK as usize);
    let key = node.key_on(0, "queued");
    let mut argv: Vec<&[u8]> = vec![b"DEL"];
    argv.extend(held.iter().map(Vec::as_slice));
    let mut bytes = frame(&argv);
    bytes.extend(frame(&[b"SET", &key, b"1"]));
    bytes.extend(frame(&[b"INCR", &key]));
    node.send(0, CLIENT, &bytes);
    node.rounds(2);
    let mut queued = 0;
    node.cells[0].plane.shared.conns.borrow_mut().for_each_mut(|conn| queued += conn.queue.len());
    assert_eq!(queued, 2, "engagement: the SET and the INCR are queued behind the held DEL");
    node.reset(0, CLIENT);
    node.rounds(2);
    assert!(node.closed(0).contains(&CLIENT), "engagement: the reset's Closed was reaped");
    node.freeze(1, false);
    node.rounds(8);
    assert_eq!(
        read_back(&mut node, 0, &key),
        b"$1\r\n2\r\n",
        "the SET and the INCR queued before the reset did not both run"
    );
    assert!(node.written(0, CLIENT).is_empty(), "a reset client is answered nothing");
}

/// How a slot reaches `Flushing` with commands queued behind a held `DEL`.
#[derive(Clone, Copy)]
enum FlushingBy {
    /// The peer's end of stream: Flushing `Peer`.
    EndOfStream,
    /// A protocol error after the commands: the plane's mark, Flushing `Open`.
    ProtocolError,
}

/// A client's `DEL` of 32 keys cell 1 owns holds its pump's window while
/// cell 1 is frozen, a `SET` and an `INCR` queued behind it; the slot then
/// moves to `Flushing` by `by`, and `CLIENT KILL ID` closes it at once. The
/// immediate close cancels no command: the queue runs to its end unanswered
/// (ADR-0123 A2 rule 3, ADR-0193 D3's immediate shape), so the key reads 2
/// and nothing is written to the client. A close that dropped the queue
/// would never write the key.
fn kill_of_a_flushing_slot_runs_its_queue(by: FlushingBy) {
    let mut node = Node::new(2);
    node.accept(0, CLIENT);
    node.accept(0, READER);
    node.freeze(1, true);
    let held = node.keys_on(1, "held", crate::limits::GATE_UNITS_PER_CONN_TASK as usize);
    let key = node.key_on(0, "queued");
    let mut argv: Vec<&[u8]> = vec![b"DEL"];
    argv.extend(held.iter().map(Vec::as_slice));
    let mut bytes = frame(&argv);
    bytes.extend(frame(&[b"SET", &key, b"1"]));
    bytes.extend(frame(&[b"INCR", &key]));
    let stream = match by {
        FlushingBy::EndOfStream => "peer",
        FlushingBy::ProtocolError => {
            bytes.extend(MALFORMED);
            "open"
        }
    };
    node.send(0, CLIENT, &bytes);
    node.rounds(2);
    if let FlushingBy::EndOfStream = by {
        node.eof(0, CLIENT);
        node.rounds(2);
    }
    assert_eq!(client_slot(&node, 0, stream_of), stream, "engagement: the slot is flushing");
    let queued = client_slot(&node, 0, |conn| conn.queue.len());
    assert!(queued >= 2, "engagement: {queued} entries queued behind the held DEL");
    assert!(!node.closed(0).contains(&CLIENT), "engagement: the flush did not close the slot");
    let id = client_slot(&node, 0, |conn| conn.cx.id);
    let marked = node.cells[0].plane.shared.node.clients.borrow_mut().request_kill(id);
    assert!(marked, "the id resolves until `Closed`");
    node.rounds(2);
    assert!(node.closed(0).contains(&CLIENT), "the kill did not close the flushing slot");
    node.freeze(1, false);
    node.rounds(8);
    assert_eq!(
        read_back(&mut node, 0, &key),
        b"$1\r\n2\r\n",
        "flushing-kill-queue-unrun: the SET and the INCR queued before the kill did not both run"
    );
    assert!(node.written(0, CLIENT).is_empty(), "a killed client was answered");
}

#[test]
fn a_kill_of_a_half_closed_slot_runs_its_queue_unanswered() {
    kill_of_a_flushing_slot_runs_its_queue(FlushingBy::EndOfStream);
}

#[test]
fn a_kill_of_a_marked_slot_runs_its_queue_unanswered() {
    kill_of_a_flushing_slot_runs_its_queue(FlushingBy::ProtocolError);
}

/// A `SET` and the peer's end of stream reach the cell in one completion
/// pass, before PARSE runs. The command the client sent before its FIN is
/// run and answered, then the connection closes (ADR-0196 A1). An end of
/// stream that closed the slot in the same pass would leave PARSE to
/// release the entry unparsed and RESPOND to send nothing.
#[test]
fn half_close_answers_replies() {
    let mut node = Node::new(1);
    node.accept(0, CLIENT);
    node.accept(0, READER);
    node.send(0, CLIENT, &frame(&[b"SET", b"half", b"closed"]));
    node.eof(0, CLIENT);
    node.rounds(4);
    assert!(node.closed(0).contains(&CLIENT), "engagement: the half-closed client was closed");
    assert_eq!(
        node.written(0, CLIENT),
        b"+OK\r\n",
        "the SET read before the end of stream was not answered"
    );
    assert_eq!(read_back(&mut node, 0, b"half"), b"$6\r\nclosed\r\n", "the SET did not run");
}

/// A client's `SET` is reaped while another client's `DEBUG SLEEP` stalls
/// the cell, so its inbox entry waits for the stall's end; the client is
/// reset and its `Closed` dispatched during the stall. The bytes it handed
/// over still run when the stall ends (ADR-0196 D2). A `Closed` that
/// removed the connection would leave the entry a vacant slot at PARSE.
#[test]
fn a_stalled_entry_runs_after_its_connection_closed() {
    const SLEEPER: RawFd = 62;
    let mut node = Node::new(1);
    node.accept(0, CLIENT);
    node.accept(0, SLEEPER);
    node.accept(0, READER);
    node.send(0, SLEEPER, &frame(&[b"DEBUG", b"SLEEP", b"1"]));
    node.rounds(1);
    let stalled = node.cells[0].plane.shared.stall_until.get();
    assert!(stalled > node.clock.now(), "engagement: DEBUG SLEEP stalls the cell");
    node.send(0, CLIENT, &frame(&[b"SET", b"stalled", b"ran"]));
    node.rounds(1);
    assert_eq!(node.cells[0].plane.inbox.len(), 1, "engagement: the SET waits in the inbox");
    node.reset(0, CLIENT);
    node.rounds(2);
    assert!(node.closed(0).contains(&CLIENT), "engagement: the Closed came during the stall");
    assert!(node.cells[0].plane.shared.stall_until.get() > node.clock.now(), "still stalled");
    node.clock.advance(Nanos::from_secs(2));
    node.rounds(2);
    assert_eq!(
        read_back(&mut node, 0, b"stalled"),
        b"$3\r\nran\r\n",
        "the SET reaped before the reset did not run after the stall"
    );
}

/// With the loop's remote-first ordering on, a pump woken by `Closed` runs
/// before that iteration's PARSE. The client's reply fails to send (the peer
/// is gone with its receive still armed), so its slot closes with its parser,
/// stamped at that reap; PARSE takes the inbox once more; then a `SET` the
/// receive returned and the `Closed` are reaped together. `Closed` stamps the
/// parser anew (ADR-0196 D2), so the pump's run-out, polled before PARSE,
/// waits for PARSE's take and the `SET` runs. A `Closed` that kept the older
/// stamp would end the parser at once and leave PARSE to release the entry.
#[test]
fn closed_restamps_the_parser_a_remote_first_pump_waits_on() {
    let mut node = Node::remote_first(1);
    node.accept(0, CLIENT);
    node.accept(0, READER);
    node.fail_sends(0, CLIENT);
    node.hold_closes(0, CLIENT);
    node.send(0, CLIENT, &frame(&[b"PING"]));
    node.rounds(3);
    let closing = |node: &Node| {
        let mut closing = 0;
        node.cells[0].plane.shared.conns.borrow_mut().for_each_mut(|conn| {
            closing +=
                usize::from(matches!(conn.slot(), ConnSlot::Closing { by: ClosedBy::Peer { .. } }));
        });
        closing
    };
    assert_eq!(closing(&node), 1, "engagement: the failed send closes the slot with its parser");
    let waits_before = node.cells[0].plane.shared.node.reader_take_waits.get();
    node.send(0, CLIENT, &frame(&[b"SET", b"restamped", b"ran"]));
    node.deliver_closed(0, CLIENT);
    node.rounds(4);
    assert!(node.closed(0).contains(&CLIENT), "engagement: the held Closed was reaped");
    let waits_after = node.cells[0].plane.shared.node.reader_take_waits.get();
    assert_eq!(
        read_back(&mut node, 0, b"restamped"),
        b"$3\r\nran\r\n",
        "closed-stamp-kept: the SET reaped with the Closed was released unparsed"
    );
    assert!(waits_after > waits_before, "the run-out polled before PARSE waited for its take");
}

// ---- PARSE's own replies leave in the order the connection owes them ----

/// A frame whose bulk length is not a number: a protocol error.
const MALFORMED: &[u8] = b"*1\r\n$x\r\n";
/// The protocol error's reply, Redis's text, after which the slot closes.
const PROTOCOL_ERROR: &str = "-ERR Protocol error: invalid bulk length\r\n";

/// A reading of the client's slot on `cell`, while it holds its descriptor.
fn client_slot<R>(node: &Node, cell: usize, read: impl Fn(&Conn) -> R) -> R {
    fd_slot(node, cell, CLIENT, read)
}

/// A reading of `fd`'s slot on `cell`, while it holds its descriptor.
fn fd_slot<R>(node: &Node, cell: usize, fd: RawFd, read: impl Fn(&Conn) -> R) -> R {
    let mut seen = None;
    node.cells[cell].plane.shared.conns.borrow_mut().for_each_mut(|conn| {
        let held = match conn.slot() {
            ConnSlot::Active { link, .. } | ConnSlot::Flushing { link, .. } => Some(link.fd),
            ConnSlot::Closing { .. } | ConnSlot::Draining { .. } => None,
        };
        if held == Some(fd) {
            seen = Some(read(conn));
        }
    });
    seen.expect("the slot holds its descriptor")
}

/// Whether the plane's mark moved the slot to a flush.
fn marked(conn: &Conn) -> bool {
    matches!(conn.slot(), ConnSlot::Flushing { .. })
}

/// That PARSE met the protocol error while the client's pump owed a reply:
/// the slot is marked to close after its flush and its pump is still active.
fn assert_error_met_owed(node: &Node, cell: usize) {
    assert!(client_slot(node, cell, marked), "engagement: the error parsed");
    assert!(
        client_slot(node, cell, |conn| conn.head() != HeadWait::None),
        "engagement: the pump owed a reply when PARSE met the error"
    );
}

/// The client's bytes on `cell` as text, for an order the message prints.
fn written_text(node: &Node, cell: usize) -> String {
    String::from_utf8_lossy(&node.written(cell, CLIENT)).into_owned()
}

/// A `SET` of a key cell 1 owns, then a malformed frame, in one buffer;
/// cell 1 is frozen while PARSE runs, so the `SET`'s reply is owed when PARSE
/// meets the error. The client reads the `+OK`, then the error, then the
/// close. A PARSE that wrote the error into the output at once would send
/// it first.
#[test]
fn protocol_error_answers_after_deferred() {
    let mut node = Node::new(2);
    node.accept(0, CLIENT);
    let key = node.key_on(1, "owed");
    let mut bytes = frame(&[b"SET", &key, b"v"]);
    bytes.extend_from_slice(MALFORMED);
    node.freeze(1, true);
    node.send(0, CLIENT, &bytes);
    node.rounds(2);
    assert_error_met_owed(&node, 0);
    node.freeze(1, false);
    node.rounds(8);
    assert!(node.closed(0).contains(&CLIENT), "the protocol error closes the connection");
    let owed = format!("+OK\r\n{PROTOCOL_ERROR}");
    assert_eq!(written_text(&node, 0), owed, "reply-order: the error left before the owed +OK");
}

/// A `SET` of a key cell 1 owns while cell 1 holds its reply, then, in a
/// later buffer, a malformed frame: the held `+OK` once cell 1 answers, then
/// the error, then the close. An error written into the output at once
/// would leave while the `+OK` is held.
#[test]
fn protocol_error_in_a_later_buffer_answers_after_a_held_reply() {
    let mut node = Node::new(2);
    node.accept(0, CLIENT);
    let key = node.key_on(1, "held");
    node.freeze(1, true);
    node.send(0, CLIENT, &frame(&[b"SET", &key, b"v"]));
    node.rounds(2);
    assert!(node.written(0, CLIENT).is_empty(), "engagement: cell 1 holds the SET's reply");
    node.send(0, CLIENT, MALFORMED);
    node.rounds(2);
    assert_error_met_owed(&node, 0);
    node.freeze(1, false);
    node.rounds(8);
    assert!(node.closed(0).contains(&CLIENT), "the protocol error closes the connection");
    let owed = format!("+OK\r\n{PROTOCOL_ERROR}");
    assert_eq!(written_text(&node, 0), owed, "reply-order: the error left before the held +OK");
}

/// Control: a malformed frame with nothing owed is answered at once, then
/// the connection closes.
#[test]
fn protocol_error_with_nothing_owed_answers_at_once() {
    let mut node = Node::new(2);
    node.accept(0, CLIENT);
    node.send(0, CLIENT, MALFORMED);
    node.rounds(1);
    assert!(client_slot(&node, 0, marked), "engagement: the error parsed");
    assert!(
        client_slot(&node, 0, |conn| conn.head() == HeadWait::None),
        "engagement: nothing was owed"
    );
    node.rounds(4);
    assert!(node.closed(0).contains(&CLIENT), "the protocol error closes the connection");
    assert_eq!(written_text(&node, 0), PROTOCOL_ERROR, "the error alone, then the close");
}

/// The error owed behind a `SET` cell 1 holds, both in one buffer, then the
/// client's socket is reset before either reply is sent: nothing is sent,
/// and the `SET` still runs. An error written into the output at once
/// would be sent before the reset.
#[test]
fn a_reset_before_the_owed_replies_leave_sends_nothing() {
    let mut node = Node::new(2);
    node.accept(0, CLIENT);
    node.accept(0, READER);
    let key = node.key_on(1, "reset");
    let mut bytes = frame(&[b"SET", &key, b"v"]);
    bytes.extend_from_slice(MALFORMED);
    node.freeze(1, true);
    node.send(0, CLIENT, &bytes);
    node.rounds(2);
    assert_error_met_owed(&node, 0);
    node.reset(0, CLIENT);
    node.rounds(2);
    assert!(node.closed(0).contains(&CLIENT), "engagement: the reset's Closed was reaped");
    node.freeze(1, false);
    node.rounds(8);
    assert_eq!(read_back(&mut node, 0, &key), b"$1\r\nv\r\n", "the SET before the error ran");
    assert_eq!(written_text(&node, 0), "", "a client reset before its replies leave reads none");
}

/// A plane loading its dataset and a namespace-bound connection: `ECHO a`,
/// which runs while loading and rides the pump, then `GET k`, which is
/// refused while loading, in one buffer. The `ECHO`'s reply is owed when
/// PARSE refuses the `GET`, so the client reads `a`, then the refusal. A
/// refusal written into the output at once would leave first. The pump
/// runs the `ECHO` inside PARSE's pass, so the slot's pump is idle again by
/// the pass's end; engagement reads the route's input
/// instead: the slot bound to a namespace, which defers every command, and
/// the plane still loading after the pass.
#[test]
fn loading_answers_after_deferred() {
    let namespace = inf_store::NsSpec {
        id: NsId(inf_store::FIRST_NAMED_NS_ID),
        name: b"loading".to_vec(),
        mode: NsMode::Memory,
        fsync: None,
        policy: None,
        maxmemory: None,
        tier: None,
        path_entries_max: None,
    };
    let mut node = Node::with_namespaces(1, &[namespace]);
    node.accept(0, CLIENT);
    node.send(0, CLIENT, &frame(&[b"INF.NS", b"USE", b"loading"]));
    node.rounds(4);
    assert_eq!(written_text(&node, 0), "+OK\r\n", "engagement: the client's USE was answered");
    assert!(
        client_slot(&node, 0, |conn| conn.cx.ns.named().is_some()),
        "engagement: the slot is namespace-bound, so every command it sends defers"
    );
    node.cells[0].plane.shared.loading.set(true);
    let mut bytes = frame(&[b"ECHO", b"a"]);
    bytes.extend(frame(&[b"GET", b"k"]));
    node.send(0, CLIENT, &bytes);
    node.rounds(4);
    assert!(node.cells[0].plane.shared.loading.get(), "engagement: the plane is still loading");
    let owed = "+OK\r\n$1\r\na\r\n-LOADING Redis is loading the dataset in memory\r\n";
    assert_eq!(written_text(&node, 0), owed, "reply-order: the refusal left before the owed reply");
}

// ---- a half-closed or marked slot's count and receive (ADR-0196 A1.2, A1.3) ----

/// A client of the subscriber's cell that publishes to it.
const PUBLISHER: RawFd = 63;
/// A second subscriber, the marked control.
const MARKED: RawFd = 64;

/// `PUBLISH channel payload` from the publisher, run until its reply
/// arrives: the receiver count's frame.
fn publish(node: &mut Node, channel: &[u8], payload: &[u8]) -> Vec<u8> {
    let before = node.written(0, PUBLISHER).len();
    node.send(0, PUBLISHER, &frame(&[b"PUBLISH", channel, payload]));
    node.rounds(4);
    node.written(0, PUBLISHER)[before..].to_vec()
}

/// The slot's state and, flushing, its stream.
fn stream_of(conn: &Conn) -> &'static str {
    match conn.slot() {
        ConnSlot::Active { .. } => "active",
        ConnSlot::Flushing { stream: PeerStream::Open, .. } => "open",
        ConnSlot::Flushing { stream: PeerStream::Ended { by: ClosedBy::Peer { .. } }, .. } => {
            "peer"
        }
        ConnSlot::Flushing { stream: PeerStream::Ended { by: ClosedBy::Plane }, .. } => "ended",
        ConnSlot::Closing { .. } | ConnSlot::Draining { .. } => "closed",
    }
}

/// The bytes staged in the slot's `out`.
fn out_len(conn: &Conn) -> usize {
    match conn.slot() {
        ConnSlot::Active { link, .. } | ConnSlot::Flushing { link, .. } => link.out_len(),
        ConnSlot::Closing { .. } | ConnSlot::Draining { .. } => 0,
    }
}

/// A subscriber counts as a receiver until the server reads its end of
/// stream (ADR-0196 A1.2). (a) A subscriber's end of stream is reaped while
/// a send of it is in flight, and PARSE's next take lets its run-out end the
/// parser (`Flushing` `Ended`): a `PUBLISH` then counts it 0, and nothing is
/// written to it. (b) A subscriber marked by `QUIT` with its `+OK` unsent is
/// counted 1, the control, then 0 once its end of stream is read. Each
/// closes once its sends complete.
#[test]
fn half_closed_subscriber_not_counted() {
    let mut node = Node::new(1);
    for fd in [CLIENT, MARKED] {
        node.accept(0, fd);
        node.send(0, fd, &frame(&[b"SUBSCRIBE", b"ch"]));
    }
    node.accept(0, PUBLISHER);
    node.rounds(4);
    for fd in [CLIENT, MARKED] {
        node.hold_sends(0, fd, true);
    }
    assert_eq!(publish(&mut node, b"ch", b"m1"), b":2\r\n", "engagement: both subscribers count");
    // (a) the end of stream, then the run-out.
    node.eof(0, CLIENT);
    node.rounds(2);
    let stream = client_slot(&node, 0, stream_of);
    assert_eq!(stream, "ended", "VACUOUS run-out-unreached: the slot is {stream}, not ended");
    let staged = client_slot(&node, 0, out_len);
    // (b) the control: marked, its stream still open.
    node.send(0, MARKED, &frame(&[b"QUIT"]));
    node.rounds(2);
    assert_eq!(fd_slot(&node, 0, MARKED, stream_of), "open", "engagement: the QUIT marked it");
    let marked_staged = fd_slot(&node, 0, MARKED, out_len);
    assert_eq!(
        publish(&mut node, b"ch", b"m2"),
        b":1\r\n",
        "count-after-eof: the half-closed subscriber counted, or the marked one did not"
    );
    assert_eq!(client_slot(&node, 0, out_len), staged, "a message written after the end of stream");
    assert_eq!(fd_slot(&node, 0, MARKED, out_len), marked_staged, "a message written after QUIT");
    node.eof(0, MARKED);
    node.rounds(2);
    assert_eq!(fd_slot(&node, 0, MARKED, stream_of), "ended", "the marked stream ended");
    assert_eq!(
        publish(&mut node, b"ch", b"m3"),
        b":0\r\n",
        "count-after-eof: the marked subscriber counted after its end of stream"
    );
    for fd in [CLIENT, MARKED] {
        node.hold_sends(0, fd, false);
    }
    node.rounds(6);
    for fd in [CLIENT, MARKED] {
        assert!(node.closed(0).contains(&fd), "a flushed subscriber closes");
        let text = String::from_utf8_lossy(&node.written(0, fd)).into_owned();
        assert!(text.contains("m1") && !text.contains("m2") && !text.contains("m3"), "{text:?}");
    }
}

/// The mark of an active slot whose reader is stopped, its receive disarmed at the queue's high
/// water, pushes one `RecvArm` (ADR-0196 A1.3), so the marked slot reads its end of stream; the
/// end of stream then ends its stream. The mark is a `QUIT` the pump dequeues behind a remote
/// head, so nothing behind it runs, the bytes the reader kept included.
#[test]
fn mark_rearms_a_disarmed_receive() {
    let mut node = Node::new(2);
    let head = node.key_on(1, "mark");
    node.accept(0, CLIENT);
    let arms = node.recv_arms(0, CLIENT);
    node.hold_sends(0, CLIENT, true);
    let mut pipeline = [frame(&[b"GET", &head]), frame(&[b"QUIT"])].concat();
    let ping = frame(&[b"PING"]);
    (0..2 * crate::limits::CONN_QUEUE_ENTRIES_HIGH_WATER)
        .for_each(|_| pipeline.extend_from_slice(&ping));
    node.send(0, CLIENT, &pipeline);
    node.rounds(6);
    let counters = &node.cells[0].plane.shared.node;
    assert_eq!(counters.conn_recv_disarms.get(), 1, "engagement: the pipeline disarms");
    assert!(counters.conn_stash_bytes_max.get() > 0, "engagement: the stopped reader kept bytes");
    assert_eq!(client_slot(&node, 0, stream_of), "open", "engagement: the QUIT marked the slot");
    assert_eq!(
        node.recv_arms(0, CLIENT),
        arms + 1,
        "no-rearm-at-mark: the mark left a disarmed receive unarmed"
    );
    node.eof(0, CLIENT);
    node.rounds(2);
    assert_eq!(client_slot(&node, 0, stream_of), "ended", "the end of stream ends the stream");
    node.hold_sends(0, CLIENT, false);
    node.rounds(4);
    assert_eq!(written_text(&node, 0), "$-1\r\n+OK\r\n", "the QUIT's +OK, then the close");
    assert!(node.closed(0).contains(&CLIENT), "the marked slot closes once its +OK is sent");
}

/// A RESP3 client subscribed to a channel cell 1 owns sends `PUBLISH` to it
/// and a malformed frame in one buffer. The publisher's own message rides
/// its publish's reply (ADR-0101 D4), though the slot is flushing when it
/// arrives, then the protocol error leaves after both, then the close.
#[test]
fn own_frame_rides_reply_after_protocol_error() {
    let mut node = Node::new(2);
    node.accept(0, CLIENT);
    let channel = node.key_on(1, "own");
    node.send(0, CLIENT, &frame(&[b"HELLO", b"3"]));
    node.send(0, CLIENT, &frame(&[b"SUBSCRIBE", &channel]));
    node.rounds(8);
    let confirmed = written_text(&node, 0);
    assert!(confirmed.ends_with(":1\r\n"), "engagement: the subscription confirmed: {confirmed:?}");
    let mut bytes = frame(&[b"PUBLISH", &channel, b"m"]);
    bytes.extend_from_slice(MALFORMED);
    node.send(0, CLIENT, &bytes);
    node.rounds(12);
    assert!(node.closed(0).contains(&CLIENT), "the protocol error closes the connection");
    let name = String::from_utf8_lossy(&channel).into_owned();
    let length = name.len();
    let message = format!(">3\r\n$7\r\nmessage\r\n${length}\r\n{name}\r\n$1\r\nm\r\n");
    let tail = written_text(&node, 0)[confirmed.len()..].to_string();
    assert!(tail.contains(&message), "own-frame-dropped: the own message is missing: {tail:?}");
    let owed = format!(":1\r\n{message}{PROTOCOL_ERROR}");
    assert_eq!(tail, owed, "reply-order: the count, the own message, then the error");
}

/// An inline `QUIT` marks the slot at once, so a `SET` in the next buffer,
/// reaped while the `+OK` is still unsent, is released unparsed (Redis
/// discards what follows `QUIT`). A mark kept as a flag beside a live parser
/// would run it.
#[test]
fn a_set_after_quit_does_not_run() {
    let mut node = Node::new(1);
    node.accept(0, CLIENT);
    node.accept(0, READER);
    node.hold_sends(0, CLIENT, true);
    node.send(0, CLIENT, &frame(&[b"QUIT"]));
    node.rounds(2);
    node.send(0, CLIENT, &frame(&[b"SET", b"after", b"quit"]));
    node.rounds(2);
    assert!(node.written(0, CLIENT).is_empty(), "engagement: the +OK is still unsent");
    assert_eq!(
        read_back(&mut node, 0, b"after"),
        b"$-1\r\n",
        "post-quit-ran: a SET after QUIT ran"
    );
    node.hold_sends(0, CLIENT, false);
    node.rounds(4);
    assert!(node.closed(0).contains(&CLIENT), "the QUIT closes the connection");
    assert_eq!(written_text(&node, 0), "+OK\r\n", "the QUIT's +OK alone, then the close");
}

/// A connection whose pump is parked is closed by a reset: `Closed` wakes
/// the pump, so its draining slot retires and frees its `conn` task, and
/// the cell holds neither once quiet (O1). A pump left parked at `Closed`
/// keeps its task and its slot for good, and after `C` such closes every
/// accept is refused.
#[test]
fn a_closed_connection_frees_its_conn_task() {
    let mut node = Node::new(1);
    node.accept(0, CLIENT);
    let owners = |node: &Node| node.cells[0].plane.conn_owners(node.cells[0].reactor.executor());
    assert_eq!(owners(&node).held, 1, "engagement: the connection's pump is alive");
    assert!(
        client_slot(&node, 0, |conn| conn.head() == HeadWait::None),
        "engagement: its pump is parked"
    );
    node.reset(0, CLIENT);
    node.rounds(4);
    assert!(node.closed(0).contains(&CLIENT), "engagement: the Closed was reaped");
    let after = owners(&node);
    assert_eq!(
        (after.held, after.slots),
        (0, 0),
        "conn-task-kept: a closed connection's task or slot outlived its close"
    );
}

// ---- `timeout` judges a slot only when the server owes it nothing (ADR-0193) ----

/// What the sweep does with a slot's answer under `timeout_ms`.
#[derive(Debug, PartialEq, Eq)]
enum Judged {
    /// Closing or Draining: not judged.
    Unjudged,
    /// Subscribed: exempt.
    Exempt,
    /// Owed work: kept, `counted` as a deferral when past `timeout` by its clock.
    Kept { counted: bool },
    /// Owed nothing: `closed` once idle for `timeout`.
    Idle { closed: bool },
}

/// One row of `idleness`'s table: how a fresh admitted connection (its clock
/// the admission's, 0 ms) is arranged, the instant and `timeout` it is judged
/// at, and the answer the sweep reads.
struct IdleRow {
    name: &'static str,
    arrange: fn(&Rig),
    now_ms: u64,
    timeout_ms: u64,
    expected: Judged,
}

/// The sweep's reading of the admitted connection at `now_ms`.
fn judged(rig: &Rig, now_ms: u64, timeout_ms: u64) -> Judged {
    let clock = SweepClock::new(Nanos::from_millis(now_ms), &rig.plane.shared);
    let mut read = None;
    rig.plane.shared.conns.borrow_mut().for_each_mut(|conn| {
        read = Some(match conn.idleness(&clock) {
            Idleness::Closing => Judged::Unjudged,
            Idleness::Subscribed => Judged::Exempt,
            Idleness::Serving { since_ms } => {
                Judged::Kept { counted: clock.past(since_ms, timeout_ms) }
            }
            Idleness::Idle(since) => Judged::Idle { closed: since.expired(&clock, timeout_ms) },
        });
    });
    read.expect("the admitted connection")
}

/// `arrange` on the admitted connection's slot entry.
fn on_conn(rig: &Rig, arrange: impl FnOnce(&mut Conn)) {
    on_conn_at(rig, |conn, _| arrange(conn));
}

/// The same, with the place of a step of its slot.
fn on_conn_at(rig: &Rig, arrange: impl FnOnce(&mut Conn, StepAt<'_>)) {
    let mut arrange = Some(arrange);
    let shared = &rig.plane.shared;
    shared.conns.borrow_mut().for_each_keyed_mut(|key, conn| {
        if let Some(arrange) = arrange.take() {
            arrange(conn, shared.step_at(key));
        }
    });
}

fn link(conn: &mut Conn) -> &mut Link {
    conn.link_mut().expect("a slot that can send")
}

/// `replies` replies staged in `out`, and a send of the first issued at
/// `at_ms`: the rest wait behind a send in flight.
fn replies_one_sent(rig: &Rig, replies: usize, at_ms: u64) {
    on_conn(rig, |conn| {
        let link = link(conn);
        for _ in 0..replies {
            link.test_reply(Protocol::Resp2).simple("OK");
        }
        link.sent(b"+OK\r\n".len());
        link.send_issued(Nanos::from_millis(at_ms), StallMs::new(at_ms));
    });
}

/// The first send completes at `at_ms`.
fn send_completed(rig: &Rig, at_ms: u64) {
    on_conn(rig, |conn| link(conn).send_completed(Nanos::from_millis(at_ms)));
}

/// A client takes what it is offered while no send waits on it, or one offered under three Keep
/// periods ago (ADR-0249 D9): each send is stamped as it is offered, and one taken leaves no age.
#[test]
fn a_client_is_live_for_three_periods_after_each_offer() {
    let rig = Rig::admitted();
    let live = |rig: &Rig, ms: u64| {
        let mut live = false;
        on_conn(rig, |conn| live = link(conn).client_takes(StallMs::new(ms)));
        live
    };
    assert!(live(&rig, 90_000), "nothing is offered it");
    for offered in [20_000, 50_000] {
        replies_one_sent(&rig, 1, offered);
        assert!(live(&rig, offered + 5_999), "offered-live");
        assert!(!live(&rig, offered + 6_000), "offered-silent");
        send_completed(&rig, offered + 7_000);
        assert!(live(&rig, offered + 7_000), "it took the send");
    }
}

/// A connection whose output ends in a frame cut short sends no more replies, so a stream that
/// waits there is not kept (ADR-0249 D9), where one of a connection that sends is.
#[test]
fn a_cut_connections_waiting_stream_is_not_kept() {
    let producer = CellId(1);
    for (cut, keeps) in [(false, 1), (true, 0)] {
        let rig = Rig::admitted();
        let mut wanted = 0;
        on_conn(&rig, |conn| {
            let taken = conn.streams.take().expect("an entry is free");
            let id = StreamId { request_token: FabricToken(1), owner_generation: NonZeroU64::MIN };
            let (_entry, first) = conn.streams.open(taken, id, producer, true);
            let _ = first.told();
            let (index, step) = conn.streams.next_step(producer, true).expect("its first step");
            conn.streams.staged(index, step);
            let chunk = StreamResult::Chunk(Chunk::new(false, b"x").expect("one byte"));
            let at = At { sends: true, stall: StallMs::new(0) };
            let landed = conn.streams.deliver(index, (id, 0), chunk, at);
            assert_eq!(landed.map(Owes::told), Some(None), "a chunk in hand asks for nothing");
            if cut {
                conn.cut_output();
            }
            conn.want_keeps(StallMs::new(2_000), |owes| {
                wanted += u32::from(owes.told().is_some());
            });
        });
        assert_eq!(wanted, keeps, "cut-is-kept: cut {cut}");
    }
}

/// A head at `Destination`: bytes in `out` behind a send issued at `at_ms`,
/// its pump asleep until they leave.
fn head_unread(rig: &Rig, at_ms: u64) {
    replies_one_sent(rig, 2, at_ms);
    on_conn(rig, |conn| conn.set_head_for_test(HeadWait::Destination(Awaits::Chunk)));
}

/// The peer's end of stream at the cell's current take count, its pump then
/// parked, so the stream's term alone is read.
fn half_closed(rig: &Rig) {
    let takes = rig.plane.shared.inbox_takes.get();
    on_conn_at(rig, |conn, at| {
        let _ = conn.end_of_stream(at, takes);
        conn.set_head_for_test(HeadWait::None);
    });
}

/// `timeout` as a 1 s knob, in milliseconds.
const SECOND_MS: u64 = 1_000;

/// The rows of `idleness`'s table (ADR-0193 D1–D3): each term of the server's
/// work keeps the slot; bytes behind a send in flight do not; the clock
/// restarts at a send issued and at a send completed; a stall keeps every
/// slot and its end restarts the idle time; the close falls at exactly
/// `timeout` and not a millisecond before.
fn idle_rows() -> Vec<IdleRow> {
    fn row(
        name: &'static str,
        arrange: fn(&Rig),
        now_ms: u64,
        timeout_ms: u64,
        expected: Judged,
    ) -> IdleRow {
        IdleRow { name, arrange, now_ms, timeout_ms, expected }
    }
    let none: fn(&Rig) = |_| {};
    vec![
        row("nothing owed, 999 ms idle", none, 999, SECOND_MS, Judged::Idle { closed: false }),
        row("nothing owed, 1 000 ms idle", none, 1_000, SECOND_MS, Judged::Idle { closed: true }),
        row(
            "the largest timeout",
            none,
            1_000_000,
            2_147_483_647_000,
            Judged::Idle { closed: false },
        ),
        row(
            "the pump holds a command",
            |rig| on_conn(rig, |conn| conn.set_head_for_test(HeadWait::Server)),
            1_000,
            SECOND_MS,
            Judged::Kept { counted: true },
        ),
        row(
            "a command queued",
            |rig| {
                on_conn(rig, |conn| {
                    conn.queue.push(Queued::Command(OwnedCmd::from_staged(Vec::new())));
                });
            },
            1_000,
            SECOND_MS,
            Judged::Kept { counted: true },
        ),
        row(
            "a reply in out, no send in flight",
            |rig| {
                on_conn(rig, |conn| {
                    link(conn).test_reply(Protocol::Resp2).simple("OK");
                });
            },
            1_000,
            SECOND_MS,
            Judged::Kept { counted: true },
        ),
        row(
            "a reply behind a send issued at 2 000 ms, 999 ms on",
            |rig| replies_one_sent(rig, 2, 2_000),
            2_999,
            SECOND_MS,
            Judged::Idle { closed: false },
        ),
        row(
            "a reply behind a send issued at 2 000 ms, 1 000 ms on",
            |rig| replies_one_sent(rig, 2, 2_000),
            3_000,
            SECOND_MS,
            Judged::Idle { closed: true },
        ),
        row(
            "a send completed at 3 500 ms, 999 ms on",
            |rig| {
                replies_one_sent(rig, 1, 2_000);
                send_completed(rig, 3_500);
            },
            4_499,
            SECOND_MS,
            Judged::Idle { closed: false },
        ),
        row(
            "a send completed at 3 500 ms, 1 000 ms on",
            |rig| {
                replies_one_sent(rig, 1, 2_000);
                send_completed(rig, 3_500);
            },
            4_500,
            SECOND_MS,
            Judged::Idle { closed: true },
        ),
        row(
            "a reply left unoffered after a send completed at 3 500 ms",
            |rig| {
                replies_one_sent(rig, 2, 2_000);
                send_completed(rig, 3_500);
            },
            4_499,
            SECOND_MS,
            Judged::Kept { counted: false },
        ),
        row(
            "a cell stalled until 7 000 ms",
            |rig| rig.plane.shared.stall_until.set(Nanos::from_millis(7_000)),
            6_999,
            SECOND_MS,
            Judged::Kept { counted: true },
        ),
        row(
            "idle since a stall's end at 7 000 ms, 999 ms on",
            |rig| rig.plane.shared.stall_until.set(Nanos::from_millis(7_000)),
            7_999,
            SECOND_MS,
            Judged::Idle { closed: false },
        ),
        row(
            "idle since a stall's end at 7 000 ms, 1 000 ms on",
            |rig| rig.plane.shared.stall_until.set(Nanos::from_millis(7_000)),
            8_000,
            SECOND_MS,
            Judged::Idle { closed: true },
        ),
        row(
            "a subscriber",
            |rig| {
                on_conn(rig, |conn| conn.cx.subscriptions.hold_for_test(SubKind::Channel, b"news"))
            },
            9_000,
            SECOND_MS,
            Judged::Exempt,
        ),
        row(
            "a pattern subscriber",
            |rig| {
                on_conn(rig, |conn| {
                    conn.cx.subscriptions.hold_for_test(SubKind::Pattern, b"news.*")
                })
            },
            9_000,
            SECOND_MS,
            Judged::Exempt,
        ),
        row(
            "a slot the plane marked, judged as an active one",
            |rig| {
                on_conn_at(rig, |conn, at| {
                    let _ = conn.mark(at);
                });
            },
            1_000,
            SECOND_MS,
            Judged::Idle { closed: true },
        ),
        row(
            "a half-closed slot with no take since its end of stream",
            half_closed,
            1_000,
            SECOND_MS,
            Judged::Kept { counted: true },
        ),
        row(
            "a half-closed slot after a take",
            |rig| {
                half_closed(rig);
                let shared = &rig.plane.shared;
                shared.inbox_takes.set(shared.inbox_takes.get().wrapping_add(1));
            },
            1_000,
            SECOND_MS,
            Judged::Idle { closed: true },
        ),
        row(
            "a stopped reader",
            |rig| on_conn(rig, |conn| assert!(conn.stop_reader().is_some())),
            1_000,
            SECOND_MS,
            Judged::Kept { counted: true },
        ),
        row(
            "a resuming reader",
            |rig| {
                on_conn(rig, |conn| assert!(conn.stop_reader().is_some()));
                let shared = &rig.plane.shared;
                on_conn(rig, |conn| conn.resume_if_low(&shared.resume_owed, &shared.node));
                assert!(shared.resume_owed.get(), "engagement: the reader resumed");
            },
            1_000,
            SECOND_MS,
            Judged::Kept { counted: true },
        ),
        row(
            "a half-closed slot's stopped reader after a take",
            |rig| {
                on_conn(rig, |conn| assert!(conn.stop_reader().is_some()));
                half_closed(rig);
                let shared = &rig.plane.shared;
                shared.inbox_takes.set(shared.inbox_takes.get().wrapping_add(1));
            },
            1_000,
            SECOND_MS,
            Judged::Kept { counted: true },
        ),
        row(
            "the head's chunk behind a send issued at 2 000 ms, 999 ms on",
            |rig| head_unread(rig, 2_000),
            2_999,
            SECOND_MS,
            Judged::Idle { closed: false },
        ),
        row(
            "the head's chunk behind a send issued at 2 000 ms, 1 000 ms on",
            |rig| head_unread(rig, 2_000),
            3_000,
            SECOND_MS,
            Judged::Idle { closed: true },
        ),
        row(
            "a command queued behind a head its client does not read",
            |rig| {
                head_unread(rig, 2_000);
                on_conn(rig, |conn| {
                    conn.queue.push(Queued::Command(OwnedCmd::from_staged(Vec::new())));
                });
            },
            3_000,
            SECOND_MS,
            Judged::Idle { closed: true },
        ),
        row(
            "a stopped reader behind a head its client does not read",
            |rig| {
                head_unread(rig, 2_000);
                on_conn(rig, |conn| assert!(conn.stop_reader().is_some()));
            },
            3_000,
            SECOND_MS,
            Judged::Idle { closed: true },
        ),
        row(
            "the head's chunk left unoffered after a send completed at 2 500 ms",
            |rig| {
                head_unread(rig, 2_000);
                send_completed(rig, 2_500);
            },
            3_500,
            SECOND_MS,
            Judged::Kept { counted: true },
        ),
        row(
            "a head its client does not read, on a cell stalled until 7 000 ms",
            |rig| {
                head_unread(rig, 2_000);
                rig.plane.shared.stall_until.set(Nanos::from_millis(7_000));
            },
            6_999,
            SECOND_MS,
            Judged::Kept { counted: true },
        ),
        row(
            "a head the server serves, a send of an earlier reply in flight",
            |rig| {
                replies_one_sent(rig, 2, 2_000);
                on_conn(rig, |conn| conn.set_head_for_test(HeadWait::Server));
            },
            3_000,
            SECOND_MS,
            Judged::Kept { counted: true },
        ),
        row(
            "a marked slot whose head its client does not read",
            |rig| {
                head_unread(rig, 2_000);
                on_conn_at(rig, |conn, at| {
                    let _ = conn.mark(at);
                });
            },
            3_000,
            SECOND_MS,
            Judged::Idle { closed: true },
        ),
        row(
            "a half-closed slot's unread head with no take since its end of stream",
            |rig| {
                half_closed(rig);
                head_unread(rig, 2_000);
            },
            3_000,
            SECOND_MS,
            Judged::Kept { counted: true },
        ),
        row(
            "a half-closed slot's unread head after a take",
            |rig| {
                half_closed(rig);
                head_unread(rig, 2_000);
                let shared = &rig.plane.shared;
                shared.inbox_takes.set(shared.inbox_takes.get().wrapping_add(1));
            },
            3_000,
            SECOND_MS,
            Judged::Idle { closed: true },
        ),
        row(
            "a closing slot",
            |rig| {
                on_conn_at(rig, |conn, at| {
                    let _ = conn.close_at_once(at);
                });
            },
            9_000,
            SECOND_MS,
            Judged::Unjudged,
        ),
    ]
}

/// The table of `idleness`, each row on a fresh admitted connection, every
/// row judged before the verdict so one failure hides none after it.
#[test]
fn idleness_judges_a_slot_only_when_the_server_owes_it_nothing() {
    let mut wrong = Vec::new();
    for IdleRow { name, arrange, now_ms, timeout_ms, expected } in idle_rows() {
        let rig = Rig::admitted();
        let parked = judged(&rig, 0, timeout_ms);
        assert_eq!(parked, Judged::Idle { closed: false }, "engagement: {name}: a fresh slot");
        arrange(&rig);
        let read = judged(&rig, now_ms, timeout_ms);
        if read != expected {
            wrong.push(format!("{name}: read {read:?}, want {expected:?}"));
        }
    }
    assert!(wrong.is_empty(), "idleness-table: {wrong:#?}");
}

/// Moves `node`'s clock to `at_ms` and lets a sweep read it.
fn sweep_at(node: &mut Node, at_ms: u64) {
    let at = Nanos::from_millis(at_ms);
    node.clock.advance(Nanos(at.0 - node.clock.now().0));
    node.rounds(3);
}

/// The bytes that the cell's connections hold now, each read afresh.
fn state_bytes_now(node: &Node) -> u64 {
    let mut bytes = 0;
    let mut conns = node.cells[0].plane.shared.conns.borrow_mut();
    conns.for_each_mut(|conn| bytes += conn.state_bytes() as u64);
    bytes
}

/// `conn_state_bytes` is the sum of the last lap that ended, so it moves once a period and not
/// with each turn: 0 before the first ends, then the open connections', and a closed one's bytes
/// until the next.
#[test]
fn the_state_gauge_is_the_last_laps_sum() {
    let mut node = Node::new(1);
    let gauge = |node: &Node| node.cells[0].plane.shared.node.conn_state_bytes.get();
    [CLIENT, READER].into_iter().for_each(|fd| node.accept(0, fd));
    node.rounds(4);
    assert_eq!(gauge(&node), 0, "gauge-a-turn: no lap has ended");
    sweep_at(&mut node, 100);
    let both = state_bytes_now(&node);
    assert_eq!(gauge(&node), both, "gauge-sum: the lap read every connection once");
    node.eof(0, READER);
    node.rounds(4);
    assert!(node.closed(0).contains(&READER), "engagement: a client has closed");
    let one = state_bytes_now(&node);
    assert!(0 < one && one < both, "engagement: {one} of {both} B are left");
    sweep_at(&mut node, 199);
    assert_eq!(gauge(&node), both, "gauge-a-turn: the next lap has not ended");
    sweep_at(&mut node, 200);
    assert_eq!(gauge(&node), one, "gauge-sum: a closed connection is counted no more");
}

/// The connection that configures and publishes beside [`CLIENT`].
const ADMIN: RawFd = 77;

/// The two classes of client an output limit judges.
#[derive(Clone, Copy)]
enum LimitClass {
    Normal,
    Subscriber,
}

impl LimitClass {
    const ALL: [LimitClass; 2] = [LimitClass::Normal, LimitClass::Subscriber];

    fn name(self) -> &'static str {
        match self {
            LimitClass::Normal => "normal",
            LimitClass::Subscriber => "pubsub",
        }
    }
}

/// A node of one cell under the output limit `<class> <limit>`, its `CLIENT` of that class.
fn limited(class: LimitClass, limit: &str) -> Node {
    let mut node = Node::new(1);
    [CLIENT, ADMIN].into_iter().for_each(|fd| node.accept(0, fd));
    let limit = format!("{} {limit}", class.name());
    let set = [b"CONFIG".as_slice(), b"SET", b"client-output-buffer-limit", limit.as_bytes()];
    node.send(0, ADMIN, &frame(&set));
    match class {
        LimitClass::Normal => {}
        LimitClass::Subscriber => node.send(0, CLIENT, &frame(&[b"SUBSCRIBE", b"channel"])),
    }
    sweep_at(&mut node, 5_000);
    assert_eq!(node.written(0, ADMIN), b"+OK\r\n");
    node
}

/// Holds 400 bytes and more of output for `CLIENT`, which reads nothing: its first send stays in
/// flight, and the second reply is what its connection holds.
fn overfill(node: &mut Node, class: LimitClass) {
    let payload = [b'x'; 400];
    node.hold_sends(0, CLIENT, true);
    for _ in 0..2 {
        match class {
            LimitClass::Normal => node.send(0, CLIENT, &frame(&[b"ECHO", &payload])),
            LimitClass::Subscriber => {
                node.send(0, ADMIN, &frame(&[b"PUBLISH", b"channel", &payload]));
            }
        }
        node.rounds(2);
    }
}

fn output_kills(node: &Node) -> u64 {
    node.cells[0].plane.shared.node.cob_disconnections.get()
}

/// A soft output limit of N seconds closes a client over it at the first sweep more than N whole
/// seconds of the clock later, as Redis does: after N seconds and by N + 1. Zero seconds is that
/// rule's least wait, not a limit turned off. A client that drains in time starts again, which in
/// Redis one that drained whole does not.
#[test]
fn a_soft_output_limit_closes_its_client_in_the_second_after_its_seconds() {
    for (class, seconds) in LimitClass::ALL.into_iter().flat_map(|c| [(c, 0), (c, 1), (c, 3)]) {
        let mut node = limited(class, &format!("0 256 {seconds}"));
        let limit = format!("{}, {seconds} s", class.name());
        sweep_at(&mut node, 9_600);
        overfill(&mut node, class);
        node.hold_sends(0, CLIENT, false);
        sweep_at(&mut node, 9_999);
        sweep_at(&mut node, 20_400);
        assert_eq!(output_kills(&node), 0, "{limit}: a client that drained is closed");

        overfill(&mut node, class);
        sweep_at(&mut node, 1_000 * (20 + seconds) + 999);
        assert_eq!(output_kills(&node), 0, "{limit}: closed inside its seconds");
        sweep_at(&mut node, 1_000 * (20 + seconds + 1));
        assert_eq!(output_kills(&node), 1, "{limit}: over it past its seconds, and not closed");
        node.hold_sends(0, CLIENT, false);
        node.rounds(4);
        assert!(node.closed(0).contains(&CLIENT), "{limit}: the client's descriptor is closed");
        assert!(!node.closed(0).contains(&ADMIN), "{limit}: a client under it stays");
    }
}

/// Zero bytes turn a limit off, whatever its seconds, and are not a limit every client is over.
#[test]
fn an_output_limit_of_zero_bytes_closes_nobody() {
    for (class, seconds) in LimitClass::ALL.into_iter().flat_map(|c| [(c, 0), (c, 1)]) {
        let mut node = limited(class, &format!("0 0 {seconds}"));
        overfill(&mut node, class);
        sweep_at(&mut node, 60_000);
        assert_eq!(
            output_kills(&node),
            0,
            "{}, {seconds} s: an output limit that is off",
            class.name()
        );
        node.hold_sends(0, CLIENT, false);
        node.rounds(4);
        assert!(!node.written(0, CLIENT).is_empty(), "engagement: the client held output");
    }
}

/// A limit that `CONFIG SET` moves is judged as it stands at each sweep, over the one clock: other
/// seconds are counted from when the client went over, and a limit turned off forgets that time.
#[test]
fn a_soft_output_limit_moved_while_its_clock_runs_is_judged_as_it_stands() {
    let set = |node: &mut Node, class: LimitClass, limit: &str| {
        let limit = format!("{} {limit}", class.name());
        let words = [b"CONFIG".as_slice(), b"SET", b"client-output-buffer-limit", limit.as_bytes()];
        node.send(0, ADMIN, &frame(&words));
        node.rounds(3);
    };
    for class in LimitClass::ALL {
        let name = class.name();
        let mut node = limited(class, "0 256 1");
        overfill(&mut node, class);
        set(&mut node, class, "0 256 3");
        sweep_at(&mut node, 8_999);
        assert_eq!(output_kills(&node), 0, "{name}: closed by the seconds it no longer has");
        set(&mut node, class, "0 0 3");
        sweep_at(&mut node, 9_000);
        assert_eq!(output_kills(&node), 0, "{name}: closed by a limit that is off");
        set(&mut node, class, "0 256 3");
        sweep_at(&mut node, 12_999);
        assert_eq!(output_kills(&node), 0, "{name}: the time before the limit was off is counted");
        set(&mut node, class, "0 256 2");
        assert_eq!(output_kills(&node), 1, "{name}: fewer seconds, passed, and not closed");
    }
}

/// The hard and the soft limit each close a client by themselves while both are set.
#[test]
fn each_output_limit_closes_beside_the_other() {
    for class in LimitClass::ALL {
        let name = class.name();
        let mut node = limited(class, "300 256 60");
        overfill(&mut node, class);
        assert_eq!(output_kills(&node), 1, "{name}: over the hard limit, inside the soft seconds");

        let mut node = limited(class, "65536 256 1");
        overfill(&mut node, class);
        sweep_at(&mut node, 6_999);
        assert_eq!(output_kills(&node), 0, "{name}: under the hard limit, inside the soft seconds");
        sweep_at(&mut node, 7_000);
        assert_eq!(output_kills(&node), 1, "{name}: past the soft seconds, under the hard limit");
    }
}

/// A message meets its receiver's output limit where it is charged (ADR-0249 D10), not at the
/// sweep: the command behind the publish that crosses the limit, in one feed, counts the close, and
/// the message that crossed it is the last one charged.
#[test]
fn a_message_is_judged_where_it_is_charged() {
    let mut node = limited(LimitClass::Subscriber, "300 0 0");
    node.hold_sends(0, CLIENT, true);
    let publish = frame(&[b"PUBLISH", b"channel", &[b'x'; 400]]);
    let info = frame(&[b"INFO", b"stats"]);
    node.send(0, ADMIN, &[&publish[..], &info, &publish].concat());
    node.rounds(4);
    let info = String::from_utf8(node.written(0, ADMIN)).expect("text replies");
    let closes = "client_output_buffer_limit_disconnections:1\r\n";
    assert!(info.contains(closes), "judged-late: the message that crossed it was not judged");
    let dropped = node.cells[0].plane.shared.node.flushing_deliveries_dropped.get();
    assert_eq!(dropped, 1, "pushed-past-the-limit: a message behind the one that crossed it");
}

/// A publisher that is its own subscriber runs its soft limit's seconds like any other: its own
/// message, judged where it waits for its publish's count, does not start them again.
#[test]
fn a_publishers_own_messages_do_not_restart_its_soft_limit() {
    let mut node = Node::new(1);
    [CLIENT, ADMIN].into_iter().for_each(|fd| node.accept(0, fd));
    let set = [b"CONFIG".as_slice(), b"SET", b"client-output-buffer-limit", b"pubsub 0 256 2"];
    node.send(0, ADMIN, &frame(&set));
    let begin = [frame(&[b"HELLO", b"3"]), frame(&[b"SUBSCRIBE", b"channel"])].concat();
    node.send(0, CLIENT, &begin);
    sweep_at(&mut node, 5_000);
    node.hold_sends(0, CLIENT, true);
    let publish = frame(&[b"PUBLISH", b"channel", &[b'x'; 400]]);
    for at_ms in [5_100, 5_200, 6_000, 7_000, 7_999] {
        node.send(0, CLIENT, &publish);
        sweep_at(&mut node, at_ms);
        assert_eq!(output_kills(&node), 0, "at {at_ms} ms: closed inside its seconds");
    }
    node.send(0, CLIENT, &publish);
    sweep_at(&mut node, 8_000);
    assert_eq!(output_kills(&node), 1, "soft-clock-restarted: past its seconds, and not closed");
}

/// `CLIENT KILL` closes its client, one that asks nothing more, and no other. The sweep reads the
/// registry only while a mark is counted, so each kill is one of its own: the first of a node that
/// never killed, and one behind a sweep that left the count at zero.
#[test]
fn a_killed_client_is_closed_and_no_other() {
    const OTHER: RawFd = 78;
    let mut node = Node::new(1);
    [CLIENT, OTHER, ADMIN].into_iter().for_each(|fd| node.accept(0, fd));
    node.rounds(4);
    let id_of = |node: &Node, fd| fd_slot(node, 0, fd, |conn| conn.cx.id).to_string();
    let ids = [CLIENT, OTHER].map(|fd| id_of(&node, fd));
    for (killed, (fd, id)) in [CLIENT, OTHER].into_iter().zip(&ids).enumerate() {
        node.send(0, ADMIN, &frame(&[b"CLIENT", b"KILL", b"ID", id.as_bytes()]));
        node.rounds(4);
        assert_eq!(node.written(0, ADMIN), b":1\r\n".repeat(killed + 1), "engagement: marked");
        assert!(node.closed(0).contains(&fd), "kill-undone: a killed client lives on");
        let left = [CLIENT, OTHER, ADMIN].len() - killed - 1;
        assert_eq!(node.closed(0).len(), killed + 1, "a client nobody killed was closed");
        assert_eq!(node.cells[0].plane.shared.node.clients.borrow().len(), left);
    }
}

/// A push to a connection whose kill is marked is dropped (ADR-0249 D10), and its client counts
/// until it is closed: one feed kills a subscriber and publishes to it, and its account takes
/// nothing of the message.
#[test]
fn a_publish_behind_a_client_kill_is_not_written() {
    let mut node = limited(LimitClass::Subscriber, "0 0 0");
    let id = client_slot(&node, 0, |conn| conn.cx.id).to_string();
    let before = node.written(0, CLIENT).len();
    let kill = frame(&[b"CLIENT", b"KILL", b"ID", id.as_bytes()]);
    node.send(0, ADMIN, &[kill, frame(&[b"PUBLISH", b"channel", b"late"])].concat());
    node.rounds(4);
    assert!(node.written(0, ADMIN).ends_with(b":1\r\n:1\r\n"), "engagement: killed, and counted");
    assert!(node.closed(0).contains(&CLIENT), "engagement: the sweep closed it");
    assert_eq!(node.written(0, CLIENT).len(), before, "a killed client is written nothing");
    let dropped = node.cells[0].plane.shared.node.flushing_deliveries_dropped.get();
    assert_eq!(dropped, 1, "pushed-after-kill: the message was held for a client that closes");
}

/// A kill's mark is its client's own (ADR-0249 D10): in the publish behind two kills, the marked
/// client that reads still counts, the marked one whose end of stream was read counts no more than
/// it did, and the third is written its message.
#[test]
fn a_kills_mark_is_its_clients_own() {
    const OTHER: RawFd = 78;
    const ENDED: RawFd = 79;
    let mut node = limited(LimitClass::Subscriber, "0 0 0");
    [OTHER, ENDED].into_iter().for_each(|fd| node.accept(0, fd));
    node.send(0, ENDED, &frame(&[b"CLIENT", b"ID"]));
    node.rounds(4);
    let ended = String::from_utf8(node.written(0, ENDED)).expect("an integer reply");
    let ended = ended.trim_matches([':', '\r', '\n']);
    for fd in [OTHER, ENDED] {
        node.send(0, fd, &frame(&[b"SUBSCRIBE", b"channel"]));
    }
    node.rounds(4);
    node.hold_sends(0, ENDED, true);
    node.send(0, ADMIN, &frame(&[b"PUBLISH", b"channel", b"early"]));
    node.rounds(4);
    node.eof(0, ENDED);
    node.rounds(1);
    let before = node.written(0, OTHER).len();
    let id = client_slot(&node, 0, |conn| conn.cx.id).to_string();
    let kill = |id: &str| frame(&[b"CLIENT", b"KILL", b"ID", id.as_bytes()]);
    let publish = frame(&[b"PUBLISH", b"channel", b"late"]);
    node.send(0, ADMIN, &[kill(&id), kill(ended), publish].concat());
    node.rounds(4);
    let answers = String::from_utf8(node.written(0, ADMIN)).expect("replies");
    assert!(answers.ends_with(":3\r\n:1\r\n:1\r\n:2\r\n"), "mark-moves-a-count: {answers}");
    let message = b"*3\r\n$7\r\nmessage\r\n$7\r\nchannel\r\n$4\r\nlate\r\n";
    assert_eq!(&node.written(0, OTHER)[before..], message, "the mark is another client's");
}

/// The same behind an output limit's kill: a subscriber that reads nothing passes its limit at one
/// of a feed's messages, and holds none of those after it, so what a subscriber is owed ends at its
/// limit and the message that passed it.
#[test]
fn a_publish_behind_an_output_limits_kill_is_not_held() {
    const MESSAGES: u64 = 40;
    let mut node = limited(LimitClass::Subscriber, "8192 0 0");
    node.hold_sends(0, CLIENT, true);
    let publish = frame(&[b"PUBLISH", b"channel", &[b'm'; 1_000]]);
    node.send(0, ADMIN, &publish.repeat(MESSAGES as usize));
    node.rounds(4);
    let node_info = Rc::clone(&node.cells[0].plane.shared.node);
    assert_eq!(node_info.cob_disconnections.get(), 1, "engagement: one kill, at the limit");
    assert!(node.closed(0).contains(&CLIENT), "engagement: the sweep closed it");
    let counted = node.written(0, ADMIN).split(|&b| b == b'\n').filter(|r| r == b":1\r").count();
    assert_eq!(counted as u64, MESSAGES, "a marked client counts until it is closed");
    let dropped = node_info.flushing_deliveries_dropped.get();
    let message = frame(&[b"message", b"channel", &[b'm'; 1_000]]).len() as u64;
    let held = 8_192 / message + 1;
    assert_eq!(dropped, MESSAGES - held, "pushed-after-kill: held past the message at the limit");
}
