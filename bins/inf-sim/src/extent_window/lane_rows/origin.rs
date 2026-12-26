//! What the origin holds back (ADR-0255 D3): its list of blob writes, its line
//! of first reads, its connections' own pipelines, and what ends a wait there.
//! An `always` blob write is answered after its extent's barrier, so with the
//! barriers withheld each one sent stays in flight.

use super::*;

/// Blob writes one origin has in flight at most.
const LISTED_SENT: usize = 128;
/// Reads and followers one origin has in flight at most: the last goes with
/// 512 of its 1,023 general credits free.
const HALF_SENT: u32 = 512;
/// A connection with nothing out has its reply within three turns of its
/// arrival.
const REPLY_STEPS_MAX: usize = 4;

impl Rig {
    /// The blob writes that wait in the origin's list, and the first reads in
    /// their line.
    pub(super) fn lines(&self) -> (u32, u32) {
        self.node().plane(ORIGIN).pair_lines_for_sim(CellId(OWNER as u16))
    }

    /// The client's end closes; what it was owed is not read.
    pub(super) fn close(&mut self, client: usize) {
        let Client { cell, fd, .. } = self.clients[client];
        self.node().nets[cell].borrow_mut().client_close(fd);
        self.clients[client].owed = 0;
    }

    /// A command of a connection with nothing out, whose reply is `reply`,
    /// within the turns it needs.
    fn answered_at_once(&mut self, client: usize, argv: &[&[u8]], reply: &[u8]) {
        self.send(client, argv);
        for _ in 0..REPLY_STEPS_MAX {
            self.step();
        }
        assert_eq!(self.replies(client), [reply], "victim-held: within {REPLY_STEPS_MAX} steps");
    }

    /// The length of each of `keys`, as `client` reads it.
    fn lengths(&mut self, client: usize, keys: &[Vec<u8>]) -> Vec<usize> {
        let mut lengths = Vec::new();
        for some in keys.chunks(64) {
            some.iter().for_each(|key| self.send(client, &[b"STRLEN", key]));
            self.until("the lengths", |rig| rig.clients[client].owed == 0);
            lengths.extend(self.replies(client).iter().map(|reply| {
                let digits = reply.strip_prefix(b":").and_then(|r| r.strip_suffix(b"\r\n"));
                let digits = digits.and_then(|digits| core::str::from_utf8(digits).ok());
                digits.and_then(|digits| digits.parse::<usize>().ok()).expect("a length")
            }));
        }
        lengths
    }
}

/// 127, 128 and 129 connections with a blob write each, the extents' barriers
/// withheld: the 129th waits in the origin's list, and nothing else does. The
/// last connection closes while its write is out, or waits: every command read
/// before a close runs once, so its key grows by one value (ADR-0123 A2). An
/// `APPEND` to no key would show a second run.
#[test]
fn a_blob_write_past_the_list_waits_and_a_close_does_not_end_it() {
    for count in [LISTED_SENT - 1, LISTED_SENT, LISTED_SENT + 1] {
        let mut rig = Rig::new(2, ALWAYS, b"4kb", None);
        let writers = rig.users(ORIGIN, count);
        let other = rig.users(ORIGIN, 1)[0];
        let keys: Vec<Vec<u8>> = (0..count).map(|n| owned("w", n)).collect();
        rig.withhold(Some(is_extent), None);
        for (&writer, key) in writers.iter().zip(&keys) {
            rig.send(writer, &[b"APPEND", key, &blob(b'w')]);
            rig.step();
        }
        rig.settle();
        let waits = count.saturating_sub(LISTED_SENT);
        assert_eq!(rig.sent() as usize, count - waits, "blob-list-count: {count} connections");
        assert_eq!(rig.lines(), (waits as u32, 0), "{count} connections");
        rig.answered_at_once(other, &[b"EXISTS", &owned("o", 0)], b":0\r\n");
        rig.close(writers[count - 1]);
        rig.settle();
        assert_eq!(rig.lines(), (waits as u32, 0), "a close leaves the write its place");
        rig.withhold(None, None);
        rig.drain();
        rig.until("the closed one's write", |rig| rig.sent() == 0 && rig.lines() == (0, 0));
        let whole = format!(":{VALUE_LEN}\r\n").into_bytes();
        for &writer in &writers[..count - 1] {
            assert_eq!(rig.replies(writer), [whole.as_slice()]);
        }
        assert_eq!(rig.lengths(other, &keys), vec![VALUE_LEN; count], "each write once");
        rig.finish();
    }
}

