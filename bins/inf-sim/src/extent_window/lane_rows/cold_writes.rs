//! A plain `SET` that finds its key's record cold leaves its pump for its
//! connection's lane to read it (ADR-0278 D9). The device withholds the tier
//! reads or the extents' barriers a test names, so each test states where a
//! command waits, and reads the wire.

use super::thin_copy::dead;
use super::*;

/// The lanes a cell has open for a read at most, and its lane tasks.
const READ_LANES: usize = 8;
const TASKS: usize = 16;
const NIL: &[u8] = b"$-1\r\n";

/// `count` keys of `stem`, the owner's on a node of `cells`, that are cold,
/// each so far from the next in its file that no read takes two.
fn cold_keys(rig: &mut Rig, cells: u16, stem: &str, count: usize) -> Vec<Vec<u8>> {
    const APART: usize = 5;
    let near = rig.users(OWNER, 1)[0];
    let keys: Vec<Vec<u8>> = (0..count).map(|n| owned_by(cells, OWNER, stem, n)).collect();
    for (n, key) in keys.iter().enumerate() {
        assert_eq!(rig.call(near, &[b"SET", key, b"old"]), OK);
        for m in 0..APART {
            let apart = owned_by(cells, OWNER, &format!("{stem}:{n}:apart"), m);
            assert_eq!(rig.call(near, &[b"SET", &apart, &[b'a'; 4000]]), OK);
        }
    }
    rig.make_cold(near, &keys);
    keys
}

/// Lanes opened to read at the owner, and writes that found none free.
fn lanes(rig: &Rig) -> (u64, u64) {
    (rig.owner(|node| node.read_lanes_opened.get()), rig.owner(|node| node.read_lanes_full.get()))
}

/// Eight cold writes wait for their reads, and a warm write of another
/// connection is answered beside each. The ninth finds no lane free: it reads
/// on its pump, which holds what stands behind it, as it did before.
#[test]
fn a_cold_write_holds_no_other_connection() {
    let mut rig = Rig::new(2, EVERYSEC, b"4kb", None);
    let cold = cold_keys(&mut rig, 2, "cold", READ_LANES + 1);
    let writers = rig.users(ORIGIN, READ_LANES + 1);
    let other = rig.users(ORIGIN, 1)[0];
    rig.withhold(None, Some(is_tier_file));
    for n in 0..READ_LANES {
        rig.send(writers[n], &[b"SET", &cold[n], b"new"]);
        rig.settle();
        rig.send(other, &[b"SET", &owned("warm", n), b"1"]);
        rig.until("read-held-the-pump", |rig| rig.clients[other].owed == 0);
        assert_eq!(rig.replies(other), [OK]);
    }
    assert_eq!(lanes(&rig), (READ_LANES as u64, 0));
    rig.send(writers[READ_LANES], &[b"SET", &cold[READ_LANES], b"new"]);
    rig.settle();
    rig.send(other, &[b"SET", &owned("warm", READ_LANES), b"1"]);
    rig.settle();
    assert_eq!(lanes(&rig), (READ_LANES as u64, 1), "a lane past the share");
    let owed: usize = writers.iter().map(|&writer| rig.clients[writer].owed).sum();
    assert_eq!((owed, rig.clients[other].owed), (READ_LANES + 1, 1), "VACUOUS: a read ended");
    rig.withhold(None, None);
    rig.drain();
    assert_eq!(rig.replies(other), [OK]);
    for (&writer, key) in writers.iter().zip(&cold) {
        assert_eq!(rig.replies(writer), [OK]);
        assert_eq!(rig.call(other, &[b"GET", key]), bulk(b"new"));
    }
    rig.finish();
}

