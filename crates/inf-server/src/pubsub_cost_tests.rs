//! What a connection's subscriptions cost (ADR-0248 D8, D12): the work of a name does not grow with
//! the names held, MAINTAIN reads none, and one connection makes a node hold a bounded number of
//! bytes. Work is counted, never timed (ADR-0240): the sets and the routing index meter what is
//! read of them. The frames' oracle is a model of one Redis client, written here.

use super::push_order_tests::{Client, bulk, exchange, settle};
use super::wire_rig::Rig;
use super::*;
use crate::limits::SUBSCRIPTION_SLICE_NAMES;
use crate::pubsub::{SetReads, charge_for_test, lower_bound_for_test, take_member_reads};
use inf_alloc::CountingAllocator;
use std::collections::BTreeSet;

/// Requested bytes this thread's allocations hold.
fn live_bytes() -> i64 {
    let allocator = CountingAllocator::new();
    allocator.thread_bytes() as i64 - allocator.thread_freed_bytes() as i64
}

/// What an allocation takes past its request: a chunk header, then 16-byte granules.
fn chunk_slack(length: usize) -> i64 {
    ((length + 8).next_multiple_of(16).max(32) - length) as i64
}

/// The bytes a node of `cells` holds for one connection's `names`: its own set's, its cell's
/// lists', and the routing index's, with what each kept gauge says of them.
pub(super) struct Held {
    pub(super) own: i64,
    pub(super) lists: i64,
    pub(super) index: i64,
    own_gauge: usize,
    lists_gauge: usize,
    index_gauge: usize,
}

pub(super) fn hold(kind: SubKind, names: &[Vec<u8>], cells: u16) -> Held {
    let slack = names.iter().map(|name| chunk_slack(name.len())).sum::<i64>();
    let mut subscriptions = Subscriptions::default();
    let mut near: PubSubCell<u64> = PubSubCell::new(cells);
    // A channel is at one owner; a pattern is on every cell, each copy as this one.
    let mut owner: PubSubCell<u64> = PubSubCell::new(cells);
    let start = live_bytes();
    for command in names.chunks(1_000) {
        let argv: Vec<&[u8]> = command.iter().map(Vec::as_slice).collect();
        let admitted = subscriptions.admits(kind, &argv, cells).expect("within the bound");
        subscriptions.gain(admitted, Standing::Confirmed, |_, _, _| {});
    }
    let own = live_bytes();
    for command in names.chunks(1_000) {
        let reservation = near.reserve(kind, command.to_vec(), 7);
        near.commit(reservation, &conn::Confirming::over_no_window(Side::Counted));
    }
    let lists = live_bytes();
    for name in names {
        owner.apply_delta(kind, name, 0, 1);
    }
    let index = live_bytes();
    Held {
        own: own - start + slack,
        lists: lists - own + slack,
        index: index - lists + slack + names.len() as i64 * chunk_slack(4 * usize::from(cells)),
        own_gauge: subscriptions.own_bytes(),
        lists_gauge: near.state_bytes(),
        index_gauge: owner.state_bytes(),
    }
}

/// `count` names of `length` bytes, ascending; shuffled by a multiplier coprime to a power of ten.
fn names(count: usize, length: usize, shuffled: bool) -> Vec<Vec<u8>> {
    let place = |at: usize| if shuffled { at * 7_919 % count } else { at };
    (0..count).map(|at| format!("{:0length$}", place(at)).into_bytes()).collect()
}

/// A connection's sets stand while it holds a name of either kind: the end of its last one, by
/// name or in a slice, frees them, and it is a subscriber no more.
#[test]
fn the_sets_are_freed_with_their_last_name() {
    let (channel, pattern) = (SubKind::Channel, SubKind::Pattern);
    for by_name in [false, true] {
        let start = live_bytes();
        let mut subscriptions = Subscriptions::default();
        assert_eq!(live_bytes(), start, "a connection that holds no name has no sets");
        subscriptions.hold_for_test(channel, b"news");
        let one = subscriptions.own_bytes();
        subscriptions.hold_for_test(pattern, b"new*");
        assert!(live_bytes() > start, "engagement: two names");
        assert!(2 * one > subscriptions.own_bytes(), "the gauge counts the sets' own allocation");
        let mut end = |kind, name: &[u8]| match by_name {
            true => assert!(subscriptions.end(kind, name).is_some(), "a held name ends"),
            false => subscriptions.end_first(&[channel, pattern], 1, |_, _, _| {}),
        };
        end(channel, b"news");
        end(pattern, b"new*");
        let left = (subscriptions.len(), subscriptions.own_bytes(), live_bytes() - start);
        assert_eq!(left, (0, 0, 0), "names, the gauge and the heap, by name: {by_name}");
        assert!(subscriptions.is_empty(), "a subscriber of nothing, by name: {by_name}");
    }
}

/// The charge covers what the allocator reads of a connection's names and passes it by a quarter at
/// most, in either order, and each kept gauge is within a tenth of what it stands for.
#[test]
fn the_charge_covers_what_a_node_holds() {
    for (kind, count, length, cells) in [
        (SubKind::Channel, 100_000, 16, 4),
        (SubKind::Channel, 100_000, 40, 4),
        (SubKind::Pattern, 10_000, 16, 4),
        // The lengths a chunk rounds up the most, and the node whose counts it does.
        (SubKind::Channel, 100_000, 5, 4),
        (SubKind::Channel, 100_000, 25, 4),
        (SubKind::Channel, 100_000, 41, 4),
        (SubKind::Channel, 100_000, 16, 1),
        (SubKind::Channel, 100_000, 5, 1),
        (SubKind::Pattern, 10_000, 5, 1),
        (SubKind::Pattern, 10_000, 5, 7),
    ] {
        for shuffled in [false, true] {
            let held = hold(kind, &names(count, length, shuffled), cells);
            let copies = match kind {
                SubKind::Channel => 1,
                SubKind::Pattern => i64::from(cells),
            };
            let read = held.own + held.lists + copies * held.index;
            let charge = count as i64 * charge_for_test(kind, length, cells) as i64;
            let leg = format!(
                "{kind:?} of {length}, {cells} cells, shuffled: {shuffled}, read {read} of {charge}"
            );
            assert!(charge >= read, "subs-charge-under: {leg}");
            assert!(4 * charge <= 5 * read, "subs-charge-over: {leg}");
            // The estimates are read at names of 16 bytes, whose chunks round the same each time.
            // The registry's is one gauge over the lists and the index.
            let (registry, kept) = (held.lists + held.index, held.lists_gauge + held.index_gauge);
            let gauges = [("own", held.own, held.own_gauge), ("registry", registry, kept)];
            for (gauge, read, kept) in gauges.into_iter().filter(|_| length == 16 && cells == 4) {
                let off = (kept as i64 - read).abs();
                assert!(10 * off <= read, "subs-gauge-off: {gauge}: {kept} for {read}: {leg}");
            }
        }
    }
}

/// Connections of one channel: each pays its own set's first node and a place among the list's
/// members, less than it is charged, and the kept gauge follows the members in either order.
#[test]
fn connections_of_one_channel_are_charged_past_what_they_hold() {
    const CONNS: u64 = 10_000;
    let argv: [&[u8]; 1] = [b"one:channel:0001"];
    for shuffled in [false, true] {
        let mut held = Vec::with_capacity(CONNS as usize);
        let start = live_bytes();
        for _ in 0..CONNS {
            let mut subscriptions = Subscriptions::default();
            let admitted =
                subscriptions.admits(SubKind::Channel, &argv, 4).expect("within the bound");
            subscriptions.gain(admitted, Standing::Confirmed, |_, _, _| {});
            held.push(subscriptions);
        }
        let own = (live_bytes() - start) / CONNS as i64 + chunk_slack(16);
        let mut near: PubSubCell<u64> = PubSubCell::new(4);
        let start = live_bytes();
        for at in 0..CONNS {
            let conn = if shuffled { at * 7_919 % CONNS } else { at };
            let reservation = near.reserve(SubKind::Channel, vec![argv[0].to_vec()], conn);
            near.commit(reservation, &conn::Confirming::over_no_window(Side::Counted));
        }
        let member = (live_bytes() - start) / CONNS as i64;
        let kept = near.state_bytes() as i64 / CONNS as i64;
        let charge = charge_for_test(SubKind::Channel, 16, 4) as i64;
        let leg = format!("shuffled: {shuffled}: {own} and {member} a connection of {charge}");
        assert!(own > 150 && member > 8, "engagement: {leg}");
        assert!(own + member <= charge, "subs-one-channel: {leg}");
        assert!(5 * (kept - member).abs() <= member, "subs-gauge-off: members: {kept}: {leg}");
    }
}

