//! `PUBSUB NUMSUB` (ADR-0248 D4): a name's count is the sum, over every cell, of the connections
//! of its delivery list there that a `PUBLISH` run at that step would count. Each test drives the
//! cells of one node on one thread; a frozen cell runs no iteration, so what its peers sent it
//! stays in flight. The oracle is Redis's reply to the same order of commands, written here.

use super::push_order_tests::{Client, SETTLE_ROUNDS, bulk, exchange, settle};
use super::wire_rig::{Rig, frame};
use super::*;

/// A `NUMSUB` of one name, as the asker reads it.
fn counted(name: &[u8], count: i64) -> String {
    format!("*2\r\n{}:{count}\r\n", bulk(name))
}

/// What `client` reads next, `length` bytes of it: a long reply leaves a few buffers a round.
fn taken_whole(rig: &mut Rig, client: &mut Client, length: usize) -> String {
    let mut read = String::new();
    let mut rounds = 0;
    while read.len() < length && rounds < 256 {
        rig.rounds(1);
        read += &client.taken(rig);
        rounds += 1;
    }
    read
}

/// The names `cell` holds reserved.
pub(super) fn reserved_names(rig: &Rig, cell: usize) -> usize {
    rig.cells[cell].plane.shared.pubsub.borrow().reserved_names()
}

/// The cell's recorded hops: the fabric gate's round-trip samples.
fn hops(rig: &Rig, cell: usize) -> u64 {
    rig.cells[cell].plane.shared.gate.borrow().round_trips().count()
}

/// The connections of `cell` flushing with their end of stream read.
pub(super) fn half_closed(rig: &Rig, cell: usize) -> usize {
    let mut found = 0;
    rig.cells[cell].plane.shared.conns.borrow_mut().for_each_mut(|conn| {
        let ended =
            matches!(conn.slot(), ConnSlot::Flushing { stream: PeerStream::Ended { .. }, .. });
        found += usize::from(ended);
    });
    found
}

/// The connections of `cell` whose close is in flight.
fn closing(rig: &Rig, cell: usize) -> usize {
    let mut found = 0;
    rig.cells[cell].plane.shared.conns.borrow_mut().for_each_mut(|conn| {
        found += usize::from(matches!(conn.slot(), ConnSlot::Closing { .. }));
    });
    found
}

/// A reserves a name and the ack of its delta reaches its cell in one drain with an asker's leg:
/// the reservation is no subscriber, and the confirmed subscription is one. Control: none frozen.
#[test]
fn a_reservation_is_not_counted() {
    const A: usize = 0;
    const OWNER: usize = 1;
    const ASKER: usize = 2;
    for frozen in [true, false] {
        let mut rig = Rig::new(3);
        let mut a = Client::connect(&mut rig, A, 100, Protocol::Resp3);
        let mut asker = Client::connect(&mut rig, ASKER, 101, Protocol::Resp2);
        let n = rig.key_on(1, "n");
        rig.freeze(OWNER, frozen);
        let mut confirmed = exchange(&mut rig, &mut a, &[&[b"SUBSCRIBE", &n]]);
        let reserved = reserved_names(&rig, A);
        rig.freeze(A, frozen);
        rig.freeze(OWNER, false);
        let early = exchange(&mut rig, &mut asker, &[&[b"PUBSUB", b"NUMSUB", &n]]);
        let held = reserved_names(&rig, A);
        rig.freeze(A, false);
        settle(&mut rig);
        confirmed += &a.taken(&rig);
        let count = i64::from(!frozen);
        let read = early.clone() + &asker.taken(&rig);
        assert_eq!(read, counted(&n, count), "numsub-reservation-counted: frozen: {frozen}");
        assert_eq!(confirmed, a.confirmed("subscribe", &n, 1));
        let window = usize::from(frozen);
        assert_eq!((reserved, held), (window, window), "engagement: the reservation stands");
        assert_eq!(early.is_empty(), frozen, "engagement: A's cell had not answered");
        let after = exchange(&mut rig, &mut asker, &[&[b"PUBSUB", b"NUMSUB", &n]]);
        assert_eq!(after, counted(&n, 1), "the confirmed subscription counts");
    }
}

/// A's `UNSUBSCRIBE` is confirmed and its delta waits on the frozen owner: an asker on a third cell
/// reads none, whichever cell's operations the owner drains first. Control: no cell frozen.
#[test]
fn an_unsubscribed_name_is_not_counted_while_its_delta_waits() {
    const OWNER: usize = 1;
    for frozen in [true, false] {
        for (a_cell, asker_cell) in [(2, 0), (0, 2)] {
            let leg = format!("A on {a_cell}, frozen: {frozen}");
            let mut rig = Rig::new(3);
            let mut a = Client::connect(&mut rig, a_cell, 100, Protocol::Resp3);
            let mut asker = Client::connect(&mut rig, asker_cell, 101, Protocol::Resp2);
            let n = rig.key_on(1, "n");
            let entered = exchange(&mut rig, &mut a, &[&[b"SUBSCRIBE", &n]]);
            assert_eq!(entered, a.confirmed("subscribe", &n, 1), "{leg}");
            rig.freeze(OWNER, frozen);
            let left = exchange(&mut rig, &mut a, &[&[b"UNSUBSCRIBE", &n]]);
            assert_eq!(left, a.confirmed("unsubscribe", &n, 0), "engagement: {leg}");
            let early = exchange(&mut rig, &mut asker, &[&[b"PUBSUB", b"NUMSUB", &n]]);
            rig.freeze(OWNER, false);
            settle(&mut rig);
            let read = early.clone() + &asker.taken(&rig);
            assert_eq!(read, counted(&n, 0), "numsub-ended-counted: {leg}");
            assert_eq!(early.is_empty(), frozen, "engagement: the owner had not answered: {leg}");
        }
    }
}

