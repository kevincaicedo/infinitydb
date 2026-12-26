//! A connection's stream budget at the wire (ADR-0249 D5, D8): a pipeline of remote `JSON.GET`s
//! opens one stream for each of its receivers, a stream behind the head pulls its first chunk
//! early, and a close with streams open in every entry state leaves no producer slot in use and
//! no connection slot occupied. The judge of what is open is the owner's own table.

use core::pin::pin;
use core::task::{Context, Poll, Waker};

use super::stream_consumer::HeldEntry;
use super::wire_rig::{Rig, frame};
use super::*;

/// The client that pipelines, on cell 0.
const CLIENT: RawFd = 100;

/// A client of cell 1, the documents' owner, which writes them and reads one there.
const LOCAL: RawFd = 101;

/// A client of cell 0, which publishes.
const PUBLISHER: RawFd = 102;

/// The account's receivers on a node of up to 32 cells, and the entries the tests below set.
const N: usize = 32;

/// Rounds a reply may take before the test calls it stalled: 4 KiB leave a round.
const ROUNDS_MAX: usize = 8_192;

/// A document of about 90 KiB, two chunks, and its reply.
fn document() -> (Vec<u8>, Vec<u8>) {
    let items: Vec<String> =
        (0..2_000).map(|i| format!("{{\"id\":{i},\"n\":\"{i:030}\"}}")).collect();
    let doc = format!("[{}]", items.join(",")).into_bytes();
    let reply = [format!("${}\r\n", doc.len()).as_bytes(), &doc, b"\r\n"].concat();
    assert!(reply.len() > inf_fabric::limits::REPLY_CHUNK_BYTES_MAX, "a stream's reply");
    (doc, reply)
}

/// The document under a key of cell 1, its owner, and its reply.
pub(super) fn stored(rig: &mut Rig) -> (Vec<u8>, Vec<u8>) {
    stored_on(rig, 1)
}

/// The document under a key of `owner`, and its reply.
fn stored_on(rig: &mut Rig, owner: u16) -> (Vec<u8>, Vec<u8>) {
    let (cell, key) = (usize::from(owner), rig.key_on(owner, "doc"));
    let (doc, reply) = document();
    rig.accept(cell, LOCAL);
    for piece in frame(&[b"JSON.SET", &key, b"$", &doc]).chunks(4_096) {
        rig.send(cell, LOCAL, piece);
        rig.rounds(1);
    }
    rig.rounds(2);
    assert_eq!(rig.written(cell, LOCAL), b"+OK\r\n");
    (key, reply)
}

/// The owner's streams in use, and those it opened.
fn streams(rig: &Rig) -> (usize, u64) {
    let (in_use, opened, diagnosed) = rig.cells[1].plane.reply_streams_for_sim();
    assert_eq!(diagnosed, 0, "no step of the consumer's is out of order");
    (in_use as usize, opened)
}

/// Runs the node until `fd` of cell 0 has read `want`, and nothing more.
pub(super) fn read_whole(rig: &mut Rig, fd: RawFd, want: &[u8]) {
    let mut rounds = 0;
    while rig.written(0, fd).len() < want.len() {
        assert!(rounds < ROUNDS_MAX, "stream-stalled: a reading client is unanswered");
        rig.rounds(1);
        rounds += 1;
    }
    rig.rounds(4);
    assert!(rig.written(0, fd) == want, "stream-order: every reply once, in order");
}

/// A node of two cells as it ships: its connections have a stream entry for each receiver of their
/// accounts.
fn rig_of_n() -> Rig {
    let shipped = [2, 32, 33, 64].map(crate::limits::conn_streams);
    assert_eq!(shipped, [N as u32, N as u32, 33, 64], "max(32, cells) entries a connection");
    Rig::new(2)
}

/// A connection of one entry has one stream open: the second streamed reply of its pipeline, and
/// what is behind it, wait for the first, and once the client reads each comes whole, in order. A
/// subscriber's too: no command of its waits for room, and each waits for the entry.
#[test]
fn a_connection_of_one_entry_streams_one_reply_at_a_time() {
    for subscribed in [false, true] {
        let mut rig = Rig::new(2);
        rig.cells[0].plane.set_conn_streams_for_sim(1);
        let (key, reply) = stored(&mut rig);
        rig.accept(0, CLIENT);
        if subscribed {
            let begin = [frame(&[b"HELLO", b"3"]), frame(&[b"SUBSCRIBE", b"news"])].concat();
            rig.send(0, CLIENT, &begin);
            rig.rounds(8);
        }
        let before = rig.written(0, CLIENT);
        rig.hold_sends(0, CLIENT, true);
        let get = frame(&[b"JSON.GET", &key]);
        rig.send(0, CLIENT, &[get.repeat(2), frame(&[b"PING"]), get].concat());
        rig.rounds(256);
        let leg = format!("subscribed: {subscribed}");
        assert_eq!(streams(&rig), (1, 1), "stream-order: a second beside the first, {leg}");
        rig.hold_sends(0, CLIENT, false);
        let want = [&before[..], &reply, &reply, b"+PONG\r\n", &reply].concat();
        read_whole(&mut rig, CLIENT, &want);
        assert_eq!(streams(&rig), (0, 3), "each reply was a stream, to its last chunk, {leg}");
        let most = rig.cells[0].plane.shared.node.conn_streams_max.get();
        assert_eq!(most, 1, "one at a time, {leg}");
    }
}

/// The budget at N: of 33 remote `JSON.GET`s written before a byte is read, 32 are open at their
/// owner, each on a receiver of its connection's account, and the last waits unexecuted; once the
/// client reads, every reply comes, in order.
#[test]
fn a_pipeline_opens_a_stream_for_each_of_its_receivers() {
    let mut rig = rig_of_n();
    let (key, reply) = stored(&mut rig);
    rig.accept(0, CLIENT);
    rig.hold_sends(0, CLIENT, true);
    let mut pipeline = frame(&[b"JSON.GET", &key]).repeat(N + 1);
    pipeline.extend(frame(&[b"PING"]));
    rig.send(0, CLIENT, &pipeline);
    let mut most = 0;
    for _ in 0..256 {
        rig.rounds(1);
        most = most.max(streams(&rig).0);
        let walked = rig.cells[0].plane.conn_reply_bytes_for_sim();
        let charged = rig.cells[0].plane.shared.node.conn_reply_bytes_max.get();
        assert!(walked <= charged, "reply-uncharged: {walked} B held, {charged} B charged");
        assert!(charged <= (N * inf_fabric::limits::REPLY_CHUNK_BYTES_MAX) as u64, "reply-bound");
    }
    let requests = rig.cells[0].plane.shared.fabric.borrow().request_bytes().0;
    assert_eq!(requests, 0, "opening-credit: an open stream holds its request's pair bytes");
    let noted = rig.cells[0].plane.shared.node.conn_streams_max.get();
    assert_eq!(noted, most as u64, "budget-gauge: the entries out at the most");
    assert_eq!(most, N, "budget-engaged: the streams open at the most, {} asked", N + 1);
    rig.hold_sends(0, CLIENT, false);
    let mut want = reply.repeat(N + 1);
    want.extend_from_slice(b"+PONG\r\n");
    read_whole(&mut rig, CLIENT, &want);
    assert_eq!(streams(&rig), (0, N as u64 + 1), "every stream ended at its last chunk");
}

