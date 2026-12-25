//! A connection whose command waits twice: for the reply of the connection's
//! own blob write at another cell (ADR-0255 D3), then for room in its reply
//! account (ADR-0249 D8). Held for the first, it keeps the one receiver it was
//! popped with; held for the second, none; and neither time is anything of it
//! at a peer. Its client reads nothing until its test says so.

use super::*;
use inf_fabric::limits::REPLY_CHUNK_BYTES_MAX;

/// The account's bound in receivers, at every cell count these rows boot.
const RECEIVERS: usize = 32;
/// A value whose reply leaves its block no room for `+OK`, so whatever is
/// answered next takes a receiver.
const FILL_BYTES: usize = REPLY_CHUNK_BYTES_MAX - 12;
/// A buffer of the node's pool. A receive takes a row's pipeline whole, so its
/// pump meets every command of it with the first un-replied; and the socket of
/// a client that does not read holds one send.
const BUFFER_BYTES: usize = 512 << 10;
/// The keys every row's node has: one of each cell of a node of four, so of
/// each cell of a node of two.
const LEGS: usize = 4;
const CHANNEL: &[u8] = b"c";
/// What a tiered namespace answers a command past its string family.
const FAMILY: &[u8] =
    b"-ERR this command is not supported on tiered namespaces in M4 (string family only)\r\n";
/// Names whose confirmations are more than two receivers.
const NAMES: usize = 40;
const NAME_BYTES: usize = 4_000;

/// What waits behind its connection's own blob write.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Behind {
    JsonMget,
    Keys,
    Dbsize,
    /// A gather that asks no key's cell, so it waits for room alone.
    Channels,
    Subscribe,
}

/// How the client of the held command goes on.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum End {
    /// It reads.
    Read,
    /// It is killed, and reads nothing.
    Kill,
    /// It sends its end of stream, and reads.
    HalfClose,
}

/// What the command waits for when its client's end comes.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum During {
    OwnWrite,
    Room,
}

/// What a connection's account says.
#[derive(PartialEq, Eq, Debug)]
struct Account {
    /// Receivers promised to commands whose replies are not written.
    promised: u32,
    /// Receivers a command may still take.
    free: usize,
    /// Its pump sleeps until there is room.
    waits: bool,
    /// Bytes of messages.
    messages: usize,
}

/// A node of `cells` over `mesh` whose reaps take a pipeline whole.
fn rig(cells: u16, mesh: inf_fabric::MeshConfig, fsync: &[u8]) -> Rig {
    let leg = if cells > 1 { ExtentWindowLeg::Peer } else { ExtentWindowLeg::Burst };
    let shape = BootShape { mesh, receive_bytes: BUFFER_BYTES, ..BootShape::default() };
    Rig::of_cells(cells, leg, shape, fsync, b"4kb")
}

impl Rig {
    fn account(&self, client: usize) -> Account {
        let Client { cell, fd, .. } = self.clients[client];
        let mut found = None;
        self.node().plane(cell).conn_replies_for_sim(|conn| {
            if conn.fd == fd {
                let [whole, mixed, messages] = conn.columns;
                let chunks = |bytes: usize| bytes.div_ceil(REPLY_CHUNK_BYTES_MAX);
                let held = conn.promised as usize + chunks(whole) + chunks(mixed);
                let free = RECEIVERS.saturating_sub(held + chunks(conn.receivers));
                let (promised, waits) = (conn.promised, conn.held_for_room);
                found = Some(Account { promised, free, waits, messages });
            }
        });
        found.expect("a live connection")
    }

    /// Commands of `client`'s cell held for room so far.
    fn holds(&self, client: usize) -> u64 {
        self.node().nodes[self.clients[client].cell].conn_reply_holds.get()
    }

    /// Whether nothing of `cell` is un-replied at a peer.
    fn none_out(&self, cell: usize) -> bool {
        let peers = (0..self.node().nets.len()).filter(|&peer| peer != cell);
        let free = |peer| self.node().plane(cell).pair_credits_for_sim(CellId(peer as u16));
        peers.into_iter().all(|peer| free(peer) == self.shape.mesh.data_credits)
    }