/// 1,100 connections with a `GET` of a blob each, the extents' reads withheld:
/// half of the pair's credits go to them, the others wait in the reads' line,
/// and a connection with nothing out is answered. Then every read is whole.
#[test]
fn a_command_is_answered_beside_more_reads_than_credits() {
    const READERS: usize = 1_100;
    let mut rig = Rig::new(2, EVERYSEC, b"4kb", None);
    let readers = rig.users(ORIGIN, READERS);
    let other = rig.users(ORIGIN, 1)[0];
    for (n, &reader) in readers.iter().enumerate() {
        rig.send(reader, &[b"SET", &owned("r", n), &blob(b'r')]);
    }
    rig.drain();
    readers.iter().for_each(|&reader| assert_eq!(rig.replies(reader), [OK]));
    rig.withhold(None, Some(is_extent));
    for (n, &reader) in readers.iter().enumerate() {
        rig.send(reader, &[b"GET", &owned("r", n)]);
    }
    rig.settle();
    for n in 0..8 {
        rig.answered_at_once(other, &[b"SET", &owned("o", n), b"17-byte-value-xyz"], OK);
    }
    let waits = READERS as u32 - HALF_SENT;
    assert_eq!((rig.sent(), rig.lines()), (HALF_SENT, (0, waits)), "the reads' half");
    rig.withhold(None, None);
    rig.drain();
    let whole = bulk(&blob(b'r'));
    readers.iter().for_each(|&reader| assert!(rig.replies(reader) == [whole.as_slice()]));
    rig.finish();
}

/// With the reads' half taken, a first command that needs its key's value waits
/// at its origin, and one that needs its place, its length or nothing of it is
/// answered. Each key holds a blob, so once the device answers, each command
/// that waited reads one at the owner, which asserts that its row says so.
#[test]
fn a_command_that_reads_its_value_waits_for_the_half() {
    let mut rig = Rig::new(2, EVERYSEC, b"4kb", None);
    let readers = rig.users(ORIGIN, HALF_SENT as usize);
    let writer = rig.users(ORIGIN, 1)[0];
    let blobs: [Vec<u8>; 21] = core::array::from_fn(|n| owned("b", n));
    for key in &blobs {
        assert_eq!(rig.call(writer, &[b"SET", key, &blob(b'b')]), OK);
    }
    let reads: [&[&[u8]]; 13] = [
        &[b"GET", &blobs[0]],
        &[b"MGET", &blobs[1]],
        &[b"GETRANGE", &blobs[2], b"0", b"1"],
        &[b"SUBSTR", &blobs[3], b"0", b"1"],
        &[b"GETEX", &blobs[4]],
        &[b"GETDEL", &blobs[5]],
        &[b"GETSET", &blobs[6], b"1"],
        &[b"SET", &blobs[7], b"1", b"get"],
        &[b"INCR", &blobs[8]],
        &[b"DECR", &blobs[9]],
        &[b"INCRBY", &blobs[10], b"1"],
        &[b"DECRBY", &blobs[11], b"1"],
        &[b"INCRBYFLOAT", &blobs[12], b"1"],
    ];
    let others: [(&[&[u8]], &[u8]); 8] = [
        (&[b"EXISTS", &blobs[13]], b":1\r\n"),
        (&[b"TOUCH", &blobs[14]], b":1\r\n"),
        (&[b"STRLEN", &blobs[15]], b":4096\r\n"),
        (&[b"TYPE", &blobs[16]], b"+string\r\n"),
        (&[b"TTL", &blobs[17]], b":-1\r\n"),
        (&[b"SET", &blobs[18], b"1"], OK),
        (&[b"SETNX", &blobs[19], b"get"], b":0\r\n"),
        (&[b"DEL", &blobs[20]], b":1\r\n"),
    ];
    let users = rig.users(ORIGIN, reads.len() + others.len());
    rig.withhold(None, Some(is_extent));
    readers.iter().for_each(|&reader| rig.send(reader, &[b"GET", &blobs[0]]));
    rig.settle();
    assert_eq!((rig.sent(), rig.lines()), (HALF_SENT, (0, 0)), "VACUOUS: the half is not taken");
    for (&user, (argv, reply)) in users.iter().zip(others) {
        rig.answered_at_once(user, argv, reply);
    }
    let users = &users[others.len()..];
    for (n, (&user, argv)) in users.iter().zip(reads).enumerate() {
        rig.send(user, argv);
        rig.settle();
        let name = String::from_utf8_lossy(argv[0]);
        assert_eq!(rig.lines(), (0, n as u32 + 1), "{name} went past the half");
    }
    rig.withhold(None, None);
    rig.drain();
    let part = bulk(b"bb");
    assert_eq!([rig.replies(users[2]), rig.replies(users[3])], [[part.clone()], [part]]);
    rig.finish();
}

