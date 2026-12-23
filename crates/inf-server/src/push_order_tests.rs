//! Push order (ADR-0218 D1): a subscribe-family command takes effect at its place in the
//! pipeline, a subscription receives from its confirmation, and an unsubscription is confirmed in
//! the step that ends it. Each test drives the cells of one node on one thread. A frozen cell runs
//! no iteration, so what its peers wait on stays in flight: a key's owner holds a `GET`'s reply, a
//! name's owner a delta's ack, and a subscriber's own cell every operation sent to it, which it
//! then drains at once. The oracle is the bytes Redis 8.0.5 writes for the same order of commands
//! (a blocked `BLPOP` in place of the frozen owner): the subscriber's whole wire, push by push,
//! and the publisher's counts.

use super::wire_rig::{Rig, frame};
use super::*;

/// Rounds in which a node with no cell frozen settles every exchange of these tests.
pub(super) const SETTLE_ROUNDS: usize = 16;

/// Rounds for the replies of one 1,024-argument command, a send buffer an iteration.
const SETTLE_ROUNDS_WIDE: usize = 256;

/// The subscriber's cell, and the cell that owns what the subscriber waits on.
const NEAR: usize = 0;
const OWNER: usize = 1;

/// A client of one cell; `read` is how much of its wire the test has taken.
pub(super) struct Client {
    pub(super) cell: usize,
    pub(super) fd: RawFd,
    proto: Protocol,
    read: usize,
}

impl Client {
    pub(super) fn connect(rig: &mut Rig, cell: usize, fd: RawFd, proto: Protocol) -> Client {
        rig.accept(cell, fd);
        let mut client = Client { cell, fd, proto, read: 0 };
        if proto == Protocol::Resp3 {
            client.send(rig, &[&[b"HELLO", b"3"]]);
            rig.rounds(SETTLE_ROUNDS);
            let hello = client.taken(rig);
            assert!(hello.starts_with('%') && hello.ends_with("*0\r\n"), "HELLO 3: {hello:?}");
        }
        client
    }

    /// Queues `commands` as one pipeline; nothing runs.
    pub(super) fn send(&self, rig: &Rig, commands: &[&[&[u8]]]) {
        let pipeline: Vec<u8> = commands.iter().flat_map(|argv| frame(argv)).collect();
        rig.send(self.cell, self.fd, &pipeline);
    }

    /// What the plane wrote to this client since the last read.
    pub(super) fn taken(&mut self, rig: &Rig) -> String {
        let written = rig.written(self.cell, self.fd);
        let taken = String::from_utf8(written[self.read..].to_vec()).expect("a text wire");
        self.read = written.len();
        taken
    }

    pub(super) fn nil(&self) -> String {
        match self.proto {
            Protocol::Resp2 => "$-1\r\n".to_string(),
            Protocol::Resp3 => "_\r\n".to_string(),
        }
    }

    fn push(&self, parts: &[&[u8]]) -> String {
        let lead = match self.proto {
            Protocol::Resp2 => '*',
            Protocol::Resp3 => '>',
        };
        let mut out = format!("{lead}{}\r\n", parts.len());
        for part in parts {
            out.push_str(&bulk(part));
        }
        out
    }

    /// A subscribe-family confirmation: `verb name` and the subscriptions left.
    pub(super) fn confirmed(&self, verb: &str, name: &[u8], count: usize) -> String {
        let head = self.push(&[verb.as_bytes(), name]);
        format!("{}3{}:{count}\r\n", &head[..1], &head[2..])
    }

    fn message(&self, channel: &[u8], payload: &[u8]) -> String {
        self.push(&[b"message", channel, payload])
    }

    fn pmessage(&self, pattern: &[u8], channel: &[u8], payload: &[u8]) -> String {
        self.push(&[b"pmessage", pattern, channel, payload])
    }
}

pub(super) fn bulk(part: &[u8]) -> String {
    format!("${}\r\n{}\r\n", part.len(), std::str::from_utf8(part).expect("a text name"))
}

/// The subscribe-family commands the barrier held on the subscriber's cell.
fn barrier_holds(rig: &Rig) -> u64 {
    rig.cells[NEAR].plane.shared.node.pubsub_barrier_holds_cell.get()
}

/// The publishes that met a subscription not yet confirmed on the subscriber's cell.
fn reserved_skips(rig: &Rig) -> u64 {
    rig.cells[NEAR].plane.shared.node.pubsub_reserved_skips_cell.get()
}

/// What every cell's lists, reserved sets and counts hold.
fn pubsub_bytes(rig: &Rig) -> usize {
    rig.cells.iter().map(|cell| cell.plane.shared.pubsub.borrow().state_bytes()).sum()
}

/// Rounds enough for what the running cells have in flight.
pub(super) fn settle(rig: &mut Rig) {
    rig.rounds(SETTLE_ROUNDS);
}

/// `commands` from `client`, and what it reads once the running cells settled.
pub(super) fn exchange(rig: &mut Rig, client: &mut Client, commands: &[&[&[u8]]]) -> String {
    client.send(rig, commands);
    rig.rounds(SETTLE_ROUNDS);
    client.taken(rig)
}

/// A node of three cells: the subscriber on [`NEAR`], a key [`OWNER`] holds, and a channel
/// `channel_owner` owns with a publisher on that cell.
fn blocked_get_node(
    proto: Protocol,
    channel_owner: u16,
) -> (Rig, Client, Client, Vec<u8>, Vec<u8>) {
    let mut rig = Rig::new(3);
    let subscriber = Client::connect(&mut rig, NEAR, 100, proto);
    let publisher = Client::connect(&mut rig, usize::from(channel_owner), 101, Protocol::Resp2);
    let key = rig.key_on(1, "k");
    let channel = rig.key_on(channel_owner, "ch");
    (rig, subscriber, publisher, key, channel)
}

