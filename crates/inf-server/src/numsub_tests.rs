//! `PUBSUB NUMSUB` (ADR-0218 A2): a name's count is the sum, over every cell, of the connections
//! of its delivery list there that a `PUBLISH` run at that step would count. Each test drives the
//! cells of one node on one thread; a frozen cell runs no iteration, so what its peers sent it
//! stays in flight. The oracle is Redis's reply to the same order of commands, written here.

use super::push_order_tests::{Client, SETTLE_ROUNDS, bulk, exchange, settle};
use super::wire_rig::Rig;
use super::*;

/// A `NUMSUB` of one name, as the asker reads it.
fn counted(name: &[u8], count: i64) -> String {
    format!("*2\r\n{}:{count}\r\n", bulk(name))
}

/// The names `cell` holds reserved.
fn reserved_names(rig: &Rig, cell: usize) -> usize {
    rig.cells[cell].plane.shared.pubsub.borrow().reserved_names()
}

/// The cell's recorded hops: the fabric gate's round-trip samples.
fn hops(rig: &Rig, cell: usize) -> u64 {
    rig.cells[cell].plane.shared.gate.borrow().round_trips().count()
}

/// The connections of `cell` flushing with their end of stream read.
fn half_closed(rig: &Rig, cell: usize) -> usize {
    let mut found = 0;
    rig.cells[cell].plane.shared.conns.borrow_mut().for_each_mut(|conn| {
        let ended =
            matches!(conn.slot(), ConnSlot::Flushing { stream: PeerStream::Ended { .. }, .. });
        found += usize::from(ended);
    });
    found
}

/// A reserves a name and the ack of its delta reaches its cell in one drain with an asker's leg:
/// the reservation is no subscriber, and the confirmed subscription is one. Control: none frozen.
#[test]
#[ignore = "red until ADR-0218 A2 is built: the owner's count reads a reservation"]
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
        assert_eq!(early.clone() + &asker.taken(&rig), counted(&n, count), "frozen: {frozen}");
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
#[ignore = "red until ADR-0218 A2 is built: the owner's count reads an ended subscription"]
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
            assert_eq!(early.clone() + &asker.taken(&rig), counted(&n, 0), "{leg}");
            assert_eq!(early.is_empty(), frozen, "engagement: the owner had not answered: {leg}");
        }
    }
}

/// B's reservation holds the owner's 0→1 unacknowledged, and C, on B's cell, is confirmed with no
/// delta of its own: an asker on a third cell reads C alone, whichever cell's operations the owner
/// drains first. Control: no cell frozen.
#[test]
#[ignore = "red until ADR-0218 A2 is built: the owner's count reads its cells' deltas"]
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
            assert_eq!(early + &asker.taken(&rig), counted(&n, count), "{leg}");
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
/// as its own `PUBLISH` would count it. Control: no cell frozen, so the slot is open.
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
            rig.freeze(OWNER, frozen);
            let pipeline: &[&[&[u8]]] =
                &[&[b"GET", &key], &[b"SUBSCRIBE", &ch], &[b"PUBSUB", b"NUMSUB", &ch]];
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
            let own = a.nil() + &a.confirmed("subscribe", &ch, 1) + &counted(&ch, 1);
            assert_eq!(read, own, "{leg}");
        }
    }
}