/// On a node of more cells than a pump's window the budget has an entry a cell, and a pipeline
/// opens no more streams than the window has replies: the count `docs/compat-matrix.md` states.
#[test]
fn a_wide_nodes_pipeline_opens_a_stream_for_each_reply_of_its_window() {
    const CELLS: u16 = 40;
    let mut rig = Rig::new(CELLS);
    let (key, reply) = stored(&mut rig);
    rig.accept(0, CLIENT);
    rig.hold_sends(0, CLIENT, true);
    rig.send(0, CLIENT, &frame(&[b"JSON.GET", &key]).repeat(N + 2));
    rig.rounds(256);
    assert_eq!(streams(&rig), (N, N as u64), "window-streams: open of {} asked", N + 2);
    rig.hold_sends(0, CLIENT, false);
    read_whole(&mut rig, CLIENT, &reply.repeat(N + 2));
    assert_eq!(streams(&rig), (0, N as u64 + 2), "each reply was a stream, to its last chunk");
}

/// A subscriber whose unread messages alone fill its account waits for no receiver and still takes
/// its entries: its streams run on grants of none, N open at the most, and every reply comes after
/// the messages before it, in order, once it reads.
#[test]
fn a_subscribers_streams_take_their_entries() {
    let mut rig = rig_of_n();
    let (key, reply) = stored(&mut rig);
    rig.accept(0, CLIENT);
    rig.send(0, CLIENT, &[frame(&[b"HELLO", b"3"]), frame(&[b"SUBSCRIBE", b"news"])].concat());
    rig.rounds(8);
    let start = rig.written(0, CLIENT);
    rig.hold_sends(0, CLIENT, true);
    rig.accept(0, PUBLISHER);
    let full = ((N + 4) * inf_fabric::limits::REPLY_CHUNK_BYTES_MAX) as u64;
    let mut messages = 0;
    while rig.cells[0].plane.conn_reply_bytes_for_sim() < full {
        rig.send(0, PUBLISHER, &frame(&[b"PUBLISH", b"news", &[b'm'; 4_000]]));
        rig.rounds(1);
        messages += 1;
    }
    let mut pipeline = frame(&[b"JSON.GET", &key]).repeat(N + 1);
    pipeline.extend(frame(&[b"PING"]));
    rig.send(0, CLIENT, &pipeline);
    rig.rounds(256);
    assert_eq!(streams(&rig).0, N, "budget-engaged: the streams open, {} asked", N + 1);
    rig.hold_sends(0, CLIENT, false);
    let head = b">3\r\n$7\r\nmessage\r\n$4\r\nnews\r\n$4000\r\n";
    let message = [&head[..], &[b'm'; 4_000], b"\r\n"].concat();
    let want = [start, message.repeat(messages), reply.repeat(N + 1), b"+PONG\r\n".to_vec()];
    read_whole(&mut rig, CLIENT, &want.concat());
    let node = &rig.cells[0].plane.shared.node;
    assert_eq!(node.conn_streams_max.get(), N as u64, "budget-gauge: the entries out at the most");
    assert_eq!(streams(&rig), (0, N as u64 + 1), "every stream ended at its last chunk");
}

/// A stream behind the head is opened where its `StreamReady` is read: its first chunk is pulled
/// while the head's owner has not answered.
#[test]
fn a_stream_behind_an_unanswered_head_pulls_its_first_chunk() {
    let mut rig = Rig::new(3);
    let (key, reply) = stored(&mut rig);
    let far = rig.key_on(2, "far");
    rig.accept(0, CLIENT);
    rig.freeze(2, true);
    let pipeline = [frame(&[b"GET", &far]), frame(&[b"JSON.GET", &key])].concat();
    rig.send(0, CLIENT, &pipeline);
    rig.rounds(64);
    assert_eq!(streams(&rig).0, 1, "engagement: a stream open behind the head");
    assert_eq!(rig.written(0, CLIENT), b"", "engagement: the head is unanswered");
    let served = rig.cells[1].plane.shared.observer.get().chunks.len();
    assert!(served > 0, "first-chunk: a stream behind the head pulled nothing");
    rig.freeze(2, false);
    read_whole(&mut rig, CLIENT, &[b"$-1\r\n", &reply[..]].concat());
}

/// Where the entries of a connection's streams stand when it closes.
#[derive(Clone, Copy, Debug)]
enum At {
    /// The owner is frozen before it answers: every entry Reserved.
    Reserved,
    /// Open, one step out and its owner frozen: one entry Pulling, the others Idle, their steps
    /// owed behind the pair's one progress credit.
    Pulling,
    /// Nothing read: the head's chunk in `out`, the others with a chunk landed or a step owed.
    Sending,
}

/// How a connection closes.
#[derive(Clone, Copy, Debug)]
enum By {
    Reset,
    Kill,
    Timeout,
}

/// Who sets `timeout` and kills, on cell 0.
const OPERATOR: RawFd = 102;

/// `argv` by the operator.
fn operate(rig: &mut Rig, argv: &[&[u8]]) {
    rig.send(0, OPERATOR, &frame(argv));
    rig.rounds(8);
}

/// A connection closed with its streams in every entry state: its queue runs to its end, each
/// stream is cancelled at its producer, no result is a stray, and its slot retires with its
/// budget whole.
#[test]
fn a_close_at_each_entry_state_leaves_no_stream_open() {
    for at in [At::Reserved, At::Pulling, At::Sending] {
        for by in [By::Reset, By::Kill, By::Timeout] {
            // A head whose owner has not answered is the server's wait: `timeout` exempts it.
            if !matches!((at, by), (At::Reserved, By::Timeout)) {
                close_at(at, by);
            }
        }
    }
}

fn close_at(at: At, by: By) {
    let mut rig = rig_of_n();
    let (key, _) = stored(&mut rig);
    rig.accept(0, OPERATOR);
    if matches!(by, By::Timeout) {
        operate(&mut rig, &[b"CONFIG", b"SET", b"timeout", b"2"]);
    }
    rig.accept(0, CLIENT);
    let asked = N + 1;
    rig.hold_sends(0, CLIENT, true);
    if matches!(at, At::Reserved) {
        rig.freeze(1, true);
    }
    rig.send(0, CLIENT, &frame(&[b"JSON.GET", &key]).repeat(asked));
    if matches!(at, At::Pulling) {
        while streams(&rig).0 < N {
            rig.rounds(1);
        }
        rig.freeze(1, true);
    }
    rig.rounds(64);
    if !matches!(at, At::Reserved) {
        assert_eq!(streams(&rig).0, N, "budget-engaged: {at:?} {by:?}");
    }
    close_by(&mut rig, by);
    rig.rounds(16);
    rig.freeze(1, false);
    rig.hold_sends(0, CLIENT, false);
    // A closed queue runs one command a turn, each stream's Cancel a round trip on the pair's one
    // progress credit.
    let mut rounds = 0;
    while streams(&rig) != (0, asked as u64) && rounds < ROUNDS_MAX {
        rig.rounds(1);
        rounds += 1;
    }
    rig.rounds(16);
    let (in_use, opened) = streams(&rig);
    assert_eq!((in_use, opened), (0, asked as u64), "stream-leaked: {at:?} {by:?}");
    assert_eq!(rig.cells[0].plane.reply_stray_results(), 0, "stray: {at:?} {by:?}");
    let mut left = 0;
    rig.cells[0].plane.shared.conns.borrow_mut().for_each_mut(|conn| {
        left += conn.streams.out();
    });
    assert_eq!(left, 0, "budget-kept: a slot stayed with an entry out, {at:?} {by:?}");
    let draining = rig.cells[0].plane.shared.conns.borrow().draining();
    assert_eq!(draining, 0, "slot-kept: the closed connection's slot, {at:?} {by:?}");
}