/// `GET k` + `SUBSCRIBE ch` while the key's owner is frozen: a publish meanwhile is ordered before
/// the `SUBSCRIBE`, so nothing reaches the subscriber ahead of the `GET`'s reply.
fn subscribe_behind_a_frozen_get(proto: Protocol, channel_owner: u16) {
    let (mut rig, mut a, mut publisher, key, ch) = blocked_get_node(proto, channel_owner);
    rig.freeze(OWNER, true);
    let held = exchange(&mut rig, &mut a, &[&[b"GET", &key], &[b"SUBSCRIBE", &ch]]);
    assert_eq!(held, "", "engagement: the GET waits on its frozen owner");
    let early = exchange(&mut rig, &mut publisher, &[&[b"PUBLISH", &ch, b"early"]]);
    assert_eq!(a.taken(&rig), "", "nothing precedes the GET's reply (publisher read {early:?})");
    assert_eq!(early, ":0\r\n", "the SUBSCRIBE has not taken effect");
    rig.freeze(OWNER, false);
    rig.rounds(SETTLE_ROUNDS);
    let thawed = a.taken(&rig);
    assert_eq!(thawed, a.nil() + &a.confirmed("subscribe", &ch, 1));
    let late = exchange(&mut rig, &mut publisher, &[&[b"PUBLISH", &ch, b"late"]]);
    assert_eq!(late, ":1\r\n");
    let delivered = a.taken(&rig);
    assert_eq!(delivered, a.message(&ch, b"late"));
    assert_eq!(barrier_holds(&rig), 1, "engagement: the SUBSCRIBE was held, once");
}

#[test]
fn subscribe_behind_a_frozen_get_same_cell_resp2() {
    subscribe_behind_a_frozen_get(Protocol::Resp2, 0);
}

#[test]
fn subscribe_behind_a_frozen_get_same_cell_resp3() {
    subscribe_behind_a_frozen_get(Protocol::Resp3, 0);
}

#[test]
fn subscribe_behind_a_frozen_get_cross_cell_resp2() {
    subscribe_behind_a_frozen_get(Protocol::Resp2, 2);
}

#[test]
fn subscribe_behind_a_frozen_get_cross_cell_resp3() {
    subscribe_behind_a_frozen_get(Protocol::Resp3, 2);
}

/// The control of the frozen lane: with no cell frozen the `GET` answers first, whatever rule
/// orders the push.
#[test]
fn subscribe_behind_an_answered_get_reads_the_same() {
    for (proto, owner) in
        [(Protocol::Resp2, 0), (Protocol::Resp2, 2), (Protocol::Resp3, 0), (Protocol::Resp3, 2)]
    {
        let (mut rig, mut a, mut publisher, key, ch) = blocked_get_node(proto, owner);
        let read = exchange(&mut rig, &mut a, &[&[b"GET", &key], &[b"SUBSCRIBE", &ch]]);
        assert_eq!(read, a.nil() + &a.confirmed("subscribe", &ch, 1));
        let count = exchange(&mut rig, &mut publisher, &[&[b"PUBLISH", &ch, b"late"]]);
        assert_eq!(count, ":1\r\n");
        let delivered = a.taken(&rig);
        assert_eq!(delivered, a.message(&ch, b"late"));
    }
}

/// `PING` in one write with the `SUBSCRIBE` before it and the `UNSUBSCRIBE` behind it, which the
/// pump runs: on RESP2 a subscriber's is answered as an array (Redis 8.0.5), once it holds no name
/// as anybody's.
#[test]
fn a_subscribers_ping_behind_its_subscribe_answers_in_its_mode() {
    let pings = [frame(&[b"PING"]), frame(&[b"PING", b"there"]), frame(&[b"PING", b"a", b"b"])];
    let pings = pings.concat();
    let feed = [frame(&[b"SUBSCRIBE", b"news"]), pings.clone()];
    let feed = [feed.concat(), frame(&[b"UNSUBSCRIBE", b"news"]), pings].concat();
    let refused = "-ERR wrong number of arguments for 'ping' command\r\n";
    let plain = &format!("+PONG\r\n$5\r\nthere\r\n{refused}");
    let array = "*2\r\n$4\r\npong\r\n$0\r\n\r\n*2\r\n$4\r\npong\r\n$5\r\nthere\r\n";
    let array = &format!("{array}{refused}");
    for (proto, push, held) in [(Protocol::Resp2, '*', array), (Protocol::Resp3, '>', plain)] {
        for (cells, fast) in [(1, false), (1, true), (4, false), (4, true)] {
            let mut rig = Rig::new(cells);
            rig.cells[NEAR].plane.set_deasync_dispatch(fast);
            let mut client = Client::connect(&mut rig, NEAR, 100, proto);
            rig.send(NEAR, 100, &feed);
            rig.rounds(SETTLE_ROUNDS);
            let confirmed = format!("{push}3\r\n$9\r\nsubscribe\r\n$4\r\nnews\r\n:1\r\n");
            let ended = format!("{push}3\r\n$11\r\nunsubscribe\r\n$4\r\nnews\r\n:0\r\n");
            let want = [&confirmed[..], held, &ended, plain].concat();
            assert_eq!(client.taken(&rig), want, "{proto:?}, {cells} cells, fast: {fast}");
        }
    }
}

/// A `SUBSCRIBE` and a `PSUBSCRIBE` with no name wait at the barrier like any other, behind 254
/// owed replies, and are refused at their place; each is one held command.
#[test]
fn a_subscribe_of_no_name_is_refused_at_its_place() {
    const PINGS: usize = 253;
    for proto in [Protocol::Resp2, Protocol::Resp3] {
        let (mut rig, mut a, _, key, _) = blocked_get_node(proto, 0);
        rig.freeze(OWNER, true);
        let get: [&[u8]; 2] = [b"GET", &key];
        let mut pipeline: Vec<&[&[u8]]> = vec![&get];
        pipeline.extend(std::iter::repeat_n::<&[&[u8]]>(&[b"PING"], PINGS));
        pipeline.extend::<[&[&[u8]]; 2]>([&[b"SUBSCRIBE"], &[b"PSUBSCRIBE"]]);
        let held = exchange(&mut rig, &mut a, &pipeline);
        assert_eq!(held, "", "engagement: the GET waits on its frozen owner");
        rig.freeze(OWNER, false);
        rig.rounds(SETTLE_ROUNDS);
        let refused =
            |verb: &str| format!("-ERR wrong number of arguments for '{verb}' command\r\n");
        let want =
            a.nil() + &"+PONG\r\n".repeat(PINGS) + &refused("subscribe") + &refused("psubscribe");
        assert_eq!(a.taken(&rig), want);
        assert_eq!(barrier_holds(&rig), 2, "each command held counts once");
    }
}