/// 31 `GET`s to a frozen owner leave their connection one unit: a `PUBSUB CHANNELS` behind them
/// sends its second peer's leg once its first's answer is taken, and answers every cell's names.
/// Control: the same command with every unit free.
#[test]
fn a_full_window_settles_its_oldest() {
    const ASKER: usize = 0;
    const OWNER: usize = 1;
    for gets in [31, 0] {
        let mut rig = Rig::new(4);
        let mut asker = Client::connect(&mut rig, ASKER, 100, Protocol::Resp2);
        let mut subscriber = Client::connect(&mut rig, 2, 101, Protocol::Resp3);
        let key = rig.key_on(1, "k");
        let names: Vec<Vec<u8>> = (0..4).map(|owner| rig.key_on(owner, "ch")).collect();
        for (n, name) in names.iter().enumerate() {
            let entered = exchange(&mut rig, &mut subscriber, &[&[b"SUBSCRIBE", name]]);
            assert_eq!(entered, subscriber.confirmed("subscribe", name, n + 1));
        }
        rig.freeze(OWNER, true);
        let before = hops(&rig, ASKER);
        let get: &[&[u8]] = &[b"GET", &key];
        let mut pipeline = vec![get; gets];
        pipeline.push(&[b"PUBSUB", b"CHANNELS"]);
        assert_eq!(exchange(&mut rig, &mut asker, &pipeline), "", "the owner is frozen");
        // With a unit for every leg the two running peers have answered; with one unit the first
        // peer's leg holds it, and the owner is that peer.
        let answered = hops(&rig, ASKER) - before;
        assert_eq!(answered, if gets == 0 { 2 } else { 0 }, "engagement: {gets} GETs");
        rig.freeze(OWNER, false);
        settle(&mut rig);
        let mut want = asker.nil().repeat(gets) + "*4\r\n";
        names.iter().for_each(|name| want.push_str(&bulk(name)));
        assert_eq!(asker.taken(&rig), want, "{gets} GETs");
    }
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
}

/// Each way a subscription ends moves its list's number in the step that ends its count and in the
/// one that removes it, one other subscriber standing: after every round of each cell the number is
/// its members whose slot no `PUBLISH` counts, and at the end the other alone is left.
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
    ] {
        let leg = format!("{leaves:?}");
        let mut rig = Rig::new(2);
        let mut a = Client::connect(&mut rig, NEAR, 100, Protocol::Resp3);
        let mut other = Client::connect(&mut rig, NEAR, 101, Protocol::Resp3);
        let (key, ch) = (rig.key_on(1, "k"), rig.key_on(0, "ch"));
        exchange(&mut rig, &mut other, &[&[b"SUBSCRIBE", &ch], &[b"PSUBSCRIBE", b"c*"]]);
        if leaves != Leaves::SubscribesAfterItsEnd {
            exchange(&mut rig, &mut a, &[&[b"SUBSCRIBE", &ch], &[b"PSUBSCRIBE", b"c*"]]);
        }
        let bytes = |rig: &Rig| rig.cells[NEAR].plane.shared.pubsub.borrow().state_bytes();
        let subscribe: [&[u8]; 2] = [b"SUBSCRIBE", &ch];
        let behind: &[&[u8]] = match leaves {
            Leaves::HalfCloses | Leaves::Resets => &[b"PING"],
            Leaves::Quits => &[b"QUIT"],
            Leaves::UnsubscribesAfterItsEnd => &[b"UNSUBSCRIBE"],
            Leaves::SubscribesAfterItsEnd => &subscribe,
        };
        let frozen =
            matches!(leaves, Leaves::UnsubscribesAfterItsEnd | Leaves::SubscribesAfterItsEnd);
        rig.freeze(OWNER, frozen);
        rig.hold_sends(NEAR, a.fd, true);
        let get: [&[u8]; 2] = [b"GET", &key];
        let pipeline: &[&[&[u8]]] = if frozen { &[&get, behind] } else { &[behind] };
        a.send(&rig, pipeline);
        rounds_without_drift(&mut rig, 4, &leg);
        if leaves == Leaves::Resets {
            rig.reset(NEAR, a.fd);
        } else {
            rig.eof(NEAR, a.fd);
        }
        rounds_without_drift(&mut rig, 4, &leg);
        let ended = half_closed(&rig, NEAR);
        assert_eq!(ended, usize::from(leaves != Leaves::Resets), "engagement: {leg}");
        rig.freeze(OWNER, false);
        rounds_without_drift(&mut rig, SETTLE_ROUNDS, &leg);
        rig.hold_sends(NEAR, a.fd, false);
        rounds_without_drift(&mut rig, SETTLE_ROUNDS, &leg);
        assert!(rig.closed(NEAR).contains(&a.fd), "engagement: {leg} closed");
        let members = rig.cells[NEAR].plane.shared.pubsub.borrow().members();
        assert_eq!(members, (2, 0), "the other subscriber alone: {leg}");
        assert!(bytes(&rig) > 0);
        exchange(&mut rig, &mut other, &[&[b"UNSUBSCRIBE"], &[b"PUNSUBSCRIBE"]]);
        assert_eq!(bytes(&rig), 0, "no list, reserved set or count holds a name: {leg}");
    }
}