fn close_by(rig: &mut Rig, by: By) {
    match by {
        By::Reset => rig.reset(0, CLIENT),
        By::Kill => operate(rig, &[b"CLIENT", b"KILL", b"TYPE", b"normal", b"SKIPME", b"yes"]),
        By::Timeout => {
            // The sweep reads the clock's steps, each under its stall rule.
            for _ in 0..64 {
                rig.clock.advance(inf_foundation::time::Nanos::from_millis(100));
                rig.rounds(1);
            }
        }
    }
}

/// 32 clients that do not read fill a producer cell's 1,024 stream slots: the next client's
/// `JSON.GET` answers the typed refusal, the cell counts it, and that client's connection goes on
/// (ADR-0249 D4, D11).
#[test]
fn a_full_table_refuses_the_next_reader_and_keeps_its_connection() {
    const LATE: RawFd = 300;
    let mut rig = rig_of_n();
    let (key, _) = stored(&mut rig);
    let slots = crate::limits::REPLY_STREAMS_PER_CELL_MAX as usize;
    for client in 0..slots / N {
        let fd = 200 + client as RawFd;
        rig.accept(0, fd);
        rig.hold_sends(0, fd, true);
        rig.send(0, fd, &frame(&[b"JSON.GET", &key]).repeat(N));
        rig.rounds(8);
    }
    rig.rounds(64);
    assert_eq!(streams(&rig).0, slots, "refusal-engaged: 32 clients hold every slot");
    rig.accept(0, LATE);
    let refusal = inf_wire::Refusal::CapacityBusy(inf_wire::Domain::Reply).render();
    let pipeline = [frame(&[b"JSON.GET", &key]), frame(&[b"PING"])].concat();
    rig.send(0, LATE, &pipeline);
    rig.rounds(16);
    let want = format!("-{refusal}\r\n+PONG\r\n");
    assert_eq!(String::from_utf8_lossy(&rig.written(0, LATE)), want, "refusal: typed, and open");
    let counts = *rig.cells[1].plane.shared.store.borrow().reply_counts();
    assert_eq!(counts.opens_refused.count(), 1, "refusal: counted at the owner");
    let noted = rig.cells[0].plane.shared.node.conn_streams_max.get();
    assert_eq!(noted, N as u64, "a refused open gave its entry back");
}

/// A stream whose receiver's memory is refused is cancelled at its producer, and its command
/// answers one whole `-TRYAGAIN` with no byte served (ADR-0249 D4): the commands beside it, and
/// their streams, do not notice.
#[test]
fn a_receiver_refused_at_the_open_answers_one_whole_tryagain() {
    use inf_foundation::fault::{self, FaultSpec};
    // A receiver is reserved at an open, and again as a chunk's bytes leave: one entry reserves for
    // its first stream's second chunk before its second stream opens.
    for (entries, second_open) in [(1, 3), (N as u32, 2)] {
        let mut rig = Rig::new(2);
        rig.cells[0].plane.set_conn_streams_for_sim(entries);
        let (key, reply) = stored(&mut rig);
        rig.accept(0, CLIENT);
        fault::arm(crate::fault::REPLY_RECEIVER_REFUSED, FaultSpec::Nth(second_open));
        let pipeline = [frame(&[b"JSON.GET", &key]).repeat(3), frame(&[b"PING"])].concat();
        rig.send(0, CLIENT, &pipeline);
        let refusal = inf_wire::Refusal::CapacityBusy(inf_wire::Domain::Reply).render();
        let line = format!("-{refusal}\r\n");
        let want = [&reply[..], line.as_bytes(), &reply, b"+PONG\r\n"].concat();
        read_whole(&mut rig, CLIENT, &want);
        let fired = fault::fired(crate::fault::REPLY_RECEIVER_REFUSED);
        fault::disarm_all();
        assert_eq!(fired, 1, "engagement: one receiver refused, {entries} entries");
        assert_eq!(streams(&rig), (0, 3), "stream-leaked: the refused stream's slot");
    }
}

/// A stream whose next receiver is refused, its first chunk already in `out` (ADR-0249 D4), is
/// cancelled at its producer and ends its connection after that chunk: the client reads a prefix
/// of the reply, then the close, and no byte of the `PING` behind it.
#[test]
fn a_receiver_refused_behind_a_chunk_ends_its_connection_after_it() {
    use inf_foundation::fault::{self, FaultSpec};
    for entries in [1, N as u32] {
        let mut rig = Rig::new(2);
        rig.cells[0].plane.set_conn_streams_for_sim(entries);
        let (key, reply) = stored(&mut rig);
        rig.accept(0, CLIENT);
        fault::arm(crate::fault::REPLY_RECEIVER_REFUSED, FaultSpec::Nth(2));
        rig.send(0, CLIENT, &[frame(&[b"JSON.GET", &key]), frame(&[b"PING"])].concat());
        let mut rounds = 0;
        while !rig.closed(0).contains(&CLIENT) && rounds < ROUNDS_MAX {
            rig.rounds(1);
            rounds += 1;
        }
        let fired = fault::fired(crate::fault::REPLY_RECEIVER_REFUSED);
        fault::disarm_all();
        assert_eq!(fired, 1, "engagement: one receiver refused, {entries} entries");
        assert!(rounds < ROUNDS_MAX, "refused-stream-served: its connection stays open");
        let wire = rig.written(0, CLIENT);
        assert!(wire.len() > 60_000, "engagement: the first chunk was read: {}", wire.len());
        assert!(wire.len() < reply.len(), "the reply is cut");
        assert!(reply.starts_with(&wire), "bytes-behind-cut: {entries} entries");
        assert_eq!(streams(&rig), (0, 1), "stream-leaked: the refused stream's slot");
    }
}

/// The key of cell 0's one connection.
fn one_connection(rig: &Rig) -> ConnKey {
    let mut keys = Vec::new();
    let conns = &rig.cells[0].plane.shared.conns;
    conns.borrow_mut().for_each_keyed_mut(|key, _| keys.push(key));
    let [conn] = keys[..] else { panic!("one connection on cell 0") };
    conn
}

/// A `JSON.GET` of `key` sent to cell 1 with a stream entry of `conn`, its waiter dropped.
fn send_orphan(rig: &Rig, conn: ConnKey, key: &[u8]) {
    let shared = &rig.cells[0].plane.shared;
    let units = shared.gate.borrow().units(4).expect("a task's units");
    let entry = Some(HeldEntry::take(shared, conn));
    let argv: [&[u8]; 2] = [b"JSON.GET", key];
    let (client, resp2) = (ApplyOrigin::Client, Protocol::Resp2);
    let sent = try_send_apply(shared, &units, CellId(1).into(), client, resp2, 0, &argv, entry);
    let SendNow::Sent(waiter) = sent else { panic!("staged on a free pair") };
    drop(waiter);
}

/// A close owes the Cancel of each of its streams at once, its reply's turn come or not (ADR-0249
/// D3, D4): the head's step is out toward a cell that stopped, two streams of another cell wait
/// behind it, and the close frees both of those slots while the head still waits.
#[test]
fn a_close_cancels_every_stream_before_its_turn() {
    let mut rig = Rig::new(3);
    let ((near, _), (far, _)) = (stored_on(&mut rig, 1), stored_on(&mut rig, 2));
    rig.accept(0, CLIENT);
    rig.hold_sends(0, CLIENT, true);
    let gets = [&far, &near, &near].map(|key| frame(&[b"JSON.GET", key]));
    rig.send(0, CLIENT, &gets.concat());
    rig.rounds(64);
    assert_eq!(streams(&rig), (2, 2), "engagement: two streams wait behind the head");
    rig.freeze(2, true);
    rig.hold_sends(0, CLIENT, false);
    rig.rounds(64);
    let out = rig.cells[0].plane.shared.fabric.borrow().steps_out(CellId(2));
    assert_eq!(out, 1, "engagement: the head's step is out toward the stopped cell");
    rig.reset(0, CLIENT);
    rig.rounds(64);
    assert_eq!(streams(&rig), (0, 2), "cancel-waits-its-turn: behind a head that never answers");
    rig.freeze(2, false);
    rig.rounds(64);
    assert_eq!(rig.cells[2].plane.reply_streams_for_sim(), (0, 1, 0), "stream-leaked: the head's");
}