// ---- the work of a name ----------------------------------------------------------------------

const NEAR: usize = 0;
const OWNER: usize = 1;
/// The names of a command, under the parser's 1,023.
const COMMAND_NAMES: usize = 1_000;

/// What `client` reads next, `length` bytes of it.
fn read_whole(rig: &mut Rig, client: &mut Client, length: usize) -> String {
    let mut read = String::new();
    for _ in 0..4_096 {
        if read.len() >= length {
            break;
        }
        rig.rounds(1);
        read += &client.taken(rig);
    }
    read
}

/// `SUBSCRIBE` or `UNSUBSCRIBE` of `names` in commands of 1,000, checking each confirmation; `held`
/// is the count before the first.
fn run(rig: &mut Rig, client: &mut Client, does: SubVerb, names: &[Vec<u8>], held: usize) {
    let verb = match does {
        SubVerb::Subscribe => "SUBSCRIBE",
        SubVerb::Unsubscribe => "UNSUBSCRIBE",
    };
    let mut count = held;
    for command in names.chunks(COMMAND_NAMES) {
        let mut argv: Vec<&[u8]> = vec![verb.as_bytes()];
        argv.extend(command.iter().map(Vec::as_slice));
        let mut want = String::new();
        for name in command {
            count = match does {
                SubVerb::Subscribe => count + 1,
                SubVerb::Unsubscribe => count - 1,
            };
            want += &client.confirmed(&verb.to_ascii_lowercase(), name, count);
        }
        client.send(rig, &[&argv]);
        assert!(read_whole(rig, client, want.len()) == want, "{verb}: its confirmations");
    }
}

/// A bare `UNSUBSCRIBE` of `names`, in the order of their bytes.
fn run_bare(rig: &mut Rig, client: &mut Client, names: &[Vec<u8>]) {
    let mut sorted: Vec<&Vec<u8>> = names.iter().collect();
    sorted.sort();
    let left = (0..sorted.len()).rev();
    let want: String = sorted
        .iter()
        .zip(left)
        .map(|(name, left)| client.confirmed("unsubscribe", name, left))
        .collect();
    client.send(rig, &[&[b"UNSUBSCRIBE"]]);
    assert!(read_whole(rig, client, want.len()) == want, "a bare form ends in name order");
}

/// Subscribed, ended by name, subscribed and ended by one bare form, from the wire: each count at
/// 2n is exactly twice the one at n, so no name costs the names already held.
#[test]
fn a_names_work_does_not_grow_with_the_names_held() {
    let reads = |count: usize| {
        let mut rig = Rig::new(2);
        let mut client = Client::connect(&mut rig, NEAR, 100, Protocol::Resp3);
        let names = names(count, 8, false);
        let _ = SetReads::take();
        run(&mut rig, &mut client, SubVerb::Subscribe, &names, 0);
        run(&mut rig, &mut client, SubVerb::Unsubscribe, &names, count);
        run(&mut rig, &mut client, SubVerb::Subscribe, &names, 0);
        run_bare(&mut rig, &mut client, &names);
        SetReads::take()
    };
    let (one, two) = (reads(8_192), reads(16_384));
    assert!(one.lookups >= 3 * 8_192, "engagement: {one:?}");
    assert!(one.entries >= 8_192, "engagement: the bare form read its names: {one:?}");
    let doubled = SetReads { lookups: 2 * one.lookups, entries: 2 * one.entries };
    assert_eq!(two, doubled, "subs-work-superlinear: {one:?} at n");
}

/// The routing index's entries a walk read, over every cell.
fn index_reads(rig: &Rig) -> usize {
    rig.cells.iter().map(|cell| cell.plane.shared.pubsub.borrow().index_reads_for_test()).sum()
}

/// MAINTAIN reads kept numbers, and a command that runs under the connection's context borrows its
/// set: neither reads a name, at n and at 2n held.
#[test]
fn an_iteration_and_a_mirror_read_no_name() {
    for count in [8_192, 16_384] {
        let mut rig = Rig::new(2);
        let mut client = Client::connect(&mut rig, NEAR, 100, Protocol::Resp3);
        let names = names(count, 8, false);
        run(&mut rig, &mut client, SubVerb::Subscribe, &names, 0);
        settle(&mut rig);
        let _ = SetReads::take();
        let index = index_reads(&rig);
        rig.clock.advance(crate::limits::CONN_LAP_PERIOD);
        rig.rounds(64);
        assert_eq!(SetReads::take().entries, 0, "subs-sweep-reads: {count} names held");
        assert_eq!(index_reads(&rig), index, "subs-gauge-reads: {count} names held");
        let node = &rig.cells[NEAR].plane.shared.node;
        assert!(node.conn_state_bytes.get() > 8 * count as u64, "engagement: the lap ran");
        let owned = rig.cells.iter().map(|cell| cell.plane.shared.node.pubsub_channels.get());
        assert_eq!(owned.sum::<u64>(), count as u64, "engagement: the gauges ran");
        // Queued behind a read its frozen owner holds, so the pump runs each under a mirror of the
        // context; with no reply owed, PARSE runs it on the context itself.
        let key = rig.key_on(OWNER as u16, "k");
        rig.freeze(OWNER, true);
        let select: &[&[u8]] = &[b"SELECT", b"0"];
        client.send(&rig, &[&[b"GET", &key]]);
        client.send(&rig, &[select; 64]);
        rig.rounds(4);
        assert_eq!(client.taken(&rig), "", "engagement: the read is owed");
        rig.freeze(OWNER, false);
        let want = client.nil() + &"+OK\r\n".repeat(64);
        assert_eq!(read_whole(&mut rig, &mut client, want.len()), want);
        assert_eq!(SetReads::take().entries, 0, "subs-mirror-reads: {count} names held");
        // The set was put back whole.
        run(&mut rig, &mut client, SubVerb::Unsubscribe, &names[..1], count);
    }
}

// ---- the frames ------------------------------------------------------------------------------

type Matches = fn(usize) -> bool;

/// The patterns of the script, each with what it matches of the channels `n0` to `n19`.
const PATTERNS: [(&[u8], Matches); 5] = [
    (b"*", |_| true),
    (b"n1*", |n| n == 1 || (10..20).contains(&n)),
    (b"n?", |n| n < 10),
    (b"n[34]", |n| n == 3 || n == 4),
    (b"x*", |_| false),
];

/// One client of a Redis server, whose bare forms end in name order: the names it holds, and what
/// each of the six commands answers it in RESP3.
#[derive(Default)]
struct Model {
    channels: BTreeSet<Vec<u8>>,
    patterns: BTreeSet<Vec<u8>>,
}

impl Model {
    fn held(&mut self, verb: &[u8]) -> &mut BTreeSet<Vec<u8>> {
        if verb.ends_with(b"PSUBSCRIBE") || verb.ends_with(b"PUNSUBSCRIBE") {
            &mut self.patterns
        } else {
            &mut self.channels
        }
    }