/// B's reservation holds the owner's 0→1 unacknowledged, and C, on B's cell, is confirmed with no
/// delta of its own: an asker on a third cell reads C alone, whichever cell's operations the owner
/// drains first. Control: no cell frozen.
#[test]
fn a_second_subscriber_is_counted_while_its_cells_delta_waits() {
    const OWNER: usize = 1;
    for frozen in [true, false] {
        for (near, asker_cell) in [(2, 0), (0, 2)] {
            let leg = format!("B and C on {near}, frozen: {frozen}");
            let mut rig = Rig::new(3);
            let mut b = Client::connect(&mut rig, near, 100, Protocol::Resp3);
            let mut c = Client::connect(&mut rig, near, 101, Protocol::Resp3);
            let mut asker = Client::connect(&mut rig, asker_cell, 102, Protocol::Resp2);
            let n = rig.key_on(1, "n");
            rig.freeze(OWNER, frozen);
            let mut b_read = exchange(&mut rig, &mut b, &[&[b"SUBSCRIBE", &n]]);
            let c_read = exchange(&mut rig, &mut c, &[&[b"SUBSCRIBE", &n]]);
            let reserved = reserved_names(&rig, near);
            let early = exchange(&mut rig, &mut asker, &[&[b"PUBSUB", b"NUMSUB", &n]]);
            rig.freeze(OWNER, false);
            settle(&mut rig);
            b_read += &b.taken(&rig);
            let count = if frozen { 1 } else { 2 };
            let read = early + &asker.taken(&rig);
            assert_eq!(read, counted(&n, count), "numsub-second-missed: {leg}");
            assert_eq!(c_read, c.confirmed("subscribe", &n, 1), "engagement: {leg}");
            assert_eq!(reserved, usize::from(frozen), "engagement: B's reservation: {leg}");
            assert_eq!(b_read, b.confirmed("subscribe", &n, 1), "{leg}");
            let after = exchange(&mut rig, &mut asker, &[&[b"PUBSUB", b"NUMSUB", &n]]);
            assert_eq!(after, counted(&n, 2), "{leg}");
        }
    }
}

/// A client half-closes behind a frozen owner's `GET`, its `SUBSCRIBE` and its `NUMSUB` read: the
/// slot is flushing with its stream ended when they run, and its own subscription counts for it,
/// as its own `PUBLISH` would count it, in the name it holds alone: in one that another connection
/// of its cell holds, that one counts. Control: no cell frozen, so the slot is open.
#[test]
fn a_half_closed_asker_counts_itself() {
    const A: usize = 0;
    const OWNER: usize = 1;
    for channel_owner in 0..3 {
        for frozen in [true, false] {
            let leg = format!("ch on {channel_owner}, frozen: {frozen}");
            let mut rig = Rig::new(3);
            let mut a = Client::connect(&mut rig, A, 100, Protocol::Resp3);
            let (key, ch) = (rig.key_on(1, "k"), rig.key_on(channel_owner, "ch"));
            let not_held = rig.key_on(channel_owner, "not");
            let mut other = Client::connect(&mut rig, A, 101, Protocol::Resp3);
            exchange(&mut rig, &mut other, &[&[b"SUBSCRIBE", &not_held]]);
            rig.freeze(OWNER, frozen);
            let numsub: &[&[u8]] = &[b"PUBSUB", b"NUMSUB", &ch, &not_held];
            let pipeline: &[&[&[u8]]] = &[&[b"GET", &key], &[b"SUBSCRIBE", &ch], numsub];
            let mut read = exchange(&mut rig, &mut a, pipeline);
            if frozen {
                assert_eq!(read, "", "engagement: the owner holds the GET: {leg}");
            }
            rig.eof(a.cell, a.fd);
            rig.rounds(SETTLE_ROUNDS);
            let ended = half_closed(&rig, A);
            assert_eq!(ended, usize::from(frozen), "engagement: the slot at the thaw: {leg}");
            rig.freeze(OWNER, false);
            settle(&mut rig);
            read += &a.taken(&rig);
            let own = a.nil() + &a.confirmed("subscribe", &ch, 1);
            let own = format!("{own}*4\r\n{}:1\r\n", bulk(&ch));
            let (held, others) = read.split_at(own.len().min(read.len()));
            assert_eq!(held, own, "numsub-own-missed: {leg}");
            assert_eq!(others, format!("{}:1\r\n", bulk(&not_held)), "numsub-own-any: {leg}");
        }
    }
}

/// 31 `GET`s to a frozen owner leave their connection one unit and one receiver: a `PUBSUB NUMSUB`
/// of 65 names behind them sends its second peer's leg once its first's answer is taken, and
/// answers every cell's part. Behind 30 `GET`s it settles its first with its second out, which
/// keeps its own. A `PUBSUB CHANNELS` holds a receiver a cell, so its legs outrun its units past 32
/// peers alone. Control: the same command with a unit for every leg.
#[test]
fn a_full_window_settles_its_oldest() {
    const ASKER: usize = 0;
    const OWNER: usize = 1;
    let mut lost = Vec::new();
    let rows = [(31, true, 4), (0, true, 4), (30, true, 4), (0, false, 4), (0, false, 35)];
    for (gets, numsub, cells) in rows {
        let leg = format!("{gets} GETs, NUMSUB: {numsub}, {cells} cells");
        let mut rig = Rig::new(cells);
        let mut asker = Client::connect(&mut rig, ASKER, 100, Protocol::Resp2);
        let key = rig.key_on(1, "k");
        let names: Vec<Vec<u8>> = (0..4).map(|owner| rig.key_on(owner, "ch")).collect();
        // The owner's cell holds a subscriber of each name, and each other peer one of its own.
        let held = [(OWNER, 101, &names[..]), (2, 102, &names[2..3]), (3, 103, &names[3..])];
        for (cell, fd, subscribed) in held {
            let mut subscriber = Client::connect(&mut rig, cell, fd, Protocol::Resp3);
            for (n, name) in subscribed.iter().enumerate() {
                let entered = exchange(&mut rig, &mut subscriber, &[&[b"SUBSCRIBE", name]]);
                assert_eq!(entered, subscriber.confirmed("subscribe", name, n + 1));
            }
        }
        let others: Vec<Vec<u8>> = (0..61).map(|n| format!("z{n:02}").into_bytes()).collect();
        let mut asked: Vec<&[u8]> = vec![b"PUBSUB", b"NUMSUB"];
        asked.extend(names.iter().chain(&others).map(Vec::as_slice));
        let get: &[&[u8]] = &[b"GET", &key];
        let mut pipeline = vec![get; gets];
        pipeline.push(if numsub { &asked } else { &[b"PUBSUB", b"CHANNELS"] });
        rig.freeze(OWNER, true);
        let before = hops(&rig, ASKER);
        assert_eq!(exchange(&mut rig, &mut asker, &pipeline), "", "the owner is frozen: {leg}");
        // Every leg out but the owner's is answered; the rest wait for the owner's to settle.
        let answered = hops(&rig, ASKER) - before;
        let out = (32 - gets as u64).min(u64::from(cells) - 1);
        assert_eq!(answered, out - 1, "engagement: {leg}");
        rig.freeze(OWNER, false);
        settle(&mut rig);
        let mut want = asker.nil().repeat(gets);
        if numsub {
            want.push_str("*130\r\n");
            for (name, count) in names.iter().zip([1, 1, 2, 2]) {
                want.push_str(&format!("{}:{count}\r\n", bulk(name)));
            }
            others.iter().for_each(|name| want.push_str(&format!("{}:0\r\n", bulk(name))));
        } else {
            let mut listed = names.clone();
            listed.sort();
            want.push_str("*4\r\n");
            listed.iter().for_each(|name| want.push_str(&bulk(name)));
        }
        if asker.taken(&rig) != want {
            lost.push(format!("{} behind {gets} GETs", if numsub { "NUMSUB" } else { "CHANNELS" }));
        }
    }
    assert!(lost.is_empty(), "window-lost-a-leg: {}", lost.join(" and "));
}

