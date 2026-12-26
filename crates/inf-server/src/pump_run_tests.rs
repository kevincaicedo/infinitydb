//! The pump's run of replies: the settled ones at its window's front leave in the order of their
//! commands, in one borrow of the connection, and a run that wrote one reads the queue before it
//! waits. Each test drives the cells of one node on one thread. A frozen cell runs no iteration,
//! so the replies it owes stay in flight, and the order in which cells are thawed is the order in
//! which their replies land. The oracle is the client's own wire: the same commands sent one at a
//! time.

use super::push_order_tests::SETTLE_ROUNDS;
use super::wire_rig::{Rig, frame};
use super::*;
use crate::limits::GATE_UNITS_PER_CONN_TASK;

/// The client that pipelines, on cell 0.
const CLIENT: RawFd = 100;

/// The commands a connection has out at once.
const UNITS: usize = GATE_UNITS_PER_CONN_TASK as usize;

/// A node whose first cell dispatches by the `short` path, or by the long one alone.
fn rig_on(cells: u16, short: bool) -> Rig {
    let rig = Rig::new(cells);
    rig.cells[0].plane.shared.deasync_dispatch.set(short);
    rig
}

/// Sends `pipeline` and settles; what the client then read.
fn answered(rig: &mut Rig, pipeline: &[u8]) -> Vec<u8> {
    let read = rig.written(0, CLIENT).len();
    rig.send(0, CLIENT, pipeline);
    rig.rounds(SETTLE_ROUNDS);
    rig.written(0, CLIENT).split_off(read)
}

/// The keys of database 0 at `cell`.
fn stored(rig: &Rig, cell: usize) -> usize {
    rig.cells[cell].plane.shared.store.borrow().db(0).map_or(0, |db| db.len())
}

/// The bytes the queue of cell 0's connection accounts for, a command the pump holds included.
fn queued_bytes(rig: &Rig) -> u64 {
    let mut bytes = 0;
    let mut conns = rig.cells[0].plane.shared.conns.borrow_mut();
    conns.for_each_mut(|conn| bytes += conn.queue.bytes());
    bytes
}

/// A run writes what is settled at the window's front, and a settled reply behind an open one
/// waits: 32 `GET`s of three other cells, whose replies land in the reverse order of the commands,
/// newest first in each batch. No byte leaves before the oldest is answered, and then all do, for
/// the wake of the front's reply finds every other one there. While the pump waits, the queue
/// accounts for none of the commands it sent (ADR-0249 D7).
#[test]
fn a_run_of_replies_waits_for_its_front() {
    for short in [false, true] {
        let mut rig = rig_on(4, short);
        rig.accept(0, CLIENT);
        // The commands' owners in their order: the first cell's all before the second's.
        let keys: Vec<Vec<u8>> = (1..4).flat_map(|owner| rig.keys_on(owner, "k", 11)).collect();
        let keys = &keys[..UNITS];
        for key in keys {
            let written = answered(&mut rig, &frame(&[b"SET", key, key]));
            assert_eq!(written, b"+OK\r\n", "THE FRONT LANDED UNWRITTEN: alone, short {short}");
        }
        let gets: Vec<Vec<u8>> = keys.iter().map(|key| frame(&[b"GET", key])).collect();
        let whole: Vec<u8> = gets.iter().flat_map(|get| answered(&mut rig, get)).collect();
        rig.reverse_replies(0, true);
        (1..4).for_each(|owner| rig.freeze(owner, true));
        assert_eq!(answered(&mut rig, &gets.concat()), b"", "engagement: nothing is answered");
        assert_eq!(queued_bytes(&rig), 0, "the pump waits, the last command's bytes with it");
        for owner in [3, 2] {
            rig.freeze(owner, false);
            let written = answered(&mut rig, b"");
            assert_eq!(written, b"", "WRITTEN AHEAD OF THE FRONT: cell {owner}'s, short {short}");
        }
        rig.freeze(1, false);
        let written = answered(&mut rig, b"");
        assert!(written == whole, "THE FRONT LANDED UNWRITTEN: short {short}: {} B", written.len());
    }
}