    /// `client` stops reading, and is answered until its account has `free`
    /// receivers left. Returns the replies it is owed.
    fn fill(&mut self, client: usize, free: usize) -> usize {
        let Client { cell, fd, .. } = self.clients[client];
        self.node().nets[cell].borrow_mut().set_read_window(fd, BUFFER_BYTES);
        self.clients[client].reads = false;
        let before = self.clients[client].owed;
        while self.account(client).free > free {
            self.send(client, &[b"ECHO", &[b'e'; FILL_BYTES]]);
            self.until("a filling reply", |rig| {
                let taken = rig.node().nets[cell].borrow().unread(fd) == Some(0);
                taken && rig.account(client).promised == 0
            });
            self.settle();
        }
        assert_eq!(self.account(client).free, free, "VACUOUS: the fill passed its mark");
        self.clients[client].owed - before
    }

    /// What `end` does to `client`, killed by `other`, whose connection is
    /// `id`.
    fn end(&mut self, end: End, client: usize, (other, id): (usize, &[u8])) {
        match end {
            End::Read => {}
            End::Kill => {
                assert_eq!(self.call(other, &[b"CLIENT", b"KILL", b"ID", id]), b":1\r\n");
            }
            End::HalfClose => {
                let owed = self.clients[client].owed;
                self.close(client);
                self.clients[client].owed = owed;
            }
        }
    }

    /// The client reads again, or is gone: it was answered whole, in order,
    /// or not at all, and nothing of it is left. Returns its replies.
    fn answered(&mut self, end: End, client: usize, open: usize) -> Vec<Vec<u8>> {
        let Client { cell, fd, .. } = self.clients[client];
        self.clients[client].reads = true;
        if end == End::Kill {
            self.clients[client].owed = 0;
        }
        self.drain();
        if end != End::Read {
            self.until("the slot given up", |rig| {
                let closed = rig.node().nets[cell].borrow().closed(fd);
                closed && rig.node().plane(cell).connections() == open - 1
            });
        } else {
            assert_eq!(self.account(client).promised, 0, "receiver-kept");
        }
        self.until("everything home", |rig| rig.none_out(cell));
        let most = self.node().nodes[cell].conn_reply_bytes_max.get();
        assert!(most <= (RECEIVERS * REPLY_CHUNK_BYTES_MAX) as u64, "{most} B charged");
        self.replies(client)
    }
}

/// An id as `CLIENT ID` answers it.
fn digits(reply: &[u8]) -> Vec<u8> {
    reply[1..reply.len() - 2].to_vec()
}

/// The `n`th name of a subscription past two receivers.
fn name(n: usize) -> Vec<u8> {
    let mut name = format!("{n}:").into_bytes();
    name.resize(NAME_BYTES, b'n');
    name
}

fn push(parts: &[&[u8]], last: &[u8]) -> Vec<u8> {
    let mut frame = format!(">{}\r\n", parts.len() + 1).into_bytes();
    parts.iter().for_each(|part| frame.extend(bulk(part)));
    frame.extend(last);
    frame
}