/// `GET k` + `UNSUBSCRIBE ch` while the key's owner is frozen: the subscription stands until the
/// `UNSUBSCRIBE`'s place, so a publish meanwhile reaches it at once, ahead of the `GET`'s reply.
/// RESP3 alone: a subscribed RESP2 connection runs no `GET`.
fn unsubscribe_behind_a_frozen_get(channel_owner: u16) {
    let (mut rig, mut a, mut publisher, key, ch) = blocked_get_node(Protocol::Resp3, channel_owner);
    let confirmed = exchange(&mut rig, &mut a, &[&[b"SUBSCRIBE", &ch]]);
    assert_eq!(confirmed, a.confirmed("subscribe", &ch, 1));
    rig.freeze(OWNER, true);
    let held = exchange(&mut rig, &mut a, &[&[b"GET", &key], &[b"UNSUBSCRIBE", &ch]]);
    assert_eq!(held, "", "engagement: the GET waits on its frozen owner");
    let during = exchange(&mut rig, &mut publisher, &[&[b"PUBLISH", &ch, b"during"]]);
    let pushed = a.taken(&rig);
    assert_eq!(pushed, a.message(&ch, b"during"), "written at once (publisher read {during:?})");
    assert_eq!(during, ":1\r\n", "the UNSUBSCRIBE has not taken effect");
    rig.freeze(OWNER, false);
    rig.rounds(SETTLE_ROUNDS);
    let thawed = a.taken(&rig);
    assert_eq!(thawed, a.nil() + &a.confirmed("unsubscribe", &ch, 0));
    let after = exchange(&mut rig, &mut publisher, &[&[b"PUBLISH", &ch, b"after"]]);
    assert_eq!(after, ":0\r\n");
    assert_eq!(a.taken(&rig), "");
    assert_eq!(barrier_holds(&rig), 1, "engagement: the UNSUBSCRIBE was held, once");
}

#[test]
fn unsubscribe_behind_a_frozen_get_same_cell_resp3() {
    unsubscribe_behind_a_frozen_get(0);
}

#[test]
fn unsubscribe_behind_a_frozen_get_cross_cell_resp3() {
    unsubscribe_behind_a_frozen_get(2);
}

/// `SUBSCRIBE ch` + `GET k` while the key's owner is frozen: a push to a confirmed subscription is
/// never held behind a later command's reply.
#[test]
fn a_push_to_a_confirmed_subscription_precedes_a_later_frozen_get() {
    for owner in [0, 2] {
        let (mut rig, mut a, mut publisher, key, ch) = blocked_get_node(Protocol::Resp3, owner);
        rig.freeze(OWNER, true);
        let read = exchange(&mut rig, &mut a, &[&[b"SUBSCRIBE", &ch], &[b"GET", &key]]);
        assert_eq!(read, a.confirmed("subscribe", &ch, 1), "the GET waits, the SUBSCRIBE does not");
        let count = exchange(&mut rig, &mut publisher, &[&[b"PUBLISH", &ch, b"during"]]);
        assert_eq!(count, ":1\r\n");
        let pushed = a.taken(&rig);
        assert_eq!(pushed, a.message(&ch, b"during"), "order.no_hold: written at once");
        rig.freeze(OWNER, false);
        rig.rounds(SETTLE_ROUNDS);
        let thawed = a.taken(&rig);
        assert_eq!(thawed, a.nil());
    }
}

/// `SUBSCRIBE ch` + `PUBLISH ch self`, another cell owning `ch`: the confirmation, the count, then
/// the connection's own frame. RESP3 alone: a subscribed RESP2 connection runs no `PUBLISH`.
#[test]
fn a_subscriber_reads_its_own_publish_after_the_count() {
    let mut rig = Rig::new(2);
    let mut a = Client::connect(&mut rig, NEAR, 100, Protocol::Resp3);
    let ch = rig.key_on(1, "ch");
    let read = exchange(&mut rig, &mut a, &[&[b"SUBSCRIBE", &ch], &[b"PUBLISH", &ch, b"self"]]);
    let want = a.confirmed("subscribe", &ch, 1) + ":1\r\n" + &a.message(&ch, b"self");
    assert_eq!(read, want, "order.self_after_reply: the own frame follows its count");
}

/// `PSUBSCRIBE *` as the window's last command, behind 255 owed replies, with a publish a round
/// before the thaw, inside the pattern's own window and after it: no `pmessage` precedes the
/// confirmation, and the pushes after it are the publishes that counted the subscriber, in order.
fn psubscribe_behind_a_full_window(proto: Protocol) {
    const PINGS: usize = 254;
    let mut rig = Rig::new(2);
    let mut a = Client::connect(&mut rig, NEAR, 100, proto);
    let mut publisher = Client::connect(&mut rig, NEAR, 101, Protocol::Resp2);
    let key = rig.key_on(1, "k");
    let ch = rig.key_on(0, "ch");
    rig.freeze(OWNER, true);
    let get: [&[u8]; 2] = [b"GET", &key];
    let mut pipeline: Vec<&[&[u8]]> = vec![&get];
    pipeline.extend(std::iter::repeat_n::<&[&[u8]]>(&[b"PING"], PINGS));
    pipeline.push(&[b"PSUBSCRIBE", b"*"]);
    let held = exchange(&mut rig, &mut a, &pipeline);
    assert_eq!(held, "", "engagement: the GET waits on its frozen owner");
    let mut counted = Vec::new();
    for round in 0..16 {
        let payload = format!("p{round}").into_bytes();
        publisher.send(&rig, &[&[b"PUBLISH", &ch, &payload]]);
        if round == 4 {
            rig.freeze(OWNER, false);
        }
        rig.rounds(1);
        counted.push(payload);
    }
    rig.rounds(SETTLE_ROUNDS);
    let counts = publisher.taken(&rig);
    let received: Vec<&[u8]> = counts
        .split_terminator("\r\n")
        .zip(&counted)
        .filter_map(|(count, payload)| match count {
            ":0" => None,
            ":1" => Some(payload.as_slice()),
            other => panic!("a publisher reads counts: {other:?}"),
        })
        .collect();
    let mut want = a.nil() + &"+PONG\r\n".repeat(PINGS) + &a.confirmed("psubscribe", b"*", 1);
    for payload in &received {
        want.push_str(&a.pmessage(b"*", &ch, payload));
    }
    assert_eq!(a.taken(&rig), want, "publisher read {counts:?}");
    assert!(counts.starts_with(":0\r\n:0\r\n"), "a held PSUBSCRIBE counts nowhere: {counts:?}");
    assert!(counts.ends_with(":1\r\n"), "engagement: the pattern receives in the end: {counts:?}");
    assert_eq!(barrier_holds(&rig), 1, "engagement: the PSUBSCRIBE was held, once");
    assert!(reserved_skips(&rig) > 0, "engagement: a publish met the pattern's window");
}