    fn confirmed(&self, verb: &[u8], name: Option<&[u8]>) -> String {
        let name = name.map_or("_\r\n".to_string(), bulk);
        let count = self.channels.len() + self.patterns.len();
        format!(">3\r\n{}{name}:{count}\r\n", bulk(&verb.to_ascii_lowercase()))
    }

    fn subscribe(&mut self, verb: &[u8], names: &[&[u8]]) -> String {
        let confirm = |name: &&[u8]| {
            self.held(verb).insert(name.to_vec());
            self.confirmed(verb, Some(name))
        };
        names.iter().map(confirm).collect()
    }

    fn unsubscribe(&mut self, verb: &[u8], names: &[&[u8]]) -> String {
        let bare = names.is_empty();
        let all: Vec<Vec<u8>> = self.held(verb).iter().cloned().collect();
        if bare && all.is_empty() {
            return self.confirmed(verb, None);
        }
        let named = names.iter().map(|name| name.to_vec()).collect();
        let end = |name: Vec<u8>| {
            self.held(verb).remove(&name);
            self.confirmed(verb, Some(&name))
        };
        (if bare { all } else { named }).into_iter().map(end).collect()
    }

    fn publish(&self, channel: usize, payload: &[u8]) -> String {
        let name = format!("n{channel}").into_bytes();
        let mut frames = Vec::new();
        if self.channels.contains(&name) {
            frames.push(format!(">3\r\n{}{}{}", bulk(b"message"), bulk(&name), bulk(payload)));
        }
        let matches = |pattern: &Vec<u8>| {
            PATTERNS.iter().any(|(held, matches)| held == pattern && matches(channel))
        };
        for pattern in self.patterns.iter().filter(|pattern| matches(pattern)) {
            let head = format!(">4\r\n{}{}", bulk(b"pmessage"), bulk(pattern));
            frames.push(format!("{head}{}{}", bulk(&name), bulk(payload)));
        }
        format!(":{}\r\n{}", frames.len(), frames.concat())
    }

    /// One of the three questions and its answer, `CHANNELS` of one name: a list has no order a
    /// client can rely on.
    fn pubsub(&self, name: &[u8], question: usize) -> (Vec<Vec<u8>>, String) {
        let held = u32::from(self.channels.contains(name));
        let (word, asked, answer): (&[u8], _, _) = match question {
            0 => {
                let listed = if held == 1 { bulk(name) } else { String::new() };
                (b"CHANNELS", Some(name), format!("*{held}\r\n{listed}"))
            }
            1 => (b"NUMSUB", Some(name), format!("*2\r\n{}:{held}\r\n", bulk(name))),
            _ => (b"NUMPAT", None, format!(":{}\r\n", self.patterns.len())),
        };
        let argv = [Some(&b"PUBSUB"[..]), Some(word), asked].into_iter().flatten();
        (argv.map(<[u8]>::to_vec).collect(), answer)
    }
}

/// A script of the six commands, 10,000 steps in pipelines of 40, each reply byte for byte the
/// model's, over channels both cells own.
#[test]
fn a_script_answers_as_the_model() {
    let mut state = 0x5eed_u64;
    let mut below = move |limit: usize| {
        state =
            state.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1_442_695_040_888_963_407);
        (state >> 33) as usize % limit
    };
    let mut rig = Rig::new(2);
    let mut client = Client::connect(&mut rig, NEAR, 100, Protocol::Resp3);
    let mut model = Model::default();
    let mut most = 0;
    for pipeline in 0..250 {
        let (mut sent, mut want) = (Vec::new(), String::new());
        for _ in 0..40 {
            let step = below(6);
            let mut argv: Vec<Vec<u8>> = Vec::new();
            let mut names = |patterns: bool, count: usize| -> Vec<Vec<u8>> {
                let mut name = |_| match patterns {
                    true => PATTERNS[below(PATTERNS.len())].0.to_vec(),
                    false => format!("n{}", below(20)).into_bytes(),
                };
                (0..count).map(&mut name).collect()
            };
            let (verb, names): (&[u8], _) = match step {
                0 => (b"SUBSCRIBE", names(false, 3)),
                1 => (b"PSUBSCRIBE", names(true, 2)),
                2 => (b"UNSUBSCRIBE", names(false, 2)),
                3 => (b"PUNSUBSCRIBE", names(true, 1)),
                _ => (b"PUBLISH", names(false, 1)),
            };
            let bare = matches!(step, 2 | 3) && below(8) == 0;
            let names: Vec<&[u8]> = names.iter().filter(|_| !bare).map(Vec::as_slice).collect();
            argv.push(verb.to_vec());
            argv.extend(names.iter().map(|name| name.to_vec()));
            if step > 3 {
                if below(2) == 0 {
                    let channel = std::str::from_utf8(&names[0][1..]).expect("a digit");
                    want += &model.publish(channel.parse().expect("a channel"), b"m");
                    argv.push(b"m".to_vec());
                } else {
                    let (asked, reply) = model.pubsub(names[0], below(3));
                    argv = asked;
                    want += &reply;
                }
            } else if step > 1 {
                want += &model.unsubscribe(verb, &names);
            } else {
                want += &model.subscribe(verb, &names);
            }
            most = most.max(model.channels.len());
            sent.push(argv);
        }
        let argv: Vec<Vec<&[u8]>> =
            sent.iter().map(|argv| argv.iter().map(Vec::as_slice).collect()).collect();
        let commands: Vec<&[&[u8]]> = argv.iter().map(Vec::as_slice).collect();
        client.send(&rig, &commands);
        let read = read_whole(&mut rig, &mut client, want.len());
        let same = read.bytes().zip(want.bytes()).take_while(|(read, want)| read == want).count();
        let (read, want) = (&read[same.saturating_sub(60)..], &want[same.saturating_sub(60)..]);
        assert!(
            read == want,
            "subs-model: pipeline {pipeline}, byte {same}: {:.160?} for {:.160?}",
            read,
            want
        );
    }
    assert!(most > 8, "engagement: {most} channels held at most");
}

// ---- the bound -------------------------------------------------------------------------------

/// Lowers this thread's bound to `names` of `length` bytes, and puts it back at its drop.
pub(super) struct Lowered;

impl Lowered {
    pub(super) fn to(kind: SubKind, names: u64, length: usize, cells: u16) -> Lowered {
        lower_bound_for_test(Some(names * charge_for_test(kind, length, cells)));
        Lowered
    }
}

impl Drop for Lowered {
    fn drop(&mut self) {
        lower_bound_for_test(None);
    }
}

const REFUSED: &str = "-ERR subscription limit reached\r\n";