/// Names past a leg's limits are asked in rounds, a leg a peer, whatever order the peers answer
/// in: 130 names, three of 30,000 bytes and one of 100,000 are five rounds, and a name asked again
/// later in the command reads its one number, in its own place.
#[test]
fn names_past_a_legs_limits_are_asked_in_rounds() {
    const ASKER: usize = 0;
    let mut rig = Rig::new(4);
    let mut asker = Client::connect(&mut rig, ASKER, 100, Protocol::Resp2);
    let long = |stem: &str, length: usize| format!("{stem}{}", "x".repeat(length)).into_bytes();
    let mut names: Vec<Vec<u8>> = (0..130).map(|n| format!("a{n:03}").into_bytes()).collect();
    names.extend(["ba", "bb", "bc"].map(|stem| long(stem, 30_000)));
    names.push(long("c", 100_000));
    let subscribed = |cell: usize, n: usize| (n + cell).is_multiple_of(3);
    for cell in 0..4 {
        let fd = 101 + RawFd::try_from(cell).expect("a small number");
        let mut subscriber = Client::connect(&mut rig, cell, fd, Protocol::Resp3);
        for (n, name) in names.iter().enumerate().filter(|&(n, _)| subscribed(cell, n)) {
            subscriber.send(&rig, &[&[b"SUBSCRIBE", name]]);
            settle(&mut rig);
            assert!(subscriber.taken(&rig).contains("subscribe"), "cell {cell}, name {n}");
        }
    }
    let count = |n: usize| (0..4).filter(|&cell| subscribed(cell, n)).count();
    let asked: Vec<usize> = (0..names.len()).rev().chain([133, 64, 0, 64]).collect();
    let mut argv: Vec<&[u8]> = vec![b"PUBSUB", b"NUMSUB"];
    argv.extend(asked.iter().map(|&n| names[n].as_slice()));
    let mut want = format!("*{}\r\n", 2 * asked.len());
    asked.iter().for_each(|&n| want.push_str(&format!("{}:{}\r\n", bulk(&names[n]), count(n))));
    let before = hops(&rig, ASKER);
    for cell in 1..4 {
        rig.freeze(cell, true);
    }
    let mut read = exchange(&mut rig, &mut asker, &[&argv]);
    for (answered, cell) in (1..4).rev().enumerate() {
        assert_eq!(hops(&rig, ASKER) - before, answered as u64, "engagement: {cell} answers next");
        rig.freeze(cell, false);
        settle(&mut rig);
    }
    read += &taken_whole(&mut rig, &mut asker, want.len() - read.len());
    assert!(read == want, "{} bytes read, {} wanted", read.len(), want.len());
    assert_eq!(
        hops(&rig, ASKER) - before,
        5 * 3,
        "numsub-leg-unbounded: five rounds of a leg a peer"
    );
    // A name past the byte limit is out to one peer at a time, so the frozen first holds the rest.
    for (n, answered) in [(133, 0), (0, 2)] {
        rig.freeze(1, true);
        let before = hops(&rig, ASKER);
        exchange(&mut rig, &mut asker, &[&[b"PUBSUB", b"NUMSUB", &names[n]]]);
        assert_eq!(hops(&rig, ASKER) - before, answered, "name {n}");
        rig.freeze(1, false);
        let want = counted(&names[n], count(n) as i64);
        assert!(taken_whole(&mut rig, &mut asker, want.len()) == want, "name {n}");
    }
}

/// A lone cell asks itself every round: 130 names, asked in reverse, each with its subscriber.
#[test]
fn a_lone_cell_answers_every_round() {
    let mut rig = Rig::new(1);
    let mut asker = Client::connect(&mut rig, 0, 100, Protocol::Resp2);
    let mut subscriber = Client::connect(&mut rig, 0, 101, Protocol::Resp3);
    let names: Vec<Vec<u8>> = (0..130).map(|n| format!("a{n:03}").into_bytes()).collect();
    let mut subscribe: Vec<&[u8]> = vec![b"SUBSCRIBE"];
    subscribe.extend(names.iter().map(Vec::as_slice));
    exchange(&mut rig, &mut subscriber, &[&subscribe]);
    let mut argv: Vec<&[u8]> = vec![b"PUBSUB", b"NUMSUB"];
    argv.extend(names.iter().rev().map(Vec::as_slice));
    let mut want = format!("*{}\r\n", 2 * names.len());
    names.iter().rev().for_each(|name| want.push_str(&format!("{}:1\r\n", bulk(name))));
    let mut read = exchange(&mut rig, &mut asker, &[&argv]);
    read += &taken_whole(&mut rig, &mut asker, want.len().saturating_sub(read.len()));
    assert!(read == want, "numsub-lone-round: {} bytes of {}", read.len(), want.len());
}