#[test]
fn psubscribe_behind_a_full_window_resp2() {
    psubscribe_behind_a_full_window(Protocol::Resp2);
}

#[test]
fn psubscribe_behind_a_full_window_resp3() {
    psubscribe_behind_a_full_window(Protocol::Resp3);
}

/// A `SUBSCRIBE` of the parser's 1,023 names behind a frozen `GET`: one confirm step for all, and
/// nothing is delivered to any of them before it.
fn a_widest_subscribe_behind_a_frozen_get(proto: Protocol) {
    const NAMES: usize = 1023;
    let mut rig = Rig::new(2);
    let mut a = Client::connect(&mut rig, NEAR, 100, proto);
    let mut publisher = Client::connect(&mut rig, NEAR, 101, Protocol::Resp2);
    let key = rig.key_on(1, "k");
    let mut names = rig.keys_on(0, "name", NAMES / 2);
    names.extend(rig.keys_on(1, "name", NAMES - names.len()));
    rig.freeze(OWNER, true);
    let mut subscribe: Vec<&[u8]> = vec![b"SUBSCRIBE"];
    subscribe.extend(names.iter().map(Vec::as_slice));
    let held = exchange(&mut rig, &mut a, &[&[b"GET", &key], &subscribe]);
    assert_eq!(held, "", "engagement: the GET waits on its frozen owner");
    for name in [&names[0], &names[NAMES / 4], &names[NAMES / 2 - 1]] {
        let early = exchange(&mut rig, &mut publisher, &[&[b"PUBLISH", name, b"early"]]);
        assert_eq!(a.taken(&rig), "", "nothing precedes the GET's reply (publisher {early:?})");
        assert_eq!(early, ":0\r\n", "the SUBSCRIBE has not taken effect");
    }
    rig.freeze(OWNER, false);
    rig.rounds(SETTLE_ROUNDS_WIDE);
    let mut want = a.nil();
    for (at, name) in names.iter().enumerate() {
        want.push_str(&a.confirmed("subscribe", name, at + 1));
    }
    assert_eq!(a.taken(&rig), want);
    assert_eq!(barrier_holds(&rig), 1, "engagement: the SUBSCRIBE was held, once");
    let late = exchange(&mut rig, &mut publisher, &[&[b"PUBLISH", &names[NAMES - 1], b"late"]]);
    assert_eq!(late, ":1\r\n");
    let delivered = a.taken(&rig);
    assert_eq!(delivered, a.message(&names[NAMES - 1], b"late"));
}

#[test]
fn a_widest_subscribe_behind_a_frozen_get_resp2() {
    a_widest_subscribe_behind_a_frozen_get(Protocol::Resp2);
}

#[test]
fn a_widest_subscribe_behind_a_frozen_get_resp3() {
    a_widest_subscribe_behind_a_frozen_get(Protocol::Resp3);
}

/// `SUBSCRIBE n m`, the owner of `m` frozen, so the command waits on one delta while `n`'s is
/// already applied on this cell: a publish to `n` meanwhile is ordered before the `SUBSCRIBE`.
fn a_publish_inside_a_subscribes_window(proto: Protocol) {
    let mut rig = Rig::new(2);
    let mut a = Client::connect(&mut rig, NEAR, 100, proto);
    let mut publisher = Client::connect(&mut rig, NEAR, 101, Protocol::Resp2);
    let (n, m) = (rig.key_on(0, "n"), rig.key_on(1, "m"));
    rig.freeze(OWNER, true);
    let held = exchange(&mut rig, &mut a, &[&[b"SUBSCRIBE", &n, &m]]);
    assert_eq!(held, "", "engagement: the SUBSCRIBE waits on its delta's ack");
    let early = exchange(&mut rig, &mut publisher, &[&[b"PUBLISH", &n, b"early"]]);
    assert_eq!(a.taken(&rig), "", "nothing precedes the confirmation (publisher {early:?})");
    assert_eq!(early, ":0\r\n", "the subscription is not confirmed");
    assert_eq!(reserved_skips(&rig), 1, "engagement: the publish met the window");
    rig.freeze(OWNER, false);
    rig.rounds(SETTLE_ROUNDS);
    let thawed = a.taken(&rig);
    assert_eq!(thawed, a.confirmed("subscribe", &n, 1) + &a.confirmed("subscribe", &m, 2));
    let late = exchange(&mut rig, &mut publisher, &[&[b"PUBLISH", &n, b"late"]]);
    assert_eq!(late, ":1\r\n");
    let delivered = a.taken(&rig);
    assert_eq!(delivered, a.message(&n, b"late"));
}

#[test]
fn a_publish_inside_a_subscribes_window_same_cell_resp2() {
    a_publish_inside_a_subscribes_window(Protocol::Resp2);
}

#[test]
fn a_publish_inside_a_subscribes_window_same_cell_resp3() {
    a_publish_inside_a_subscribes_window(Protocol::Resp3);
}