/// The bound's last name is admitted and the next one refused; a command that crosses it at its
/// middle name is refused whole, counted for none; one of held names is served there.
#[test]
fn a_command_past_the_bound_is_refused_whole() {
    const CELLS: u16 = 2;
    for (kind, verb) in [(SubKind::Channel, "SUBSCRIBE"), (SubKind::Pattern, "PSUBSCRIBE")] {
        let _lowered = Lowered::to(kind, 10, 8, CELLS);
        let mut rig = Rig::new(CELLS);
        let mut client = Client::connect(&mut rig, NEAR, 100, Protocol::Resp3);
        let mut asker = Client::connect(&mut rig, NEAR, 101, Protocol::Resp2);
        let names = names(16, 8, false);
        let ask = |names: &[Vec<u8>]| -> Vec<Vec<u8>> {
            [verb.as_bytes().to_vec()].into_iter().chain(names.iter().cloned()).collect()
        };
        let sent = |rig: &mut Rig, client: &mut Client, argv: Vec<Vec<u8>>| {
            let argv: Vec<&[u8]> = argv.iter().map(Vec::as_slice).collect();
            exchange(rig, client, &[&argv])
        };
        let confirmed = |client: &Client, names: &[Vec<u8>], first: usize, step: usize| -> String {
            let word = verb.to_ascii_lowercase();
            let count = |at: usize| first + at * step;
            names
                .iter()
                .enumerate()
                .map(|(at, name)| client.confirmed(&word, name, count(at)))
                .collect()
        };
        let read = sent(&mut rig, &mut client, ask(&names[..10]));
        assert_eq!(read, confirmed(&client, &names[..10], 1, 1), "{verb}: the bound's last name");
        let read = sent(&mut rig, &mut client, ask(&names[10..11]));
        assert_eq!(read, REFUSED, "subs-bound: {verb}: one name past it");
        let read = sent(&mut rig, &mut client, ask(&names[..10]));
        assert_eq!(
            read,
            confirmed(&client, &names[..10], 10, 0),
            "{verb}: held names charge nothing"
        );
        let ends: &[u8] = if kind == SubKind::Channel { b"UNSUBSCRIBE" } else { b"PUNSUBSCRIBE" };
        exchange(&mut rig, &mut client, &[&[ends, &names[8], &names[9]]]);
        // Eight held: the third of these four crosses.
        let read = sent(&mut rig, &mut client, ask(&names[10..14]));
        for name in &names[10..14] {
            let counted = match kind {
                SubKind::Channel => {
                    exchange(&mut rig, &mut asker, &[&[b"PUBSUB", b"NUMSUB", name]])
                        .ends_with(":1\r\n")
                }
                SubKind::Pattern => {
                    exchange(&mut rig, &mut asker, &[&[b"PUBLISH", name, b"m"]]) == ":1\r\n"
                }
            };
            assert!(!counted, "subs-refusal-partial: {verb}: a name of a refused command counted");
        }
        assert_eq!(read, REFUSED, "{verb}: no frame of a refused command");
        // A name repeated is charged at each repeat, so this one is refused early, by its repeats.
        let thrice = vec![names[10].clone(); 3];
        assert_eq!(sent(&mut rig, &mut client, ask(&thrice)), REFUSED, "{verb}: its repeats");
        let read = sent(&mut rig, &mut client, ask(&names[10..12]));
        assert_eq!(read, confirmed(&client, &names[10..12], 9, 1), "{verb}: the connection stands");
    }
}

/// A client refused more commands than its account has receivers, in one pipeline and one at a
/// time, with and without a subscription: each refusal answers with its command's one grant, so
/// the account owes nothing after them and the client is still answered.
#[test]
fn refused_commands_leave_the_reply_account_whole() {
    const REFUSALS: usize = 40;
    for cells in [1, 4] {
        let _lowered = Lowered::to(SubKind::Channel, 1, 8, cells);
        let receivers = crate::limits::reply_receivers(cells).expect("the widest fits");
        assert!(REFUSALS > receivers as usize, "engagement");
        for held in [false, true] {
            let leg = format!("{cells} cells, held: {held}");
            let mut rig = Rig::new(cells);
            let mut client = Client::connect(&mut rig, NEAR, 100, Protocol::Resp3);
            if held {
                run(&mut rig, &mut client, SubVerb::Subscribe, &names(1, 8, false), 0);
            }
            let crossing: &[&[u8]] = &[b"SUBSCRIBE", b"channel:one", b"channel:two"];
            let ping: &[&[u8]] = &[b"PING"];
            let pipeline = [vec![crossing; REFUSALS], vec![ping]].concat();
            let read = exchange(&mut rig, &mut client, &pipeline);
            assert_eq!(read, REFUSED.repeat(REFUSALS) + "+PONG\r\n", "subs-refused: {leg}");
            for _ in 0..REFUSALS {
                assert_eq!(exchange(&mut rig, &mut client, &[crossing]), REFUSED, "{leg}");
            }
            assert_eq!(exchange(&mut rig, &mut client, &[ping]), "+PONG\r\n", "{leg}: held");
            let mut owing = 0;
            rig.cells[NEAR].plane.shared.conns.borrow_mut().for_each_mut(|conn| {
                owing += usize::from(!conn.owes_nothing());
            });
            assert_eq!(owing, 0, "reply-charge-kept: {leg}");
        }
    }
}

/// The bound is over both kinds: what the patterns are charged for leaves the channels that much
/// less, and the other way round.
#[test]
fn channels_and_patterns_share_one_bound() {
    const CELLS: u16 = 2;
    let names = names(6, 8, false);
    let four = |verb: &str| -> Vec<Vec<u8>> {
        [verb.as_bytes().to_vec()].into_iter().chain(names[..4].iter().cloned()).collect()
    };
    for (first, then) in [("SUBSCRIBE", "PSUBSCRIBE"), ("PSUBSCRIBE", "SUBSCRIBE")] {
        // Four of the dearer kind and three of the other fit, and not four of each.
        let each = |kind| charge_for_test(kind, 8, CELLS);
        let (channel, pattern) = (each(SubKind::Channel), each(SubKind::Pattern));
        lower_bound_for_test(Some(4 * (channel + pattern) - 1));
        let _lowered = Lowered;
        let mut rig = Rig::new(CELLS);
        let mut client = Client::connect(&mut rig, NEAR, 100, Protocol::Resp3);
        let mut read = |verb: &str| {
            let argv = four(verb);
            let argv: Vec<&[u8]> = argv.iter().map(Vec::as_slice).collect();
            exchange(&mut rig, &mut client, &[&argv])
        };
        assert!(read(first).ends_with(":4\r\n"), "{first}: four fit");
        assert_eq!(read(then), REFUSED, "subs-bound-kinds: {then} after {first}");
    }
}

/// A command run with no plane is refused by the same bound, at one cell's charge.
#[test]
fn the_bound_holds_without_a_plane() {
    let _lowered = Lowered::to(SubKind::Channel, 1, 1, 1);
    let mut cx = ConnCx::try_default().expect("fixture cache allocation");
    let mut sent = |argv: &[&[u8]]| {
        let mut store = Keyspace::new(
            inf_store::StoreConfig::default(),
            &inf_foundation::bounded::CapCensus::new(CellId(0)).0,
        );
        let mut out = ReplyStream::new(Vec::new());
        execute_slices(argv, &mut store, &mut cx, Nanos::ZERO, out.open());
        String::from_utf8(out.as_bytes().to_vec()).expect("a text wire")
    };
    assert_eq!(
        sent(&[b"SUBSCRIBE", b"a"]),
        format!("*3\r\n{}{}:1\r\n", bulk(b"subscribe"), bulk(b"a"))
    );
    assert_eq!(sent(&[b"SUBSCRIBE", b"b"]), REFUSED);
}

/// Names at the edges of their length, at the shipped bound: the empty one, and one of 16 MiB,
/// charged three times its bytes as a channel and served, and once a cell as a pattern.
#[test]
fn names_of_any_length_are_charged_by_their_bytes() {
    let whole = vec![b'x'; 16 << 20];
    let argv: [&[u8]; 2] = [b"", &whole];
    let subscriptions = Subscriptions::default();
    assert!(subscriptions.admits(SubKind::Channel, &argv, 64).is_ok(), "three copies of 16 MiB");
    assert!(subscriptions.admits(SubKind::Pattern, &argv, 1).is_ok(), "one cell: three copies");
    assert!(
        subscriptions.admits(SubKind::Pattern, &argv, 2).is_err(),
        "two cells: 64 MiB and more"
    );
}

// ---- the bare form -----------------------------------------------------------------------------

/// The channels and the patterns the near cell's connections hold.
fn kinds_held(rig: &Rig) -> [usize; 2] {
    let mut held = [0, 0];
    rig.cells[NEAR].plane.shared.conns.borrow_mut().for_each_mut(|conn| {
        held[0] += conn.cx.subscriptions.names(SubKind::Channel).len();
        held[1] += conn.cx.subscriptions.names(SubKind::Pattern).len();
    });
    held
}