/// One connection's pipeline behind a cold write, a blob write in it, answers
/// what it answers on a node of one cell, which has no pump.
#[test]
fn a_pipeline_round_a_cold_write_reads_as_on_one_cell() {
    let replies = |cells: u16| {
        let mut rig = Rig::new(cells, EVERYSEC, b"4kb", None);
        let cold = cold_keys(&mut rig, 2, "cold", 3);
        let (warm, large) = (owned("warm", 0), owned("large", 0));
        // Not the cell's first connection, whose number a send of none has too.
        let client = rig.users(usize::from(cells) - 1, 2)[1];
        assert_eq!(rig.call(client, &[b"SET", &large, &blob(b'1')]), OK);
        rig.withhold(None, Some(is_tier_file));
        rig.send(client, &[b"SET", &cold[0], b"new"]);
        rig.send(client, &[b"SET", &warm, b"1"]);
        rig.send(client, &[b"GET", &cold[0]]);
        rig.send(client, &[b"SET", &large, &blob(b'2')]);
        rig.send(client, &[b"GET", &large]);
        rig.send(client, &[b"DEL", &cold[1], &warm, &cold[2]]);
        rig.send(client, &[b"GET", &cold[1]]);
        rig.send(client, &[b"DBSIZE"]);
        rig.settle();
        if cells > 1 {
            assert_eq!(lanes(&rig), (1, 0), "VACUOUS: the write is on its pump");
            assert_eq!(rig.clients[client].replies.len(), 0, "VACUOUS: a read ended");
        }
        rig.withhold(None, None);
        rig.drain();
        let replies = rig.replies(client);
        rig.finish();
        replies
    };
    let one_cell = replies(1);
    let head: [&[u8]; 4] = [OK, OK, &bulk(b"new"), OK];
    assert_eq!(one_cell[..4], head, "one cell");
    assert_eq!(one_cell[5..7], [b":3\r\n".as_slice(), NIL], "one cell");
    assert!(replies(2) == one_cell, "the lane's replies are not one cell's");
}

/// Sixteen reads of a blob hold every task and the device never answers them. A
/// cold write opens no lane, which would wait in line behind them: it reads on
/// its pump and is answered.
#[test]
fn extents_hold_no_cold_write() {
    let mut rig = Rig::new(2, EVERYSEC, b"4kb", None);
    let cold = cold_keys(&mut rig, 2, "cold", 1);
    let readers = rig.users(ORIGIN, TASKS);
    let other = rig.users(ORIGIN, 1)[0];
    assert_eq!(rig.call(other, &[b"SET", &owned("b", 0), &blob(b'b')]), OK);
    rig.withhold(None, Some(is_extent));
    readers.iter().for_each(|&reader| rig.send(reader, &[b"GET", &owned("b", 0)]));
    rig.settle();
    rig.send(other, &[b"SET", &cold[0], b"new"]);
    rig.until("extent-held-a-cold-write", |rig| rig.clients[other].owed == 0);
    assert_eq!(lanes(&rig), (0, 1));
    assert!(readers.iter().all(|&r| rig.clients[r].owed == 1), "VACUOUS: a blob's read ended");
    rig.withhold(None, None);
    rig.drain();
    assert_eq!(rig.replies(other), [OK]);
    rig.finish();
}

/// Twice as many cold writes of one origin as may leave, whose reads never end:
/// the extents keep their tasks, and a blob write of a third cell is answered.
#[test]
fn reads_hold_no_blob_write() {
    const THIRD: usize = 2;
    let mut rig = Rig::new(3, EVERYSEC, b"4kb", None);
    let cold = cold_keys(&mut rig, 3, "cold", TASKS);
    let writers = rig.users(ORIGIN, TASKS);
    let other = rig.users(THIRD, 1)[0];
    rig.withhold(None, Some(is_tier_file));
    for (key, &writer) in cold.iter().zip(&writers) {
        rig.send(writer, &[b"SET", key, b"new"]);
    }
    rig.settle();
    rig.send(other, &[b"SET", &owned_by(3, OWNER, "b", 0), &blob(b'b')]);
    rig.until("read-held-an-extent", |rig| rig.clients[other].owed == 0);
    assert_eq!(lanes(&rig), (READ_LANES as u64, 1), "eight lanes, the ninth write on its pump");
    assert!(writers.iter().all(|&w| rig.clients[w].owed == 1), "VACUOUS: a read ended");
    rig.withhold(None, None);
    rig.drain();
    assert_eq!(rig.replies(other), [OK]);
    rig.finish();
}

/// A cold queue of one read at once and four behind it: one lane opens, the
/// pump has the queue's next, and none of twelve cold writes is refused.
#[test]
fn a_read_queue_of_one_refuses_no_cold_write() {
    const WRITERS: usize = 12;
    let mut rig = Rig::with_read_depth(EVERYSEC, b"1");
    let cold = cold_keys(&mut rig, 2, "cold", WRITERS);
    let writers = rig.users(ORIGIN, WRITERS);
    rig.withhold(None, Some(is_tier_file));
    for (key, &writer) in cold.iter().zip(&writers) {
        rig.send(writer, &[b"SET", key, b"new"]);
    }
    rig.settle();
    rig.withhold(None, None);
    rig.drain();
    for &writer in &writers {
        assert_eq!(rig.replies(writer), [OK], "cold-queue-filled");
    }
    let (opened, full) = lanes(&rig);
    assert!(opened > 0 && full > 0, "VACUOUS: {opened} lanes, {full} writes with none free");
    rig.finish();
}

