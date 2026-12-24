//! A connection's reply account at the wire (ADR-0249 D8, D10): a client that pipelines and does
//! not read holds its cell to the account's bound, its later commands wait unexecuted, and once it
//! reads every reply comes, in order. The judge of the bound is a walk over the buffers after each
//! round, and the client's own bytes.

use super::conn::Awaits;
use super::wire_rig::{Rig, Route, frame};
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

/// The connections cell 0 has a slot for.
fn slots(rig: &Rig) -> usize {
    let mut slots = 0;
    rig.cells[0].plane.shared.conns.borrow_mut().for_each_mut(|_| slots += 1);
    slots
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

/// Whether `receivers` more fit the account of connection `id` of cell 0, asked and given back.
fn fits(rig: &Rig, id: u64, receivers: u32) -> bool {
    let mut fits = None;
    rig.cells[0].plane.shared.conns.borrow_mut().for_each_mut(|conn| {
        if conn.cx.id == id {
            let grant = conn.reserve(Wants::legs(receivers));
            fits = Some(grant.map(|grant| conn.give_back(grant)).is_ok());
        }
    });
    fits.expect("the connection is live")
}

/// Whether RESPOND's next send wakes the pump of connection `id` of cell 0: the room its held
/// command waits for is there.
fn wakes(rig: &Rig, id: u64) -> bool {
    let mut wakes = false;
    rig.cells[0].plane.shared.conns.borrow_mut().for_each_mut(|conn| {
        wakes |= conn.cx.id == id && conn.made_room();
    });
    wakes
}

/// `GET`s of a key of [`VALUE`] bytes on cell 0, written with no byte read, until the client's
/// account has room for `room` receivers alone; how many.
fn fill_to(rig: &mut Rig, id: u64, key: &[u8], room: u32) -> usize {
    rig.hold_sends(0, CLIENT, true);
    let mut gets = 0;
    while fits(rig, id, room + 1) {
        assert!(gets < 64, "the account never fills");
        rig.send(0, CLIENT, &frame(&[b"GET", key]));
        rig.rounds(2);
        gets += 1;
    }
    assert!(fits(rig, id, room), "engagement: room for {room}");
    gets
}

/// A node of `cells` cells with a memory namespace, `named`.
fn with_named(cells: u16) -> Rig {
    let spec = inf_store::NsSpec {
        id: inf_store::NsId(inf_store::FIRST_NAMED_NS_ID),
        name: b"named".to_vec(),
        mode: inf_store::NsMode::Memory,
        fsync: None,
        policy: None,
        maxmemory: None,
        tier: None,
        path_entries_max: None,
    };
    Rig::with_namespaces(cells, &[spec])
}

/// `fd` of cell 0, which has sent nothing yet, on the namespace `named`.
fn use_named(rig: &mut Rig, fd: RawFd) {
    rig.send(0, fd, &frame(&[b"INF.NS", b"USE", b"named"]));
    rig.rounds(2);
    assert_eq!(rig.written(0, fd), b"+OK\r\n");
}

/// A command whose cells each answer a part of its reply holds a receiver for each before its first
/// leg (ADR-0249 D8): with room for one and four cells it is held once, waits for all four, keeps
/// none, and no leg of it ran; once the client reads, it answers what it answers unheld. In the
/// default namespace and in a named one, whose dispatch is its own.
#[test]
fn a_gather_is_held_for_a_receiver_a_leg() {
    const CELLS: u16 = 4;
    for (named, nth) in (0..2).flat_map(|named| (0..4).map(move |nth| (named == 1, nth))) {
        let mut rig = with_named(CELLS);
        rig.accept(0, CLIENT);
        let id = only_id(&rig);
        rig.accept(0, OTHER);
        [CLIENT, OTHER].into_iter().filter(|_| named).for_each(|fd| use_named(&mut rig, fd));
        let big = rig.key_on(0, "big");
        let big_reply = set_value(&mut rig, 0, CLIENT, &big, b'x');
        let keys: Vec<Vec<u8>> = (0..CELLS).map(|cell| rig.key_on(cell, "leg")).collect();
        for key in &keys {
            let set: [&[u8]; 4] = [b"JSON.SET", key, b"$", br#"{"a":1}"#];
            rig.send(0, OTHER, &frame(&set));
            rig.rounds(8);
        }
        let json_mget: Vec<&[u8]> =
            [&b"JSON.MGET"[..]].into_iter().chain(keys.iter().map(Vec::as_slice)).collect();
        let gathers: [&[&[u8]]; 4] = [
            &[&json_mget[..], &[b"$.a"]].concat(),
            &[b"KEYS", b"leg:*"],
            &[b"PUBSUB", b"CHANNELS"],
            &[b"PUBSUB", b"NUMPAT"],
        ];
        let (gather, leg) = (frame(gathers[nth]), format!("gather {nth}, named: {named}"));
        let before = rig.written(0, OTHER).len();
        rig.send(0, OTHER, &gather);
        rig.rounds(16);
        let unheld = rig.written(0, OTHER)[before..].to_vec();
        assert!(!unheld.is_empty() && !unheld.starts_with(b"-"), "engagement: {leg}");

        let read_from = rig.written(0, CLIENT).len();
        let gets = fill_to(&mut rig, id, &big, 1);
        let holds = node(&rig).conn_reply_holds.get();
        let legs = rig.cells[0].plane.shared.gate.borrow().round_trips().count();
        let behind = [gather, frame(&[b"SET", b"done", b"1"])].concat();
        rig.send(0, CLIENT, &behind);
        (0..16).for_each(|_| round_within(&mut rig, CELLS));
        let ran = rig.cells[0].plane.shared.gate.borrow().round_trips().count() - legs;
        assert_eq!(ran, 0, "leg-before-its-receivers: {leg}");
        assert_eq!(node(&rig).conn_reply_holds.get(), holds + 1, "held once: {leg}");
        let waits = Some(HeadWait::Destination(Awaits::Room(Wants::legs(u32::from(CELLS)))));
        assert_eq!(head(&rig, id), waits, "it waits for a receiver a leg: {leg}");
        assert!(fits(&rig, id, 1), "a held gather kept the receiver it was popped with: {leg}");
        assert!(!wakes(&rig, id), "room for one wakes it: {leg}");
        rig.hold_sends(0, CLIENT, false);
        let want = [&big_reply.repeat(gets)[..], &unheld, b"+OK\r\n"].concat();
        read_within(&mut rig, CELLS, read_from, &want);
        assert!(fits(&rig, id, 32), "receiver-kept: {leg}");
    }
}

/// A list of one cell's names, on a node of one cell or one whose cells route nothing to each
/// other, is one part: at room for one it is not held.
#[test]
fn a_list_of_one_cell_asks_for_one_receiver() {
    for (mut rig, cells) in [(Rig::new(1), 1), (Rig::local_only(4), 4)] {
        rig.accept(0, CLIENT);
        let id = only_id(&rig);
        let big = rig.key_on(0, "big");
        let big_reply = set_value(&mut rig, 0, CLIENT, &big, b'x');
        let read_from = rig.written(0, CLIENT).len();
        let gets = fill_to(&mut rig, id, &big, 1);
        rig.send(0, CLIENT, &frame(&[b"PUBSUB", b"CHANNELS"]));
        rig.rounds(8);
        assert_eq!(node(&rig).conn_reply_holds.get(), 0, "held for no cell's part: {cells} cells");
        rig.hold_sends(0, CLIENT, false);
        let want = [&big_reply.repeat(gets)[..], b"*0\r\n"].concat();
        read_within(&mut rig, cells, read_from, &want);
    }
}

/// A command whose legs fold into one reply is held for one receiver alone and sends as many legs
/// as it has receivers (ADR-0249 D8): with its peers frozen, one leg stands at room for one, two
/// at room for two, and every leg where all fit; it answers what it answers unheld.
#[test]
fn a_fan_sends_a_leg_for_each_receiver_that_fits() {
    const CELLS: u16 = 4;
    const KEYS_REMOTE: usize = 6;
    let router = Rig::new(CELLS);
    // Its own cell's keys are no legs, ahead of the others' or behind them.
    let mut keys = router.keys_on(0, "own", 1);
    keys.extend(router.keys_on(1, "fan", KEYS_REMOTE));
    keys.extend(router.keys_on(0, "fan", 1));
    let over = |verb: &'static [u8]| {
        [verb].into_iter().chain(keys.iter().map(Vec::as_slice)).collect::<Vec<&[u8]>>()
    };
    let mut mset: Vec<&[u8]> = vec![b"MSET"];
    keys.iter().for_each(|key| mset.extend([&key[..], b"v"]));
    let peers = usize::from(CELLS) - 1;
    let fans: [(Vec<&[u8]>, usize, bool); 12] = [
        (over(b"DEL"), KEYS_REMOTE, false),
        (over(b"UNLINK"), KEYS_REMOTE, false),
        (over(b"EXISTS"), KEYS_REMOTE, false),
        (over(b"TOUCH"), KEYS_REMOTE, false),
        (over(b"MGET"), KEYS_REMOTE, false),
        (mset, KEYS_REMOTE, false),
        (vec![b"DBSIZE"], peers, false),
        (vec![b"DBSIZE"], peers, true),
        (vec![b"PUBSUB", b"NUMSUB", b"ch"], peers, false),
        (vec![b"CONFIG", b"SET", b"maxmemory", b"0"], peers, false),
        (vec![b"CONFIG", b"RESETSTAT"], peers, false),
        (vec![b"FLUSHALL"], peers, false),
    ];
    for (fan, legs, named) in &fans {
        let mut unheld = Vec::new();
        for room in [32, 1, 2] {
            let verb = String::from_utf8_lossy(fan[0]);
            let leg = format!("{verb} at room for {room}, named: {named}");
            let mut rig = with_named(CELLS);
            rig.accept(0, CLIENT);
            let id = only_id(&rig);
            if *named {
                use_named(&mut rig, CLIENT);
            }
            let big = rig.key_on(0, "big");
            let big_reply = set_value(&mut rig, 0, CLIENT, &big, b'x');
            let read_from = rig.written(0, CLIENT).len();
            let gets = fill_to(&mut rig, id, &big, room);
            (1..usize::from(CELLS)).for_each(|cell| rig.freeze(cell, true));
            let holders = |rig: &Rig| rig.cells[0].plane.shared.gate.borrow().holders();
            let (before, holds) = (holders(&rig), node(&rig).conn_reply_holds.get());
            rig.send(0, CLIENT, &frame(fan));
            (0..16).for_each(|_| round_within(&mut rig, CELLS));
            let out = holders(&rig) - before;
            assert_eq!(out, (*legs).min(room as usize), "leg-without-its-receiver: {leg}");
            let left = room - out as u32;
            assert!(fits(&rig, id, left), "fan-takes-past-its-legs: {leg}");
            assert!(!fits(&rig, id, left + 1), "a receiver a leg out: {leg}");
            assert_eq!(node(&rig).conn_reply_holds.get(), holds, "fan-held: {leg}");
            (1..usize::from(CELLS)).for_each(|cell| rig.freeze(cell, false));
            (0..64).for_each(|_| round_within(&mut rig, CELLS));
            assert_eq!(holders(&rig), before, "every leg is answered: {leg}");
            rig.hold_sends(0, CLIENT, false);
            rig.rounds(2 * gets * VALUE / 4_096 + 64);
            let read = rig.written(0, CLIENT)[read_from..].to_vec();
            let (first, answer) = read.split_at(gets * big_reply.len());
            assert!(first == big_reply.repeat(gets), "reply-order: {leg}");
            if room == 32 {
                assert!(!answer.is_empty() && !answer.starts_with(b"-"), "engagement: {leg}");
                unheld = answer.to_vec();
            }
            assert_eq!(answer, unheld, "{leg}");
            assert!(fits(&rig, id, 32), "receiver-kept: {leg}");
        }
    }
}

/// Above 32 cells the account is wider than a task's 32 units, and a fan of more legs takes a
/// receiver for each it can have out and no more (ADR-0177 D4; ADR-0249 D8).
#[test]
fn a_fan_takes_no_more_receivers_than_its_task_has_units() {
    const CELLS: u16 = 35;
    let mut rig = Rig::new(CELLS);
    rig.accept(0, CLIENT);
    let id = only_id(&rig);
    let keys = rig.keys_on(1, "fan", 40);
    let mget: Vec<&[u8]> =
        [&b"MGET"[..]].into_iter().chain(keys.iter().map(Vec::as_slice)).collect();
    let nulls = [&b"*40\r\n"[..], &b"$-1\r\n".repeat(40)].concat();
    // A leg a key of one owner, and a leg a peer: 40 and 34 of them.
    for (fan, want) in [(&mget[..], &nulls[..]), (&[b"DBSIZE"], b":0\r\n")] {
        let before = rig.written(0, CLIENT).len();
        (1..usize::from(CELLS)).for_each(|cell| rig.freeze(cell, true));
        rig.send(0, CLIENT, &frame(fan));
        rig.rounds(8);
        let out = rig.cells[0].plane.shared.gate.borrow().holders();
        assert_eq!(out, 32, "engagement: every unit is out");
        assert!(fits(&rig, id, 3) && !fits(&rig, id, 4), "a receiver for each unit");
        (1..usize::from(CELLS)).for_each(|cell| rig.freeze(cell, false));
        read_within(&mut rig, CELLS, before, want);
    }
}

/// A reset of a client whose gather, or whose fan, is held for room: a slot that sends nothing
/// holds neither, so its queue runs to its end and it retires (ADR-0229 D8; ADR-0249 D8).
#[test]
fn a_gather_held_at_a_reset_runs() {
    const CELLS: u16 = 3;
    let router = Rig::new(CELLS);
    let keys: Vec<Vec<u8>> = (0..CELLS).map(|cell| router.key_on(cell, "k")).collect();
    let over = |name: &'static [u8], tail: &[&'static [u8]]| {
        let named = [name].into_iter().chain(keys.iter().map(Vec::as_slice));
        frame(&named.chain(tail.iter().copied()).collect::<Vec<_>>())
    };
    // The receivers free as each is held: one short of a gather's, none of a fan's.
    let commands = [
        (over(b"JSON.MGET", &[b"$"]), 2),
        (frame(&[b"KEYS", b"*"]), 2),
        (frame(&[b"PUBSUB", b"CHANNELS"]), 2),
        (frame(&[b"PUBSUB", b"NUMPAT"]), 2),
        (over(b"DEL", &[]), 0),
    ];
    for (at, (command, free)) in commands.iter().enumerate() {
        let mut rig = Rig::new(CELLS);
        rig.accept(0, CLIENT);
        let id = only_id(&rig);
        let (big, after) = (rig.key_on(0, "big"), rig.key_on(0, "after"));
        let _ = set_value(&mut rig, 0, CLIENT, &big, b'x');
        let _ = fill_to(&mut rig, id, &big, *free);
        let holds = node(&rig).conn_reply_holds.get();
        rig.send(0, CLIENT, &[command.clone(), frame(&[b"SET", &after, b"1"])].concat());
        rig.rounds(8);
        assert_eq!(node(&rig).conn_reply_holds.get(), holds + 1, "engagement: {at} is held");
        rig.reset(0, CLIENT);
        rig.rounds(64);
        assert_eq!(slots(&rig), 0, "the slot retires past {at}");
        rig.accept(0, OTHER);
        rig.send(0, OTHER, &frame(&[b"GET", &after]));
        rig.rounds(8);
        assert_eq!(rig.written(0, OTHER), b"$1\r\n1\r\n", "the command behind {at} ran");
    }
}