/// A command behind its connection's own blob write, which waits at a lane of
/// the owner, over an account that leaves `free` receivers. It is held at its
/// connection with its one receiver, whatever its legs ask for, and nothing of
/// it is at a peer; the write answered, a gather or a subscription past the
/// room left waits for its client with none, and a fan takes what fits. The
/// client is answered as on one cell, however it ends. The two that list keys
/// are refused in a tiered namespace, once they had their receivers.
fn waits_twice(cells: u16, behind: Behind, free: usize, (end, during): (End, During)) {
    let leg = format!("{cells} cells, {behind:?}, {free} free, {end:?} during {during:?}");
    let mut rig = rig(cells, crate::harness::BINARY_MESH, ALWAYS);
    let cell = usize::from(cells.min(2)) - 1;
    let [client, other] = rig.users(cell, 2)[..] else { unreachable!("two users") };
    let legs: Vec<Vec<u8>> = (0..LEGS).map(|at| owned_by(4, at, "leg", 0)).collect();
    for leg in &legs {
        assert_eq!(rig.call(other, &[b"SET", leg, b"1"]), OK);
    }
    let id = digits(&rig.call(client, &[b"CLIENT", b"ID"]));
    if behind == Behind::Subscribe {
        rig.call(client, &[b"HELLO", b"3"]);
        let confirmed = push(&[b"subscribe", CHANNEL], b":1\r\n");
        assert_eq!(rig.call(client, &[b"SUBSCRIBE", CHANNEL]), confirmed);
    }
    if behind == Behind::Channels {
        rig.call(other, &[b"HELLO", b"3"]);
        rig.call(other, &[b"SUBSCRIBE", CHANNEL]);
    }
    let writers = rig.users(cell, WINDOW_ENTRIES);
    let open = rig.node().plane(cell).connections();
    let filled = rig.fill(client, free);
    let holds = rig.holds(client);

    let key = owned_by(4, OWNER, "k", 0);
    rig.withhold(Some(is_extent), None);
    for (n, &writer) in writers.iter().enumerate() {
        rig.send(writer, &[b"SET", &owned_by(4, OWNER, "w", n), &blob(b'w')]);
    }
    rig.settle();
    rig.send(client, &[b"SET", &key, &blob(b'k')]);
    let names: Vec<Vec<u8>> = (1..=NAMES).map(name).collect();
    let argv: Vec<&[u8]> = match behind {
        Behind::JsonMget => {
            let legs = legs.iter().map(Vec::as_slice);
            [&b"JSON.MGET"[..]].into_iter().chain(legs).chain([&b"$.a"[..]]).collect()
        }
        Behind::Keys => vec![b"KEYS", b"leg:*"],
        Behind::Dbsize => vec![b"DBSIZE"],
        Behind::Channels => vec![b"PUBSUB", b"CHANNELS"],
        Behind::Subscribe => {
            [&b"SUBSCRIBE"[..]].into_iter().chain(names.iter().map(Vec::as_slice)).collect()
        }
    };
    rig.send(client, &argv);
    if behind == Behind::Subscribe {
        rig.clients[client].owed += NAMES - 1;
    }
    rig.send(client, &[b"GET", &key]);
    let Client { fd, .. } = rig.clients[client];
    rig.until("the pipeline read", |rig| rig.node().nets[cell].borrow().unread(fd) == Some(0));
    rig.settle();
    let held = |rig: &Rig| (rig.account(client).promised, rig.holds(client) - holds);
    let short = free == 2 && behind != Behind::Dbsize;
    if cells > 1 && (short || behind != Behind::Channels) {
        let sent = WINDOW_ENTRIES as u32 + 1;
        assert_eq!(rig.sent(), sent, "left-before-its-own: {leg}");
        let want = if behind == Behind::Channels { (1, 1) } else { (2, 0) };
        assert_eq!(held(&rig), want, "receivers-before-its-own: {leg}");
    }
    if behind == Behind::Subscribe {
        // A message for the connection waits for nothing its pump waits for.
        assert_eq!(rig.call(other, &[b"PUBLISH", CHANNEL, b"m"]), b":1\r\n");
        assert!(rig.account(client).messages > 0, "message-behind-the-window: {leg}");
        rig.clients[client].owed += 1;
    }
    if during == During::OwnWrite {
        rig.end(end, client, (other, &id));
        rig.settle();
    }
    rig.withhold(None, None);
    // A fan is never held for more than the receiver it has, and a killed
    // connection's command for none.
    if cells > 1 && short && (during == During::Room || end != End::Kill) {
        rig.until("VACUOUS: short of room", |rig| rig.account(client).waits);
        rig.settle();
        assert_eq!(held(&rig), (0, 1), "receiver-kept-in-a-hold: {leg}");
        assert!(rig.none_out(cell), "leg-before-its-receivers: {leg}");
    }
    if during == During::Room {
        rig.settle();
        rig.end(end, client, (other, &id));
        rig.settle();
    }
    let mut replies = rig.answered(end, client, open);
    if end != End::Kill {
        let echo = bulk(&[b'e'; FILL_BYTES]);
        let echoes: Vec<Vec<u8>> = replies.drain(..filled).collect();
        assert!(echoes.iter().all(|reply| *reply == echo), "{leg}");
        let mut want = vec![OK.to_vec()];
        match behind {
            Behind::JsonMget | Behind::Keys => want.push(FAMILY.to_vec()),
            Behind::Channels => want.push([b"*1\r\n", &bulk(CHANNEL)[..]].concat()),
            Behind::Dbsize => {
                want.push(format!(":{}\r\n", LEGS + WINDOW_ENTRIES + 1).into_bytes());
            }
            Behind::Subscribe => {
                want.insert(0, push(&[b"message", CHANNEL], &bulk(b"m")));
                want.extend((1..=NAMES).map(|n| {
                    push(&[b"subscribe", &name(n)], format!(":{}\r\n", n + 1).as_bytes())
                }));
            }
        }
        want.push(bulk(&blob(b'k')));
        let text = |replies: &[Vec<u8>]| {
            let head = |reply: &Vec<u8>| {
                String::from_utf8_lossy(&reply[..reply.len().min(99)]).into_owned()
            };
            replies.iter().map(head).collect::<Vec<_>>()
        };
        assert!(
            replies == want,
            "not-as-on-one-cell: {leg}: {:?}, not {:?}",
            text(&replies),
            text(&want)
        );
    }
    assert_eq!(rig.call(other, &[b"GET", &key]), bulk(&blob(b'k')), "the write ran: {leg}");
    rig.finish();
}