/// A connection with commands out toward the owner sends no more of them than
/// leaves half of the pair free, takes no place in a line of the pair, and
/// reads its replies in order; its `DBSIZE` waits until nothing of it is out
/// there, and counts what it wrote.
#[test]
fn followers_leave_half_and_wait_at_their_connections() {
    const PIPELINES: usize = 80;
    const DEPTH: usize = 16;
    let mut rig = Rig::new(2, EVERYSEC, b"4kb", None);
    let users = rig.users(ORIGIN, PIPELINES);
    let other = rig.users(ORIGIN, 1)[0];
    for (n, &user) in users.iter().enumerate() {
        rig.send(user, &[b"SET", &owned("p", n), &blob(b'p')]);
    }
    rig.drain();
    users.iter().for_each(|&user| assert_eq!(rig.replies(user), [OK]));
    rig.withhold(Some(is_extent), Some(is_extent));
    for (n, &user) in users.iter().enumerate() {
        let key = owned("p", n);
        rig.send(user, &[b"SETRANGE", &key, b"0", b"x"]);
        (1..DEPTH - 1).for_each(|_| rig.send(user, &[b"APPEND", &key, b"+"]));
        rig.send(user, &[b"DBSIZE"]);
    }
    rig.settle();
    // Each connection's first has a credit whatever the half holds, and the
    // half's last leaves 511 free.
    let firsts = PIPELINES as u32;
    assert!((HALF_SENT..=HALF_SENT + firsts).contains(&rig.sent()), "sent {}", rig.sent());
    assert_eq!(rig.lines(), (0, 0));
    assert_eq!(rig.node().plane(ORIGIN).pair_bytes_for_sim(CellId(OWNER as u16)).1, 0);
    rig.answered_at_once(other, &[b"SET", &owned("o", 0), b"1"], OK);
    rig.withhold(None, None);
    rig.drain();
    let count = format!(":{}\r\n", PIPELINES + 1).into_bytes();
    for &user in &users {
        let mut whole: Vec<Vec<u8>> =
            (0..DEPTH - 1).map(|n| format!(":{}\r\n", VALUE_LEN + n).into_bytes()).collect();
        whole.push(count.clone());
        assert_eq!(rig.replies(user), whole, "a connection's order");
    }
    rig.finish();
}