/// A lone cell's poll of the parser's most names takes a run of them: none places, or counts, more
/// than a leg's.
#[test]
fn a_poll_takes_a_run_of_names() {
    let mut rig = Rig::new(1);
    let mut asker = Client::connect(&mut rig, 0, 100, Protocol::Resp2);
    let names: Vec<Vec<u8>> = (0..1_022).map(|n| format!("a{n:04}").into_bytes()).collect();
    let mut argv: Vec<&[u8]> = vec![b"PUBSUB", b"NUMSUB"];
    argv.extend(names.iter().map(Vec::as_slice));
    let mut want = format!("*{}\r\n", 2 * names.len());
    names.iter().for_each(|name| want.push_str(&format!("{}:0\r\n", bulk(name))));
    publish::poll_meter::take_most();
    let mut read = exchange(&mut rig, &mut asker, &[&argv]);
    read += &taken_whole(&mut rig, &mut asker, want.len().saturating_sub(read.len()));
    assert!(read == want, "engagement: every name is answered");
    let most = publish::poll_meter::take_most();
    assert_eq!(most.placed, 64, "numsub-sort-poll");
    assert_eq!(most.counted, 64, "numsub-lone-poll");
}

/// A poll of the sort places, past its first name, a leg's bytes of names at most: of one byte and
/// five names of 30,002, three runs, the first of 60,004 bytes past its first.
#[test]
fn a_poll_places_a_run_of_bytes() {
    let mut rig = Rig::new(1);
    let mut asker = Client::connect(&mut rig, 0, 100, Protocol::Resp2);
    let mut names = vec![b"a".to_vec()];
    let long = |stem: &str| format!("{stem}{}", "x".repeat(30_000)).into_bytes();
    names.extend(["ba", "bb", "bc", "bd", "be"].map(long));
    let mut argv: Vec<&[u8]> = vec![b"PUBSUB", b"NUMSUB"];
    argv.extend(names.iter().map(Vec::as_slice));
    let mut want = format!("*{}\r\n", 2 * names.len());
    names.iter().for_each(|name| want.push_str(&format!("{}:0\r\n", bulk(name))));
    publish::poll_meter::take_most();
    let mut read = exchange(&mut rig, &mut asker, &[&argv]);
    read += &taken_whole(&mut rig, &mut asker, want.len().saturating_sub(read.len()));
    assert!(read == want, "engagement: every name is answered");
    let most = publish::poll_meter::take_most();
    assert_eq!(most.placed_bytes, 2 * 30_002, "numsub-sort-bytes");
}

/// A cell that cannot answer its counts is the command's error, whole: a list whose number is past
/// its members (which no transition makes) refuses its leg, and its own cell's command. Control:
/// the list as it was.
#[test]
fn a_cell_without_an_answer_is_the_replys_error() {
    const NEAR: usize = 2;
    for (asker_cell, overcounted) in [(0, true), (NEAR, true), (0, false), (NEAR, false)] {
        let leg = format!("asker on {asker_cell}, overcounted: {overcounted}");
        let mut rig = Rig::new(3);
        let mut a = Client::connect(&mut rig, NEAR, 100, Protocol::Resp3);
        let mut asker = Client::connect(&mut rig, asker_cell, 101, Protocol::Resp2);
        let (sound, broken) = (rig.key_on(0, "sound"), rig.key_on(1, "broken"));
        exchange(&mut rig, &mut a, &[&[b"SUBSCRIBE", &sound, &broken]]);
        if overcounted {
            rig.cells[NEAR].plane.shared.pubsub.borrow_mut().overcount_for_test(&broken);
        }
        let read = exchange(&mut rig, &mut asker, &[&[b"PUBSUB", b"NUMSUB", &sound, &broken]]);
        let want = if overcounted {
            "-ERR cross-cell execution failed\r\n".to_owned()
        } else {
            format!("*4\r\n{}:1\r\n{}:1\r\n", bulk(&sound), bulk(&broken))
        };
        assert_eq!(read, want, "failed-leg-counted: {leg}");
    }
}

/// `NUMSUB` and `PUBLISH` of one name, as `client` reads them.
fn counts(rig: &mut Rig, client: &mut Client, name: &[u8]) -> (String, String) {
    let numsub = exchange(rig, client, &[&[b"PUBSUB", b"NUMSUB", name]]);
    (numsub, exchange(rig, client, &[&[b"PUBLISH", name, b"m"]]))
}

/// Two subscribers on one cell and one on another, each cell the asker in turn and each the
/// name's owner: every cell is asked, so `NUMSUB` reads 3 wherever it runs, and `PUBLISH` 3.
/// Control: one subscriber a cell, where a count of cells reads the same.
#[test]
fn every_cell_is_asked_for_its_count() {
    for near in 0..3usize {
        for owner in 0..3 {
            for pair in [true, false] {
                let mut rig = Rig::new(3);
                let ch = rig.key_on(owner, "ch");
                let cells = [near, if pair { near } else { (near + 2) % 3 }, (near + 1) % 3];
                for (fd, cell) in (100..).zip(cells) {
                    let mut subscriber = Client::connect(&mut rig, cell, fd, Protocol::Resp3);
                    exchange(&mut rig, &mut subscriber, &[&[b"SUBSCRIBE", &ch]]);
                }
                for cell in 0..3usize {
                    let fd = 110 + RawFd::try_from(cell).expect("a small number");
                    let mut asker = Client::connect(&mut rig, cell, fd, Protocol::Resp2);
                    let leg = format!("{cells:?}, owner {owner}, asker {cell}");
                    let read = counts(&mut rig, &mut asker, &ch);
                    assert_eq!(read, (counted(&ch, 3), ":3\r\n".into()), "numsub-cells: {leg}");
                }
            }
        }
    }
}