/// A bare form ends its own kind's names, 1,024 a turn at most, in the order of their bytes, and
/// answers as one command: the count runs down over the slices, one nil frame where it held none,
/// and the command behind it is answered after its last confirmation. A neighbour is served in
/// each turn of it.
#[test]
fn a_bare_form_ends_its_names_a_slice_a_turn() {
    const OTHERS: usize = 3;
    let channels = ("SUBSCRIBE", "UNSUBSCRIBE", 0);
    let patterns = ("PSUBSCRIBE", "PUNSUBSCRIBE", 1);
    for (cells, (gains, bare, of), (others, ..)) in
        [(1, channels, patterns), (2, channels, patterns), (1, patterns, channels)]
    {
        for count in [0, 1, 1_023, 1_024, 1_025, 2_049] {
            let leg = format!("{bare} of {count} names, {cells} cells");
            let mut rig = Rig::new(cells);
            let mut client = Client::connect(&mut rig, NEAR, 100, Protocol::Resp3);
            let mut neighbour = Client::connect(&mut rig, NEAR, 101, Protocol::Resp2);
            let names = names(count, 8, false);
            hold_on(&mut rig, &mut client, gains, &names, 0);
            hold_on(&mut rig, &mut client, others, &self::names(OTHERS, 9, false), count);
            assert_eq!(kinds_held(&rig)[of], count, "engagement: {leg}");
            let mut sorted: Vec<&Vec<u8>> = names.iter().collect();
            sorted.sort();
            let word = bare.to_ascii_lowercase();
            let mut want: String = (sorted.iter().zip((0..count).rev()))
                .map(|(name, left)| client.confirmed(&word, name, left + OTHERS))
                .collect();
            if count == 0 {
                want = format!(">3\r\n{}{}:{OTHERS}\r\n", bulk(word.as_bytes()), client.nil());
            }
            client.send(&rig, &[&[bare.as_bytes()], &[b"PING"]]);
            let (mut left, mut slices, mut turns) = (count, 0, 0);
            let mut read = String::new();
            while !read.ends_with("+PONG\r\n") {
                assert!(turns < 64, "{leg}: {left} names left");
                neighbour.send(&rig, &[&[b"PING"]]);
                rig.rounds(1);
                turns += 1;
                read += &client.taken(&rig);
                let held = kinds_held(&rig)[of];
                let ended = left - held;
                assert!(ended <= SUBSCRIPTION_SLICE_NAMES, "subs-slice: {ended} in a turn: {leg}");
                slices += usize::from(ended > 0);
                left = held;
                let near = &rig.cells[NEAR].plane;
                assert_eq!(near.pubsub_receiver_drift_for_sim(), 0, "subs-drift: {leg}");
                let waiting = near.shared.slice_waiters.waiting();
                assert!(waiting == 0 || held > 0, "{leg}: a wait with no name left");
            }
            assert!(read == want + "+PONG\r\n", "{leg}: its answer");
            assert_eq!(slices, count.div_ceil(SUBSCRIPTION_SLICE_NAMES), "{leg}: slices");
            assert_eq!(kinds_held(&rig)[1 - of], OTHERS, "{leg}: the other kind stands");
            settle(&mut rig);
            assert_eq!(neighbour.taken(&rig).matches("+PONG").count(), turns, "{leg}: a neighbour");
            rig.eof(NEAR, 100);
            settle(&mut rig);
            holds_nothing(&rig, &leg);
        }
    }
}

/// `names` gained by `client` with `verb` in commands of 1,000; `held` is its count before them.
fn hold_on(rig: &mut Rig, client: &mut Client, verb: &str, names: &[Vec<u8>], held: usize) {
    let word = verb.to_ascii_lowercase();
    let mut count = held;
    for command in names.chunks(COMMAND_NAMES) {
        let argv: Vec<&[u8]> =
            [verb.as_bytes()].into_iter().chain(command.iter().map(Vec::as_slice)).collect();
        let mut want = String::new();
        for name in command {
            count += 1;
            want += &client.confirmed(&word, name, count);
        }
        client.send(rig, &[&argv]);
        assert!(read_whole(rig, client, want.len()) == want, "{verb}: its confirmations");
    }
}

/// Between two slices a message arrives for a name not ended yet, whole and between two
/// confirmations, and none for a name that was ended: each publish counts the client as it stood.
#[test]
fn a_message_between_two_slices_is_for_a_name_not_ended() {
    const NAMES: usize = 4 * SUBSCRIPTION_SLICE_NAMES;
    for cells in [1, 2] {
        let mut rig = Rig::new(cells);
        let mut client = Client::connect(&mut rig, NEAR, 100, Protocol::Resp3);
        let mut publisher = Client::connect(&mut rig, NEAR, 101, Protocol::Resp2);
        let mut names = names(NAMES, 8, false);
        run(&mut rig, &mut client, SubVerb::Subscribe, &names, 0);
        names.sort();
        let (first, last) = (names[0].clone(), names[NAMES - 1].clone());
        client.send(&rig, &[&[b"UNSUBSCRIBE"]]);
        rig.rounds(1);
        while kinds_held(&rig)[0] > 0 {
            let publishes: [&[&[u8]]; 2] =
                [&[b"PUBLISH", &first, b"gone"], &[b"PUBLISH", &last, b"kept"]];
            publisher.send(&rig, &publishes);
            rig.rounds(1);
        }
        // 4 KiB of its answer leave a round.
        rig.rounds(256);
        let counts = publisher.taken(&rig);
        let reached = counts.matches(":1\r\n").count();
        assert!(reached > 0, "engagement: {cells} cells: no publish met a name not ended");
        let read = client.taken(&rig);
        let message = |name: &[u8], payload: &[u8]| {
            format!(">3\r\n{}{}{}", bulk(b"message"), bulk(name), bulk(payload))
        };
        assert!(!read.contains(&message(&first, b"gone")), "subs-slice-push: an ended name's");
        let kept = message(&last, b"kept");
        assert_eq!(read.matches(&kept).count(), reached, "subs-slice-push: as counted");
        let confirmed: String = (names.iter().zip((0..NAMES).rev()))
            .map(|(name, left)| client.confirmed("unsubscribe", name, left))
            .collect();
        assert!(read.replace(&kept, "") == confirmed, "{cells} cells: whole confirmations");
        let end = client.confirmed("unsubscribe", &last, 0);
        assert!(read.ends_with(&end), "{cells} cells: a message after its name ended");
    }
}

/// A peer that hangs up between two slices of its bare form: the names left are ended once, by the
/// form or by its close, and the slot is vacated.
#[test]
fn a_close_between_two_slices_ends_the_rest() {
    const NAMES: usize = 4 * SUBSCRIPTION_SLICE_NAMES;
    for cells in [1, 2] {
        let mut rig = Rig::new(cells);
        let mut client = Client::connect(&mut rig, NEAR, 100, Protocol::Resp3);
        let mut publisher = Client::connect(&mut rig, NEAR, 101, Protocol::Resp2);
        let mut names = names(NAMES, 8, false);
        run(&mut rig, &mut client, SubVerb::Subscribe, &names, 0);
        names.sort();
        client.send(&rig, &[&[b"UNSUBSCRIBE"]]);
        while kinds_held(&rig)[0] == NAMES {
            rig.rounds(1);
        }
        rig.eof(NEAR, 100);
        let mut left = held_on(&rig, NEAR).0;
        assert!(left > 0, "engagement: {cells} cells: names are left at the hang-up");
        // 4 KiB of the confirmations leave a round, and the slot after them.
        for _ in 0..256 {
            rig.rounds(1);
            let held = held_on(&rig, NEAR).0;
            assert!(
                left - held <= SUBSCRIPTION_SLICE_NAMES,
                "subs-slice: a close's, {cells} cells"
            );
            left = held;
            let drifted = rig.cells[NEAR].plane.pubsub_receiver_drift_for_sim();
            assert_eq!(drifted, 0, "subs-drift: {cells} cells");
        }
        assert_eq!(held_on(&rig, NEAR), (0, 1), "{cells} cells: the slot is vacated");
        let told = exchange(&mut rig, &mut publisher, &[&[b"PUBLISH", &names[NAMES - 1], b"m"]]);
        assert_eq!(told, ":0\r\n", "{cells} cells: an ended name's publish");
        holds_nothing(&rig, "a close between two slices");
    }
}