/// A Cancel needs no data credit (ADR-0249 D3, F12's schedule): the owner stops, clients of the
/// same origin spend every data credit toward it, the leg of a third cell's publish the fan's
/// reserved one, and the stream's client disconnects. Its Cancel is in the owner's ring before the
/// stop ends, and frees the slot as the owner runs again.
#[test]
fn a_cancel_leaves_with_every_data_credit_out() {
    const FLOOD: std::ops::Range<RawFd> = 300..308;
    // A channel each, so that cell 0 owns one of them: its owner pump alone spends that credit.
    const PUBLISHERS: std::ops::Range<RawFd> = 340..348;
    let mut rig = Rig::with_progress_credits(3, 1);
    let (key, _) = stored(&mut rig);
    rig.accept(1, LOCAL + 1);
    let channel = |fd: RawFd| format!("news-{fd}").into_bytes();
    for fd in PUBLISHERS {
        rig.send(1, LOCAL + 1, &frame(&[b"SUBSCRIBE", &channel(fd)]));
    }
    rig.accept(0, CLIENT);
    for (cell, clients) in [(0, FLOOD), (2, PUBLISHERS)] {
        for fd in clients {
            rig.accept(cell, fd);
        }
    }
    rig.hold_sends(0, CLIENT, true);
    rig.send(0, CLIENT, &frame(&[b"JSON.GET", &key]));
    rig.rounds(64);
    assert_eq!(streams(&rig), (1, 1), "engagement: a stream rests, its client reading nothing");
    rig.freeze(1, true);
    let absent = rig.key_on(1, "absent");
    let credits = |rig: &Rig| rig.cells[0].plane.shared.fabric.borrow().credits_for_test(CellId(1));
    for fd in FLOOD {
        rig.send(0, fd, &frame(&[b"GET", &absent]).repeat(8));
    }
    rig.rounds(8);
    for fd in PUBLISHERS {
        rig.send(2, fd, &frame(&[b"PUBLISH", &channel(fd), b"m"]));
    }
    rig.rounds(8);
    assert_eq!(credits(&rig), 0, "engagement: every data credit is out, the reserved one too");
    rig.reset(0, CLIENT);
    rig.rounds(1);
    rig.hold_sends(0, CLIENT, false);
    rig.rounds(63);
    assert_eq!(credits(&rig), 0, "engagement: none came back in the 64 steps");
    let steps = rig.cells[0].plane.shared.fabric.borrow().steps_out(CellId(1));
    assert_eq!(steps, 1, "cancel-waits-on-data: it is not in the ring at the stop's end");
    rig.freeze(1, false);
    rig.rounds(64);
    assert_eq!(streams(&rig), (0, 1), "stream-leaked: the disconnected client's slot");
}

/// A step asked for behind FABRIC-OUT, where MAINTAIN stands, owes the next iteration's pass, so
/// the cell does not park on it (ADR-0249 D3). The pass made, whatever it staged, the cell parks.
#[test]
fn a_cell_that_owes_the_pass_does_not_park() {
    let mut rig = Rig::new(2);
    let (key, _) = stored(&mut rig);
    rig.accept(0, CLIENT);
    rig.hold_sends(0, CLIENT, true);
    rig.send(0, CLIENT, &frame(&[b"JSON.GET", &key]));
    rig.rounds(64);
    assert_eq!(streams(&rig).0, 1, "engagement: a stream waits for its reader");
    assert!(!rig.cells[0].plane.before_park(), "a cell that owes no step parks");
    let slot = one_connection(&rig).slot;
    let owes = super::stream_budget::Owes::for_test(CellId(1));
    rig.cells[0].plane.shared.fabric.borrow_mut().want_step(slot, owes);
    assert!(rig.cells[0].plane.before_park(), "parked-over-the-pass");
    rig.rounds(1);
    assert!(!rig.cells[0].plane.before_park(), "a pass made owes no other");
}

/// An op whose waiter was dropped (ADR-0249 D5): its `StreamReady` opens the entry FABRIC-IN
/// cancels, with no relay, and the entry returns at the Cancel's result; an outcome that is no
/// stream returns it at once. A connection that closes meanwhile keeps its slot until then.
#[test]
fn an_orphans_stream_is_cancelled_and_its_slot_retires_after_it() {
    for opens in [true, false] {
        let mut rig = Rig::new(2);
        let (doc, _) = stored(&mut rig);
        let key = if opens { doc } else { rig.key_on(1, "absent") };
        rig.accept(0, CLIENT);
        let conn = one_connection(&rig);
        send_orphan(&rig, conn, &key);
        rig.reset(0, CLIENT);
        rig.freeze(1, true);
        rig.rounds(4);
        assert_eq!(entries_out(&rig), 1, "slot-early: it retired with its entry out");
        rig.freeze(1, false);
        rig.rounds(32);
        assert_eq!(streams(&rig), (0, u64::from(opens)), "stream-leaked: the orphan's slot");
        assert_eq!(rig.cells[0].plane.shared.conns.borrow().live(), 0, "slot-kept: {opens}");
    }
}

/// An orphan beside a stream its connection relays: the orphan's alone is cancelled, and the
/// client reads the other to its end (ADR-0249 D5).
#[test]
fn an_orphan_beside_a_relayed_stream_is_the_one_cancelled() {
    let mut rig = Rig::new(2);
    let (key, reply) = stored(&mut rig);
    rig.accept(0, CLIENT);
    rig.hold_sends(0, CLIENT, true);
    rig.send(0, CLIENT, &frame(&[b"JSON.GET", &key]));
    rig.rounds(64);
    assert_eq!(streams(&rig), (1, 1), "engagement: a stream is relayed");
    send_orphan(&rig, one_connection(&rig), &key);
    rig.rounds(64);
    assert_eq!(streams(&rig), (1, 2), "stream-leaked: the orphan's slot");
    rig.hold_sends(0, CLIENT, false);
    read_whole(&mut rig, CLIENT, &reply);
    assert_eq!((streams(&rig).0, entries_out(&rig)), (0, 0), "entry-kept");
}