/// A reply that leaves gives its gate unit back, and the pump reads its queue before it waits at
/// the next front: of 33 units' commands two are answered, and the last runs with 30 still open.
/// Two, for the account holds what they wrote as one receiver's until it is sent. The front that
/// is open is a remote op's, then a fan's, which settles in steps of its own. The same of a client
/// that is gone, whose replies are dropped: its last command waits no longer.
#[test]
fn a_freed_unit_sends_the_next_command_in_the_same_poll() {
    for case in 0..8 {
        let (short, fan, gone) = (case & 1 != 0, case & 2 != 0, case & 4 != 0);
        let mut rig = rig_on(4, short);
        rig.accept(0, CLIENT);
        let (first, open) = (rig.key_on(1, "first"), rig.keys_on(2, "open", 2));
        let last = rig.key_on(3, "last");
        (1..3).for_each(|owner| rig.freeze(owner, true));
        let get = frame(&[b"GET", &open[0]]);
        // Two legs of the fan, a unit each, in two `GET`s' place.
        let (front, reply) = match fan {
            false => (get.repeat(2), &b"$-1\r\n$-1\r\n"[..]),
            true => (frame(&[b"EXISTS", &open[0], &open[1]]), &b":0\r\n"[..]),
        };
        let write = frame(&[b"SET", &last, b"v"]);
        let pipeline =
            [frame(&[b"GET", &first]).repeat(2), front, get.repeat(UNITS - 4), write].concat();
        assert_eq!(answered(&mut rig, &pipeline), b"");
        if gone {
            rig.reset(0, CLIENT);
            rig.rounds(SETTLE_ROUNDS);
        }
        assert_eq!(stored(&rig, 3), 0, "engagement: the units are out");
        let read = |all: &[u8]| if gone { Vec::new() } else { all.to_vec() };
        let of = format!("short {short}, fan {fan}, gone {gone}");
        rig.freeze(1, false);
        assert_eq!(answered(&mut rig, b""), read(b"$-1\r\n$-1\r\n"), "engagement: {of}");
        assert_eq!(stored(&rig, 3), 1, "A COMMAND WAITS UNREAD: {of}");
        rig.freeze(2, false);
        let rest = [reply, &b"$-1\r\n".repeat(UNITS - 4), b"+OK\r\n"].concat();
        assert_eq!(answered(&mut rig, b""), read(&rest), "{of}");
    }
}

/// Every settled reply leaves before a command behind them waits inside its dispatch: two `GET`s
/// answered in one step are read while the `KEYS` behind them has a leg of its own open, or an
/// `EXISTS` of more keys than the task has units waits for the first of its own.
#[test]
fn settled_replies_leave_before_a_dispatch_waits() {
    for case in 0..4 {
        let (short, fan) = (case & 1 != 0, case & 2 == 0);
        let mut rig = rig_on(3, short);
        rig.accept(0, CLIENT);
        let get = frame(&[b"GET", &rig.key_on(1, "absent")]);
        let keys = rig.keys_on(2, "k", UNITS + 1);
        let wide: Vec<&[u8]> =
            [&b"EXISTS"[..]].into_iter().chain(keys.iter().map(Vec::as_slice)).collect();
        let (waits, reply) = match fan {
            false => (frame(&[b"KEYS", b"*"]), &b"*0\r\n"[..]),
            true => (frame(&wide), &b":0\r\n"[..]),
        };
        (1..3).for_each(|owner| rig.freeze(owner, true));
        assert_eq!(answered(&mut rig, &get.repeat(2)), b"");
        assert_eq!(answered(&mut rig, &waits), b"", "engagement: all wait");
        rig.freeze(1, false);
        let read = answered(&mut rig, b"");
        assert_eq!(read, b"$-1\r\n$-1\r\n", "A SETTLED REPLY WAITS: short {short}, fan {fan}");
        rig.freeze(2, false);
        assert_eq!(answered(&mut rig, b""), reply, "short {short}, fan {fan}");
    }
}