/// A subscriber whose end of stream was read, a reply unsent, is counted by neither command; a
/// subscription run after the end of stream joins uncounted. Control: no end of stream.
#[test]
fn a_half_closed_subscriber_is_not_counted() {
    const NEAR: usize = 0;
    const OWNER: usize = 1;
    for late in [false, true] {
        for ends in [true, false] {
            let leg = format!("subscribed late: {late}, ends: {ends}");
            let mut rig = Rig::new(2);
            let mut a = Client::connect(&mut rig, NEAR, 100, Protocol::Resp3);
            let mut asker = Client::connect(&mut rig, NEAR, 101, Protocol::Resp2);
            let (key, ch) = (rig.key_on(1, "k"), rig.key_on(0, "ch"));
            if !late {
                exchange(&mut rig, &mut a, &[&[b"SUBSCRIBE", &ch]]);
            }
            rig.freeze(OWNER, true);
            rig.hold_sends(NEAR, a.fd, true);
            let pipeline: &[&[&[u8]]] = &[&[b"GET", &key], &[b"SUBSCRIBE", &ch]];
            a.send(&rig, pipeline);
            settle(&mut rig);
            if ends {
                rig.eof(NEAR, a.fd);
            }
            settle(&mut rig);
            rig.freeze(OWNER, false);
            settle(&mut rig);
            assert_eq!(half_closed(&rig, NEAR), usize::from(ends), "engagement: {leg}");
            let members = rig.cells[NEAR].plane.shared.pubsub.borrow().members(|_| true);
            assert_eq!(members, (1, 0), "engagement: the list holds the subscriber: {leg}");
            let want = i64::from(!ends);
            let read = counts(&mut rig, &mut asker, &ch);
            assert_eq!(read, (counted(&ch, want), format!(":{want}\r\n")), "numsub-closed: {leg}");
        }
    }
}

/// Ten thousand subscribers of one name half-close in one reap, one other standing: the name reads
/// 1 at once and once they are closed, a bare `UNSUBSCRIBE` run after its end of stream among them.
/// At the end no list and no owner's count holds the name.
#[test]
fn a_mass_close_leaves_the_one_that_stands() {
    const NEAR: usize = 0;
    const OWNER: usize = 1;
    // A debug build's list asserts cost a scan a member, so it closes fewer.
    const CLOSERS: usize = if cfg!(debug_assertions) { 2_000 } else { 10_000 };
    const FIRST: RawFd = 1_000;
    const BATCH: RawFd = 32;
    let mut rig = Rig::with_maxclients(2, 20_010);
    let mut other = Client::connect(&mut rig, NEAR, 100, Protocol::Resp3);
    let mut late = Client::connect(&mut rig, NEAR, 101, Protocol::Resp3);
    let mut asker = Client::connect(&mut rig, OWNER, 102, Protocol::Resp2);
    let (key, ch) = (rig.key_on(1, "k"), rig.key_on(1, "ch"));
    exchange(&mut rig, &mut other, &[&[b"SUBSCRIBE", &ch]]);
    exchange(&mut rig, &mut late, &[&[b"SUBSCRIBE", &ch]]);
    let closers = || (FIRST..).take(CLOSERS);
    for fd in closers() {
        rig.offer(NEAR, fd);
        if fd % 512 == 0 {
            rig.rounds(1);
        }
    }
    rig.rounds(2);
    let subscribe = frame(&[b"SUBSCRIBE", &ch]);
    for fd in closers() {
        rig.hold_closes(NEAR, fd);
        rig.send(NEAR, fd, &subscribe);
        if fd % BATCH == 0 {
            rig.rounds(1);
        }
    }
    settle(&mut rig);
    let members = |rig: &Rig| rig.cells[NEAR].plane.shared.pubsub.borrow().members(|_| true).0;
    assert_eq!(members(&rig), CLOSERS + 2, "engagement: every subscription stands");
    rig.freeze(OWNER, true);
    late.send(&rig, &[&[b"GET", &key], &[b"UNSUBSCRIBE"]]);
    rig.hold_sends(NEAR, late.fd, true);
    rig.rounds(2);
    closers().chain([late.fd]).for_each(|fd| rig.eof(NEAR, fd));
    rig.rounds(1);
    rig.freeze(OWNER, false);
    settle(&mut rig);
    assert_eq!(members(&rig), CLOSERS + 1, "engagement: the closes are held, the UNSUBSCRIBE ran");
    assert_eq!(half_closed(&rig, NEAR), 1, "engagement: its slot's stream is ended");
    let one = (counted(&ch, 1), ":1\r\n".to_owned());
    assert_eq!(counts(&mut rig, &mut asker, &ch), one, "numsub-mass: ended");
    rig.hold_sends(NEAR, late.fd, false);
    closers().for_each(|fd| rig.deliver_closed(NEAR, fd));
    settle(&mut rig);
    assert_eq!(members(&rig), 1, "engagement: they are closed");
    assert_eq!(counts(&mut rig, &mut asker, &ch), one, "numsub-mass: closed");
    exchange(&mut rig, &mut other, &[&[b"UNSUBSCRIBE"]]);
    for (cell, node) in rig.cells.iter().enumerate() {
        assert_eq!(node.plane.pubsub_gauges(), (0, 0, 0), "cell {cell}: no name is held");
    }
    assert_eq!(counts(&mut rig, &mut asker, &ch), (counted(&ch, 0), ":0\r\n".into()));
}

/// What a leg and a fall read of `cell`'s delivery lists.
fn list_reads(rig: &Rig, cell: usize) -> (usize, usize) {
    rig.cells[cell].plane.shared.pubsub.borrow().list_reads_for_test()
}

/// A leg looks each of its names up once and reads no member of their lists, however many they
/// hold.
#[test]
fn a_leg_reads_no_member_of_its_lists() {
    const FAR: usize = 1;
    const SUBSCRIBERS: usize = 3;
    let mut rig = Rig::new(2);
    let mut asker = Client::connect(&mut rig, 0, 100, Protocol::Resp2);
    let names: Vec<Vec<u8>> = (0..5).map(|n| rig.key_on(n % 2, &format!("n{n}"))).collect();
    let mut subscribe: Vec<&[u8]> = vec![b"SUBSCRIBE"];
    let mut numsub: Vec<&[u8]> = vec![b"PUBSUB", b"NUMSUB"];
    subscribe.extend(names.iter().map(Vec::as_slice));
    numsub.extend(names.iter().map(Vec::as_slice));
    for fd in (101..).take(SUBSCRIBERS) {
        let mut subscriber = Client::connect(&mut rig, FAR, fd, Protocol::Resp3);
        exchange(&mut rig, &mut subscriber, &[&subscribe]);
    }
    let (looked_up, read) = list_reads(&rig, FAR);
    let answer = exchange(&mut rig, &mut asker, &[&numsub]);
    let counts: String =
        names.iter().map(|name| format!("{}:{SUBSCRIBERS}\r\n", bulk(name))).collect();
    assert_eq!(answer, format!("*{}\r\n{counts}", 2 * names.len()), "engagement");
    let (lookups, members) = list_reads(&rig, FAR);
    assert_eq!(lookups - looked_up, names.len(), "numsub-leg-lookups");
    assert_eq!(members - read, 0, "numsub-leg-walks");
}