/// A streamed op refused before its send, its argv past the codec's cap, gives its connection the
/// stream entry back (ADR-0249 D5), on the fast path and on the waiting one: a connection has one
/// entry as shipped, and one that kept it runs no later command. The parser's cap is the codec's
/// today, so the sends are called here and not from the wire.
#[test]
fn a_refused_streamed_op_gives_its_entry_back() {
    let mut rig = Rig::new(2);
    rig.accept(0, CLIENT);
    let (conn, key) = (one_connection(&rig), rig.key_on(1, "absent"));
    let shared = Rc::clone(&rig.cells[0].plane.shared);
    let units = shared.gate.borrow().units(4).expect("a task's units");
    let mut wide: Vec<&[u8]> = vec![b"JSON.GET", &key];
    wide.resize(inf_fabric::MAX_APPLY_ARGS + 1, b"$");
    let (client, resp2, to) = (ApplyOrigin::Client, Protocol::Resp2, CellId(1).into());
    let entry = Some(HeldEntry::take(&shared, conn));
    let first = try_send_apply(&shared, &units, to, client, resp2, 0, &wide, entry);
    assert!(matches!(first, SendNow::Refused(_)), "engagement: refused on the fast path");
    assert_eq!(entries_out(&rig), 0, "entry-kept: by a refused first attempt");
    let entry = HeldEntry::take(&shared, conn);
    assert_eq!(entries_out(&rig), 1, "engagement: the send holds its entry");
    let send = send_streamed(
        &shared,
        &units,
        (to, pair::Pace::First),
        resp2,
        0,
        ScatterScope::Db,
        &wide,
        entry,
    );
    let step = pin!(send).poll(&mut Context::from_waker(Waker::noop()));
    let refused = matches!(step, Poll::Ready(Err(SendRefused::Reply(_))));
    assert!(refused, "engagement: refused on the waiting path");
    assert_eq!(entries_out(&rig), 0, "entry-kept: by a refused send");
    rig.send(0, CLIENT, &frame(&[b"JSON.GET", &key]));
    read_whole(&mut rig, CLIENT, b"$-1\r\n");
}

/// A streamed op that did not leave gives its connection the stream entry back (ADR-0249 D5), at
/// each end its send has without a waiter: the first attempt paced, the waiting send refused, and
/// the waiting send dropped, which holds the entry while it waits.
#[test]
fn a_streamed_op_that_did_not_leave_gives_its_entry_back() {
    let mut rig = Rig::new(2);
    let (key, reply) = stored(&mut rig);
    rig.accept(0, CLIENT);
    let conn = one_connection(&rig);
    let shared = Rc::clone(&rig.cells[0].plane.shared);
    let units = |count| shared.gate.borrow().units(count).expect("a task's units");
    let (none, some) = (units(0), units(4));
    let argv: [&[u8]; 2] = [b"JSON.GET", &key];
    let (client, resp2, to) = (ApplyOrigin::Client, Protocol::Resp2, CellId(1));
    // A waiter ahead in the pair's FIFO paces each fresh send.
    let asks = pair::Asks { pace: pair::Pace::First, bytes: 64 };
    let ahead = shared.fabric.borrow_mut().join(to, asks).1.expect("the line's head");
    let entry = Some(HeldEntry::take(&shared, conn));
    let first = try_send_apply(&shared, &some, to.into(), client, resp2, 0, &argv, entry);
    assert!(matches!(first, SendNow::NoCredit), "engagement: the first attempt is paced");
    assert_eq!(entries_out(&rig), 0, "entry-kept: by a paced first attempt");
    for (units, waits) in [(&none, false), (&some, true)] {
        let entry = HeldEntry::take(&shared, conn);
        let scope = ScatterScope::Db;
        let to = (to.into(), pair::Pace::First);
        let send = send_streamed(&shared, units, to, resp2, 0, scope, &argv, entry);
        let mut send = Box::pin(send);
        let step = send.as_mut().poll(&mut Context::from_waker(Waker::noop()));
        assert_eq!(step.is_pending(), waits, "engagement: refused with no unit, else it waits");
        assert_eq!(entries_out(&rig), u32::from(waits), "entry-kept: by a refused send");
        drop((step, send));
        assert_eq!(entries_out(&rig), 0, "entry-kept: by a send dropped as it waits");
    }
    assert_eq!(shared.fabric.borrow_mut().leave_head(ahead), None, "nobody is behind it");
    rig.send(0, CLIENT, &frame(&[b"JSON.GET", &key]));
    read_whole(&mut rig, CLIENT, &reply);
}

/// A command held behind an orphan whose Cancel found no credit as its stream opened (ADR-0249
/// D5): the cursor stages that Cancel at its turn, so the connection's one entry returns and the
/// command runs. One client's step holds the pair's one progress credit and a second client's
/// waits for it, so none is free for the orphan's.
#[test]
fn a_command_held_behind_an_orphan_runs_once_its_cancel_had_a_turn() {
    const READERS: [RawFd; 2] = [103, 104];
    let mut rig = Rig::new(2);
    rig.cells[0].plane.set_conn_streams_for_sim(1);
    let (key, reply) = stored(&mut rig);
    rig.accept(0, CLIENT);
    let conn = one_connection(&rig);
    for fd in READERS {
        rig.accept(0, fd);
        rig.hold_sends(0, fd, true);
        rig.send(0, fd, &frame(&[b"JSON.GET", &key]));
        rig.rounds(64);
    }
    rig.freeze(1, true);
    for fd in READERS {
        rig.hold_sends(0, fd, false);
        rig.rounds(64);
    }
    let shared = Rc::clone(&rig.cells[0].plane.shared);
    let steps = || shared.fabric.borrow().steps_out(CellId(1));
    assert_eq!(steps(), 1, "engagement: the pair's one credit is out");
    send_orphan(&rig, conn, &key);
    // A command of another cell's key, which the pump dispatches: PARSE runs none of them.
    rig.send(0, CLIENT, &frame(&[b"GET", &rig.key_on(1, "absent")]));
    rig.rounds(4);
    assert_eq!(shared.node.conn_reply_holds.get(), 1, "engagement: the `GET` is held");
    rig.freeze(1, false);
    let mut owed = 0;
    for _ in 0..256 {
        rig.rounds(1);
        let orphan = shared.with_conn(conn, |conn| conn.step_waits());
        owed += usize::from(orphan == Some(true));
    }
    assert!(owed > 0, "engagement: the orphan's Cancel found no turn");
    assert_eq!(rig.written(0, CLIENT), b"$-1\r\n", "held-behind-orphan: {owed} rounds owed");
    for fd in READERS {
        read_whole(&mut rig, fd, &reply);
    }
    assert_eq!(streams(&rig), (0, 3), "stream-leaked: the orphan's slot");
    assert_eq!(entries_out(&rig), 0, "entry-kept: the orphan's entry");
}

/// A pump that holds a command for room sleeps through no wake while a stream of its connection
/// waits for its turn at the cursor (ADR-0249 D3, D8): RESPOND sends the output that stands before
/// the command, the room it leaves wakes the pump, and the command runs with the step still
/// unstaged. 62 readers share the pair's one progress credit, so the orphan's Cancel waits a lap of
/// them, twice the rounds in which the output's first block, two replies of 60 KB, leaves.
#[test]
fn a_held_command_runs_while_a_stream_of_its_connection_waits_its_turn() {
    let mut rig = Rig::new(2);
    let (key, reply) = stored(&mut rig);
    rig.accept(0, CLIENT);
    let conn = one_connection(&rig);
    let readers = 200..262;
    for fd in readers.clone() {
        rig.accept(0, fd);
        rig.hold_sends(0, fd, true);
        rig.send(0, fd, &frame(&[b"JSON.GET", &key]));
    }
    let (big, marker) = (rig.key_on(0, "big"), rig.key_on(0, "marker"));
    let value = vec![b'v'; 60_000];
    for piece in frame(&[b"SET", &big, &value]).chunks(4_096) {
        rig.send(0, CLIENT, piece);
    }
    rig.rounds(2);
    rig.hold_sends(0, CLIENT, true);
    // A receiver each, so the account is full and the write behind them is what waits.
    let gets = frame(&[b"GET", &big]).repeat(N);
    rig.send(0, CLIENT, &[gets, frame(&[b"SET", &marker, b"1"])].concat());
    rig.rounds(64);
    let shared = Rc::clone(&rig.cells[0].plane.shared);
    assert!(shared.node.conn_reply_holds.get() > 0, "engagement: a command is held for room");
    // The readers' chunks leave in one round, so each waits for its next beside the orphan's
    // Cancel.
    for fd in readers.clone() {
        rig.hold_sends(0, fd, false);
    }
    let waiting = || {
        let mut waiting = 0;
        let mut conns = shared.conns.borrow_mut();
        conns.for_each_mut(|conn| waiting += usize::from(conn.step_waits()));
        waiting
    };
    let mut rounds = 0;
    while waiting() < 58 {
        rig.rounds(1);
        rounds += 1;
        assert!(rounds < ROUNDS_MAX, "engagement: the readers wait for their turns");
    }
    send_orphan(&rig, conn, &key);
    rig.rounds(2);
    let waits = || shared.with_conn(conn, |conn| conn.step_waits()) == Some(true);
    assert!(waits(), "engagement: the orphan's Cancel waits for its turn");
    rig.hold_sends(0, CLIENT, false);
    let ran = || shared.store.borrow().db(0).is_some_and(|db| db.len() == 2);
    while waits() && !ran() {
        rig.rounds(1);
    }
    assert!(ran(), "held-sleeps-at-cursor: the held command waited for the Cancel's turn");
    for fd in readers {
        read_whole(&mut rig, fd, &reply);
    }
    assert_eq!(streams(&rig), (0, 63), "stream-leaked: the orphan's slot");
    assert_eq!(entries_out(&rig), 0, "entry-kept: the orphan's entry");
}