/// Bare forms and closes share the turns: past each one's first slice, one connection ends one
/// slice a turn, whichever it is, and none has its next before every other that waits has had one.
/// So the last of k waits k turns a slice.
#[test]
fn bare_forms_and_closes_share_the_turns() {
    const EACH: usize = 3_000;
    const CONNS: usize = 6;
    let mut rig = Rig::new(1);
    let mut clients: Vec<Client> = (0..CONNS)
        .map(|at| Client::connect(&mut rig, NEAR, 100 + at as RawFd, Protocol::Resp3))
        .collect();
    for client in &mut clients {
        run(&mut rig, client, SubVerb::Subscribe, &names(EACH, 8, false), 0);
    }
    for (at, client) in clients.iter().enumerate() {
        if at % 2 == 0 {
            client.send(&rig, &[&[b"UNSUBSCRIBE"]]);
        } else {
            rig.eof(NEAR, 100 + at as RawFd);
        }
    }
    let each = |rig: &Rig| {
        let mut left = Vec::new();
        rig.cells[NEAR].plane.shared.conns.borrow_mut().for_each_mut(|conn| {
            left.extend(Some(conn.cx.subscriptions.len()).filter(|&names| names > 0));
        });
        left
    };
    let (mut left, mut ended) = (EACH * CONNS, Vec::new());
    while left > 0 {
        rig.rounds(1);
        let held = each(&rig);
        let now = held.iter().sum::<usize>();
        ended.extend((left > now).then_some(left - now));
        left = now;
        assert!(ended.len() < 64, "every connection's names end: {ended:?}");
        if ended.iter().sum::<usize>() >= CONNS * SUBSCRIPTION_SLICE_NAMES {
            let (most, least) = (held.iter().max(), held.iter().min());
            let apart = most.zip(least).map_or(0, |(most, least)| most - least);
            assert!(apart <= SUBSCRIPTION_SLICE_NAMES, "subs-slice-turns: {held:?} left");
        }
    }
    let firsts = CONNS * SUBSCRIPTION_SLICE_NAMES;
    let past =
        ended.iter().map(|names| names.saturating_sub(SUBSCRIPTION_SLICE_NAMES)).sum::<usize>();
    assert!(past <= firsts, "subs-slice-turns: {ended:?}: more than the first slices share a turn");
    rig.rounds(64);
    for (at, client) in clients.iter_mut().enumerate() {
        let read = client.taken(&rig);
        assert_eq!(read.matches("unsubscribe").count(), if at % 2 == 0 { EACH } else { 0 });
    }
}

// ---- the close ---------------------------------------------------------------------------------

/// The names `cell`'s connections hold, and how many connections stand there.
fn held_on(rig: &Rig, cell: usize) -> (usize, usize) {
    let (mut names, mut standing) = (0, 0);
    rig.cells[cell].plane.shared.conns.borrow_mut().for_each_keyed_mut(|_, conn| {
        names += conn.cx.subscriptions.len();
        standing += 1;
    });
    (names, standing)
}

/// No cell holds a name or a delta's trace of one, and no list stands apart from its connections.
fn holds_nothing(rig: &Rig, leg: &str) {
    for (cell, node) in rig.cells.iter().enumerate() {
        assert_eq!(node.plane.pubsub_receiver_drift_for_sim(), 0, "subs-drift: {leg}, cell {cell}");
        let registry = node.plane.shared.pubsub.borrow();
        assert_eq!(registry.state_bytes(), 0, "subs-gauge-left: {leg}, cell {cell}");
        assert_eq!(registry.indexed_channels(), 0, "subs-delta-lost: {leg}, cell {cell}");
    }
}

/// A closing connection's names end 1,024 a turn at most: at every edge of a slice, whether its
/// deltas wait for a peer or not, a neighbour is served in each turn of it.
#[test]
fn a_close_ends_its_names_a_slice_a_turn() {
    for cells in [1, 2] {
        for count in [0, 1, 1_023, 1_024, 1_025, 2_049] {
            let leg = format!("{count} names, {cells} cells");
            let mut rig = Rig::new(cells);
            let mut client = Client::connect(&mut rig, NEAR, 100, Protocol::Resp3);
            let mut neighbour = Client::connect(&mut rig, NEAR, 101, Protocol::Resp2);
            run(&mut rig, &mut client, SubVerb::Subscribe, &names(count, 8, false), 0);
            rig.eof(NEAR, 100);
            let (mut left, mut slices) = (count, 0);
            for _ in 0..64 {
                neighbour.send(&rig, &[&[b"PING"]]);
                rig.rounds(1);
                let (held, standing) = held_on(&rig, NEAR);
                let ended = left - held;
                assert!(ended <= SUBSCRIPTION_SLICE_NAMES, "subs-slice: {ended} in a turn: {leg}");
                slices += usize::from(ended > 0);
                left = held;
                let node = &rig.cells[NEAR].plane;
                assert_eq!(node.pubsub_receiver_drift_for_sim(), 0, "subs-drift: {leg}");
                if standing == 1 {
                    break;
                }
            }
            assert_eq!(left, 0, "{leg}: a name is left");
            assert_eq!(slices, count.div_ceil(SUBSCRIPTION_SLICE_NAMES), "{leg}: slices");
            settle(&mut rig);
            assert_eq!(held_on(&rig, NEAR), (0, 1), "{leg}: the slot is vacated");
            holds_nothing(&rig, &leg);
            assert!(neighbour.taken(&rig).matches("+PONG").count() > slices, "{leg}: a neighbour");
        }
    }
}

/// Connections that close together take their turns: past the first slice of each, taken where its
/// last entry was read, one ends a slice a turn.
#[test]
fn closes_together_take_turns() {
    const CLOSES: usize = 4;
    const EACH: usize = 3_000;
    let mut rig = Rig::new(1);
    let _stays = Client::connect(&mut rig, NEAR, 99, Protocol::Resp2);
    for at in 0..CLOSES {
        let mut client = Client::connect(&mut rig, NEAR, 100 + at as RawFd, Protocol::Resp3);
        run(&mut rig, &mut client, SubVerb::Subscribe, &names(EACH, 8, false), 0);
    }
    for at in 0..CLOSES {
        rig.eof(NEAR, 100 + at as RawFd);
    }
    let mut left = held_on(&rig, NEAR).0;
    let mut ended = Vec::new();
    for round in 0.. {
        if held_on(&rig, NEAR).1 == 1 {
            break;
        }
        assert!(round < 64, "every close ends: {ended:?}");
        rig.rounds(1);
        let held = held_on(&rig, NEAR).0;
        ended.extend((left > held).then_some(left - held));
        left = held;
        // The plane's own word at the loop's park decision, whatever the loop reads beside it.
        let waiting = rig.cells[NEAR].plane.shared.slice_waiters.waiting();
        let vetoed = rig.cells[NEAR].plane.before_park();
        assert_eq!(vetoed, waiting > 0, "subs-slice-parks: {waiting} closes wait");
    }
    let (firsts, rest) = (CLOSES * SUBSCRIPTION_SLICE_NAMES, CLOSES * EACH);
    assert_eq!(ended[0], firsts, "engagement: the first slices");
    assert!(
        ended[1..].iter().all(|&names| names <= SUBSCRIPTION_SLICE_NAMES),
        "subs-slice-turns: {ended:?}"
    );
    assert_eq!(ended.iter().sum::<usize>(), rest, "every name ended once");
    holds_nothing(&rig, "closes together");
}