/// A gather of more legs than its window holds a receiver for each, and settles its oldest leg
/// before its next, `KEYS` for a unit of its task (ADR-0177 D4) and `JSON.MGET` within its own
/// window: every part is in its reply.
#[test]
fn a_gather_of_more_legs_than_its_window_answers_every_part() {
    const CELLS: u16 = 35;
    let mut rig = Rig::new(CELLS);
    rig.accept(0, CLIENT);
    let keys: Vec<Vec<u8>> = (0..CELLS).map(|cell| rig.key_on(cell, "leg")).collect();
    for key in &keys {
        rig.send(0, CLIENT, &frame(&[b"JSON.SET", key, b"$", br#"{"a":1}"#]));
        rig.rounds(8);
    }
    assert_eq!(rig.written(0, CLIENT), b"+OK\r\n".repeat(keys.len()), "engagement: the documents");
    let named = [&b"JSON.MGET"[..]].into_iter().chain(keys.iter().map(Vec::as_slice));
    let json_mget = frame(&named.chain([&b"$.a"[..]]).collect::<Vec<_>>());
    let bulks =
        keys.iter().map(|key| [format!("${}\r\n", key.len()).as_bytes(), key, b"\r\n"].concat());
    let gathers = [
        (frame(&[b"KEYS", b"leg:*"]), bulks.collect::<Vec<_>>().concat(), 32),
        (json_mget, b"$3\r\n[1]\r\n".repeat(keys.len()), 3),
    ];
    for (gather, parts, window) in gathers {
        let before = rig.written(0, CLIENT).len();
        (1..usize::from(CELLS)).for_each(|cell| rig.freeze(cell, true));
        rig.send(0, CLIENT, &gather);
        rig.rounds(8);
        let out = rig.cells[0].plane.shared.gate.borrow().holders();
        assert_eq!(out, window, "engagement: its window is full, and legs are left");
        (1..usize::from(CELLS)).for_each(|cell| rig.freeze(cell, false));
        read_within(&mut rig, CELLS, before, &[&b"*35\r\n"[..], &parts].concat());
    }
}

/// A `JSON.MGET` whose keys all live on one cell is that cell's whole, whichever it is (ADR-0173
/// D4).
#[test]
fn a_gather_of_one_owner_is_that_owners() {
    let mut rig = Rig::new(3);
    rig.accept(0, CLIENT);
    let keys: Vec<Vec<u8>> = (0..3).map(|cell| rig.key_on(cell, "doc")).collect();
    for (at, key) in keys.iter().enumerate() {
        rig.send(0, CLIENT, &frame(&[b"JSON.SET", key, b"$", format!("[{at}]").as_bytes()]));
        rig.rounds(8);
    }
    let before = rig.written(0, CLIENT).len();
    for key in &keys {
        rig.send(0, CLIENT, &frame(&[b"JSON.MGET", key, b"$[0]"]));
        rig.rounds(8);
    }
    let each = (0..3).map(|at| format!("*1\r\n$3\r\n[{at}]\r\n")).collect::<String>();
    assert_eq!(String::from_utf8_lossy(&rig.written(0, CLIENT)[before..]), each);
}

/// A gather whose oldest leg refuses, with its window full, sends no other: it is answered once
/// the legs it has out are in.
#[test]
fn a_refused_gather_waits_for_its_legs() {
    let mut rig = Rig::new(6);
    rig.accept(0, CLIENT);
    let keys: Vec<Vec<u8>> = (1..5).map(|cell| rig.key_on(cell, "doc")).collect();
    [2, 3].into_iter().for_each(|cell| rig.freeze(cell, true));
    let named = [&b"JSON.MGET"[..]].into_iter().chain(keys.iter().map(Vec::as_slice));
    rig.send(0, CLIENT, &frame(&named.chain([&b"$["[..]]).collect::<Vec<_>>()));
    rig.rounds(8);
    let out = rig.cells[0].plane.shared.gate.borrow().holders();
    assert_eq!(out, 2, "engagement: the first leg refused, two are out, the fourth was not sent");
    assert_eq!(rig.written(0, CLIENT), b"", "its reply waits for them");
    [2, 3].into_iter().for_each(|cell| rig.freeze(cell, false));
    rig.rounds(8);
    let answer = rig.written(0, CLIENT);
    assert!(answer.starts_with(b"-"), "{}", String::from_utf8_lossy(&answer));
}

/// Two clients of one cell whose commands dispatch in one pass, their legs out: each connection's
/// account holds its own command's receivers, none of its neighbour's.
#[test]
fn two_clients_each_hold_their_own_legs_receivers() {
    const CELLS: u16 = 4;
    let router = Rig::new(CELLS);
    let far = router.keys_on(1, "two", 3);
    let each: Vec<Vec<u8>> = (0..CELLS).map(|cell| router.key_on(cell, "two")).collect();
    let over = |verb: &'static [u8], keys: &[Vec<u8>], tail: &[&'static [u8]]| {
        let named = [verb].into_iter().chain(keys.iter().map(Vec::as_slice));
        frame(&named.chain(tail.iter().copied()).collect::<Vec<_>>())
    };
    let pairs: Vec<&[u8]> = far.iter().flat_map(|key| [&key[..], b"v"]).collect();
    let (peers, cells) = (u32::from(CELLS) - 1, u32::from(CELLS));
    let commands = [
        (over(b"DEL", &far, &[]), 3),
        (over(b"MGET", &far, &[]), 3),
        (frame(&[&[&b"MSET"[..]], &pairs[..]].concat()), 3),
        (frame(&[b"DBSIZE"]), peers),
        (frame(&[b"FLUSHALL"]), peers),
        (frame(&[b"PUBSUB", b"NUMSUB", b"ch"]), peers),
        (frame(&[b"KEYS", b"*"]), cells),
        (frame(&[b"PUBSUB", b"CHANNELS"]), cells),
        (frame(&[b"PUBSUB", b"NUMPAT"]), cells),
        (over(b"JSON.MGET", &each, &[b"$"]), cells),
    ];
    // A named namespace's keyed commands of several owners are refused: from `DBSIZE` on.
    let cases = [(false, 0), (true, 3)];
    let cases = cases.map(|(named, from)| commands[from..].iter().map(move |c| (named, c)));
    for (named, (command, legs)) in cases.into_iter().flatten() {
        let mut rig = with_named(CELLS);
        for fd in [CLIENT, OTHER] {
            rig.accept(0, fd);
            if named {
                use_named(&mut rig, fd);
            }
        }
        rig.rounds(2);
        (1..usize::from(CELLS)).for_each(|cell| rig.freeze(cell, true));
        [CLIENT, OTHER].into_iter().for_each(|fd| rig.send(0, fd, command));
        rig.rounds(8);
        let mut promised = Vec::new();
        rig.cells[0].plane.shared.conns.borrow_mut().for_each_mut(|conn| {
            promised.push(conn.link_mut().map(|link| link.replies().promised()));
        });
        let command = String::from_utf8_lossy(command);
        assert_eq!(promised, [Some(*legs); 2], "{command:?}, named: {named}");
    }
}

/// A gather's and a fan's receivers are in the cell's gauge from the step that takes them, their
/// legs not answered yet: the most a connection was charged is what every walk is judged by.
#[test]
fn receivers_taken_for_legs_are_in_the_gauge() {
    const CELLS: u16 = 4;
    let commands: [(&[&[u8]], u64); 2] = [(&[b"PUBSUB", b"NUMPAT"], 4), (&[b"DBSIZE"], 3)];
    for (command, receivers) in commands {
        let mut rig = Rig::new(CELLS);
        rig.accept(0, CLIENT);
        rig.rounds(2);
        (1..usize::from(CELLS)).for_each(|cell| rig.freeze(cell, true));
        node(&rig).conn_reply_bytes_max.set(0);
        rig.send(0, CLIENT, &frame(command));
        rig.rounds(8);
        assert!(rig.written(0, CLIENT).is_empty(), "engagement: its legs are out");
        let most = node(&rig).conn_reply_bytes_max.get();
        assert_eq!(most, receivers * bound(CELLS) / 32, "gauge-short: {receivers} receivers");
    }
}

/// Two clients of one cell, each held at its own account, whose sends make room in the same pass:
/// each one's pump is woken, and both are answered whole.
#[test]
fn two_held_clients_are_each_woken_by_their_own_sends() {
    const GETS: usize = 64;
    let mut rig = Rig::new(1);
    rig.accept(0, CLIENT);
    let want = set_value(&mut rig, 0, CLIENT, b"big", b'x').repeat(GETS);
    rig.accept(0, OTHER);
    let clients = [CLIENT, OTHER].map(|fd| (fd, rig.written(0, fd).len()));
    for (fd, _) in clients {
        rig.hold_sends(0, fd, true);
        rig.send(0, fd, &frame(&[b"GET", b"big"]).repeat(GETS));
    }
    (0..8).for_each(|_| round_within(&mut rig, 1));
    assert_eq!(node(&rig).conn_reply_holds.get(), 2, "engagement: each pump holds a command");
    clients.iter().for_each(|&(fd, _)| rig.hold_sends(0, fd, false));
    let owed = |rig: &Rig| {
        clients.iter().any(|&(fd, before)| rig.written(0, fd).len() < before + want.len())
    };
    let mut rounds = 0;
    while owed(&rig) {
        assert!(rounds < ROUNDS_MAX, "reply-stalled: a reading client's pump was not woken");
        round_within(&mut rig, 1);
        rounds += 1;
    }
    for (fd, before) in clients {
        assert!(rig.written(0, fd)[before..] == want[..], "reply-order: {fd} reads its own");
    }
}

/// A message to a subscriber whose own replies fill its account is written at once, whatever it
/// has not read, and takes no room from them; its later commands wait for its replies to leave.
/// Once it reads, every reply and every message is there, each in its order. Past its output limit
/// it is closed.
#[test]
fn a_message_to_a_full_subscriber_is_written_at_once() {
    const GETS: usize = 64;
    const MESSAGES: usize = 40;
    let mut rig = Rig::new(1);
    rig.accept(0, CLIENT);
    let reply = set_value(&mut rig, 0, CLIENT, b"big", b'x');
    rig.send(0, CLIENT, &[frame(&[b"HELLO", b"3"]), frame(&[b"SUBSCRIBE", b"news"])].concat());
    rig.rounds(4);
    let before = rig.written(0, CLIENT).len();
    rig.hold_sends(0, CLIENT, true);
    rig.send(0, CLIENT, &frame(&[b"GET", b"big"]).repeat(GETS));
    for _ in 0..8 {
        round_within(&mut rig, 1);
    }
    assert_eq!(node(&rig).conn_reply_holds.get(), 1, "subscriber-unpaced: by its own replies");
    let message = vec![b'm'; 9_000];
    rig.accept(0, OTHER);
    for _ in 0..MESSAGES {
        send_whole(&mut rig, 0, OTHER, &frame(&[b"PUBLISH", b"news", &message]));
    }
    rig.rounds(2);
    assert_eq!(rig.written(0, OTHER), b":1\r\n".repeat(MESSAGES));
    let walked = rig.cells[0].plane.conn_reply_bytes_for_sim();
    assert!(walked > bound(1), "push-paced: {walked} B held with every message sent");
    rig.hold_sends(0, CLIENT, false);
    let push = [&b">3\r\n$7\r\nmessage\r\n$4\r\nnews\r\n$9000\r\n"[..], &message, b"\r\n"].concat();
    let owed = before + GETS * reply.len() + MESSAGES * push.len();
    let mut rounds = 0;
    while rig.written(0, CLIENT).len() < owed {
        assert!(rounds < ROUNDS_MAX, "reply-stalled: a reading subscriber is unanswered");
        rig.rounds(1);
        rounds += 1;
    }
    let read = rig.written(0, CLIENT).split_off(before);
    let pushes = push.repeat(MESSAGES);
    let at = read.windows(8).position(|at| at == &push[..8]).expect("a message");
    assert!(at < GETS * reply.len(), "engagement: replies were held behind the messages");
    let want = [&reply.repeat(at / reply.len())[..], &pushes].concat();
    assert!(read.starts_with(&want), "reply-order: the messages follow the replies made before");
    assert!(read[want.len()..] == reply.repeat(GETS - at / reply.len()), "reply-order: the held");
    limit_subscribers(&mut rig, 3 << 20);
    rig.hold_sends(0, CLIENT, true);
    let mut published = 0;
    while !rig.closed(0).contains(&CLIENT) {
        assert!(published < 600, "output-limit: {published} messages unread");
        send_whole(&mut rig, 0, OTHER, &frame(&[b"PUBLISH", b"news", &message]));
        published += 1;
    }
    assert!(published * push.len() > 3 << 20, "output-limit: closed after {published} messages");
    assert_eq!(node(&rig).cob_disconnections.get(), 1);
}

/// A publisher's own frames give back what they were charged as they follow their publish's count:
/// its pump parks owing its account nothing, which the park asserts. They follow it whoever
/// published before: a client with no subscription here.
#[test]
fn a_publishers_own_frames_leave_its_account() {
    let mut rig = Rig::new(1);
    [CLIENT, OTHER].into_iter().for_each(|fd| rig.accept(0, fd));
    rig.send(0, CLIENT, &[frame(&[b"HELLO", b"3"]), frame(&[b"SUBSCRIBE", b"news"])].concat());
    rig.rounds(4);
    rig.send(0, OTHER, &frame(&[b"PUBLISH", b"news", b"hi"]));
    rig.rounds(4);
    let before = rig.written(0, CLIENT).len();
    rig.send(0, CLIENT, &frame(&[b"PUBLISH", b"news", b"hi"]).repeat(3));
    rig.rounds(4);
    let own = b":1\r\n>3\r\n$7\r\nmessage\r\n$4\r\nnews\r\n$2\r\nhi\r\n";
    assert_eq!(rig.written(0, CLIENT)[before..], own.repeat(3));
}

/// The subscriber's own replies unread up to its account: `PING`s of [`VALUE`] bytes until no
/// receiver fits. What it is owed for them. None waits, whatever its messages hold.
fn fill_replies(rig: &mut Rig, proto: &[u8]) -> Vec<u8> {
    let argument = [b'q'; VALUE];
    let head: &[u8] = if proto == b"3" { b"" } else { b"*2\r\n$4\r\npong\r\n" };
    let pong = [head, format!("${VALUE}\r\n").as_bytes(), &argument, b"\r\n"].concat();
    let (holds, mut owed) = (node(rig).conn_reply_holds.get(), Vec::new());
    while client_fits(rig) {
        send_whole(rig, 0, CLIENT, &frame(&[b"PING", &argument]));
        rig.rounds(1);
        owed.extend_from_slice(&pong);
        assert!(owed.len() < 4 << 20, "subscriber-unpaced: {} B of replies unread", owed.len());
    }
    assert_eq!(node(rig).conn_reply_holds.get(), holds, "subscriber-held: a PING with room");
    assert!(owed.len() > 1 << 20, "engagement: {} B of replies", owed.len());
    owed
}

/// Whether [`CLIENT`]'s account has room for a command.
fn client_fits(rig: &Rig) -> bool {
    let mut fits = false;
    rig.cells[0].plane.shared.conns.borrow_mut().for_each_mut(|conn| {
        let link = conn.link_mut().filter(|link| link.fd == CLIENT);
        fits |= link.is_some_and(|link| link.replies().fits(Wants::ONE));
    });
    fits
}

/// The messages [`unread_subscriber`] is sent, past the account's bound by themselves.
const MESSAGES: usize = 240;

/// A message of `news`, as its publisher sends it.
fn publish_news() -> Vec<u8> {
    frame(&[b"PUBLISH", b"news", &[b'm'; 10_000]])
}

/// A client of cell 0 on a node of `cells` that subscribed `news` and reads none of [`MESSAGES`]
/// messages: the rig, the bytes it was written before them, and what it is owed for them.
fn unread_subscriber(cells: u16, proto: &[u8]) -> (Rig, usize, Vec<u8>) {
    let mut rig = Rig::new(cells);
    rig.accept(0, CLIENT);
    rig.send(0, CLIENT, &[frame(&[b"HELLO", proto]), frame(&[b"SUBSCRIBE", b"news"])].concat());
    rig.rounds(8);
    let before = rig.written(0, CLIENT).len();
    rig.hold_sends(0, CLIENT, true);
    rig.accept(0, OTHER);
    (0..MESSAGES).for_each(|_| send_whole(&mut rig, 0, OTHER, &publish_news()));
    rig.rounds(8);
    assert_eq!(rig.written(0, OTHER), b":1\r\n".repeat(MESSAGES), "each message was counted");
    let walked = rig.cells[0].plane.conn_reply_bytes_for_sim();
    assert!(walked > bound(cells), "engagement: the messages pass the account, {walked} B");
    let kind: &[u8] = if proto == b"3" { b">3" } else { b"*3" };
    let head = b"\r\n$7\r\nmessage\r\n$4\r\nnews\r\n$10000\r\n";
    let push = [kind, head, &[b'm'; 10_000], b"\r\n"].concat();
    (rig, before, push.repeat(MESSAGES))
}

/// The subscriber reads again: what it is written past `before`.
fn read_on(rig: &mut Rig, before: usize) -> Vec<u8> {
    rig.hold_sends(0, CLIENT, false);
    rig.rounds(ROUNDS_MAX);
    rig.written(0, CLIENT).split_off(before)
}

/// A subscriber's `UNSUBSCRIBE` and its `QUIT` run whatever its unread messages hold: they would
/// wait for room the messages they end go on taking. No later message is written, and the
/// confirmation follows the messages before it. Behind its own unread replies each waits, and it
/// still receives until its turn.
#[test]
fn a_subscriber_ends_its_messages_and_waits_for_its_replies_alone() {
    let ended = b"*3\r\n$11\r\nunsubscribe\r\n$4\r\nnews\r\n:0\r\n";
    for (end, answer, counted) in [
        (frame(&[b"UNSUBSCRIBE", b"news"]), &ended[..], b":0\r\n"),
        (frame(&[b"QUIT"]), b"+OK\r\n", b":1\r\n"),
    ] {
        for full in [false, true] {
            let (mut rig, before, messages) = unread_subscriber(1, b"2");
            let replies = if full { fill_replies(&mut rig, b"2") } else { Vec::new() };
            rig.send(0, CLIENT, &end);
            rig.rounds(4);
            let holds = node(&rig).conn_reply_holds.get();
            assert_eq!(holds, u64::from(full), "subscriber-held: replies unread: {full}");
            let told = rig.written(0, OTHER).len();
            send_whole(&mut rig, 0, OTHER, &publish_news());
            rig.rounds(2);
            let told = &rig.written(0, OTHER)[told..];
            let later = if full { &messages[..messages.len() / MESSAGES] } else { &[] };
            assert_eq!(told, if full { b":1\r\n" } else { counted }, "replies unread: {full}");
            let read = read_on(&mut rig, before);
            let want = [&messages[..], &replies, later, answer].concat();
            assert!(read == want, "subscriber-held: {} B read of {}", read.len(), want.len());
        }
    }
}

/// A subscriber's `PING` and `QUIT` queued behind a `SUBSCRIBE` the pump runs, on a node of
/// cells, wait for no room its messages take, and the `SUBSCRIBE` waits for its own unread
/// replies. The message published after the `QUIT` ran is not written, and each command is
/// answered in its place, as its mode has it.
#[test]
fn a_subscribers_queued_commands_wait_for_its_replies_alone() {
    for full in [false, true] {
        queued_behind_a_subscribe(full, b"3", b">", b"+PONG\r\n");
        queued_behind_a_subscribe(full, b"2", b"*", b"*2\r\n$4\r\npong\r\n$0\r\n\r\n");
    }
}

fn queued_behind_a_subscribe(full: bool, proto: &[u8], push: &[u8], pong: &[u8]) {
    let (mut rig, before, messages) = unread_subscriber(2, proto);
    let replies = if full { fill_replies(&mut rig, proto) } else { Vec::new() };
    let feed = [frame(&[b"SUBSCRIBE", b"more"]), frame(&[b"PING"]), frame(&[b"QUIT"])].concat();
    rig.send(0, CLIENT, &feed);
    rig.rounds(8);
    let holds = node(&rig).conn_reply_holds.get();
    assert_eq!(holds, u64::from(full), "subscriber-held: replies unread: {full}");
    send_whole(&mut rig, 0, OTHER, &publish_news());
    rig.rounds(8);
    let later = if full { &messages[..messages.len() / MESSAGES] } else { &[] };
    let confirmed = b"3\r\n$9\r\nsubscribe\r\n$4\r\nmore\r\n:2\r\n";
    let want = [&messages[..], &replies, later, push, confirmed, pong, b"+OK\r\n"].concat();
    let read = read_on(&mut rig, before);
    assert!(read == want, "subscriber-held: {} B read of {}", read.len(), want.len());
}

/// The confirmations of a `SUBSCRIBE` and of an `UNSUBSCRIBE` are replies, whatever messages stand
/// ahead of them unread: their bytes stand in the replies' columns (ADR-0249 D8), which hold a
/// subscriber's later commands.
#[test]
fn a_confirmation_behind_messages_stands_in_the_replies_columns() {
    let columns = |rig: &Rig| {
        let mut held = [0; 2];
        rig.cells[0].plane.conn_replies_for_sim(|conn| {
            let [whole, mixed, messages] = conn.columns;
            held = [held[0].max(whole + mixed), held[1].max(messages)];
        });
        held
    };
    let name = [b'n'; 9_000];
    for (cells, proto) in [(1, b"2"), (1, b"3"), (2, b"2"), (2, b"3")] {
        let (mut rig, ..) = unread_subscriber(cells, proto);
        let commands = [frame(&[b"SUBSCRIBE", &name]), frame(&[b"UNSUBSCRIBE", &name])];
        for (word, command) in ["its begin", "its end"].into_iter().zip(commands) {
            let leg = format!("{cells} cells, RESP{}, {word}", char::from(proto[0]));
            let [replies, messages] = columns(&rig);
            assert!(messages as u64 > bound(cells), "engagement: {leg}: {messages} B of messages");
            rig.send(0, CLIENT, &command);
            rig.rounds(8);
            let grown = columns(&rig)[0] - replies;
            assert!(grown >= name.len(), "confirmation-as-push: {leg}: {grown} B of replies more");
        }
    }
}

/// A client of the last cell, which writes the values a subscriber asks for.
const WRITER: RawFd = 102;

/// What a subscriber sends beside its messages: on RESP3 any command, a gather of 33 names and a
/// document over a chunk among them, which its owner streams; on RESP2 a command its mode refuses
/// and one no table has.
fn subscriber_commands(rig: &mut Rig, cells: u16, proto: &[u8]) -> Vec<u8> {
    if proto == b"2" {
        return [
            &[&b"GET"[..], b"k"][..],
            &[b"NOSUCH", b"k"],
            &[b"HELLO", b"3"],
            &[b"SELECT", b"1"],
        ]
        .map(frame)
        .concat();
    }
    let owner = cells - 1;
    let (key, doc) = (rig.key_on(owner, "k"), rig.key_on(owner, "doc"));
    let text = format!("[\"{}\"]", "d".repeat(2 * CHUNK));
    rig.accept(usize::from(owner), WRITER);
    send_whole(rig, usize::from(owner), WRITER, &frame(&[b"SET", &key, b"value"]));
    if cfg!(feature = "doc") {
        let set = frame(&[b"JSON.SET", &doc, b"$", text.as_bytes()]);
        send_whole(rig, usize::from(owner), WRITER, &set);
    }
    rig.rounds(2);
    let names: Vec<Vec<u8>> = (0..32).map(|i| format!("absent:{i}").into_bytes()).collect();
    let gather: Vec<&[u8]> =
        [&b"MGET"[..], &key].into_iter().chain(names.iter().map(Vec::as_slice)).collect();
    [
        &[&b"GET"[..], &key][..],
        &[b"HELLO", b"3"],
        &[b"SELECT", b"1"],
        &[b"GET", &key],
        &[b"SELECT", b"0"],
        &gather,
        &[b"NOSUCH", b"k"],
        &[b"JSON.GET", &doc],
        &[b"PING"],
    ]
    .map(frame)
    .concat()
}

/// What [`CLIENT`] read past `from`, without its messages.
fn answers(rig: &Rig, from: usize, message: &str) -> Vec<u8> {
    let read = rig.written(0, CLIENT).split_off(from);
    String::from_utf8(read).expect("ASCII").replace(message, "").into_bytes()
}

/// The client reads on, a message published each round, as 4 KiB of its backlog leave, until past
/// `from` it was answered `want`; the count published. Read in passes, since each copies it.
fn answered_under_messages(
    rig: &mut Rig,
    (publish, message): (&[u8], &str),
    (from, want): (usize, &[u8]),
    judge: impl Fn(&Rig),
) -> usize {
    let mut published = 0;
    while !answers(rig, from, message).starts_with(want) {
        assert!(published < 4_096, "subscriber-held: a reading subscriber is unanswered");
        for _ in 0..64 {
            rig.send(0, OTHER, publish);
            rig.rounds(1);
            published += 1;
            judge(rig);
        }
    }
    // The message cut at the last pass's end is read whole, and nothing follows the answers.
    rig.rounds(ROUNDS_MAX);
    let read = answers(rig, from, message);
    assert!(read == want, "{} B answered of {}", read.len(), want.len());
    published
}

/// A subscriber whose unread messages pass its account's bound, and come as fast as it reads
/// them: whatever it sends is answered, in order, as the same commands were before the messages,
/// and none waits for a message. Behind its own unread replies the same commands wait, and are
/// answered as it reads those, whatever comes meanwhile.
#[test]
fn a_subscriber_is_answered_whatever_its_messages_hold() {
    const PAYLOAD: [u8; 4_000] = [b'm'; 4_000];
    for (cells, proto) in [(1, b"3"), (4, b"3"), (1, b"2"), (4, b"2")] {
        let leg = format!("RESP{}, {cells} cells", char::from(proto[0]));
        let mut rig = Rig::new(cells);
        // The publisher's own cell owns it, so a message a round is counted and delivered.
        let channel = rig.key_on(0, "news");
        let pipeline = subscriber_commands(&mut rig, cells, proto);
        rig.accept(0, CLIENT);
        rig.send(
            0,
            CLIENT,
            &[frame(&[b"HELLO", proto]), frame(&[b"SUBSCRIBE", &channel])].concat(),
        );
        rig.rounds(8);
        let start = rig.written(0, CLIENT).len();
        rig.send(0, CLIENT, &pipeline);
        rig.rounds(256);
        let want = rig.written(0, CLIENT).split_off(start);
        // What is behind a stream waits for its entry, with messages as without.
        let entry_waits = node(&rig).conn_reply_holds.get();
        rig.hold_sends(0, CLIENT, true);
        rig.accept(0, OTHER);
        let publish = frame(&[b"PUBLISH", &channel, &PAYLOAD]);
        let held = |rig: &Rig| rig.cells[0].plane.conn_reply_bytes_for_sim();
        let mut published = 0;
        // Twice the bound: a block's capacity is up to twice the messages in it.
        while held(&rig) < 2 * bound(cells) {
            rig.send(0, OTHER, &publish);
            rig.rounds(1);
            published += 1;
        }
        rig.hold_sends(0, CLIENT, false);
        rig.send(0, CLIENT, &pipeline);
        let name = String::from_utf8_lossy(&channel);
        let message = format!(
            "{}3\r\n$7\r\nmessage\r\n${}\r\n{name}\r\n$4000\r\n{}\r\n",
            if proto == b"3" { '>' } else { '*' },
            channel.len(),
            "m".repeat(PAYLOAD.len()),
        );
        let from = start + want.len();
        published +=
            answered_under_messages(&mut rig, (&publish, &message), (from, &want), |rig| {
                let holds = node(rig).conn_reply_holds.get();
                assert!(holds <= 2 * entry_waits, "subscriber-held: {leg}: {holds} commands");
                assert!(
                    held(rig) > bound(cells),
                    "engagement: {leg}: the messages passed the bound"
                );
            });
        let read = rig.written(0, CLIENT).len() - start - 2 * want.len();
        assert_eq!(read, published * message.len(), "{leg}: every message is delivered");
        let (in_use, opened, _) = rig.cells[usize::from(cells) - 1].plane.reply_streams_for_sim();
        let streamed = cells > 1 && proto == b"3" && cfg!(feature = "doc");
        assert_eq!((in_use, opened), (0, 2 * u64::from(streamed)), "engagement: {leg}: streams");
        let from = rig.written(0, CLIENT).len();
        rig.hold_sends(0, CLIENT, true);
        let want = [fill_replies(&mut rig, proto), want].concat();
        let holds = node(&rig).conn_reply_holds.get();
        rig.send(0, CLIENT, &pipeline);
        rig.rounds(16);
        assert!(node(&rig).conn_reply_holds.get() > holds, "subscriber-unpaced: {leg}");
        rig.hold_sends(0, CLIENT, false);
        let _ = answered_under_messages(&mut rig, (&publish, &message), (from, &want), |_| {});
    }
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

/// `client-output-buffer-limit pubsub <hard> 0 0`, set through [`OTHER`].
fn limit_subscribers(rig: &mut Rig, hard: usize) {
    let before = rig.written(0, OTHER).len();
    let limits = format!("pubsub {hard} 0 0");
    let set = [&b"CONFIG"[..], b"SET", b"client-output-buffer-limit", limits.as_bytes()];
    rig.send(0, OTHER, &frame(&set));
    rig.rounds(4);
    assert_eq!(&rig.written(0, OTHER)[before..], b"+OK\r\n");
}

/// A subscriber that reads nothing and sends `PING`s is held at its account's bound (ADR-0249 D8)
/// and stays open: its replies never reach a `pubsub` limit above it. The messages that arrive meet
/// the limit beside them, and close it. One name of either kind makes it a subscriber.
#[test]
fn a_silent_subscriber_is_held_at_its_replies_and_closed_by_its_messages() {
    const HARD: usize = 3 << 20;
    const ARGUMENT: [u8; 3_000] = [b'p'; 3_000];
    for (cells, proto) in [(1, b"2"), (1, b"3"), (4, b"2"), (4, b"3")] {
        let begins = [frame(&[b"SUBSCRIBE", b"n"]), frame(&[b"PSUBSCRIBE", b"n"])];
        for (kind, begin) in ["a channel", "a pattern"].into_iter().zip(begins) {
            let leg = format!("{cells} cells, RESP{}, {kind}", char::from(proto[0]));
            let mut rig = Rig::new(cells);
            rig.accept(0, OTHER);
            limit_subscribers(&mut rig, HARD);
            rig.accept(0, CLIENT);
            rig.send(0, CLIENT, &[frame(&[b"HELLO", proto]), begin].concat());
            rig.rounds(8);
            rig.hold_sends(0, CLIENT, true);
            let mut sent = 0;
            while node(&rig).conn_reply_holds.get() == 0 {
                assert!(sent * ARGUMENT.len() < HARD, "subscriber-unpaced: {leg}: {sent} PINGs");
                rig.send(0, CLIENT, &frame(&[b"PING", &ARGUMENT]));
                round_within(&mut rig, cells);
                sent += 1;
            }
            rig.send(0, CLIENT, &frame(&[b"PING"]));
            (0..64).for_each(|_| round_within(&mut rig, cells));
            assert!(!rig.closed(0).contains(&CLIENT), "{leg}: closed with no message unread");
            let mut published = 0;
            while !rig.closed(0).contains(&CLIENT) {
                assert!(published * ARGUMENT.len() < HARD, "subscriber-unbounded: {leg}");
                rig.send(0, OTHER, &frame(&[b"PUBLISH", b"n", &ARGUMENT]));
                rig.rounds(1);
                published += 1;
            }
            let least = HARD - usize::try_from(bound(cells)).expect("a usize");
            assert!(published * ARGUMENT.len() > least, "{leg}: closed at {published} messages");
        }
    }
}

/// An output limit that closes a subscriber between two slices of its own bare form, whose
/// confirmations passed it: the close's names fall and end, no list keeps one and the slot vacates
/// (ADR-0248 D1, ADR-0249 D10).
#[test]
fn a_limits_close_between_two_slices_leaves_nothing_behind() {
    const NAMES: usize = 5_000;
    for cells in [1, 4] {
        let mut rig = Rig::new(cells);
        rig.accept(0, OTHER);
        rig.accept(0, CLIENT);
        let names: Vec<Vec<u8>> = (0..NAMES).map(|at| format!("n:{at:06}").into_bytes()).collect();
        for part in names.chunks(100) {
            let words: Vec<&[u8]> =
                [&b"SUBSCRIBE"[..]].into_iter().chain(part.iter().map(Vec::as_slice)).collect();
            rig.send(0, CLIENT, &frame(&words));
            rig.rounds(4);
        }
        rig.rounds(ROUNDS_MAX / 4);
        limit_subscribers(&mut rig, 64 * 1_024);
        rig.hold_sends(0, CLIENT, true);
        let held = |rig: &Rig| {
            let mut held = Vec::new();
            rig.cells[0].plane.shared.conns.borrow_mut().for_each_mut(|conn| {
                held.push(conn.cx.subscriptions.names(SubKind::Channel).len());
            });
            held
        };
        assert_eq!(held(&rig), [0, NAMES], "{cells} cells");
        rig.send(0, CLIENT, &frame(&[b"UNSUBSCRIBE"]));
        let mut rounds = 0;
        while !rig.closed(0).contains(&CLIENT) {
            assert!(rounds < 64, "{cells} cells: the limit closes it");
            rig.rounds(1);
            rounds += 1;
        }
        let left = held(&rig).get(1).copied().unwrap_or(0);
        assert!(left > 0 && left < NAMES, "engagement: {cells} cells: {left} names at the close");
        // A slice a turn, each behind the acks of the one before it.
        let mut rounds = 0;
        while held(&rig) != [0] {
            assert!(rounds < 512, "{cells} cells: the slot vacates: {:?} names held", held(&rig));
            rig.rounds(1);
            rounds += 1;
        }
        for (cell, at) in rig.cells.iter().enumerate() {
            let bytes = at.plane.shared.pubsub.borrow().state_bytes();
            assert_eq!(bytes, 0, "subs-left: {cells} cells: cell {cell}");
        }
    }
}

/// A reply past a chunk that no stream carries, an `MGET`'s of values on the other cell, is more
/// than the receiver it was promised: the most a connection was charged holds it as it enters.
#[test]
fn a_gathered_reply_past_a_chunk_is_charged_as_it_enters() {
    let mut rig = Rig::new(2);
    let keys = ["a", "b", "c", "d"].map(|name| rig.key_on(1, name));
    rig.accept(1, WRITER);
    for key in &keys {
        send_whole(&mut rig, 1, WRITER, &frame(&[b"SET", key, &[b'v'; 40_000]]));
    }
    rig.accept(0, CLIENT);
    rig.hold_sends(0, CLIENT, true);
    let [a, b, c, d] = &keys;
    rig.send(0, CLIENT, &frame(&[b"MGET", a, b, c, d]));
    rig.rounds(32);
    let held = rig.cells[0].plane.conn_reply_bytes_for_sim();
    let most = node(&rig).conn_reply_bytes_max.get();
    assert!(held >= 160_000, "engagement: the reply stands in the output: {held} B");
    assert!(held <= most, "reply-uncharged: {held} B held, {most} B charged at the most");
}

/// A stream a subscriber opens behind messages past the account's bound: its receiver holds a
/// chunk, so it is charged one, and the messages are no part of the charge (ADR-0249 D8).
#[cfg(feature = "doc")]
#[test]
fn a_subscribers_receiver_is_charged_beside_its_messages() {
    const CELLS: u16 = 4;
    let mut rig = Rig::new(CELLS);
    let (channel, doc) = (rig.key_on(0, "news"), rig.key_on(CELLS - 1, "doc"));
    let text = format!("[\"{}\"]", "d".repeat(2 * CHUNK));
    rig.accept(usize::from(CELLS - 1), WRITER);
    let set = frame(&[b"JSON.SET", &doc, b"$", text.as_bytes()]);
    send_whole(&mut rig, usize::from(CELLS - 1), WRITER, &set);
    rig.accept(0, CLIENT);
    rig.accept(0, OTHER);
    rig.send(0, CLIENT, &[frame(&[b"HELLO", b"3"]), frame(&[b"SUBSCRIBE", &channel])].concat());
    rig.rounds(8);
    rig.hold_sends(0, CLIENT, true);
    let walked = |rig: &Rig| rig.cells[0].plane.conn_reply_bytes_for_sim();
    while walked(&rig) <= bound(CELLS) {
        rig.send(0, OTHER, &frame(&[b"PUBLISH", &channel, &[b'm'; 4_000]]));
        rig.rounds(1);
    }
    let (messages, most) = (walked(&rig), |rig: &Rig| node(rig).conn_reply_bytes_max.get());
    assert!(most(&rig) < messages, "push-charged: {} B with no reply unread", most(&rig));
    rig.send(0, CLIENT, &frame(&[b"JSON.GET", &doc]));
    let mut opened = false;
    for _ in 0..16 {
        rig.rounds(1);
        let (mut replies, most) = (0, most(&rig));
        rig.cells[0].plane.conn_replies_for_sim(|conn| {
            let [whole, mixed, _] = conn.columns;
            replies = replies.max((whole + mixed + conn.receivers) as u64);
        });
        assert!(replies <= most, "reply-uncharged: {replies} B held, {most} B charged");
        assert!(most <= bound(CELLS), "push-charged: {most} B, past the bound");
        opened |= replies >= CHUNK as u64;
    }
    assert!(opened, "engagement: the stream's receiver stood beside the messages");
}

/// A subscriber's staged commands wait for no message (ADR-0249 D8): behind unread messages past
/// its account's bound three `GET`s of one feed run through PARSE's stage. Behind its own unread
/// replies none is staged. Each is answered in order.
#[test]
fn a_subscribers_staged_commands_run_behind_its_messages() {
    let mut rig = Rig::new(1);
    rig.cells[0].plane.shared.parse_prefetch.set(true);
    rig.accept(0, OTHER);
    send_whole(&mut rig, 0, OTHER, &frame(&[b"SET", b"k", b"small"]));
    rig.accept(0, CLIENT);
    rig.send(0, CLIENT, &[frame(&[b"HELLO", b"3"]), frame(&[b"SUBSCRIBE", b"news"])].concat());
    rig.rounds(4);
    let before = rig.written(0, CLIENT).len();
    rig.hold_sends(0, CLIENT, true);
    while rig.cells[0].plane.conn_reply_bytes_for_sim() <= bound(1) {
        rig.send(0, OTHER, &frame(&[b"PUBLISH", b"news", &[b'm'; 4_000]]));
        rig.rounds(1);
    }
    let gets = |rig: &mut Rig| {
        let staged = rig.cells[0].plane.parse_stage_commands();
        rig.send(0, CLIENT, &frame(&[b"GET", b"k"]).repeat(3));
        rig.rounds(2);
        rig.cells[0].plane.parse_stage_commands() - staged
    };
    assert_eq!(gets(&mut rig), 3, "subscriber-held: its commands wait behind messages");
    let replies = fill_replies(&mut rig, b"3");
    assert_eq!(gets(&mut rig), 0, "subscriber-unpaced: a command ran past its own replies");
    rig.hold_sends(0, CLIENT, false);
    let answers = b"$5\r\nsmall\r\n".repeat(3);
    let want = [&answers[..], &replies, &answers].concat();
    let mut rounds = 0;
    while !rig.written(0, CLIENT)[before..].ends_with(&want) {
        assert!(rounds < 4_096, "reply-order: the replies are not behind the messages");
        rig.rounds(1);
        rounds += 1;
    }
}

/// Subscribes [`CLIENT`], on RESP3, to `count` patterns that `channel` matches.
fn match_channel(rig: &mut Rig, channel: &[u8], count: usize) {
    let patterns: Vec<Vec<u8>> =
        (1..=count).map(|stars| [channel, &b"*".repeat(stars)].concat()).collect();
    let words = [&b"PSUBSCRIBE"[..]].into_iter().chain(patterns.iter().map(Vec::as_slice));
    rig.accept(0, CLIENT);
    let begin = frame(&words.collect::<Vec<_>>());
    rig.send(0, CLIENT, &[frame(&[b"HELLO", b"3"]), begin].concat());
    rig.rounds(8);
    rig.hold_sends(0, CLIENT, true);
}

/// A publisher that is its own subscriber and reads nothing: its pipeline's own frames wait behind
/// a streamed reply it does not read, and are judged as they are held (ADR-0249 D10), so they close
/// it at its limit and one frame with none of them in its output.
#[cfg(feature = "doc")]
#[test]
fn a_publishers_waiting_frames_close_it_at_its_limit() {
    const CELLS: u16 = 2;
    const HARD: usize = 2 * CHUNK;
    const PATTERNS: usize = 64;
    const PUBLISHES: usize = 16;
    for owner in 0..CELLS {
        let mut rig = Rig::new(CELLS);
        let (channel, doc) = (rig.key_on(owner, "news"), rig.key_on(1, "doc"));
        let text = format!("[\"{}\"]", "d".repeat(2 * CHUNK));
        rig.accept(1, WRITER);
        let set = frame(&[b"JSON.SET", &doc, b"$", text.as_bytes()]);
        send_whole(&mut rig, 1, WRITER, &set);
        rig.accept(0, OTHER);
        limit_subscribers(&mut rig, HARD);
        match_channel(&mut rig, &channel, PATTERNS);
        let publishes = frame(&[b"PUBLISH", &channel, &[b'm'; 200]]).repeat(PUBLISHES);
        rig.send(0, CLIENT, &[frame(&[b"JSON.GET", &doc]), publishes].concat());
        let mut rounds = 0;
        while !rig.closed(0).contains(&CLIENT) {
            assert!(rounds < 64, "own-unjudged: owner {owner}: a client past its limit is open");
            rig.cells[0].plane.conn_replies_for_sim(|conn| {
                assert_eq!(conn.columns[1], 0, "engagement: none of its frames is in the output");
            });
            rig.rounds(1);
            rounds += 1;
        }
        let most = usize::try_from(node(&rig).conn_output_unsent_bytes_max.get()).expect("a usize");
        assert!(most > HARD, "engagement: owner {owner}: {most} B unread");
        assert!(most <= HARD + 400, "own-unjudged: owner {owner}: {most} B unread");
        assert_eq!(node(&rig).cob_disconnections.get(), 1, "owner {owner}");
    }
}

/// A publish whose channel matches eight patterns of its own client is written frame by frame, each
/// judged (ADR-0249 D10): the client is owed its limit and one frame, whatever it matches, whoever
/// owns the channel, and every pattern counts as a receiver.
#[test]
fn a_publisher_of_eight_patterns_is_owed_its_limit_and_one_frame() {
    const PATTERNS: usize = 8;
    const MESSAGE: usize = 100_000;
    const HARD: usize = 350_000;
    for (cells, owner) in [(1, 0), (2, 0), (2, 1)] {
        let mut rig = Rig::new(cells);
        let channel = rig.key_on(owner, "news");
        rig.accept(0, OTHER);
        limit_subscribers(&mut rig, HARD);
        match_channel(&mut rig, &channel, PATTERNS);
        let publish = frame(&[b"PUBLISH", &channel, &[b'm'; MESSAGE]]);
        send_whole(&mut rig, 0, CLIENT, &publish);
        rig.rounds(8);
        let leg = format!("{cells} cells, the owner {owner}");
        let most = usize::try_from(node(&rig).conn_output_unsent_bytes_max.get()).expect("a usize");
        assert!(most > HARD, "engagement: {leg}: {most} B unread");
        assert!(most <= HARD + MESSAGE + 100, "own-judged-whole: {leg}: {most} B unread");
        let written = HARD / MESSAGE + 1;
        let dropped = node(&rig).flushing_deliveries_dropped.get();
        assert_eq!(dropped, (PATTERNS - written) as u64, "own-judged-whole: {leg}");
        assert_eq!(node(&rig).pubsub_delivered.get(), PATTERNS as u64, "{leg}: each is counted");
        assert!(rig.closed(0).contains(&CLIENT), "{leg}: the sweep closes it");
    }
}

/// One publish's frames are judged each by its own receiver (ADR-0249 D10): of two subscribers that
/// read nothing, the one two of its names matched passes the limit and closes, the frame before
/// its last written to the other, which stays. `INFO` has the most the judge read.
#[test]
fn an_output_limit_closes_the_subscriber_it_judged() {
    const MESSAGE: usize = 100 << 10;
    let mut rig = Rig::new(1);
    rig.accept(0, OTHER);
    limit_subscribers(&mut rig, MESSAGE + (MESSAGE >> 1));
    rig.accept(0, CLIENT);
    let begin = [frame(&[b"SUBSCRIBE", b"n"]), frame(&[b"PSUBSCRIBE", b"n*"])].concat();
    rig.send(0, CLIENT, &begin);
    rig.accept(0, WRITER);
    rig.send(0, WRITER, &frame(&[b"SUBSCRIBE", b"n"]));
    rig.rounds(8);
    [CLIENT, WRITER].into_iter().for_each(|fd| rig.hold_sends(0, fd, true));
    send_whole(&mut rig, 0, OTHER, &frame(&[b"PUBLISH", b"n", &[b'm'; MESSAGE]]));
    rig.rounds(8);
    assert!(rig.closed(0).contains(&CLIENT), "the subscriber past its limit is open");
    assert!(!rig.closed(0).contains(&WRITER), "a subscriber under its limit is closed");
    assert_eq!(node(&rig).cob_disconnections.get(), 1);
    let most = node(&rig).conn_output_unsent_bytes_max.get();
    assert!(most > 2 * MESSAGE as u64, "engagement: {most} B unread");
    let before = rig.written(0, OTHER).len();
    rig.send(0, OTHER, &frame(&[b"INFO", b"tripwires"]));
    rig.rounds(8);
    let info = String::from_utf8_lossy(&rig.written(0, OTHER)[before..]).into_owned();
    let row = format!("\r\nconn_output_unsent_bytes_max:{most}\r\n");
    assert!(info.contains(&row), "the gauge's row is not in INFO: {info}");
}

/// Under a `pubsub` class with neither limit a silent subscriber is closed at [`PUSH_BYTES_MAX`]
/// and a frame (ADR-0249 D10), by the message that passes it, and by the sweep where its class
/// lost its limits behind that message.
#[test]
fn a_silent_subscriber_with_no_limit_is_closed_at_the_engines() {
    const PATTERNS: usize = 16;
    const MESSAGE: usize = 512 << 10;
    let max = usize::try_from(crate::limits::PUSH_BYTES_MAX).expect("a usize");
    for raised in [false, true] {
        let mut rig = Rig::new(1);
        rig.accept(0, OTHER);
        limit_subscribers(&mut rig, if raised { 2 * max } else { 0 });
        match_channel(&mut rig, b"news", PATTERNS);
        for _ in 0..=max / (PATTERNS * MESSAGE) {
            let publish = frame(&[b"PUBLISH", b"news", &[b'm'; MESSAGE]]);
            send_whole(&mut rig, 0, OTHER, &publish);
            rig.rounds(2);
        }
        let most = usize::try_from(node(&rig).conn_output_unsent_bytes_max.get()).expect("a usize");
        assert!(most > max, "engagement: {most} B unread");
        if raised {
            assert!(!rig.closed(0).contains(&CLIENT), "engagement: under its own limit");
            limit_subscribers(&mut rig, 0);
        } else {
            assert!(most <= max + MESSAGE + 100, "push-bytes-max-unread: {most} B unread");
        }
        rig.rounds(8);
        assert!(rig.closed(0).contains(&CLIENT), "push-bytes-max-unread: it is open");
        assert_eq!(node(&rig).cob_disconnections.get(), 1);
    }
}

/// A pipeline of more staged commands than the account has receivers, each reply a few bytes, is
/// never held: a spent run's receivers leave as its stage executes, before the next is promised
/// (ADR-0249 D8).
#[test]
fn a_stage_past_one_run_is_never_held() {
    const GETS: usize = 512;
    let mut rig = Rig::new(1);
    rig.cells[0].plane.shared.parse_prefetch.set(true);
    rig.accept(0, CLIENT);
    let staged = rig.cells[0].plane.parse_stage_commands();
    rig.send(0, CLIENT, &frame(&[b"GET", b"absent"]).repeat(GETS));
    rig.rounds(8);
    assert_eq!(rig.written(0, CLIENT), b"$-1\r\n".repeat(GETS));
    let staged = rig.cells[0].plane.parse_stage_commands() - staged;
    assert_eq!(staged, GETS as u64, "engagement: each runs in PARSE's stage");
    assert_eq!(node(&rig).conn_reply_holds.get(), 0, "a stage's run held the next");
}

/// Commands reaped with their client's reset run through PARSE's stage, their replies dropped
/// (ADR-0196 D2, ADR-0249 D10): both writes stand, and nothing is written to the client.
#[test]
fn staged_commands_reaped_with_a_reset_run_unanswered() {
    let mut rig = Rig::new(1);
    rig.cells[0].plane.shared.parse_prefetch.set(true);
    rig.accept(0, CLIENT);
    rig.accept(0, OTHER);
    let staged = rig.cells[0].plane.parse_stage_commands();
    rig.send(0, CLIENT, &[frame(&[b"SET", b"n", b"1"]), frame(&[b"INCR", b"n"])].concat());
    rig.reset(0, CLIENT);
    rig.rounds(8);
    let staged = rig.cells[0].plane.parse_stage_commands() - staged;
    assert_eq!(staged, 2, "engagement: both commands were staged");
    assert!(rig.closed(0).contains(&CLIENT), "engagement: the client's reset closed it");
    assert!(rig.written(0, CLIENT).is_empty(), "a reset client is answered nothing");
    send_whole(&mut rig, 0, OTHER, &frame(&[b"GET", b"n"]));
    rig.rounds(2);
    assert_eq!(rig.written(0, OTHER), b"$1\r\n2\r\n", "staged-write-lost: reaped, never run");
}

/// One command as the observer heard it: its connection, its words and its reply.
type Heard = (ExecOrigin, Vec<Vec<u8>>, Vec<u8>);

/// An observer that keeps every command its cell executed.
#[derive(Default)]
struct Listener(Vec<Heard>);

impl PlaneObserver for Listener {
    const READS_RETAINED: bool = false;

    fn on_execute(
        &mut self,
        cell: CellId,
        origin: ExecOrigin,
        _: ExecScope,
        argv: &[&[u8]],
        reply: &[u8],
        _: Nanos,
    ) {
        assert_eq!(cell, CellId(0), "the one cell");
        self.0.push((origin, argv.iter().map(|word| word.to_vec()).collect(), reply.to_vec()));
    }

    fn on_stream(&mut self, _: CellId, _: StreamEvent<'_>) {}
}

/// A replay oracle hears a staged command as it hears an inline one: once, in the order it ran,
/// from its own connection, with its own words and reply. Two connections are open and two were
/// reset with their commands, whose replies no one is sent.
#[test]
fn a_staged_command_is_observed_as_an_inline_one() {
    const CLIENTS: [RawFd; 4] = [100, 101, 102, 103];
    let [inline, staged] = [false, true].map(|stage| {
        let mut rig = Rig::<Listener>::with_config(
            1,
            &[],
            inf_runtime::LoopConfig::default(),
            None,
            Route::Natural,
        );
        rig.cells[0].plane.shared.parse_prefetch.set(stage);
        CLIENTS.into_iter().for_each(|client| rig.accept(0, client));
        let before = rig.cells[0].plane.parse_stage_commands();
        for client in CLIENTS {
            let pipeline: [&[&[u8]]; 4] =
                [&[b"INCR", b"n"], &[b"GET", b"n"], &[b"SELECT", b"1"], &[b"INCR", b"n"]];
            rig.send(0, client, &pipeline.map(frame).concat());
        }
        CLIENTS[2..].iter().for_each(|&client| rig.reset(0, client));
        rig.rounds(8);
        let ran = rig.cells[0].plane.parse_stage_commands() - before;
        assert_eq!(ran, if stage { 12 } else { 0 }, "engagement: all but SELECT are staged");
        CLIENTS[2..].iter().for_each(|&client| assert!(rig.written(0, client).is_empty()));
        rig.cells[0].plane.shared.observer.get().0.clone()
    });
    let mut origins: Vec<ExecOrigin> = inline.iter().map(|heard| heard.0).collect();
    origins.dedup();
    assert_eq!((inline.len(), origins.len()), (16, 4), "each command, once, of its connection");
    assert_eq!(staged, inline, "observed-alike");
}

/// On 33 cells a gather wants its connection's whole account. A subscriber fed a message a round,
/// as fast as it reads or slower, is still answered each gather in its turn: what its messages
/// hold is none of the room one waits for (ADR-0249 D8).
#[test]
fn a_gather_of_the_whole_account_is_answered_under_messages() {
    const CELLS: u16 = 33;
    const GETS: usize = 6;
    for payload in [4_000, 100] {
        let mut rig = Rig::new(CELLS);
        let (channel, big) = (rig.key_on(0, "news"), rig.key_on(0, "big"));
        rig.accept(0, OTHER);
        let big_reply = set_value(&mut rig, 0, OTHER, &big, b'x');
        rig.accept(0, CLIENT);
        let subscribe = [frame(&[b"HELLO", b"3"]), frame(&[b"SUBSCRIBE", &channel])].concat();
        rig.send(0, CLIENT, &subscribe);
        rig.rounds(8);
        let start = rig.written(0, CLIENT).len();
        let body = vec![b'm'; payload];
        let publish = frame(&[b"PUBLISH", &channel, &body]);
        rig.hold_sends(0, CLIENT, true);
        let lists = [frame(&[b"KEYS", b"*"]), frame(&[b"PUBSUB", b"CHANNELS"])].concat();
        rig.send(0, CLIENT, &[frame(&[b"GET", &big]).repeat(GETS), lists.repeat(2)].concat());
        for _ in 0..16 {
            rig.send(0, OTHER, &publish);
            rig.rounds(1);
        }
        assert_eq!(node(&rig).conn_reply_holds.get(), 1, "engagement: {payload} B: a gather waits");
        rig.hold_sends(0, CLIENT, false);
        let bulk = |v: &[u8]| [format!("${}\r\n", v.len()).as_bytes(), v, b"\r\n"].concat();
        let list = |name: &[u8]| [&b"*1\r\n"[..], &bulk(name)].concat();
        let answered = [list(&big), list(&channel)].concat();
        let want = [big_reply.repeat(GETS), answered.repeat(2)].concat();
        let push = [&b">3\r\n$7\r\nmessage\r\n"[..], &bulk(&channel), &bulk(&body)].concat();
        let message = String::from_utf8(push).expect("ASCII");
        answered_under_messages(&mut rig, (&publish, &message), (start, &want), |_| {});
    }
}

/// What moves while a gather is held is what it meets once it is dispatched again: the namespace
/// its client uses is dropped, and it answers what the same command sent after the drop does, as
/// the command behind it. A node that stops waits for the client's read, as for any reply, and the
/// queue behind the gather runs.
#[test]
fn a_held_gather_meets_the_node_it_is_dispatched_on() {
    const CELLS: u16 = 4;
    for (gather, dropped) in [(0, true), (1, true), (0, false)] {
        let leg = format!("gather {gather}, dropped: {dropped}");
        let mut rig = with_named(CELLS);
        rig.accept(0, CLIENT);
        let id = only_id(&rig);
        rig.accept(0, OTHER);
        [CLIENT, OTHER].into_iter().for_each(|fd| use_named(&mut rig, fd));
        let big = rig.key_on(0, "big");
        let big_reply = set_value(&mut rig, 0, CLIENT, &big, b'x');
        let keys: Vec<Vec<u8>> = (0..CELLS).map(|cell| rig.key_on(cell, "leg")).collect();
        let named = [&b"JSON.MGET"[..]].into_iter().chain(keys.iter().map(Vec::as_slice));
        let json_mget = frame(&named.chain([&b"$"[..]]).collect::<Vec<_>>());
        let gathers = [frame(&[b"KEYS", b"*"]), json_mget];
        let both = [&gathers[gather][..], &frame(&[b"GET", &big])].concat();
        let from = rig.written(0, CLIENT).len();
        let gets = fill_to(&mut rig, id, &big, 1);
        let holds = node(&rig).conn_reply_holds.get();
        rig.send(0, CLIENT, &both);
        rig.rounds(8);
        assert_eq!(node(&rig).conn_reply_holds.get(), holds + 1, "engagement: held: {leg}");
        for cell in rig.cells.iter().filter(|_| dropped) {
            cell.plane.shared.store.borrow_mut().ns_drop_uncataloged(b"named").expect("the drop");
        }
        let before = rig.written(0, OTHER).len();
        rig.send(0, OTHER, &both);
        rig.rounds(64);
        let unheld = rig.written(0, OTHER)[before..].to_vec();
        assert_eq!(unheld.starts_with(b"-"), dropped, "engagement: {leg}");
        if !dropped {
            rig.eof(0, OTHER);
            rig.cells.iter_mut().for_each(|cell| cell.plane.request_stop());
            rig.rounds(64);
            let stops = &rig.cells[0].plane;
            let phase = (stops.stop_phase(), stops.connections());
            assert_eq!(phase, (StopPhase::Draining, 1), "a reply is owed: {leg}");
        }
        rig.hold_sends(0, CLIENT, false);
        read_within(&mut rig, CELLS, from, &[&big_reply.repeat(gets)[..], &unheld].concat());
        if dropped {
            assert!(fits(&rig, id, 32), "receiver-kept: {leg}");
        } else {
            let quiet = rig.cells.iter().all(|cell| cell.plane.stop_phase() == StopPhase::Quiet);
            assert!(quiet && slots(&rig) == 0, "the stop ends: {leg}");
        }
    }
}