/// A pump that holds a command for room, woken for another cause once a message made that room,
/// runs it, and its head waits on the server from the grant (ADR-0249 D10): here on a `GET` whose
/// owner stopped, which `timeout` lays to no client. The other cause is an orphan's result; a
/// message makes room where it turns the output's last block mixed, and wakes nobody.
#[test]
fn a_held_command_granted_at_anothers_wake_leaves_the_head_the_servers() {
    let mut rig = Rig::new(2);
    let (big, far) = (rig.key_on(0, "big"), rig.key_on(1, "far"));
    rig.accept(0, CLIENT);
    let conn = one_connection(&rig);
    let subscribe = [frame(&[b"HELLO", b"3"]), frame(&[b"SUBSCRIBE", b"news"])].concat();
    rig.send(0, CLIENT, &subscribe);
    rig.rounds(8);
    rig.accept(0, PUBLISHER);
    let send_whole = |rig: &mut Rig, request: &[u8]| {
        for piece in request.chunks(4_096) {
            rig.send(0, PUBLISHER, piece);
            rig.rounds(1);
        }
        rig.rounds(4);
    };
    send_whole(&mut rig, &frame(&[b"SET", &big, &[b'v'; 20_000]]));
    rig.hold_sends(0, CLIENT, true);
    // The output's first block holds a message, so its replies' share is under a third of it.
    send_whole(&mut rig, &frame(&[b"PUBLISH", b"news", &[b'm'; 50_000]]));
    let shared = Rc::clone(&rig.cells[0].plane.shared);
    let mut gets = 0;
    while shared.node.conn_reply_holds.get() == 0 {
        assert!(gets < 4 * N, "engagement: a command is held");
        rig.send(0, CLIENT, &frame(&[b"GET", &big]));
        rig.rounds(4);
        gets += 1;
    }
    rig.send(0, CLIENT, &frame(&[b"GET", &far]));
    let state = || shared.with_conn(conn, |conn| (conn.made_room(), conn.head())).expect("open");
    let held = HeadWait::Destination(super::conn::Awaits::Room(Wants::ONE));
    assert_eq!(state(), (false, held), "engagement: held, with no room");
    send_whole(&mut rig, &frame(&[b"PUBLISH", b"news", b"m"]));
    assert_eq!(state(), (true, held), "engagement: a message made room and woke nobody");
    let trips = shared.gate.borrow().round_trips().count();
    send_orphan(&rig, conn, &far);
    rig.rounds(1);
    // The owner answered the orphan, and answers nothing behind it.
    rig.freeze(1, true);
    rig.rounds(4);
    let queued = shared.with_conn(conn, |conn| conn.queue.len());
    assert_eq!(queued, Some(0), "engagement: the held command ran, and the `GET` behind it is out");
    assert_eq!(shared.gate.borrow().round_trips().count(), trips, "engagement: unanswered");
    assert_eq!(state().1, HeadWait::Server, "head-stale: a grant left the head the client's");
}

/// The entries out over cell 0's connections.
fn entries_out(rig: &Rig) -> u32 {
    let mut out = 0;
    let conns = &rig.cells[0].plane.shared.conns;
    conns.borrow_mut().for_each_mut(|conn| out += conn.streams.out());
    out
}

/// A `Next` read marks its stream `Asked` in the step that reads it (ADR-0249 D9), so no open of
/// the same drain takes a stream whose reader has just asked: one mark a chunk.
#[test]
fn each_next_read_marks_its_stream_asked() {
    let mut rig = Rig::new(2);
    let (key, reply) = stored(&mut rig);
    rig.cells[1].plane.shared.store.borrow_mut().arm_retained(1 << 10);
    rig.accept(0, CLIENT);
    rig.send(0, CLIENT, &frame(&[b"JSON.GET", &key]));
    read_whole(&mut rig, CLIENT, &reply);
    let chunks = reply.len().div_ceil(inf_fabric::limits::REPLY_CHUNK_BYTES_MAX) as u64;
    assert!(chunks > 1, "engagement: a reply of more than one chunk");
    assert_eq!(rig.cells[1].plane.shared.observer.get().asked, chunks, "stream-unasked");
}

/// A stream that lost its source once a chunk of it entered `out` ends its connection after that
/// chunk (ADR-0249 D4), whatever was dispatched, held or streamed behind it: the client reads a
/// prefix of the reply, then the close. A byte of a later reply there is read as the document's,
/// whose bulk header counts it in: here the `GET`'s value fills the frame to its length.
#[test]
fn nothing_follows_a_stream_cut_after_its_first_chunk() {
    let get = |_: &[u8], filler: &[u8]| frame(&[b"GET", filler]);
    for (entries, messages) in [(1, 0), (1, 3), (N as u32, 0), (N as u32, 3)] {
        cut_with_behind(entries, messages, get);
    }
    for messages in [0, 3] {
        cut_with_behind(N as u32, messages, |key, _| frame(&[b"JSON.GET", key]));
        let subscribes = [frame(&[b"SUBSCRIBE", b"c"]), frame(&[b"PING"])].concat();
        cut_with_behind(N as u32, messages, |_, _| subscribes);
    }
}