/// Ends keep pace with what their cell gains, channels or patterns. Each turn four clients take
/// 2,000 names each and the four that took theirs eight turns before end them, by a hang-up, by a
/// bare form, or two by each: the connections that wait for a slice do not pile up, nor the names
/// they hold.
#[test]
fn ends_keep_pace_with_the_names_gained() {
    const TURNS: usize = 48;
    const A_TURN: usize = 4;
    const LIVES: usize = 8;
    const EACH: usize = 2_000;
    let (channels, patterns) = (("SUBSCRIBE", "UNSUBSCRIBE"), ("PSUBSCRIBE", "PUNSUBSCRIBE"));
    let legs = [(channels, 0), (channels, A_TURN / 2), (channels, A_TURN), (patterns, A_TURN / 2)];
    for ((begin, end), bare) in legs {
        let mut rig = Rig::new(1);
        let names = names(EACH, 8, false);
        // An accept runs rounds of its own: every one is before the first turn.
        let clients: Vec<Client> = (0..TURNS * A_TURN)
            .map(|at| Client::connect(&mut rig, NEAR, 100 + at as RawFd, Protocol::Resp2))
            .collect();
        let (mut most, mut drains, mut halfway) = (0, 0, 0);
        for turn in 0..TURNS {
            for client in &clients[turn * A_TURN..][..A_TURN] {
                for command in names.chunks(COMMAND_NAMES) {
                    let argv: Vec<&[u8]> = [begin.as_bytes()]
                        .into_iter()
                        .chain(command.iter().map(Vec::as_slice))
                        .collect();
                    client.send(&rig, &[&argv]);
                }
            }
            for (nth, at) in (turn.checked_sub(LIVES).into_iter())
                .flat_map(|came| (0..A_TURN).map(move |n| (n, came * A_TURN + n)))
            {
                if nth < bare {
                    clients[at].send(&rig, &[&[end.as_bytes()]]);
                } else {
                    rig.eof(NEAR, 100 + at as RawFd);
                }
            }
            rig.rounds(1);
            let shared = &rig.cells[NEAR].plane.shared;
            drains = drains.max(shared.conns.borrow().draining());
            most = most.max(shared.slice_waiters.waiting());
            if turn == TURNS / 2 {
                halfway = held_on(&rig, NEAR).0;
            }
        }
        let leg = format!("{begin}, {bare} of {A_TURN} by a bare form");
        let (held, _) = held_on(&rig, NEAR);
        assert!(
            held >= LIVES * A_TURN * EACH,
            "engagement: the live clients' names, {held}: {leg}"
        );
        assert_eq!(drains > 0, bare < A_TURN, "engagement: {leg}");
        // A connection that hung up holds its names while its confirmations are sent, a send
        // buffer a turn, so the names held stand past the live clients', and they do not grow.
        let grown = held.saturating_sub(halfway);
        assert!(grown <= A_TURN * EACH, "subs-slice-pace: {grown} more than {halfway}: {leg}");
        assert!(most <= 3 * A_TURN, "subs-slice-pace: {most} wait: {leg}");
        assert!(drains <= 3 * A_TURN, "subs-slice-pace: {drains} connections drain: {leg}");
    }
}

/// `verb` of `names`, in commands of 1,000, by a client that holds `held` names of either kind.
fn hold_more(rig: &mut Rig, client: &mut Client, verb: &str, names: &[Vec<u8>], held: usize) {
    for (at, command) in names.chunks(COMMAND_NAMES).enumerate() {
        let argv: Vec<&[u8]> =
            [verb.as_bytes()].into_iter().chain(command.iter().map(Vec::as_slice)).collect();
        let first = held + at * COMMAND_NAMES + 1;
        let want: String = command
            .iter()
            .zip(first..)
            .map(|(name, count)| client.confirmed(&verb.to_ascii_lowercase(), name, count))
            .collect();
        client.send(rig, &[&argv]);
        assert!(read_whole(rig, client, want.len()) == want, "{verb}: its confirmations");
    }
}

/// A slice is of the two kinds together: 700 channels and 700 patterns end in two steps, the
/// second of the patterns the first left.
#[test]
fn a_slice_is_of_both_kinds_together() {
    const EACH: usize = 700;
    let mut rig = Rig::new(2);
    let mut client = Client::connect(&mut rig, NEAR, 100, Protocol::Resp3);
    let names = names(EACH, 8, false);
    hold_more(&mut rig, &mut client, "SUBSCRIBE", &names, 0);
    hold_more(&mut rig, &mut client, "PSUBSCRIBE", &names, EACH);
    rig.eof(NEAR, 100);
    let mut slices = Vec::new();
    let mut left = 2 * EACH;
    for _ in 0..256 {
        rig.rounds(1);
        let (held, standing) = held_on(&rig, NEAR);
        slices.extend((left > held).then_some(left - held));
        left = held;
        if standing == 0 {
            break;
        }
    }
    let rest = 2 * EACH - SUBSCRIPTION_SLICE_NAMES;
    assert_eq!(slices, [SUBSCRIPTION_SLICE_NAMES, rest], "subs-slice-kinds");
    settle(&mut rig);
    holds_nothing(&rig, "both kinds");
}

/// How a connection of many names leaves.
#[derive(Clone, Copy, Debug)]
enum Leaves {
    HangsUp,
    Resets,
    Quits,
    IsKilled,
}

/// Runs one round, after which every cell's lists stand as its connections do.
fn round_without_drift(rig: &mut Rig, leg: &str) {
    rig.rounds(1);
    for (cell, node) in rig.cells.iter().enumerate() {
        assert_eq!(node.plane.pubsub_receiver_drift_for_sim(), 0, "subs-drift: {leg}, cell {cell}");
    }
}

/// `argv` from `client`, a round at a time until it is answered.
fn answered(rig: &mut Rig, client: &mut Client, argv: &[&[u8]], leg: &str) -> String {
    client.send(rig, &[argv]);
    for _ in 0..64 {
        round_without_drift(rig, leg);
        let read = client.taken(rig);
        if !read.is_empty() {
            return read;
        }
    }
    panic!("{leg}: no answer");
}

/// Between two slices of a close, whichever way it began: a publish counts and reaches no
/// connection that left, a connection accepted on its descriptor takes a name the old one's last
/// slice ends, and it alone holds that name after it.
#[test]
fn a_name_taken_between_two_slices_outlives_the_close() {
    // At one cell a slice is a turn; at four it waits for its deltas' acks, turns each.
    for (cells, count) in [(1, 12_000), (4, 6_000)] {
        let all = names(count, 8, false);
        let last = &all[count - 1];
        for leaves in [Leaves::HangsUp, Leaves::Resets, Leaves::Quits, Leaves::IsKilled] {
            let leg = format!("{leaves:?}, {cells} cells");
            let mut rig = Rig::new(cells);
            let mut old = Client::connect(&mut rig, NEAR, 100, Protocol::Resp3);
            let neighbour = Client::connect(&mut rig, NEAR, 101, Protocol::Resp2);
            let far = usize::from(cells) - 1;
            let mut publisher = Client::connect(&mut rig, far, 102, Protocol::Resp2);
            let stand = held_on(&rig, NEAR).1 - 1;
            let id = exchange(&mut rig, &mut old, &[&[b"CLIENT", b"ID"]]);
            run(&mut rig, &mut old, SubVerb::Subscribe, &all, 0);
            match leaves {
                Leaves::HangsUp => rig.eof(NEAR, 100),
                Leaves::Resets => rig.reset(NEAR, 100),
                Leaves::Quits => old.send(&rig, &[&[b"QUIT"]]),
                Leaves::IsKilled => {
                    let id = id.trim_start_matches(':').trim_end().as_bytes();
                    neighbour.send(&rig, &[&[b"CLIENT", b"KILL", b"ID", id]]);
                }
            }
            for _ in 0..64 {
                round_without_drift(&mut rig, &leg);
                if held_on(&rig, NEAR).0 < count {
                    break;
                }
            }
            let written = rig.written(NEAR, 100).len();
            let publish: [&[u8]; 3] = [b"PUBLISH", last, b"m"];
            let read = answered(&mut rig, &mut publisher, &publish, &leg);
            assert_eq!(read, ":0\r\n", "subs-gone-counted: {leg}");
            assert_eq!(rig.written(NEAR, 100).len(), written, "subs-gone-written: {leg}");
            let mut new = Client::connect(&mut rig, NEAR, 100, Protocol::Resp2);
            let _ = new.taken(&rig);
            let read = answered(&mut rig, &mut new, &[b"SUBSCRIBE", last], &leg);
            assert_eq!(read, new.confirmed("subscribe", last, 1), "{leg}");
            let read = answered(&mut rig, &mut publisher, &publish, &leg);
            assert_eq!(read, ":1\r\n", "subs-new-counted: {leg}");
            let (held, _) = held_on(&rig, NEAR);
            assert!(held > SUBSCRIPTION_SLICE_NAMES, "engagement: slices are left: {held}: {leg}");
            for _ in 0..4_096 {
                round_without_drift(&mut rig, &leg);
                if held_on(&rig, NEAR) == (1, stand + 1) {
                    break;
                }
            }
            assert_eq!(held_on(&rig, NEAR), (1, stand + 1), "subs-close-ends: {leg}");
            settle(&mut rig);
            let read = answered(&mut rig, &mut publisher, &publish, &leg);
            assert_eq!(read, ":1\r\n", "subs-new-ended: {leg}");
            let pushed = format!("*3\r\n{}{}{}", bulk(b"message"), bulk(last), bulk(b"m"));
            settle(&mut rig);
            assert_eq!(new.taken(&rig), pushed.repeat(2), "{leg}: its two messages");
            exchange(&mut rig, &mut new, &[&[b"UNSUBSCRIBE"]]);
            holds_nothing(&rig, &leg);
        }
    }
}