/// One step of a count, the asking cell's and a peer's, looks at most a leg's names up, reads no
/// member of their lists and, past its first, takes at most a leg's bytes of names: 130 names and
/// three of 30,002 bytes, each with a subscriber there, are four steps, the third of four names
/// and the last of the one that its bytes leave.
#[test]
fn a_count_reads_a_leg_of_names_at_most() {
    const FAR: usize = 1;
    let mut rig = Rig::new(2);
    let mut asker = Client::connect(&mut rig, 0, 100, Protocol::Resp2);
    let mut names: Vec<Vec<u8>> = (0..130).map(|n| format!("a{n:03}").into_bytes()).collect();
    names.extend(
        ["ba", "bb", "bc"].map(|stem| format!("{stem}{}", "x".repeat(30_000)).into_bytes()),
    );
    for (cell, fd) in [(0, 101), (FAR, 102)] {
        let subscriber = Client::connect(&mut rig, cell, fd, Protocol::Resp3);
        for name in &names {
            subscriber.send(&rig, &[&[b"SUBSCRIBE", name]]);
            settle(&mut rig);
        }
    }
    let mut argv: Vec<&[u8]> = vec![b"PUBSUB", b"NUMSUB"];
    argv.extend(names.iter().map(Vec::as_slice));
    let mut want = format!("*{}\r\n", 2 * names.len());
    names.iter().for_each(|name| want.push_str(&format!("{}:2\r\n", bulk(name))));
    let mut read = exchange(&mut rig, &mut asker, &[&argv]);
    read += &taken_whole(&mut rig, &mut asker, want.len().saturating_sub(read.len()));
    assert!(read == want, "engagement: every name is answered");
    for cell in [0, FAR] {
        let most = rig.cells[cell].plane.shared.pubsub.borrow().most_read_for_test();
        let (lookups, members, name_bytes) = (most.lookups, most.members, most.name_bytes);
        assert_eq!(lookups, 64, "numsub-step-lookups: cell {cell}");
        assert_eq!(members, 0, "numsub-step-members: cell {cell}");
        assert_eq!(name_bytes, 4 + 2 * 30_002, "numsub-step-bytes: cell {cell}");
    }
}

/// What the fall of one subscriber of 20 names reads, two others standing: lists looked up, and
/// members of them.
fn fall_reads() -> (usize, usize) {
    const NEAR: usize = 0;
    const OWNER: usize = 1;
    let mut rig = Rig::new(2);
    let names: Vec<Vec<u8>> = (0..20).map(|n| rig.key_on(n % 2, &format!("n{n}"))).collect();
    let key = rig.key_on(1, "k");
    let mut subscribe: Vec<&[u8]> = vec![b"SUBSCRIBE"];
    subscribe.extend(names.iter().map(Vec::as_slice));
    for fd in 100..103 {
        let mut subscriber = Client::connect(&mut rig, NEAR, fd, Protocol::Resp3);
        exchange(&mut rig, &mut subscriber, &[&subscribe]);
        if fd == 102 {
            rig.freeze(OWNER, true);
            subscriber.send(&rig, &[&[b"GET", &key]]);
            rig.rounds(2);
        }
    }
    let (looked_up, read) = list_reads(&rig, NEAR);
    rig.eof(NEAR, 102);
    rig.rounds(2);
    assert_eq!(half_closed(&rig, NEAR), 1, "engagement");
    let (lookups, members) = list_reads(&rig, NEAR);
    (lookups - looked_up, members - read)
}

/// A fall looks each of its connection's names up once.
#[test]
fn a_fall_looks_each_name_up_once() {
    assert_eq!(fall_reads().0, 20, "numsub-fall-lookups");
}

/// A fall reads no member of its names' lists.
#[test]
fn a_fall_scans_no_list() {
    assert_eq!(fall_reads().1, 0, "numsub-fall-scans");
}

/// A subscriber whose kill is marked and not swept counts, as it does for a `PUBLISH` (ADR-0248
/// D11); swept, it does not.
#[test]
fn a_killed_subscriber_counts_until_its_sweep() {
    let mut rig = Rig::new(2);
    let mut a = Client::connect(&mut rig, 0, 100, Protocol::Resp3);
    let mut asker = Client::connect(&mut rig, 0, 101, Protocol::Resp2);
    let ch = rig.key_on(1, "ch");
    let id = exchange(&mut rig, &mut a, &[&[b"CLIENT", b"ID"]]);
    let id = id.trim_start_matches(':').trim_end();
    exchange(&mut rig, &mut a, &[&[b"SUBSCRIBE", &ch]]);
    let pipeline: &[&[&[u8]]] =
        &[&[b"CLIENT", b"KILL", b"ID", id.as_bytes()], &[b"PUBSUB", b"NUMSUB", &ch]];
    let read = exchange(&mut rig, &mut asker, pipeline);
    assert_eq!(read, format!(":1\r\n{}", counted(&ch, 1)));
    assert!(rig.closed(0).contains(&a.fd), "engagement: the sweep closed it");
    assert_eq!(counts(&mut rig, &mut asker, &ch), (counted(&ch, 0), ":0\r\n".into()));
}