/// A client that does not read yet, a stream with its first chunk in `out`, `behind` the stream's
/// key and a 60 KB value of cell 0 sent in the same write, `messages` for a channel it subscribed
/// to waiting behind the frame, and the owner's database flushed; then the client reads.
fn cut_with_behind(entries: u32, messages: usize, behind: impl FnOnce(&[u8], &[u8]) -> Vec<u8>) {
    let mut rig = Rig::new(2);
    rig.cells[0].plane.set_conn_streams_for_sim(entries);
    let (key, reply) = stored(&mut rig);
    let filler = rig.key_on(0, "filler");
    rig.accept(0, PUBLISHER);
    for piece in frame(&[b"SET", &filler, &[b'x'; 60_000]]).chunks(4_096) {
        rig.send(0, PUBLISHER, piece);
        rig.rounds(1);
    }
    rig.accept(0, CLIENT);
    if messages > 0 {
        rig.send(0, CLIENT, &[frame(&[b"HELLO", b"3"]), frame(&[b"SUBSCRIBE", b"news"])].concat());
        rig.rounds(8);
    }
    let start = rig.written(0, CLIENT).len();
    rig.hold_sends(0, CLIENT, true);
    rig.send(0, CLIENT, &[frame(&[b"JSON.GET", &key]), behind(&key, &filler)].concat());
    rig.rounds(64);
    for _ in 0..messages {
        rig.send(0, PUBLISHER, &frame(&[b"PUBLISH", b"news", &[b'm'; 3_000]]));
        rig.rounds(8);
    }
    let told = rig.written(0, PUBLISHER);
    assert!(told.ends_with(&b":1\r\n".repeat(messages)), "engagement: each message was counted");
    let served = rig.cells[1].plane.shared.observer.get().chunks.len();
    assert!(served > 0, "engagement: a chunk of the head's stream was served");
    rig.cells[1].plane.shared.store.borrow_mut().flush_all(inf_foundation::time::Nanos(1));
    rig.hold_sends(0, CLIENT, false);
    let mut rounds = 0;
    while !rig.closed(0).contains(&CLIENT) {
        assert!(rounds < ROUNDS_MAX, "stream-stalled: a cut stream's connection stays open");
        rig.rounds(1);
        rounds += 1;
    }
    let wire = rig.written(0, CLIENT).split_off(start);
    assert!(wire.len() > 60_000, "engagement: the first chunk was read: {}", wire.len());
    let own = wire.iter().zip(&reply).take_while(|(wire, reply)| wire == reply).count();
    let (more, whole) = (wire.len() - own, wire.len() >= reply.len());
    assert!(more == 0, "cut-stream-followed: {more} B behind {own}, the frame filled: {whole}");
    rig.rounds(8);
    assert_eq!(streams(&rig).0, 0, "every stream of the closed connection ended");
}

/// The streams behind one that was cut are pulled for nobody (ADR-0249 D4, D5): one open with its
/// first chunk landed, and one its owner opens after the cut, each end at a Cancel, and their owner
/// serves no chunk past the cut.
#[test]
fn a_cut_connections_later_streams_are_cancelled() {
    for opened_after in [false, true] {
        let mut rig = Rig::new(3);
        rig.cells[0].plane.set_conn_streams_for_sim(N as u32);
        let (key, _) = stored(&mut rig);
        let (later, _) = stored_on(&mut rig, 2);
        rig.accept(0, CLIENT);
        rig.hold_sends(0, CLIENT, true);
        rig.freeze(2, opened_after);
        rig.send(0, CLIENT, &[frame(&[b"JSON.GET", &key]), frame(&[b"JSON.GET", &later])].concat());
        rig.rounds(64);
        let served = |rig: &Rig, cell: usize| {
            let observer = rig.cells[cell].plane.shared.observer.get();
            (observer.chunks.len(), observer.ended, observer.aborted)
        };
        assert!(served(&rig, 1).0 > 0, "engagement: a chunk of the head's stream was served");
        let before = served(&rig, 2);
        assert_eq!(before.0 > 0, !opened_after, "engagement: the later stream's first chunk");
        rig.cells[1].plane.shared.store.borrow_mut().flush_all(inf_foundation::time::Nanos(1));
        rig.hold_sends(0, CLIENT, false);
        rig.rounds(64);
        let mut sends = false;
        let conns = &rig.cells[0].plane.shared.conns;
        conns.borrow_mut().for_each_mut(|conn| sends |= conn.sends());
        assert!(!sends, "engagement: the head's stream was cut");
        rig.freeze(2, false);
        rig.rounds(64);
        assert!(rig.closed(0).contains(&CLIENT), "stream-stalled: the cut connection stays open");
        let want = (before.0, 0, 1);
        assert_eq!(served(&rig, 2), want, "pulled-for-nobody: opened after: {opened_after}");
    }
}

/// A remote document whose reply is a chunk less a byte, a chunk, a byte more, and each length
/// about a stream's second step reads as it does at its owner: one that passes a chunk opens a
/// stream, and one that fits it travels whole.
#[test]
fn a_reply_about_a_chunks_length_reads_the_same_on_either_cell() {
    const CHUNK: usize = inf_fabric::limits::REPLY_CHUNK_BYTES_MAX;
    let mut rig = Rig::new(2);
    let key = rig.key_on(1, "edge");
    rig.accept(1, LOCAL);
    rig.accept(0, CLIENT);
    let (mut local, mut remote) = (rig.written(1, LOCAL).len(), 0);
    let mut opened = 0;
    let about = |at: usize| at - 2..=at + 2;
    for length in [1, 2]
        .into_iter()
        .flat_map(|chunks| about(chunks * CHUNK - 34).chain(about(chunks * CHUNK)))
    {
        // A string of ASCII: `$<6 digits>\r\n"…"\r\n`, or 5 digits.
        let digits = if length - 10 < 100_000 { 5 } else { 6 };
        let text: Vec<u8> = (0..length - 5 - digits - 2).map(|at| b'a' + (at % 23) as u8).collect();
        let doc = [&b"\""[..], &text, b"\""].concat();
        let reply = [format!("${}\r\n", doc.len()).as_bytes(), &doc, b"\r\n"].concat();
        assert_eq!(reply.len(), length, "engagement: a frame of the length asked");
        for piece in frame(&[b"JSON.SET", &key, b"$", &doc]).chunks(4_096) {
            rig.send(1, LOCAL, piece);
            rig.rounds(1);
        }
        rig.rounds(2);
        local += 5;
        assert_eq!(rig.written(1, LOCAL).len(), local, "stored");
        rig.send(0, CLIENT, &frame(&[b"JSON.GET", &key]));
        let mut rounds = 0;
        while rig.written(0, CLIENT).len() < remote + length {
            assert!(rounds < ROUNDS_MAX, "stream-stalled: {length} B");
            rig.rounds(1);
            rounds += 1;
        }
        rig.rounds(2);
        assert!(rig.written(0, CLIENT)[remote..] == reply, "{length} B: another reply");
        remote += length;
        opened += u64::from(length > CHUNK);
        assert_eq!(streams(&rig), (0, opened), "{length} B: a stream past one chunk alone");
    }
}

/// S, the owner's producer slots.
const S: usize = crate::limits::REPLY_STREAMS_PER_CELL_MAX as usize;

/// Clients of cell 0 that open `count` streams at the owner, N each, and read nothing.
fn unread_streams(rig: &mut Rig, key: &[u8], count: usize) -> core::ops::Range<RawFd> {
    let before = rig.cells[1].plane.reply_streams_for_sim().1;
    let clients = 200..200 + count.div_ceil(N) as RawFd;
    for (fd, at) in clients.clone().zip(0..) {
        rig.accept(0, fd);
        rig.hold_sends(0, fd, true);
        let asked = N.min(count - at * N);
        rig.send(0, fd, &frame(&[b"JSON.GET", key]).repeat(asked));
        rig.rounds(8);
    }
    rig.rounds(64);
    let opened = rig.cells[1].plane.reply_streams_for_sim().1 - before;
    assert_eq!(opened, count as u64, "engagement: each asked for is open");
    clients
}

/// `count` seconds of the node's clock, a pass each.
fn seconds(rig: &mut Rig, count: usize) {
    for _ in 0..count {
        rig.clock.advance(inf_foundation::time::Nanos::from_secs(1));
        rig.rounds(1);
    }
}

/// A client of cell 0 whose stream has one chunk in `out`: silent from before its open, so no Keep
/// is the stream's last step.
fn silent_stream(rig: &mut Rig, key: &[u8], fd: RawFd) {
    rig.accept(0, fd);
    rig.hold_sends(0, fd, true);
    rig.send(0, fd, &frame(&[b"PING"]));
    seconds(rig, 7);
    rig.send(0, fd, &frame(&[b"JSON.GET", key]));
    rig.rounds(64);
}