/// A command held at its connection goes at the connection's next reply, though
/// another of its ops is still out: the half is free again, and a pipeline is
/// not run down to its last reply first (ADR-0255 D3).
#[test]
fn a_held_command_goes_at_its_connections_next_reply() {
    // Seven general credits: a follower goes with at most three taken.
    let mesh = crate::harness::scenario_mesh(1024, 8);
    let shape = BootShape { mesh, ..BootShape::default() };
    let mut rig = Rig::shaped(ExtentWindowLeg::Peer, shape, EVERYSEC, b"4kb");
    let [user, one, two] = rig.users(ORIGIN, 3)[..] else { unreachable!("three users") };
    let [a, b, c] = [0, 1, 2].map(|n| owned("cold", n));
    let held = owned("blob", 0);
    for key in [&a, &b, &c] {
        assert_eq!(rig.call(user, &[b"SET", key, b"1"]), OK);
    }
    assert_eq!(rig.call(user, &[b"SET", &held, &blob(b'h')]), OK);
    rig.make_cold(user, &[a.clone(), b.clone(), c.clone()]);
    rig.withhold(None, Some(|name| is_extent(name) || is_tier_file(name)));
    rig.send(one, &[b"GET", &a]);
    rig.send(two, &[b"GET", &b]);
    rig.settle();
    rig.send(user, &[b"GET", &c]);
    rig.send(user, &[b"APPEND", &held, b"+"]);
    rig.send(user, &[b"SET", &c, b"2"]);
    rig.settle();
    assert_eq!(rig.sent(), 4, "VACUOUS: the third command is not held");
    // The reads are answered; the `APPEND` waits for its extent.
    rig.withhold(None, Some(is_extent));
    rig.until("the reads", |rig| rig.clients[user].owed == 2);
    rig.settle();
    assert_eq!(rig.sent(), 2, "held-past-a-reply: the free half took no command of it");
    rig.withhold(None, None);
    rig.drain();
    let whole = format!(":{}\r\n", VALUE_LEN + 1).into_bytes();
    assert_eq!(rig.replies(user), [bulk(b"1"), whole, OK.to_vec()]);
    rig.finish();
}

/// How a killed connection's waiting blob writes end.
#[derive(Clone, Copy, PartialEq, Debug)]
enum End {
    /// The device answers again: they run.
    Run,
    /// Their namespace is dropped: each is answered its error.
    Drop,
    /// The node stops: they run, and the stop waits for them.
    Stop,
}