/// The deviation of a total that is no single instant's: a command held between two cells' parts
/// reads 2 of a name that had one subscriber at most, and 0 of one that had one at least, as the
/// subscription moves from the cell read first to the one read last, or back.
#[test]
fn a_sum_spans_the_command() {
    const ASKER: usize = 0;
    const HELD: usize = 1;
    const LAST: usize = 3;
    for (first, total) in [(ASKER, 2), (LAST, 0)] {
        let mut rig = Rig::new(4);
        let mut asker = Client::connect(&mut rig, ASKER, 100, Protocol::Resp2);
        let mut near = Client::connect(&mut rig, ASKER, 101, Protocol::Resp3);
        let mut far = Client::connect(&mut rig, LAST, 102, Protocol::Resp3);
        let (key, ch) = (rig.key_on(1, "k"), rig.key_on(0, "ch"));
        let (leaves, enters) =
            if first == ASKER { (&mut near, &mut far) } else { (&mut far, &mut near) };
        exchange(&mut rig, leaves, &[&[b"SUBSCRIBE", &ch]]);
        rig.freeze(HELD, true);
        // One unit is left, so the legs go out one at a time, the held cell's first.
        let get: &[&[u8]] = &[b"GET", &key];
        let mut pipeline = vec![get; 31];
        let numsub: [&[u8]; 3] = [b"PUBSUB", b"NUMSUB", &ch];
        pipeline.push(&numsub);
        assert_eq!(exchange(&mut rig, &mut asker, &pipeline), "", "engagement: held");
        if total == 2 {
            exchange(&mut rig, leaves, &[&[b"UNSUBSCRIBE", &ch]]);
        }
        let entered = exchange(&mut rig, enters, &[&[b"SUBSCRIBE", &ch]]);
        assert_eq!(entered, enters.confirmed("subscribe", &ch, 1));
        if total == 0 {
            exchange(&mut rig, leaves, &[&[b"UNSUBSCRIBE", &ch]]);
        }
        rig.freeze(HELD, false);
        settle(&mut rig);
        let want = asker.nil().repeat(31) + &counted(&ch, total);
        assert_eq!(asker.taken(&rig), want);
        let after = exchange(&mut rig, &mut asker, &[&[b"PUBSUB", b"NUMSUB", &ch]]);
        assert_eq!(after, counted(&ch, 1), "with nothing held, the one that stands");
    }
}

/// At rest `CHANNELS` and `NUMPAT` list a name exactly when `NUMSUB` counts it: a subscriber that
/// hung up with a reply unread is in none of the three, and a second subscriber confirmed while its
/// cell's delta waits is in each (ADR-0248 D4).
#[test]
fn channels_and_numpat_follow_numsub() {
    const OWNER: usize = 1;
    let mut rig = Rig::new(3);
    let mut a = Client::connect(&mut rig, 0, 100, Protocol::Resp3);
    let mut asker = Client::connect(&mut rig, 0, 101, Protocol::Resp2);
    let ch = rig.key_on(1, "ch");
    exchange(&mut rig, &mut a, &[&[b"SUBSCRIBE", &ch], &[b"PSUBSCRIBE", b"c*"]]);
    rig.hold_sends(0, a.fd, true);
    a.send(&rig, &[&[b"PING"]]);
    rig.rounds(2);
    rig.eof(0, a.fd);
    settle(&mut rig);
    assert_eq!(half_closed(&rig, 0), 1, "engagement");
    let asked: &[&[&[u8]]] =
        &[&[b"PUBSUB", b"CHANNELS"], &[b"PUBSUB", b"NUMPAT"], &[b"PUBSUB", b"NUMSUB", &ch]];
    let read = exchange(&mut rig, &mut asker, asked);
    assert_eq!(read, format!("*0\r\n:0\r\n{}", counted(&ch, 0)), "live-follows-numsub");

    let mut rig = Rig::new(3);
    let mut b = Client::connect(&mut rig, 2, 100, Protocol::Resp3);
    let mut c = Client::connect(&mut rig, 2, 101, Protocol::Resp3);
    let mut lists = Client::connect(&mut rig, 0, 102, Protocol::Resp2);
    let mut counter = Client::connect(&mut rig, 0, 103, Protocol::Resp2);
    rig.freeze(OWNER, true);
    exchange(&mut rig, &mut b, &[&[b"SUBSCRIBE", &ch]]);
    let confirmed = exchange(&mut rig, &mut c, &[&[b"SUBSCRIBE", &ch]]);
    assert_eq!(confirmed, c.confirmed("subscribe", &ch, 1), "engagement: ADR-0185 C4.6");
    exchange(&mut rig, &mut lists, &[&[b"PUBSUB", b"CHANNELS"]]);
    exchange(&mut rig, &mut counter, &[&[b"PUBSUB", b"NUMSUB", &ch]]);
    rig.freeze(OWNER, false);
    settle(&mut rig);
    assert_eq!(lists.taken(&rig), format!("*1\r\n{}", bulk(&ch)), "live-follows-numsub");
    assert_eq!(counter.taken(&rig), counted(&ch, 1));
}

/// Runs `rounds` rounds, and after each one every cell's lists stand as its connections do.
fn rounds_without_drift(rig: &mut Rig, rounds: usize, leg: &str) {
    for round in 0..rounds {
        rig.rounds(1);
        for (cell, node) in rig.cells.iter().enumerate() {
            let drift = node.plane.pubsub_receiver_drift_for_sim();
            assert_eq!(drift, 0, "numsub-drift: {leg}, cell {cell}, round {round}");
        }
    }
}

/// How one of a name's subscribers leaves it.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Leaves {
    /// The peer's end of stream, with a reply unsent, then its last bytes sent.
    HalfCloses,
    /// A receive error, with a reply unsent.
    Resets,
    /// `QUIT` with its `+OK` unsent, then the end of stream, then the flush's end.
    Quits,
    /// A bare `UNSUBSCRIBE` that runs after the end of stream, behind a frozen owner's `GET`.
    UnsubscribesAfterItsEnd,
    /// A `SUBSCRIBE` that runs after the end of stream, behind a frozen owner's `GET`.
    SubscribesAfterItsEnd,
    /// `QUIT`, and no end of stream: its flush's end closes it.
    QuitsAndStays,
    /// Another connection's `CLIENT KILL`, with a reply unsent.
    IsKilled,
    /// The end of stream inside its `SUBSCRIBE`'s window, which the frozen owner of the second
    /// name holds open: the fall takes the channel it confirmed and passes over the two reserved.
    HalfClosesInItsWindow,
}

impl Leaves {
    /// Whether its slot flushes with its stream ended.
    fn half_closes(self) -> bool {
        match self {
            Leaves::HalfCloses
            | Leaves::Quits
            | Leaves::UnsubscribesAfterItsEnd
            | Leaves::SubscribesAfterItsEnd
            | Leaves::HalfClosesInItsWindow => true,
            Leaves::Resets | Leaves::QuitsAndStays | Leaves::IsKilled => false,
        }
    }

    /// What the two connections hold as its close is in flight, the other's two names included.
    fn members(self) -> usize {
        match self {
            // The pattern alone, and the channel alone.
            Leaves::UnsubscribesAfterItsEnd | Leaves::SubscribesAfterItsEnd => 3,
            Leaves::HalfCloses
            | Leaves::Resets
            | Leaves::Quits
            | Leaves::QuitsAndStays
            | Leaves::IsKilled => 4,
            Leaves::HalfClosesInItsWindow => 5,
        }
    }