/// A stop asked between two slices: the cell is not `Quiet` while a name is left, and every cell
/// is once the last slice's deltas are acknowledged.
#[test]
fn a_stop_waits_for_the_last_slice() {
    const NAMES: usize = 6_000;
    for cells in [1, 4] {
        let leg = format!("a stop, {cells} cells");
        let mut rig = Rig::new(cells);
        let mut client = Client::connect(&mut rig, NEAR, 100, Protocol::Resp3);
        run(&mut rig, &mut client, SubVerb::Subscribe, &names(NAMES, 8, false), 0);
        rig.eof(NEAR, 100);
        for _ in 0..64 {
            rig.rounds(1);
            if held_on(&rig, NEAR).0 < NAMES {
                break;
            }
        }
        assert!(held_on(&rig, NEAR).0 > SUBSCRIPTION_SLICE_NAMES, "engagement: {leg}");
        rig.cells.iter_mut().for_each(|cell| cell.plane.request_stop());
        for _ in 0..4_096 {
            round_without_drift(&mut rig, &leg);
            let quiet = rig.cells[NEAR].plane.stop_phase() == StopPhase::Quiet;
            assert!(!quiet || held_on(&rig, NEAR) == (0, 0), "subs-stop-quiet: {leg}");
            if quiet {
                break;
            }
        }
        let quiet = |cell: &super::wire_rig::RigCell| cell.plane.stop_phase() == StopPhase::Quiet;
        assert!(rig.cells.iter().all(quiet), "subs-stop-hangs: {leg}");
        holds_nothing(&rig, &leg);
    }
}

/// The peer hangs up inside a reservation its frozen owner holds open, with whole commands behind
/// it: every name is confirmed and then ended in slices, each held until the owner acknowledged its
/// deltas, and the slot stands meanwhile.
#[test]
fn a_close_behind_a_frozen_owner_ends_every_name() {
    const NAMES: usize = 2_500;
    for cells in [2, 4] {
        let mut rig = Rig::new(cells);
        let client = Client::connect(&mut rig, NEAR, 100, Protocol::Resp3);
        let names = rig.keys_on(OWNER as u16, "ch", NAMES);
        rig.freeze(OWNER, true);
        for command in names.chunks(COMMAND_NAMES) {
            let argv: Vec<&[u8]> =
                [&b"SUBSCRIBE"[..]].into_iter().chain(command.iter().map(Vec::as_slice)).collect();
            client.send(&rig, &[&argv]);
        }
        rig.rounds(4);
        rig.eof(NEAR, 100);
        rig.rounds(8);
        assert_eq!(held_on(&rig, NEAR), (COMMAND_NAMES, 1), "engagement: a reservation is open");
        rig.freeze(OWNER, false);
        let mut held = 0;
        for _ in 0..4_096 {
            rig.rounds(1);
            held = held_on(&rig, NEAR).0;
            if held == NAMES - SUBSCRIPTION_SLICE_NAMES {
                break;
            }
        }
        assert_eq!(held, NAMES - SUBSCRIPTION_SLICE_NAMES, "engagement: the first slice ended");
        rig.freeze(OWNER, true);
        rig.rounds(16);
        let (held, standing) = held_on(&rig, NEAR);
        assert!(held > 0, "a slice waits for the acks before it: {held} names held");
        assert_eq!(standing, 1, "the slot stands until its last slice's acks");
        rig.freeze(OWNER, false);
        for _ in 0..4_096 {
            rig.rounds(1);
            if held_on(&rig, NEAR).1 == 0 {
                break;
            }
        }
        settle(&mut rig);
        assert_eq!(held_on(&rig, NEAR), (0, 0), "every slice ran");
        holds_nothing(&rig, &format!("a frozen owner, {cells} cells"));
    }
}

/// The last slice's deltas wait for a frozen owner: no name is left, and the slot stands until
/// they are acknowledged.
#[test]
fn the_slot_stands_until_its_last_slices_acks() {
    for cells in [2, 4] {
        let mut rig = Rig::new(cells);
        let mut client = Client::connect(&mut rig, NEAR, 100, Protocol::Resp3);
        // The first slice is of this cell's own names, so the frozen owner holds the last alone.
        let mut names = rig.keys_on(NEAR as u16, "a", SUBSCRIPTION_SLICE_NAMES);
        names.extend(rig.keys_on(OWNER as u16, "z", 3));
        run(&mut rig, &mut client, SubVerb::Subscribe, &names, 0);
        rig.freeze(OWNER, true);
        rig.eof(NEAR, 100);
        rig.rounds(32);
        assert_eq!(held_on(&rig, NEAR), (0, 1), "subs-slice-acks: {cells} cells");
        rig.freeze(OWNER, false);
        settle(&mut rig);
        assert_eq!(held_on(&rig, NEAR), (0, 0), "the slot is vacated: {cells} cells");
        holds_nothing(&rig, &format!("the last slice's acks, {cells} cells"));
    }
}

/// Connections of one channel that subscribe and close: none is walked past, at n and at 2n.
#[test]
fn a_connection_leaves_a_list_unwalked() {
    for count in [1_024_usize, 2_048] {
        let mut rig = Rig::new(2);
        let channel: &[u8] = b"one:channel";
        let clients: Vec<Client> = (0..count)
            .map(|at| Client::connect(&mut rig, NEAR, 100 + at as RawFd, Protocol::Resp2))
            .collect();
        let _ = take_member_reads();
        // A round's receives are bounded by the fixture's buffers.
        for client in &clients {
            client.send(&rig, &[&[b"SUBSCRIBE", channel]]);
            rig.rounds(1);
        }
        settle(&mut rig);
        let near = &rig.cells[NEAR].plane;
        assert_eq!(near.pubsub_list_for_sim(channel), (count, 0), "engagement: every one joined");
        for at in 0..count {
            rig.eof(NEAR, 100 + at as RawFd);
            if at % 16 == 0 {
                rig.rounds(1);
            }
        }
        settle(&mut rig);
        assert_eq!(held_on(&rig, NEAR), (0, 0), "every close ran");
        assert_eq!(take_member_reads(), 0, "subs-member-scan: {count} connections of a channel");
        holds_nothing(&rig, "one channel");
    }
}