/// The subscriber's cell frozen once its delta is sent, then a publish on the name's owner: the
/// ack and the fan reach the subscriber's cell in one drain, and the publish is ordered before the
/// `SUBSCRIBE`, whose confirmation was not written when it ran.
fn a_fan_behind_the_deltas_ack(proto: Protocol, verb: &'static [u8]) {
    let pattern = verb == b"PSUBSCRIBE";
    let mut rig = Rig::new(2);
    let mut a = Client::connect(&mut rig, NEAR, 100, proto);
    let mut publisher = Client::connect(&mut rig, OWNER, 101, Protocol::Resp2);
    let ch = rig.key_on(1, "ch");
    let name: &[u8] = if pattern { b"ch:*" } else { &ch };
    a.send(&rig, &[&[verb, name]]);
    rig.rounds(1);
    rig.freeze(NEAR, true);
    assert_eq!(exchange(&mut rig, &mut publisher, &[&[b"PUBLISH", &ch, b"early"]]), "");
    rig.freeze(NEAR, false);
    rig.rounds(SETTLE_ROUNDS);
    let confirmation = a.confirmed(if pattern { "psubscribe" } else { "subscribe" }, name, 1);
    let early = publisher.taken(&rig);
    assert_eq!(a.taken(&rig), confirmation, "the confirmation alone (publisher read {early:?})");
    assert_eq!(early, ":0\r\n", "the subscription was not confirmed");
    assert_eq!(reserved_skips(&rig), 1, "engagement: the fan met the window");
    let late = exchange(&mut rig, &mut publisher, &[&[b"PUBLISH", &ch, b"late"]]);
    assert_eq!(late, ":1\r\n");
    let want = if pattern { a.pmessage(name, &ch, b"late") } else { a.message(&ch, b"late") };
    assert_eq!(a.taken(&rig), want);
}

#[test]
fn a_fan_behind_the_deltas_ack_channel_resp2() {
    a_fan_behind_the_deltas_ack(Protocol::Resp2, b"SUBSCRIBE");
}

#[test]
fn a_fan_behind_the_deltas_ack_channel_resp3() {
    a_fan_behind_the_deltas_ack(Protocol::Resp3, b"SUBSCRIBE");
}

#[test]
fn a_fan_behind_the_deltas_ack_pattern_resp2() {
    a_fan_behind_the_deltas_ack(Protocol::Resp2, b"PSUBSCRIBE");
}

#[test]
fn a_fan_behind_the_deltas_ack_pattern_resp3() {
    a_fan_behind_the_deltas_ack(Protocol::Resp3, b"PSUBSCRIBE");
}

/// Where the two names of an unsubscribe lane are owned: `n` is left, `m` is kept.
struct Lane {
    n_owner: u16,
    m_owner: u16,
    pattern: bool,
}

/// Subscribed to `n` and `m`, the subscriber sends `UNSUBSCRIBE n` and its cell is frozen in the
/// round that sent the delta; a publisher on [`OWNER`] then runs `PUBLISH n` + `PUBLISH m`, so all
/// of it reaches the subscriber's cell in one drain. The `PUBLISH n` reads 0, so it ran after the
/// `UNSUBSCRIBE`, and the later push for `m` follows `unsubscribe n`.
fn unsubscribe_amid_a_publisher(proto: Protocol, lane: &Lane) {
    let mut rig = Rig::new(2);
    let mut a = Client::connect(&mut rig, NEAR, 100, proto);
    let mut publisher = Client::connect(&mut rig, OWNER, 101, Protocol::Resp2);
    let (n, m) = (rig.key_on(lane.n_owner, "n"), rig.key_on(lane.m_owner, "m"));
    let (name, left): (&[u8], &str) =
        if lane.pattern { (b"n:*", "punsubscribe") } else { (&n, "unsubscribe") };
    let (enter, leave): (&[u8], &[u8]) = if lane.pattern {
        (b"PSUBSCRIBE", b"PUNSUBSCRIBE")
    } else {
        (b"SUBSCRIBE", b"UNSUBSCRIBE")
    };
    let entered = exchange(&mut rig, &mut a, &[&[enter, name], &[b"SUBSCRIBE", &m]]);
    assert!(entered.ends_with(":2\r\n"), "both confirmed: {entered:?}");
    a.send(&rig, &[&[leave, name]]);
    rig.rounds(1);
    rig.freeze(NEAR, true);
    publisher.send(&rig, &[&[b"PUBLISH", &n, b"missed"], &[b"PUBLISH", &m, b"kept"]]);
    rig.rounds(SETTLE_ROUNDS);
    rig.freeze(NEAR, false);
    rig.rounds(SETTLE_ROUNDS);
    assert_eq!(publisher.taken(&rig), ":0\r\n:1\r\n", "engagement: the PUBLISH n missed A");
    let want = a.confirmed(left, name, 1) + &a.message(&m, b"kept");
    assert_eq!(a.taken(&rig), want, "no push ordered after the {left} precedes it");
}

#[test]
fn unsubscribe_amid_a_publisher_channel_resp2() {
    let lane = Lane { n_owner: 1, m_owner: 1, pattern: false };
    unsubscribe_amid_a_publisher(Protocol::Resp2, &lane);
}

#[test]
fn unsubscribe_amid_a_publisher_channel_resp3() {
    let lane = Lane { n_owner: 1, m_owner: 1, pattern: false };
    unsubscribe_amid_a_publisher(Protocol::Resp3, &lane);
}

#[test]
fn unsubscribe_amid_a_publisher_pattern_resp2() {
    let lane = Lane { n_owner: 1, m_owner: 1, pattern: true };
    unsubscribe_amid_a_publisher(Protocol::Resp2, &lane);
}

#[test]
fn unsubscribe_amid_a_publisher_pattern_resp3() {
    let lane = Lane { n_owner: 1, m_owner: 1, pattern: true };
    unsubscribe_amid_a_publisher(Protocol::Resp3, &lane);
}

/// The subscriber's own cell owning `m`: the ack wakes the pump and the `INF.PUB` the publish
/// queue, two tasks of one drain. The wake order decides what a rule that confirms after the ack
/// reads, so this row is no canary's target.
#[test]
fn unsubscribe_amid_a_publish_its_own_cell_owns() {
    for proto in [Protocol::Resp2, Protocol::Resp3] {
        let lane = Lane { n_owner: 1, m_owner: 0, pattern: false };
        unsubscribe_amid_a_publisher(proto, &lane);
    }
}

/// The control of the unsubscribe lane: the subscriber's own cell owning `n`, no delta is in
/// flight, and every rule reads the same bytes.
#[test]
fn unsubscribe_with_no_delta_in_flight_reads_the_same() {
    for proto in [Protocol::Resp2, Protocol::Resp3] {
        let lane = Lane { n_owner: 0, m_owner: 1, pattern: false };
        unsubscribe_amid_a_publisher(proto, &lane);
    }
}