/// A connection is killed with a thousand blob writes behind the ones it sent,
/// the extents' barriers withheld. What it read is its queue's own bound and
/// holds nothing of the pair but the one place in the list; a connection
/// beside it is answered; and its slot is given up once the queue ended, by
/// each of the three ends. Those that ran are the first of its pipeline, each
/// once.
#[test]
fn a_killed_connections_blob_writes_end() {
    const WRITES: usize = 1_000;
    for end in [End::Run, End::Drop, End::Stop] {
        let mut rig = Rig::new(2, ALWAYS, b"4kb", None);
        let others = rig.users(ORIGIN, LISTED_SENT);
        let [killed, killer] = rig.users(ORIGIN, 2)[..] else { unreachable!("two users") };
        let id = rig.call(killed, &[b"CLIENT", b"ID"]);
        let id = id[1..id.len() - 2].to_vec();
        let keys: Vec<Vec<u8>> = (0..WRITES).map(|n| owned("k", n)).collect();
        rig.withhold(Some(is_extent), None);
        for (n, &other) in others.iter().enumerate() {
            rig.send(other, &[b"SET", &owned("w", n), &blob(b'w')]);
        }
        rig.settle();
        for key in &keys {
            rig.send(killed, &[b"APPEND", key, &blob(b'k')]);
        }
        (0..WRITES).for_each(|_| rig.step());
        assert_eq!(rig.lines(), (1, 0), "{end:?}: one place in the list a connection");
        let bytes = rig.node().plane(ORIGIN).pair_bytes_for_sim(CellId(OWNER as u16)).0;
        assert!(
            bytes <= (LISTED_SENT * (VALUE_LEN + 256)) as u64,
            "{end:?}: {bytes} B of the pair"
        );
        assert_eq!(rig.call(killer, &[b"CLIENT", b"KILL", b"ID", &id]), b":1\r\n");
        rig.clients[killed].owed = 0;
        rig.settle();
        assert_eq!(rig.lines(), (1, 0), "{end:?}: the kill leaves the write its place");
        rig.answered_at_once(killer, &[b"EXISTS", &owned("o", 0)], b":0\r\n");
        let live = rig.node().plane(ORIGIN).connections();
        match end {
            End::Run => rig.withhold(None, None),
            End::Drop => {
                let dropper = rig.connect(ORIGIN);
                rig.send(dropper, &[b"INF.NS", b"DROP", NS_NAME]);
                rig.settle();
                rig.withhold(None, None);
                rig.until("the drop", |rig| rig.clients[dropper].owed == 0);
                assert_eq!(rig.replies(dropper), [OK]);
            }
            End::Stop => {
                rig.withhold(None, None);
                rig.finish();
                continue;
            }
        }
        let gone = live - usize::from(end == End::Run);
        rig.until("the killed connection's slot", |rig| {
            rig.node().plane(ORIGIN).connections() <= gone && rig.sent() == 0
        });
        rig.drain();
        assert_eq!(rig.lines(), (0, 0));
        if end == End::Run {
            let lengths = rig.lengths(killer, &keys);
            let ran = lengths.iter().take_while(|&&len| len == VALUE_LEN).count();
            assert!(ran > 1, "VACUOUS: none of the queue ran");
            assert!(lengths[ran..].iter().all(|&len| len == 0), "each once, and in order");
        }
        rig.finish();
    }
}

/// Connections that each keep one command out that needs no value, more than
/// half of the pair's credits of them, at an owner whose queue is a device read
/// a command: a first read among them is answered with those that were ahead of
/// it.
#[test]
fn a_first_read_goes_beside_a_crowd_that_holds_more_than_half() {
    const CROWD: usize = 700;
    let mut rig = Rig::new(2, EVERYSEC, b"4kb", None);
    let crowd = rig.users(ORIGIN, CROWD);
    let [reader, filler] = rig.users(ORIGIN, 2)[..] else { unreachable!("two users") };
    let keys: Vec<Vec<u8>> = (0..CROWD).map(|n| owned("c", n)).collect();
    for (&user, key) in crowd.iter().zip(&keys) {
        rig.send(user, &[b"SET", key, b"1"]);
    }
    rig.drain();
    crowd.iter().for_each(|&user| assert_eq!(rig.replies(user), [OK]));
    rig.make_cold(filler, &keys);
    let warm = owned("warm", 0);
    assert_eq!(rig.call(filler, &[b"SET", &warm, b"1"]), OK);
    // It finds its key by a read of the device, and offers it for no promotion.
    let ask = |rig: &mut Rig, user: usize| rig.send(user, &[b"SETNX", &keys[user % CROWD], b"2"]);
    crowd.iter().for_each(|&user| ask(&mut rig, user));
    rig.settle();
    assert!(rig.sent() > HALF_SENT, "VACUOUS: {} sent", rig.sent());
    rig.send(reader, &[b"GET", &warm]);
    let mut served = 0;
    while rig.clients[reader].owed > 0 {
        rig.step();
        for &user in &crowd {
            if !rig.replies(user).is_empty() {
                served += 1;
                ask(&mut rig, user);
            }
        }
        assert!(
            served < 2 * CROWD,
            "read-starved: {served} others were answered first, {:?} wait, {} sent",
            rig.lines(),
            rig.sent()
        );
    }
    assert_eq!(rig.replies(reader), [bulk(b"1")]);
    rig.drain();
    rig.finish();
}