/// A closed connection's window and queue run to their end, their replies dropped (ADR-0123 A2):
/// the client is gone with one command open, 31 answered behind it and 16 more queued.
#[test]
fn a_run_on_a_closed_slot_drops_its_replies_and_reads_on() {
    for short in [false, true] {
        let mut rig = rig_on(3, short);
        rig.accept(0, CLIENT);
        let front = rig.key_on(1, "front");
        let keys = rig.keys_on(2, "k", UNITS + 15);
        let mut commands = vec![frame(&[b"GET", &front])];
        commands.extend(keys.iter().map(|key| frame(&[b"SET", key, b"v"])));
        rig.freeze(1, true);
        assert_eq!(answered(&mut rig, &commands.concat()), b"");
        assert_eq!(stored(&rig, 2), UNITS - 1, "engagement: a command a unit is out");
        rig.reset(0, CLIENT);
        rig.rounds(SETTLE_ROUNDS);
        rig.freeze(1, false);
        assert_eq!(answered(&mut rig, b""), b"", "WRITTEN BEHIND THE CLOSE: short {short}");
        assert_eq!(stored(&rig, 2), keys.len(), "THE QUEUE IS DROPPED: short {short}");
        let occupied = rig.cells[0].plane.shared.conns.borrow().key_at(0);
        assert_eq!(occupied, None, "THE SLOT STAYS: short {short}");
    }
}

/// A run gives the buffer of each reply it wrote back to its cell's pool, not the first one's alone:
/// 32 replies of another cell leave the pool's level as it was.
#[test]
fn a_run_gives_its_buffers_back() {
    for short in [false, true] {
        let mut rig = rig_on(2, short);
        rig.accept(0, CLIENT);
        let get = frame(&[b"GET", &rig.key_on(1, "absent")]);
        // More than a run takes, or a buffer lost would be made anew and the level read the same.
        for _ in 0..2 * UNITS {
            rig.cells[0].plane.shared.recycle_reply_buf(Vec::with_capacity(16));
        }
        let level = |rig: &Rig| rig.cells[0].plane.shared.reply_pool.borrow().len();
        let before = level(&rig);
        assert!(before >= 2 * UNITS, "engagement: {before}");
        assert_eq!(answered(&mut rig, &get.repeat(UNITS)), b"$-1\r\n".repeat(UNITS));
        assert_eq!(level(&rig), before, "A BUFFER IS LOST: short {short}");
    }
}

/// A send that takes a place in a line of its pair is counted, once: with a pair's credits all out
/// each connection behind them has one command there.
#[test]
fn a_send_that_waits_for_its_pair_is_counted() {
    for short in [false, true] {
        let mut rig = rig_on(2, short);
        let key = rig.key_on(1, "k");
        let node = Rc::clone(&rig.cells[0].plane.shared.node);
        let credits = rig.cells[0].plane.shared.fabric.borrow().credits_for_sim(CellId(1));
        let whole = (credits - crate::limits::FAN_RESERVE_PER_PEER) as usize / UNITS;
        rig.freeze(1, true);
        for (at, fd) in (0..whole + 8).zip(CLIENT..) {
            rig.accept(0, fd);
            rig.send(0, fd, &frame(&[b"GET", &key]).repeat(UNITS));
            rig.rounds(2);
            let waits = (at + 1).saturating_sub(whole) as u64;
            assert_eq!(node.send_waits.get(), waits, "connection {at}, short {short}");
        }
        rig.freeze(1, false);
        rig.rounds(4 * SETTLE_ROUNDS);
        for (_, fd) in (0..whole + 8).zip(CLIENT..) {
            assert_eq!(rig.written(0, fd), b"$-1\r\n".repeat(UNITS), "short {short}");
        }
    }
}