/// An `UNSUBSCRIBE` whose delta waits on a frozen owner is confirmed at once, and the command
/// behind it waits for the delta's ack; a peer that resets meanwhile leaves nothing behind.
#[test]
fn an_unsubscribe_is_confirmed_ahead_of_its_deltas_ack() {
    for (proto, reset) in
        [(Protocol::Resp2, false), (Protocol::Resp3, false), (Protocol::Resp2, true)]
    {
        let mut rig = Rig::new(2);
        let mut a = Client::connect(&mut rig, NEAR, 100, proto);
        let mut publisher = Client::connect(&mut rig, OWNER, 101, Protocol::Resp2);
        let n = rig.key_on(1, "n");
        let entered = exchange(&mut rig, &mut a, &[&[b"SUBSCRIBE", &n]]);
        assert_eq!(entered, a.confirmed("subscribe", &n, 1));
        rig.freeze(OWNER, true);
        let left = exchange(&mut rig, &mut a, &[&[b"UNSUBSCRIBE", &n], &[b"PING"]]);
        assert_eq!(left, a.confirmed("unsubscribe", &n, 0), "the PING waits for the delta's ack");
        if reset {
            rig.reset(a.cell, a.fd);
            rig.rounds(SETTLE_ROUNDS);
        }
        rig.freeze(OWNER, false);
        rig.rounds(SETTLE_ROUNDS);
        assert_eq!(a.taken(&rig), if reset { "" } else { "+PONG\r\n" });
        let none = exchange(&mut rig, &mut publisher, &[&[b"PUBLISH", &n, b"late"]]);
        assert_eq!(none, ":0\r\n");
        assert_eq!(pubsub_bytes(&rig), 0, "no list, reserved set or count holds the name");
    }
}

/// A peer that resets with its `SUBSCRIBE` still waiting, on an owed reply or on its delta's ack:
/// no frame reaches it, and no list, count or publish knows it afterwards.
#[test]
fn a_reset_inside_the_window_leaves_no_subscriber() {
    for behind_get in [true, false] {
        let mut rig = Rig::new(2);
        let mut a = Client::connect(&mut rig, NEAR, 100, Protocol::Resp3);
        let mut other = Client::connect(&mut rig, NEAR, 101, Protocol::Resp2);
        let (key, ch) = (rig.key_on(1, "k"), rig.key_on(1, "ch"));
        rig.freeze(OWNER, true);
        let (get, subscribe): ([&[u8]; 2], [&[u8]; 2]) = ([b"GET", &key], [b"SUBSCRIBE", &ch]);
        let pipeline: &[&[&[u8]]] = if behind_get { &[&get, &subscribe] } else { &[&subscribe] };
        assert_eq!(exchange(&mut rig, &mut a, pipeline), "", "engagement: the command waits");
        rig.reset(a.cell, a.fd);
        rig.rounds(SETTLE_ROUNDS);
        rig.freeze(OWNER, false);
        rig.rounds(SETTLE_ROUNDS);
        assert_eq!(a.taken(&rig), "", "behind a GET: {behind_get}");
        assert_unsubscribed(&mut rig, &mut other, &ch, &format!("behind a GET: {behind_get}"));
    }
}

/// `HELLO 3` + `SUBSCRIBE ch` + `HELLO 2`: each takes effect at its place, so the confirmation is
/// a RESP3 push and the second reply a RESP2 array.
#[test]
fn a_confirmation_keeps_the_protocol_of_its_place() {
    let mut rig = Rig::new(2);
    let mut a = Client::connect(&mut rig, NEAR, 100, Protocol::Resp2);
    let ch = rig.key_on(1, "ch");
    let pipeline: [&[&[u8]]; 3] = [&[b"HELLO", b"3"], &[b"SUBSCRIBE", &ch], &[b"HELLO", b"2"]];
    let read = exchange(&mut rig, &mut a, &pipeline);
    a.proto = Protocol::Resp3;
    let confirmation = a.confirmed("subscribe", &ch, 1);
    let (hello3, hello2) = read.split_once(&confirmation).expect("a RESP3 confirmation");
    assert!(hello3.starts_with('%') && hello3.ends_with("*0\r\n"), "{hello3:?}");
    assert!(hello2.starts_with('*') && hello2.ends_with("*0\r\n"), "{hello2:?}");
}

/// A peer's window under another's 1→0: B's `SUBSCRIBE n` waits on its delta, C confirms and
/// leaves `n` on the same cell, and the cell goes on bearing `n` for B.
#[test]
fn a_peers_unsubscribe_keeps_the_cell_a_waiting_subscription_bears() {
    for proto in [Protocol::Resp2, Protocol::Resp3] {
        let mut rig = Rig::new(2);
        let mut b = Client::connect(&mut rig, NEAR, 100, proto);
        let mut c = Client::connect(&mut rig, NEAR, 101, proto);
        let mut publisher = Client::connect(&mut rig, OWNER, 102, Protocol::Resp2);
        let n = rig.key_on(1, "n");
        rig.freeze(OWNER, true);
        assert_eq!(exchange(&mut rig, &mut b, &[&[b"SUBSCRIBE", &n]]), "", "engagement");
        let left = exchange(&mut rig, &mut c, &[&[b"SUBSCRIBE", &n], &[b"UNSUBSCRIBE", &n]]);
        assert_eq!(left, c.confirmed("subscribe", &n, 1) + &c.confirmed("unsubscribe", &n, 0));
        rig.freeze(OWNER, false);
        rig.rounds(SETTLE_ROUNDS);
        let thawed = b.taken(&rig);
        assert_eq!(thawed, b.confirmed("subscribe", &n, 1));
        let count = exchange(&mut rig, &mut publisher, &[&[b"PUBLISH", &n, b"late"]]);
        assert_eq!(count, ":1\r\n", "the owner's fan names the cell");
        let delivered = b.taken(&rig);
        assert_eq!(delivered, b.message(&n, b"late"));
        assert_eq!(c.taken(&rig), "");
    }
}