    /// The names its open window holds reserved as it ends.
    fn reserved(self) -> usize {
        match self {
            Leaves::HalfClosesInItsWindow => 2,
            Leaves::HalfCloses
            | Leaves::Resets
            | Leaves::Quits
            | Leaves::UnsubscribesAfterItsEnd
            | Leaves::SubscribesAfterItsEnd
            | Leaves::QuitsAndStays
            | Leaves::IsKilled => 0,
        }
    }
}

/// Each way a subscription ends moves its list's number in the step that ends its count and in the
/// one that removes it, one other subscriber standing: after every round of each cell the number is
/// its members whose slot no `PUBLISH` counts, its close in flight included, and at the end the
/// other alone is left.
#[test]
fn every_end_of_a_subscription_keeps_its_lists_number() {
    const NEAR: usize = 0;
    const OWNER: usize = 1;
    for leaves in [
        Leaves::HalfCloses,
        Leaves::Resets,
        Leaves::Quits,
        Leaves::UnsubscribesAfterItsEnd,
        Leaves::SubscribesAfterItsEnd,
        Leaves::QuitsAndStays,
        Leaves::IsKilled,
        Leaves::HalfClosesInItsWindow,
    ] {
        let leg = format!("{leaves:?}");
        let mut rig = Rig::new(2);
        let mut a = Client::connect(&mut rig, NEAR, 100, Protocol::Resp3);
        let mut other = Client::connect(&mut rig, NEAR, 101, Protocol::Resp3);
        let mut asker = Client::connect(&mut rig, NEAR, 102, Protocol::Resp2);
        let id = exchange(&mut rig, &mut a, &[&[b"CLIENT", b"ID"]]);
        let id = id.trim_start_matches(':').trim_end();
        let (key, ch) = (rig.key_on(1, "k"), rig.key_on(0, "ch"));
        let (held, far) = (rig.key_on(0, "held"), rig.key_on(1, "far"));
        exchange(&mut rig, &mut other, &[&[b"SUBSCRIBE", &ch], &[b"PSUBSCRIBE", b"c*"]]);
        let before: &[&[&[u8]]] = match leaves {
            Leaves::SubscribesAfterItsEnd => &[],
            Leaves::HalfClosesInItsWindow => &[&[b"SUBSCRIBE", &held]],
            Leaves::HalfCloses
            | Leaves::Resets
            | Leaves::Quits
            | Leaves::UnsubscribesAfterItsEnd
            | Leaves::QuitsAndStays
            | Leaves::IsKilled => &[&[b"SUBSCRIBE", &ch], &[b"PSUBSCRIBE", b"c*"]],
        };
        exchange(&mut rig, &mut a, before);
        let bytes = |rig: &Rig| rig.cells[NEAR].plane.shared.pubsub.borrow().state_bytes();
        let subscribe: [&[u8]; 3] = [b"SUBSCRIBE", &ch, &far];
        let behind: &[&[u8]] = match leaves {
            Leaves::HalfCloses | Leaves::Resets | Leaves::IsKilled => &[b"PING"],
            Leaves::Quits | Leaves::QuitsAndStays => &[b"QUIT"],
            Leaves::UnsubscribesAfterItsEnd => &[b"UNSUBSCRIBE"],
            Leaves::SubscribesAfterItsEnd => &subscribe[..2],
            Leaves::HalfClosesInItsWindow => &subscribe,
        };
        let queued =
            matches!(leaves, Leaves::UnsubscribesAfterItsEnd | Leaves::SubscribesAfterItsEnd);
        rig.freeze(OWNER, queued || leaves == Leaves::HalfClosesInItsWindow);
        rig.hold_sends(NEAR, a.fd, true);
        rig.hold_closes(NEAR, a.fd);
        let get: [&[u8]; 2] = [b"GET", &key];
        let pipeline: &[&[&[u8]]] = if queued { &[&get, behind] } else { &[behind] };
        a.send(&rig, pipeline);
        rounds_without_drift(&mut rig, 4, &leg);
        if leaves.half_closes() {
            rig.eof(NEAR, a.fd);
        } else if leaves == Leaves::Resets {
            rig.reset(NEAR, a.fd);
        } else if leaves == Leaves::IsKilled {
            asker.send(&rig, &[&[b"CLIENT", b"KILL", b"ID", id.as_bytes()]]);
        }
        rounds_without_drift(&mut rig, 4, &leg);
        let ended = half_closed(&rig, NEAR);
        assert_eq!(ended, usize::from(leaves.half_closes()), "engagement: {leg}");
        assert_eq!(reserved_names(&rig, NEAR), leaves.reserved(), "engagement: window: {leg}");
        rig.freeze(OWNER, false);
        rounds_without_drift(&mut rig, SETTLE_ROUNDS, &leg);
        rig.hold_sends(NEAR, a.fd, false);
        rounds_without_drift(&mut rig, SETTLE_ROUNDS, &leg);
        asker.taken(&rig);
        // The other's channel and pattern both take the publish.
        let one = (counted(&ch, 1), ":2\r\n".to_owned());
        assert_eq!(counts(&mut rig, &mut asker, &ch), one, "numsub-closing: {leg}");
        assert_eq!(closing(&rig, NEAR), 1, "engagement: its close is in flight: {leg}");
        let members = rig.cells[NEAR].plane.shared.pubsub.borrow().members(|_| true);
        assert_eq!(members, (leaves.members(), 0), "engagement: what stands: {leg}");
        rig.deliver_closed(NEAR, a.fd);
        rounds_without_drift(&mut rig, SETTLE_ROUNDS, &leg);
        assert!(rig.closed(NEAR).contains(&a.fd), "engagement: {leg} closed");
        let members = rig.cells[NEAR].plane.shared.pubsub.borrow().members(|_| true);
        assert_eq!(members, (2, 0), "the other subscriber alone: {leg}");
        assert!(bytes(&rig) > 0);
        exchange(&mut rig, &mut other, &[&[b"UNSUBSCRIBE"], &[b"PUNSUBSCRIBE"]]);
        assert_eq!(bytes(&rig), 0, "no list, reserved set or count holds a name: {leg}");
    }
}