/// A reply that settles in steps of its own ends the run in front of it, and the pump's own steps
/// answer it; a program waits for its legs inside its dispatch, and its reply is settled there:
/// each kind, at each place of a pipeline of 16, among `GET`s of another cell, answers as the same
/// commands do one at a time.
#[test]
fn a_run_ends_at_each_kind_that_settles_in_steps() {
    let mut kinds = 0;
    for short in [false, true] {
        let mut rig = rig_on(3, short);
        rig.accept(0, CLIENT);
        let keys = [0, 1, 2].map(|owner| rig.key_on(owner, "k"));
        let get = frame(&[b"GET", &keys[1]]);
        let of_all = |name: &[u8]| frame(&[name, &keys[0], &keys[1], &keys[2]]);
        let [a, b, c] = &keys;
        let push = [frame(&[b"HELLO", b"3"]), frame(&[b"SUBSCRIBE", b"ch"])].concat();
        let read = answered(&mut rig, &push);
        assert!(read.ends_with(b">3\r\n$9\r\nsubscribe\r\n$2\r\nch\r\n:1\r\n"), "engagement");
        let mset = frame(&[b"MSET", a, b"1", b, b"2", c, b"3"]);
        assert_eq!(answered(&mut rig, &mset), b"+OK\r\n");
        #[allow(unused_mut, reason = "the document rows join with their feature")]
        let mut rows: Vec<Vec<u8>> = vec![
            mset,
            of_all(b"EXISTS"),
            of_all(b"MGET"),
            frame(&[b"DBSIZE"]),
            frame(&[b"MSETNX", a, b"4", b, b"5", c, b"6"]),
            frame(&[b"COPY", c, a, b"REPLACE"]),
            frame(&[b"KEYS", b"*"]),
            frame(&[b"SCAN", b"0", b"COUNT", b"100"]),
            frame(&[b"PUBLISH", b"ch", b"m"]),
            frame(&[b"PING"]),
            frame(&[b"GET", a]),
            frame(&[b"NOPE", b]),
            frame(&[b"SELECT", b"0"]),
            frame(&[b"SUBSCRIBE", b"ch"]),
            frame(&[&[&b"EXISTS"[..]][..], &[&b[..]; 17][..]].concat()),
        ];
        #[cfg(feature = "doc")]
        {
            let docs = [1, 2].map(|owner| rig.key_on(owner, "doc"));
            for doc in &docs {
                let set = frame(&[b"JSON.SET", doc, b"$", b"{\"n\":1}"]);
                assert_eq!(answered(&mut rig, &set), b"+OK\r\n");
            }
            rows.push(frame(&[b"JSON.GET", &docs[1]]));
            rows.push(frame(&[b"JSON.MGET", &docs[0], &docs[1], b"$.n"]));
        }
        let got = answered(&mut rig, &get);
        for row in &rows {
            let alone = answered(&mut rig, row);
            assert!(!alone.is_empty(), "engagement: {}", row.escape_ascii());
            for place in 0..16 {
                let mut commands = vec![get.clone(); 16];
                commands[place] = row.clone();
                let want = [got.repeat(place), alone.clone(), got.repeat(15 - place)].concat();
                rig.reverse_replies(0, place % 2 == 0);
                let read = answered(&mut rig, &commands.concat());
                let shown = (row.escape_ascii(), read.escape_ascii());
                assert!(read == want, "short {short}, place {place}: {} read {}", shown.0, shown.1);
            }
            kinds += 1;
        }
    }
    assert!(kinds >= 30, "VACUOUS: {kinds} kinds");
}

/// A run that wrote a reply takes no stream, whose relay waits for its client: the queue is read
/// first. Two `GET`s leave, the `JSON.GET` behind them is answered by a stream of two chunks, and
/// the 33rd command runs though the client reads nothing.
#[cfg(feature = "doc")]
#[test]
fn a_run_reads_the_queue_before_it_takes_a_stream() {
    for short in [false, true] {
        let mut rig = rig_on(4, short);
        let (doc, reply) = super::stream_budget_tests::stored(&mut rig);
        rig.accept(0, CLIENT);
        let (absent, open) = (rig.key_on(1, "absent"), rig.key_on(2, "open"));
        let last = rig.key_on(3, "last");
        (1..3).for_each(|owner| rig.freeze(owner, true));
        rig.hold_sends(0, CLIENT, true);
        let get = frame(&[b"GET", &absent]);
        let mut commands = vec![get.clone(), get, frame(&[b"JSON.GET", &doc])];
        commands.extend((3..UNITS).map(|_| frame(&[b"GET", &open])));
        commands.push(frame(&[b"SET", &last, b"v"]));
        rig.send(0, CLIENT, &commands.concat());
        rig.rounds(SETTLE_ROUNDS);
        assert_eq!(stored(&rig, 3), 0, "engagement: the units are out");
        rig.freeze(1, false);
        rig.rounds(SETTLE_ROUNDS);
        assert_eq!(stored(&rig, 3), 1, "A COMMAND WAITS BEHIND A STREAM: short {short}");
        rig.freeze(2, false);
        rig.hold_sends(0, CLIENT, false);
        let nils = |count| b"$-1\r\n".repeat(count);
        let whole = [&nils(2)[..], &reply, &nils(UNITS - 3), b"+OK\r\n"].concat();
        super::stream_budget_tests::read_whole(&mut rig, CLIENT, &whole);
    }
}