/// A bare `UNSUBSCRIBE` of every name amid a publish to each, every round: a name's pushes are the
/// publishes that counted the subscriber, and none follows its `unsubscribe`.
#[test]
fn a_bare_unsubscribe_ends_every_name_amid_publishes() {
    const NAMES: usize = 8;
    for proto in [Protocol::Resp2, Protocol::Resp3] {
        let mut rig = Rig::new(2);
        let mut a = Client::connect(&mut rig, NEAR, 100, proto);
        let mut publisher = Client::connect(&mut rig, OWNER, 101, Protocol::Resp2);
        let names = rig.keys_on(1, "n", NAMES);
        let mut subscribe: Vec<&[u8]> = vec![b"SUBSCRIBE"];
        subscribe.extend(names.iter().map(Vec::as_slice));
        let entered = exchange(&mut rig, &mut a, &[&subscribe]);
        assert!(entered.ends_with(":8\r\n"), "every name confirmed: {entered:?}");
        for round in 0..8 {
            for name in &names {
                publisher.send(&rig, &[&[b"PUBLISH", name, b"x"]]);
            }
            if round == 2 {
                a.send(&rig, &[&[b"UNSUBSCRIBE"]]);
            }
            rig.rounds(1);
        }
        rig.rounds(SETTLE_ROUNDS);
        let (wire, counts) = (a.taken(&rig), publisher.taken(&rig));
        let counts: Vec<&str> = counts.split_terminator("\r\n").collect();
        assert_eq!(counts.len(), 8 * NAMES);
        assert_eq!(counts[counts.len() - 1], ":0", "engagement: the publishes outlast the names");
        for (at, name) in names.iter().enumerate() {
            let counted = counts.iter().skip(at).step_by(NAMES).filter(|c| **c == ":1").count();
            let (message, leave) =
                (a.message(name, b"x"), format!("unsubscribe\r\n{}", bulk(name)));
            let (before, after) = wire.split_once(&leave).expect("each name is confirmed left");
            assert_eq!(before.matches(&message).count(), counted, "{proto:?} {name:?}");
            assert!(counted > 0, "engagement: the name received before it was left");
            assert!(!after.contains(&message), "a push for {name:?} follows its unsubscribe");
        }
    }
}

/// `GET k` + `SUBSCRIBE ch` while the key's owner is frozen, the channel's owner running: the
/// delta's ack comes first, and the replies leave in command order nonetheless.
#[test]
fn replies_and_confirmations_leave_in_command_order() {
    for proto in [Protocol::Resp2, Protocol::Resp3] {
        let (mut rig, mut a, _, key, ch) = blocked_get_node(proto, 2);
        rig.freeze(OWNER, true);
        let held = exchange(&mut rig, &mut a, &[&[b"GET", &key], &[b"SUBSCRIBE", &ch]]);
        assert_eq!(held, "", "wire.reply_order: no confirmation precedes the GET's reply");
        rig.freeze(OWNER, false);
        rig.rounds(SETTLE_ROUNDS);
        let thawed = a.taken(&rig);
        assert_eq!(thawed, a.nil() + &a.confirmed("subscribe", &ch, 1));
    }
}

/// A `GET` + `SUBSCRIBE ch` on a cell whose other subscriber already bears `ch`, so no delta is
/// sent and none is awaited, with two publishes to the subscriber it joins.
#[test]
fn a_subscription_that_sends_no_delta_is_answered() {
    for proto in [Protocol::Resp2, Protocol::Resp3] {
        let (mut rig, mut a, mut publisher, key, ch) = blocked_get_node(proto, 2);
        let mut other = Client::connect(&mut rig, NEAR, 102, proto);
        let entered = exchange(&mut rig, &mut other, &[&[b"SUBSCRIBE", &ch]]);
        assert_eq!(entered, other.confirmed("subscribe", &ch, 1));
        let read = exchange(&mut rig, &mut a, &[&[b"GET", &key], &[b"SUBSCRIBE", &ch]]);
        let want = a.nil() + &a.confirmed("subscribe", &ch, 1);
        assert_eq!(read, want, "wire.complete: every command is answered");
        let counts = exchange(&mut rig, &mut publisher, &[&[b"PUBLISH", &ch, b"both"]]);
        assert_eq!(counts, ":2\r\n");
        let (first, second) = (a.taken(&rig), other.taken(&rig));
        assert_eq!((&first, &second), (&a.message(&ch, b"both"), &other.message(&ch, b"both")));
    }
}

/// A `SUBSCRIBE` of more names than the connection's delta window while their owner is frozen, and
/// a publish the owner runs, as it thaws, before the last name's delta is sent: it reaches the
/// subscriber if that name's confirmation is on its wire.
#[test]
fn a_publish_run_after_a_confirmation_reaches_the_subscriber() {
    const NAMES: usize = 2 * crate::limits::GATE_UNITS_PER_CONN_TASK as usize;
    for proto in [Protocol::Resp2, Protocol::Resp3] {
        let mut rig = Rig::new(2);
        let mut a = Client::connect(&mut rig, NEAR, 100, proto);
        let mut publisher = Client::connect(&mut rig, OWNER, 101, Protocol::Resp2);
        let names = rig.keys_on(1, "n", NAMES);
        let last = names.last().expect("a name");
        rig.freeze(OWNER, true);
        let mut subscribe: Vec<&[u8]> = vec![b"SUBSCRIBE"];
        subscribe.extend(names.iter().map(Vec::as_slice));
        let window = exchange(&mut rig, &mut a, &[&subscribe]);
        let confirmed = window.contains(&a.confirmed("subscribe", last, NAMES));
        rig.freeze(OWNER, false);
        let early = exchange(&mut rig, &mut publisher, &[&[b"PUBLISH", last, b"early"]]);
        rig.rounds(SETTLE_ROUNDS);
        let reached = a.taken(&rig).contains(&a.message(last, b"early"));
        assert!(
            reached || !confirmed,
            "order.reach_after_confirm: a publish run after the confirmation (read {early:?})"
        );
        assert_eq!(early, ":0\r\n", "engagement: the publish ran before the last name's delta");
        assert_eq!(window, "", "engagement: the command waits on its deltas");
        let late = exchange(&mut rig, &mut publisher, &[&[b"PUBLISH", last, b"late"]]);
        assert_eq!(late, ":1\r\n");
        let delivered = a.taken(&rig);
        assert_eq!(delivered, a.message(last, b"late"));
    }
}