/// Two connections write one cold key while its record is read for both, one
/// in a lane and the other in a lane or on their pump. The second effect
/// displaces what the first left, so the cold record dies once, whichever is
/// first, and the key reads as the last one left it.
#[test]
fn two_writes_of_one_cold_key_displace_it_once() {
    let mut rig = Rig::new(2, EVERYSEC, b"4kb", None);
    let cold = cold_keys(&mut rig, 2, "cold", 4);
    let [first, second] = rig.users(ORIGIN, 2)[..] else { unreachable!("two users") };
    let before = dead(&rig);
    assert_eq!(rig.call(first, &[b"SET", &cold[0], b"one"]), OK);
    let one_death = dead(&rig) - before;
    assert!(one_death > 0, "VACUOUS: a cold record's death is not counted");
    type Words<'a> = &'a [&'a [u8]];
    let others: [(Words, u64, &[u8], Words); 3] = [
        (&[b"SET", &cold[1], b"two"], 2, OK, &[b"$3\r\none\r\n", b"$3\r\ntwo\r\n"]),
        (&[b"DEL", &cold[2]], 1, b":1\r\n", &[b"$3\r\none\r\n", NIL]),
        (&[b"SETNX", &cold[3], b"two"], 1, b":0\r\n", &[b"$3\r\none\r\n"]),
    ];
    for (argv, opens, reply, left) in others {
        let (before, opened) = (dead(&rig), lanes(&rig).0);
        rig.withhold(None, Some(is_tier_file));
        rig.send(first, &[b"SET", argv[1], b"one"]);
        rig.send(second, argv);
        rig.settle();
        assert_eq!(lanes(&rig).0 - opened, opens, "VACUOUS: a SET is on its pump");
        assert_eq!((rig.clients[first].owed, rig.clients[second].owed), (1, 1), "VACUOUS");
        rig.withhold(None, None);
        rig.drain();
        assert_eq!(rig.replies(first), [OK]);
        assert_eq!(rig.replies(second), [reply]);
        let read = rig.call(first, &[b"GET", argv[1]]);
        assert!(left.contains(&read.as_slice()), "lost-update: {}", read.escape_ascii());
        assert_eq!(dead(&rig) - before, one_death, "displaced-twice: {}", argv[0].escape_ascii());
    }
    rig.finish();
}

/// A checkpoint taken while eight cold writes wait for their reads holds none
/// of them, and a cut after they are durable finds each key once.
#[test]
fn a_checkpoint_beside_the_read_lanes_keeps_no_old_record() {
    let mut rig = Rig::new(2, EVERYSEC, b"4kb", None);
    let cold = cold_keys(&mut rig, 2, "cold", READ_LANES);
    let writers = rig.users(ORIGIN, READ_LANES);
    let admin = rig.connect(OWNER);
    rig.withhold(None, Some(is_tier_file));
    for (key, &writer) in cold.iter().zip(&writers) {
        rig.send(writer, &[b"SET", key, b"new"]);
    }
    rig.settle();
    assert_eq!(lanes(&rig), (READ_LANES as u64, 0), "VACUOUS: a write is on its pump");
    assert_eq!(rig.call(admin, &[b"INF.CKPT", b"WAIT"]), OK, "a checkpoint waits for no lane");
    assert!(writers.iter().all(|&w| rig.clients[w].owed == 1), "VACUOUS: a read ended");
    rig.withhold(None, None);
    rig.drain();
    writers.iter().for_each(|&writer| assert_eq!(rig.replies(writer), [OK]));
    rig.cut_and_boot();
    let client = rig.users(ORIGIN, 1)[0];
    for key in &cold {
        assert_eq!(rig.call(client, &[b"GET", key]), bulk(b"new"), "old-record-kept");
        assert_eq!(rig.call(client, &[b"DEL", key]), b":1\r\n");
        assert_eq!(rig.call(client, &[b"GET", key]), NIL, "old-record-kept: past a DEL");
    }
    rig.finish();
}

/// Clients whose socket is reset while their cold writes wait, more than there
/// are lanes: a stop waits for every command they sent, and each took effect.
#[test]
fn a_stop_waits_for_the_read_lanes_of_clients_that_left() {
    const GONE: usize = READ_LANES + 4;
    let mut rig = Rig::new(2, EVERYSEC, b"4kb", None);
    let cold = cold_keys(&mut rig, 2, "cold", GONE);
    let users = rig.users(ORIGIN, GONE);
    rig.withhold(None, Some(is_tier_file));
    for (key, &user) in cold.iter().zip(&users) {
        rig.send(user, &[b"SET", key, b"1"]);
        rig.send(user, &[b"SET", key, b"2"]);
    }
    rig.settle();
    assert_eq!(rig.sent(), 2 * GONE as u32, "VACUOUS: the commands are not at the owner");
    for &user in &users {
        let Client { cell, fd, .. } = rig.clients[user];
        rig.node().nets[cell].borrow_mut().client_reset(fd);
        rig.clients[user].owed = 0;
    }
    rig.settle();
    let node = rig.node.as_mut().expect("a life");
    (0..2).for_each(|cell| node.plane_mut(cell).request_stop());
    (0..4 * SETTLE_STEPS).for_each(|_| rig.step());
    let quiet = (0..2).all(|cell| rig.node().plane(cell).stop_phase() == StopPhase::Quiet);
    assert!(!quiet && rig.sent() == 2 * GONE as u32, "stopped-over-a-lane");
    rig.withhold(None, None);
    rig.finish_and_boot();
    let reader = rig.users(ORIGIN, 1)[0];
    for key in &cold {
        assert_eq!(rig.call(reader, &[b"GET", key]), bulk(b"2"));
    }
    rig.finish();
}

/// A namespace dropped under its read lanes, a write on the pump beside them:
/// none has taken effect, so each is answered the refusal, and none waits.
#[test]
fn a_namespace_dropped_under_its_read_lanes_answers_each_write() {
    const USERS: usize = READ_LANES + 4;
    const DROPPED: &[u8] = b"-ERR the selected namespace was dropped (INF.NS USE again)\r\n";
    let mut rig = Rig::new(2, EVERYSEC, b"4kb", None);
    let cold = cold_keys(&mut rig, 2, "cold", USERS);
    let (admin, users) = (rig.connect(OWNER), rig.users(ORIGIN, USERS));
    rig.withhold(None, Some(is_tier_file));
    for (key, &user) in cold.iter().zip(&users) {
        rig.send(user, &[b"SET", key, b"new"]);
        rig.send(user, &[b"GET", key]);
    }
    rig.settle();
    assert_eq!(lanes(&rig), (READ_LANES as u64, 1), "VACUOUS: no write is on the pump");
    rig.send(admin, &[b"INF.NS", b"DROP", NS_NAME]);
    rig.settle();
    assert!(users.iter().all(|&user| rig.clients[user].owed == 2), "VACUOUS: a read ended");
    rig.withhold(None, None);
    rig.drain();
    assert_eq!(rig.replies(admin), [OK]);
    for (n, &user) in users.iter().enumerate() {
        assert_eq!(rig.replies(user), [DROPPED, DROPPED], "client {n}");
    }
    rig.finish();
}

/// Four cold keys, two writes each, read in lanes, and no room in the staging
/// when the reads end. Each write keeps the record it read: once there is room
/// it takes effect with no read more, which the device would never answer. Of
/// two that kept one record, the later finds it gone and looks again.
#[test]
fn a_write_that_waits_for_room_reads_its_record_once() {
    let mut rig = Rig::new(2, EVERYSEC, b"4kb", None);
    let cold = cold_keys(&mut rig, 2, "cold", READ_LANES / 2);
    let writers = rig.users(ORIGIN, READ_LANES);
    // Filled first: a write waits for room for so long and no longer.
    rig.withhold(Some(|_: &Path| true), Some(is_tier_file));
    let filled = fill_the_staging(&mut rig);
    for (n, &writer) in writers.iter().enumerate() {
        rig.send(writer, &[b"SET", &cold[n % cold.len()], &[b'0' + n as u8; 3000]]);
    }
    rig.settle();
    assert_eq!(lanes(&rig), (READ_LANES as u64, 0), "VACUOUS: a write is on its pump");
    rig.withhold(Some(|_: &Path| true), None);
    rig.settle();
    assert!(writers.iter().all(|&w| rig.clients[w].owed == 1), "VACUOUS: the staging had room");
    rig.withhold(None, Some(is_tier_file));
    rig.until("cold-record-read-again", |rig| writers.iter().all(|&w| rig.clients[w].owed == 0));
    rig.withhold(None, None);
    rig.drain();
    writers.iter().chain(&filled).for_each(|&writer| assert_eq!(rig.replies(writer), [OK]));
    for (n, key) in cold.iter().enumerate() {
        let read = rig.call(writers[0], &[b"GET", key]);
        let left = [n, n + cold.len()].map(|n| bulk(&[b'0' + n as u8; 3000]));
        assert!(left.contains(&read), "lost-update: key {n}");
    }
    rig.finish();
}

/// A `SET` with `NX` or `XX` stays on its pump while its key's cold record is
/// read, and what stands behind it waits (ADR-0278 D9).
#[test]
fn a_set_with_a_condition_stays_on_its_pump() {
    let mut rig = Rig::new(2, EVERYSEC, b"4kb", None);
    let cold = cold_keys(&mut rig, 2, "cold", 2);
    let [writer, other] = rig.users(ORIGIN, 2)[..] else { unreachable!("two users") };
    let rows: [(&[u8], &[u8], &[u8]); 2] = [(b"NX", NIL, b"old"), (b"XX", OK, b"new")];
    for (n, (condition, reply, left)) in rows.into_iter().enumerate() {
        rig.withhold(None, Some(is_tier_file));
        rig.send(writer, &[b"SET", &cold[n], b"new", condition]);
        rig.settle();
        rig.send(other, &[b"SET", &owned("warm", n), b"1"]);
        rig.settle();
        assert_eq!(lanes(&rig), (0, 0), "condition-left-its-pump: {}", condition.escape_ascii());
        let owed = (rig.clients[writer].owed, rig.clients[other].owed);
        assert_eq!(owed, (1, 1), "VACUOUS: the pump read no cold record");
        rig.withhold(None, None);
        rig.drain();
        assert_eq!(rig.replies(writer), [reply]);
        assert_eq!(rig.replies(other), [OK]);
        assert_eq!(rig.call(other, &[b"GET", &cold[n]]), bulk(left));
    }
    rig.finish();
}

/// A `SET` whose answer is the old value stays on its pump, and one that waited
/// for room after its read answers that value: it reads it again, since what a
/// write keeps over a wait is the record's place.
#[test]
fn a_set_that_answers_the_old_value_answers_it_after_a_wait_for_room() {
    let mut rig = Rig::new(2, EVERYSEC, b"4kb", None);
    let cold = cold_keys(&mut rig, 2, "cold", 1);
    let writer = rig.users(ORIGIN, 1)[0];
    rig.withhold(Some(|_: &Path| true), Some(is_tier_file));
    let filled = fill_the_staging(&mut rig);
    rig.send(writer, &[b"SET", &cold[0], &[b'n'; 3000], b"GET"]);
    rig.settle();
    assert_eq!(lanes(&rig), (0, 0), "a write that asks left its pump");
    rig.withhold(Some(|_: &Path| true), None);
    rig.settle();
    assert_eq!(rig.clients[writer].owed, 1, "VACUOUS: the staging had room");
    rig.withhold(None, None);
    rig.drain();
    assert_eq!(rig.replies(writer), [bulk(b"old")], "old-value-lost");
    filled.iter().for_each(|&writer| assert_eq!(rig.replies(writer), [OK]));
    assert_eq!(rig.call(writer, &[b"GET", &cold[0]]), bulk(&[b'n'; 3000]));
    rig.finish();
}

/// Writes of the owner's own cell, which stand on no pump, until not one byte
/// more finds room. The device withholds every barrier. The writers, one write
/// each.
fn fill_the_staging(rig: &mut Rig) -> Vec<usize> {
    let writers = rig.users(OWNER, 1_000);
    let mut sent = 0;
    for len in [3_000, 300, 1] {
        let full = writers[sent..].iter().any(|&writer| {
            rig.send(writer, &[b"SET", &owned("fill", sent), &vec![b'f'; len]]);
            rig.settle();
            sent += 1;
            rig.clients[writer].owed == 1
        });
        assert!(full, "VACUOUS: the staging was never full for {len} bytes");
    }
    writers[..sent].to_vec()
}