/// The answer of an open refused, and of a stream lost with no byte of it sent.
fn refusal() -> Vec<u8> {
    let refused = inf_wire::Refusal::CapacityBusy(inf_wire::Domain::Reply).render();
    format!("-{refused}\r\n").into_bytes()
}

/// A stream an open's cap ended at its producer answers its reader's next step `Stale`, read as
/// lost (ADR-0249 D4): one whole refusal in its reply's place where no byte of it left, else the
/// close after its chunk. Every other reply comes whole and in order.
#[test]
fn a_reader_whose_stream_a_cap_ended_is_told_so() {
    const LATE: RawFd = 300;
    let mut rig = rig_of_n();
    let (key, reply) = stored(&mut rig);
    let readers = unread_streams(&mut rig, &key, S);
    seconds(&mut rig, 12);
    rig.accept(0, LATE);
    rig.send(0, LATE, &frame(&[b"JSON.GET", &key]));
    read_whole(&mut rig, LATE, &reply);
    // Every reader reads now: one of them alone lost a stream, and each other is answered whole.
    readers.clone().for_each(|fd| rig.hold_sends(0, fd, false));
    let mut rounds = 0;
    while streams(&rig).0 > 0 {
        assert!(rounds < ROUNDS_MAX, "stream-stalled: a reading client is unanswered");
        rig.rounds(1);
        rounds += 1;
    }
    rig.rounds(64);
    let refusal = refusal();
    let (mut lost, mut at_byte) = (0, None);
    for fd in readers {
        let wire = rig.written(0, fd);
        // Its replies in order: each whole, or the one refusal of a stream lost unserved.
        let mut rest = &wire[..];
        let mut replies = 0;
        while let Some(next) =
            rest.strip_prefix(&reply[..]).or_else(|| rest.strip_prefix(&refusal[..]))
        {
            lost += usize::from(rest.starts_with(&refusal));
            (rest, replies) = (next, replies + 1);
        }
        if replies < N {
            assert!(reply.starts_with(rest), "capped-stream-followed: bytes behind a cut frame");
            assert!(rig.closed(0).contains(&fd), "capped-stream-unanswered: {replies} of {N}");
            (lost, at_byte) = (lost + 1, Some(rest.len()));
        }
    }
    assert_eq!(lost, 1, "the open ended one stream, its reader cut at {at_byte:?}");
}

/// A stream a cap ended with one chunk of it in `out` ends its connection after that chunk, which
/// has left `out` when its reader learns the loss: the client reads a prefix of the reply, then the
/// close, and no refusal behind it (ADR-0249 D4).
#[test]
fn a_reader_a_cap_cut_after_one_chunk_reads_nothing_behind_it() {
    const STALLED: RawFd = 301;
    const LATE: RawFd = 300;
    let mut rig = rig_of_n();
    let (key, reply) = stored(&mut rig);
    silent_stream(&mut rig, &key, STALLED);
    assert_eq!(streams(&rig), (1, 1), "engagement: its stream is the oldest");
    seconds(&mut rig, 5);
    unread_streams(&mut rig, &key, S - 1);
    seconds(&mut rig, 6);
    rig.accept(0, LATE);
    rig.send(0, LATE, &frame(&[b"JSON.GET", &key]));
    read_whole(&mut rig, LATE, &reply);
    rig.hold_sends(0, STALLED, false);
    rig.rounds(256);
    let wire = rig.written(0, STALLED);
    let read = wire.strip_prefix(b"+PONG\r\n").expect("its first command's reply");
    let own = read.iter().zip(&reply).take_while(|(read, reply)| read == reply).count();
    assert!(own > 0 && own < reply.len(), "engagement: one chunk of the reply was read, {own} B");
    let more = read.len() - own;
    assert!(more == 0, "capped-stream-followed: {more} B behind the {own} of a cut frame");
    assert!(rig.closed(0).contains(&STALLED), "capped-stream-unanswered: its connection is open");
}

/// A cap that ends a stream no step was taken of sends its reader's cell nothing; the reader's
/// first step learns it, and with no byte of its reply sent it is answered one whole refusal, its
/// connection open for the next command (ADR-0249 D4, D9).
#[test]
fn a_cap_ends_an_unread_stream_with_no_word_until_its_first_step() {
    const UNREAD: RawFd = 301;
    const LATE: RawFd = 300;
    let mut rig = Rig::new(3);
    let (key, reply) = stored(&mut rig);
    let get = frame(&[b"JSON.GET", &key]);
    // The first open is a reader's of cell 2, which then runs nothing: no step of its is taken.
    rig.accept(2, UNREAD);
    rig.freeze(1, true);
    rig.send(2, UNREAD, &get);
    rig.rounds(8);
    rig.freeze(2, true);
    rig.freeze(1, false);
    rig.rounds(8);
    assert_eq!(streams(&rig), (1, 1), "engagement: the unread stream is the oldest");
    unread_streams(&mut rig, &key, S - 1);
    seconds(&mut rig, 12);
    rig.accept(0, LATE);
    rig.send(0, LATE, &get);
    read_whole(&mut rig, LATE, &reply);
    rig.freeze(2, false);
    rig.rounds(64);
    let unasked = rig.cells[2].plane.reply_stray_results();
    assert_eq!(
        unasked, 0,
        "capped-end-pushed: results at the reader's cell that no step asked for"
    );
    let answered = rig.written(2, UNREAD);
    assert!(
        answered == refusal(),
        "capped-stream-unread: its reader is answered {:?}",
        String::from_utf8_lossy(&answered[..answered.len().min(64)])
    );
    rig.send(2, UNREAD, &frame(&[b"PING"]));
    rig.rounds(8);
    assert_eq!(rig.written(2, UNREAD)[answered.len()..], *b"+PONG\r\n", "its connection is open");
}

/// A step of a sequence its stream has passed is diagnosed, no pull and no demand (ADR-0249 D4,
/// D9): a stream whose step is delivered twice, seconds after its chunk was served, is as stale as
/// before, and an open at S takes its slot.
#[test]
fn a_step_delivered_twice_leaves_its_stream_stalled() {
    const STALLED: RawFd = 301;
    const LATE: RawFd = 300;
    let mut rig = Rig::with_progress_credits(2, 16);
    let (key, reply) = stored(&mut rig);
    let get = frame(&[b"JSON.GET", &key]);
    silent_stream(&mut rig, &key, STALLED);
    seconds(&mut rig, 5);
    assert_eq!(streams(&rig), (1, 1), "engagement: one stream, its first chunk served");
    assert!(rig.cells[0].plane.reply_step_twice_for_sim(), "engagement: its step is staged again");
    rig.rounds(8);
    let diagnosed = rig.cells[1].plane.reply_streams_for_sim().2;
    assert_eq!(diagnosed, 1, "engagement: the owner diagnosed the second");
    // Every other stream is 6 s old at the open below, and the stalled one 11.
    unread_streams(&mut rig, &key, S - 1);
    seconds(&mut rig, 6);
    rig.accept(0, LATE);
    rig.send(0, LATE, &get);
    rig.rounds(64);
    let answered = rig.written(0, LATE);
    assert!(
        !answered.is_empty() && reply.starts_with(&answered),
        "diagnosed-step-counted: open S + 1 over the stalled stream is answered {:?}",
        String::from_utf8_lossy(&answered[..answered.len().min(64)])
    );
    read_whole(&mut rig, LATE, &reply);
}