/// Every end, while the command waits for its connection's own write and while
/// it waits for room.
const ENDS: [(End, During); 5] = [
    (End::Read, During::Room),
    (End::Kill, During::OwnWrite),
    (End::Kill, During::Room),
    (End::HalfClose, During::OwnWrite),
    (End::HalfClose, During::Room),
];

fn every_way(behind: Behind) {
    for cells in [1, 2, 4] {
        for free in [2, 8] {
            for end in ENDS {
                waits_twice(cells, behind, free, end);
            }
        }
    }
}

#[test]
fn a_gather_waits_for_its_own_write_and_then_for_room() {
    every_way(Behind::JsonMget);
}

#[test]
fn a_list_waits_for_its_own_write_and_then_for_room() {
    every_way(Behind::Keys);
}

#[test]
fn a_count_waits_for_its_own_write_and_takes_the_room_there_is() {
    every_way(Behind::Dbsize);
}

#[test]
fn a_gather_of_no_key_waits_for_room_beside_its_connections_write() {
    every_way(Behind::Channels);
}

#[test]
fn a_subscription_waits_for_its_own_write_and_then_for_room() {
    every_way(Behind::Subscribe);
}

/// A blob write that goes behind its connection's own waits for its bytes
/// beside another's, and its turn finds half of the pair taken: it is sent
/// back to its connection, whose account is promised whole. It keeps its
/// receiver, goes at the connection's next reply, and the list behind it waits
/// for its own reply, then for the client's read.
fn sent_back(cells: u16, (end, during): (End, During)) {
    /// The two pass a side's share of the pair's bytes, one frame of any size.
    const AHEAD_BYTES: usize = 16_500_000;
    const BEHIND_BYTES: usize = 400_000;
    let leg = format!("{cells} cells, {end:?} during {during:?}");
    // Seven general credits: a follower goes with at most three taken.
    let mut rig = rig(cells, crate::harness::scenario_mesh(1024, 8), EVERYSEC);
    let cell = usize::from(cells.min(2)) - 1;
    let [client, other, ahead] = rig.users(cell, 3)[..] else { unreachable!("three users") };
    let readers = rig.users(cell, 3);
    let [cold, own, behind] = ["cold", "own", "behind"].map(|stem| owned_by(4, OWNER, stem, 0));
    assert_eq!(rig.call(other, &[b"SET", &cold, b"1"]), OK);
    let keys: Vec<Vec<u8>> = (0..readers.len()).map(|n| owned_by(4, OWNER, "read", n)).collect();
    for key in [&own].into_iter().chain(&keys) {
        assert_eq!(rig.call(other, &[b"SET", key, &blob(b'o')]), OK);
    }
    rig.make_cold(other, core::slice::from_ref(&cold));
    let id = digits(&rig.call(client, &[b"CLIENT", b"ID"]));
    let open = rig.node().plane(cell).connections();
    let filled = rig.fill(client, 2);
    let holds = rig.holds(client);

    rig.withhold(None, Some(|name| is_extent(name) || is_tier_file(name)));
    rig.send(ahead, &[b"APPEND", &cold, &vec![b'a'; AHEAD_BYTES]]);
    let sent = |rig: &mut Rig, count: u32| {
        if cells > 1 {
            rig.until("VACUOUS: the ops at the owner", |rig| rig.sent() == count);
        }
        rig.settle();
    };
    sent(&mut rig, 1);
    rig.send(client, &[b"APPEND", &own, b"+"]);
    rig.send(client, &[b"SET", &behind, &vec![b'b'; BEHIND_BYTES]]);
    rig.send(client, &[b"KEYS", b"leg:*"]);
    let Client { fd, .. } = rig.clients[client];
    rig.until("the pipeline read", |rig| rig.node().nets[cell].borrow().unread(fd) == Some(0));
    rig.settle();
    for (&reader, key) in readers.iter().zip(&keys) {
        rig.send(reader, &[b"GET", key]);
    }
    if cells > 1 {
        rig.settle();
        assert_eq!((rig.sent(), rig.lines()), (5, (1, 0)), "VACUOUS: half of the pair: {leg}");
    }
    // The other's record is read, and its write is answered at its extent.
    rig.withhold(None, Some(is_extent));
    rig.until("the write ahead", |rig| rig.clients[ahead].owed == 0);
    rig.settle();
    if cells > 1 {
        assert_eq!((rig.sent(), rig.lines()), (4, (0, 0)), "it stayed in its line: {leg}");
        let Account { promised, free, waits, .. } = rig.account(client);
        assert_eq!((promised, free, waits), (2, 0, false), "sent-back-without-its-receiver: {leg}");
    }
    if during == During::OwnWrite {
        rig.end(end, client, (other, &id));
        rig.settle();
    }
    rig.withhold(None, None);
    if cells > 1 && (during == During::Room || end != End::Kill) {
        rig.until("VACUOUS: short of room", |rig| rig.account(client).waits);
        rig.settle();
        // Twice: for the receiver it is popped with, beside the two, then for
        // one a leg.
        let held = (rig.account(client).promised, rig.holds(client) - holds);
        assert_eq!(held, (0, 2), "receiver-kept-in-a-hold: {leg}");
        assert!(rig.none_out(cell), "leg-before-its-receivers: {leg}");
    }
    if during == During::Room {
        rig.settle();
        rig.end(end, client, (other, &id));
        rig.settle();
    }
    let mut replies = rig.answered(end, client, open);
    if end != End::Kill {
        replies.drain(..filled);
        let appended = format!(":{}\r\n", VALUE_LEN + 1).into_bytes();
        assert!(replies == [appended, OK.to_vec(), FAMILY.to_vec()], "not-as-on-one-cell: {leg}");
    }
    let written = format!(":{BEHIND_BYTES}\r\n").into_bytes();
    assert_eq!(rig.call(other, &[b"STRLEN", &behind]), written, "the write ran once: {leg}");
    rig.finish();
}

#[test]
fn a_follower_sent_back_keeps_its_receiver_beside_a_full_account() {
    for cells in [1, 2, 4] {
        for end in ENDS {
            sent_back(cells, end);
        }
    }
}
