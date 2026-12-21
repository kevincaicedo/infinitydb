//! A connection's reply account at the wire (ADR-0229 D8, D10): a client that pipelines and does
//! not read holds its cell to the account's bound, its later commands wait unexecuted, and once it
//! reads every reply comes, in order. The judge of the bound is a walk over the buffers after each
//! round, and the client's own bytes.

use super::conn::Awaits;
use super::wire_rig::{Rig, frame};
use super::*;

/// The client that pipelines, on cell 0.
const CLIENT: RawFd = 100;

/// Another client of cell 0, which writes values and looks.
const OTHER: RawFd = 101;

const CHUNK: usize = inf_fabric::limits::REPLY_CHUNK_BYTES_MAX;

/// Rounds a pipeline may take before the test calls it stalled: 4 KiB leave a round.
const ROUNDS_MAX: usize = 2_048;

/// A `GET`'s reply of 60 KiB, its frame included.
const VALUE: usize = 60 * 1024 - 10;

fn node(rig: &Rig) -> &NodeInfo {
    &rig.cells[0].plane.shared.node
}

/// The account's bound in bytes on a node of `cells`: 32 chunks, or one a cell above 32 cells.
fn bound(cells: u16) -> u64 {
    u64::from(cells.max(32)) * CHUNK as u64
}

/// What the client's head waits for, and whether its connection is occupied.
fn head(rig: &Rig, id: u64) -> Option<HeadWait> {
    let mut head = None;
    rig.cells[0].plane.shared.conns.borrow_mut().for_each_mut(|conn| {
        if conn.cx.id == id {
            head = Some(conn.head());
        }
    });
    head
}

/// The client's connection id, the one connection of cell 0 when it asks.
fn only_id(rig: &Rig) -> u64 {
    let mut ids = Vec::new();
    rig.cells[0].plane.shared.conns.borrow_mut().for_each_mut(|conn| ids.push(conn.cx.id));
    assert_eq!(ids.len(), 1, "one connection on cell 0");
    ids[0]
}

/// Runs a round and judges the bound: the walk over the buffers, the gauge, the bound.
fn round_within(rig: &mut Rig, cells: u16) {
    rig.rounds(1);
    let walked = rig.cells[0].plane.conn_reply_bytes_for_sim();
    let most = node(rig).conn_reply_bytes_max.get();
    assert!(walked <= most, "reply-uncharged: {walked} B held, {most} B charged at the most");
    let bound = bound(cells);
    assert!(most <= bound, "reply-bound: {most} B charged, past {bound}");
}

/// `request` sent on `fd` of `cell` in receive-buffer pieces, a round each.
fn send_whole(rig: &mut Rig, cell: usize, fd: RawFd, request: &[u8]) {
    for piece in request.chunks(4_096) {
        rig.send(cell, fd, piece);
        rig.rounds(1);
    }
}

/// `key` set to [`VALUE`] bytes of `fill` through `fd` of its owner `cell`; its `GET`'s reply.
fn set_value(rig: &mut Rig, cell: usize, fd: RawFd, key: &[u8], fill: u8) -> Vec<u8> {
    let value = vec![fill; VALUE];
    let before = rig.written(cell, fd).len();
    send_whole(rig, cell, fd, &frame(&[b"SET", key, &value]));
    rig.rounds(2);
    assert_eq!(&rig.written(cell, fd)[before..], b"+OK\r\n");
    [format!("${VALUE}\r\n").as_bytes(), &value, b"\r\n"].concat()
}

/// Rounds within the bound until the client read `want` past `before`, and nothing more.
fn read_within(rig: &mut Rig, cells: u16, before: usize, want: &[u8]) {
    let mut rounds = 0;
    while rig.written(0, CLIENT).len() < before + want.len() {
        assert!(rounds < ROUNDS_MAX, "reply-stalled: a reading client is unanswered");
        round_within(rig, cells);
        rounds += 1;
    }
    rig.rounds(4);
    assert!(rig.written(0, CLIENT)[before..] == *want, "reply-order: every reply once, in order");
}

/// Q1, Q2 and Q4 at one cell, PARSE's inline path: 100 `GET`s of 60 KiB and a `SET`, written
/// before a byte is read. The connection is charged its bound at the most and the `SET` waits
/// unexecuted, its head on the client's read; once the client reads, every command is answered.
#[test]
fn a_client_that_does_not_read_is_held_at_its_account() {
    let mut rig = Rig::new(1);
    rig.accept(0, CLIENT);
    let id = only_id(&rig);
    let reply = set_value(&mut rig, 0, CLIENT, b"big", b'x');
    let before = rig.written(0, CLIENT).len();
    rig.hold_sends(0, CLIENT, true);
    let mut pipeline = frame(&[b"GET", b"big"]).repeat(100);
    pipeline.extend(frame(&[b"SET", b"done", b"1"]));
    rig.send(0, CLIENT, &pipeline);
    (0..64).for_each(|_| round_within(&mut rig, 1));
    let most = node(&rig).conn_reply_bytes_max.get();
    assert!(most > bound(1) - 2 * CHUNK as u64, "engagement: the account filled, {most} B");
    assert!(node(&rig).conn_reply_holds.get() > 0, "VACUOUS: no command was held");
    let waits = head(&rig, id);
    assert_eq!(waits, Some(HeadWait::Destination(Awaits::Room(Wants::ONE))));
    rig.accept(0, OTHER);
    rig.send(0, OTHER, &frame(&[b"GET", b"done"]));
    rig.rounds(4);
    assert_eq!(rig.written(0, OTHER), b"$-1\r\n", "a command behind the account executed");
    rig.hold_sends(0, CLIENT, false);
    let mut want = reply.repeat(100);
    want.extend_from_slice(b"+OK\r\n");
    read_within(&mut rig, 1, before, &want);
    assert_eq!(head(&rig, id), Some(HeadWait::None), "the pump is parked, owing nothing");
}