/// Subscribed to two names of one owner, an `UNSUBSCRIBE` of one: the other's publishes go on
/// reaching the subscriber.
#[test]
fn an_unsubscribe_leaves_the_connections_other_name_reached() {
    for proto in [Protocol::Resp2, Protocol::Resp3] {
        let mut rig = Rig::new(2);
        let mut a = Client::connect(&mut rig, NEAR, 100, proto);
        let mut publisher = Client::connect(&mut rig, OWNER, 101, Protocol::Resp2);
        let (n, m) = (rig.key_on(1, "n"), rig.key_on(1, "m"));
        let entered = exchange(&mut rig, &mut a, &[&[b"SUBSCRIBE", &m], &[b"SUBSCRIBE", &n]]);
        assert_eq!(entered, a.confirmed("subscribe", &m, 1) + &a.confirmed("subscribe", &n, 2));
        let left = exchange(&mut rig, &mut a, &[&[b"UNSUBSCRIBE", &n]]);
        assert_eq!(left, a.confirmed("unsubscribe", &n, 1));
        let count = exchange(&mut rig, &mut publisher, &[&[b"PUBLISH", &m, b"kept"]]);
        let delivered = a.taken(&rig);
        let reach = "order.reach_after_confirm: a publish run after the confirmation";
        assert_eq!(delivered, a.message(&m, b"kept"), "{reach} (read {count:?})");
        assert_eq!(count, ":1\r\n");
    }
}

/// A connection gone ahead of its confirm step leaves nothing reserved: the step on its vacant slot
/// ends the reservation and names the 1→0 its deltas are owed, a name another connection reserved
/// aside.
#[test]
fn a_vacant_slots_reservation_ends_at_its_confirm_step() {
    let key = |slot| ConnKey { slot, generation: 1 };
    let mut slab: ConnSlab = ConnSlab::new(1);
    let mut registry = PubSubCell::new(2);
    let _standing = registry.reserve(SubKind::Channel, vec![b"m".to_vec()], key(1));
    let standing_bytes = registry.state_bytes();
    let names = vec![b"n".to_vec(), b"m".to_vec()];
    let reservation = registry.reserve(SubKind::Channel, names, key(0));
    let mut frames = OpenReply::new(Vec::new());
    RespWriter::new(frames.reply(), Protocol::Resp2).int(1);
    let frames = frames.finish();
    let step = ConfirmStep::Subscribe { reservation, frames: &frames };
    let mut grant = Some(ReplyGrant::unlinked(Wants::ONE));
    let (emitted, notes) = slab.confirm(Drained::over_no_window(&mut grant), &mut registry, step);
    assert_eq!(emitted, Emitted::Vacant);
    assert_eq!(notes, [(SubKind::Channel, b"n".to_vec(), -1)]);
    assert_eq!(registry.state_bytes(), standing_bytes, "the reservation is released");
}

/// Nothing of `ch` stands once its subscriber has gone: to another cell's client no cell counts
/// one, the owner's structure lists it no more (its last 1→0 applied), and a publish meets none.
fn assert_unsubscribed(rig: &mut Rig, other: &mut Client, ch: &[u8], leg: &str) {
    let numsub: &[&[u8]] = &[b"PUBSUB", b"NUMSUB", ch];
    let channels: &[&[u8]] = &[b"PUBSUB", b"CHANNELS", ch];
    let read = exchange(rig, other, &[numsub, channels, &[b"PUBLISH", ch, b"late"]]);
    assert_eq!(read, format!("*2\r\n{}:0\r\n*0\r\n:0\r\n", bulk(ch)), "{leg}");
    assert_eq!(pubsub_bytes(rig), 0, "{leg}");
}

/// A peer that half-closes while its command is held behind a frozen owner's `GET` is owed the
/// command's confirmation, which the flushing slot sends (ADR-0196).
#[test]
fn a_half_closed_peer_is_written_the_confirmation_it_waits_for() {
    for (verb, before, left) in [(&b"SUBSCRIBE"[..], false, 1), (&b"UNSUBSCRIBE"[..], true, 0)] {
        let leg = String::from_utf8_lossy(verb).to_lowercase();
        let mut rig = Rig::new(2);
        let mut a = Client::connect(&mut rig, NEAR, 100, Protocol::Resp3);
        let mut other = Client::connect(&mut rig, NEAR, 101, Protocol::Resp2);
        let (key, ch) = (rig.key_on(1, "k"), rig.key_on(1, "ch"));
        if before {
            exchange(&mut rig, &mut a, &[&[b"SUBSCRIBE", &ch]]);
        }
        rig.freeze(OWNER, true);
        assert_eq!(exchange(&mut rig, &mut a, &[&[b"GET", &key], &[verb, &ch]]), "", "{leg}");
        rig.eof(a.cell, a.fd);
        rig.rounds(SETTLE_ROUNDS);
        rig.freeze(OWNER, false);
        rig.rounds(SETTLE_ROUNDS);
        let confirmed = a.nil() + &a.confirmed(&leg, &ch, left);
        assert_eq!(a.taken(&rig), confirmed, "the half-closed peer's confirmation: {leg}");
        assert_unsubscribed(&mut rig, &mut other, &ch, &leg);
    }
}

/// The same with the delta in flight: the slot is flushing at the confirm step of a reservation.
#[test]
fn a_peer_half_closed_inside_its_window_is_written_the_confirmation() {
    let mut rig = Rig::new(2);
    let mut a = Client::connect(&mut rig, NEAR, 100, Protocol::Resp3);
    let mut other = Client::connect(&mut rig, NEAR, 101, Protocol::Resp2);
    let ch = rig.key_on(1, "ch");
    rig.freeze(OWNER, true);
    assert_eq!(exchange(&mut rig, &mut a, &[&[b"SUBSCRIBE", &ch]]), "");
    rig.eof(a.cell, a.fd);
    rig.rounds(SETTLE_ROUNDS);
    rig.freeze(OWNER, false);
    rig.rounds(SETTLE_ROUNDS);
    let confirmed = a.confirmed("subscribe", &ch, 1);
    assert_eq!(a.taken(&rig), confirmed, "the half-closed peer's confirmation");
    assert_unsubscribed(&mut rig, &mut other, &ch, "reserved");
}