/// The pump's path: a remote `GET` whose owner is frozen, and behind it more local replies than the
/// account has receivers, nothing in the output. The command held beside that window stops no
/// emit, and the head is the server's while its owner has not answered (Q3, Q8).
#[test]
fn a_held_command_beside_a_full_window_stops_no_emit() {
    let mut rig = Rig::new(2);
    let far = rig.key_on(1, "far");
    rig.accept(1, OTHER);
    let far_reply = set_value(&mut rig, 1, OTHER, &far, b'r');
    rig.accept(0, CLIENT);
    let id = only_id(&rig);
    let near = rig.key_on(0, "near");
    let near_reply = set_value(&mut rig, 0, CLIENT, &near, b'n');
    let before = rig.written(0, CLIENT).len();
    rig.freeze(1, true);
    let (get_far, get_near) = (frame(&[b"GET", &far]), frame(&[b"GET", &near]));
    rig.send(0, CLIENT, &[&get_far[..], &get_near.repeat(40), &get_far.repeat(40)].concat());
    (0..16).for_each(|_| round_within(&mut rig, 2));
    let waited = head(&rig, id);
    rig.freeze(1, false);
    let want = [far_reply.clone(), near_reply.repeat(40), far_reply.repeat(40)].concat();
    read_within(&mut rig, 2, before, &want);
    assert!(node(&rig).conn_reply_holds.get() > 0, "VACUOUS: no command was held");
    // Judged last, so a pump that never emits again reads as the stall it is.
    assert_eq!(waited, Some(HeadWait::Server), "head-wait: the front's owner had not answered");
}

/// A close wakes a pump that holds a command: its queue runs to its end, each reply dropped, and
/// the slot vacates.
#[test]
fn a_close_runs_a_held_queue_to_its_end() {
    let mut rig = Rig::new(1);
    rig.accept(0, CLIENT);
    let id = only_id(&rig);
    let _ = set_value(&mut rig, 0, CLIENT, b"big", b'x');
    rig.hold_sends(0, CLIENT, true);
    let mut pipeline = frame(&[b"GET", b"big"]).repeat(100);
    pipeline.extend(frame(&[b"SET", b"done", b"1"]));
    rig.send(0, CLIENT, &pipeline);
    rig.rounds(16);
    let waits = head(&rig, id);
    assert_eq!(waits, Some(HeadWait::Destination(Awaits::Room(Wants::ONE))), "engagement");
    rig.reset(0, CLIENT);
    rig.rounds(32);
    assert_eq!(head(&rig, id), None, "reply-close: a held queue never ran to its end");
    rig.accept(0, OTHER);
    rig.send(0, OTHER, &frame(&[b"GET", b"done"]));
    rig.rounds(4);
    assert_eq!(rig.written(0, OTHER), b"$1\r\n1\r\n", "the queue ran to its last command");
}

/// Q11: two connections' feeds in one take of the inbox, the first with room for `room` more
/// receivers and 204 small `GET`s in its feed. Each connection's replies are on its own socket, in
/// order: a staged command never outlives its own feed.
#[test]
fn a_full_account_leaves_no_command_staged_for_the_next_connection() {
    for room in [0usize, 1, 31] {
        let mut rig = Rig::new(1);
        rig.cells[0].plane.shared.parse_prefetch.set(true);
        rig.accept(0, CLIENT);
        let reply = set_value(&mut rig, 0, CLIENT, b"big", b'x');
        send_whole(&mut rig, 0, CLIENT, &frame(&[b"SET", b"k", b"small"]));
        rig.accept(0, OTHER);
        let before = rig.written(0, CLIENT).len();
        rig.hold_sends(0, CLIENT, true);
        let filled = 32 - room;
        rig.send(0, CLIENT, &frame(&[b"GET", b"big"]).repeat(filled));
        rig.rounds(2);
        let staged = rig.cells[0].plane.parse_stage_commands();
        rig.send(0, CLIENT, &frame(&[b"GET", b"k"]).repeat(204));
        rig.send(0, OTHER, &frame(&[b"PING"]).repeat(3));
        (0..8).for_each(|_| round_within(&mut rig, 1));
        let staged = rig.cells[0].plane.parse_stage_commands() - staged;
        assert!(staged >= room as u64, "VACUOUS room {room}: {staged} commands were staged");
        let theirs = rig.written(0, OTHER);
        assert_eq!(theirs, b"+PONG\r\n".repeat(3), "room {room}: another connection's bytes");
        rig.hold_sends(0, CLIENT, false);
        let want = [reply.repeat(filled), b"$5\r\nsmall\r\n".repeat(204)].concat();
        read_within(&mut rig, 1, before, &want);
    }
}
