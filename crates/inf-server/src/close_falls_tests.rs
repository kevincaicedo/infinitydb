//! The names that stop counting in one turn are bounded (ADR-0196 A2): a closing connection past
//! `CLOSE_NAMES_TURN` counts on until a later turn's lap. Each test hangs whole crowds of
//! subscribers up between two rounds of a node on one thread, and reads after each round which of
//! them a `PUBLISH` still counts, by their slots and by the wire's own `NUMSUB`. The budget's level
//! is never read. Work is counted in names and rounds, never timed (ADR-0240).

use std::collections::BTreeSet;

use inf_foundation::fault::{self, FaultSpec};

use super::push_order_tests::{Client, SETTLE_ROUNDS, bulk, exchange, settle};
use super::wire_rig::{Rig, frame};
use super::*;
use crate::limits::{CLOSE_NAMES_TURN, CONN_QUEUE_ENTRIES_HIGH_WATER};

const NEAR: usize = 0;

/// The first of a crowd's descriptors.
const CROWD: RawFd = 1_000;

/// Names a `SUBSCRIBE` of a crowd carries.
const COMMAND_NAMES: usize = 1_000;

/// The channel each member of a crowd holds beside its own names.
const SHARED: &[u8] = b"shared";

/// A crowd whose hang-up in one turn is five budgets of names, and its falls, round by round.
const SIXTEEN: [usize; 16] = [5_000; 16];
const SIXTEEN_FALLS: [usize; 5] = [30_000, 15_000, 15_000, 15_000, 5_000];

/// Rounds after which a fall that is still owed is one never made.
const ROUNDS_MAX: usize = 128;

/// A member of a crowd: its descriptor, its slot's key, its client id and the names it holds.
#[derive(Clone, Copy)]
struct Member {
    fd: RawFd,
    key: ConnKey,
    id: u64,
    names: usize,
}

/// Subscribers of one cell, and which of them a `PUBLISH` counts.
struct Crowd {
    cell: usize,
    members: Vec<Member>,
    counted: BTreeSet<RawFd>,
}

impl Crowd {
    /// `each[n]` names held by the `n`th member, on descriptors from `first` on: [`SHARED`] and its
    /// own, confirmed, and every confirmation sent.
    fn subscribe(rig: &mut Rig, cell: usize, first: RawFd, each: &[usize]) -> Crowd {
        for (fd, &names) in (first..).zip(each) {
            rig.accept(cell, fd);
            rig.send(cell, fd, &frame(&[b"HELLO", b"3"]));
            let own = (1..names).map(|n| format!("{fd}:{n:05}").into_bytes());
            let shared = (names > 0).then(|| SHARED.to_vec());
            let held: Vec<Vec<u8>> = shared.into_iter().chain(own).collect();
            for command in held.chunks(COMMAND_NAMES) {
                let mut argv: Vec<&[u8]> = vec![b"SUBSCRIBE"];
                argv.extend(command.iter().map(Vec::as_slice));
                rig.send(cell, fd, &frame(&argv));
                rig.rounds(1);
            }
        }
        let mut members = Vec::new();
        for _ in 0..4_096 {
            rig.rounds(1);
            members = Crowd::settled(rig, cell, first, each);
            if members.len() == each.len() {
                break;
            }
        }
        assert_eq!(members.len(), each.len(), "engagement: every subscription stands and is told");
        members.sort_by_key(|member| member.fd);
        Crowd { cell, counted: members.iter().map(|member| member.fd).collect(), members }
    }

    /// The members whose names are all confirmed and told.
    fn settled(rig: &Rig, cell: usize, first: RawFd, each: &[usize]) -> Vec<Member> {
        let mut members = Vec::new();
        rig.cells[cell].plane.shared.conns.borrow_mut().for_each_keyed_mut(|key, conn| {
            let ConnSlot::Active { link, .. } = conn.slot() else { return };
            let names = conn.cx.subscriptions.len();
            let of = usize::try_from(link.fd - first).ok().and_then(|n| each.get(n));
            if of == Some(&names) && link.out_is_empty() && !link.send_inflight() {
                members.push(Member { fd: link.fd, key, id: conn.cx.id, names });
            }
        });
        members
    }

    /// One round of the node, and the members whose fall it made: after it, every cell's lists
    /// stand as their connections do.
    fn round(&mut self, rig: &mut Rig, leg: &str) -> Vec<RawFd> {
        rig.rounds(1);
        for (cell, node) in rig.cells.iter().enumerate() {
            let drift = node.plane.pubsub_receiver_drift_for_sim();
            assert_eq!(drift, 0, "close-fall-drift: {leg}, cell {cell}");
        }
        let mut conns = rig.cells[self.cell].plane.shared.conns.borrow_mut();
        let mut fell = Vec::new();
        for &Member { fd, key, .. } in &self.members {
            let counts = conns.get_mut(key).is_some_and(|conn| conn.side() == Side::Counted);
            if !counts && self.counted.remove(&fd) {
                fell.push(fd);
            }
        }
        fell
    }

    /// The names of `fds`, all together.
    fn names(&self, fds: &[RawFd]) -> usize {
        let of = self.members.iter().filter(|member| fds.contains(&member.fd));
        of.map(|member| member.names).sum()
    }

    /// The names that stopped counting, round by round, from the next one until every member's did.
    fn falls(&mut self, rig: &mut Rig, leg: &str) -> Vec<usize> {
        let mut falls = Vec::new();
        while !self.counted.is_empty() {
            assert!(falls.len() < ROUNDS_MAX, "close-fall-owed: {leg}: {falls:?}");
            let fell = self.round(rig, leg);
            falls.push(self.names(&fell));
        }
        falls
    }
}

/// The slots of `cell` that owe their fall, the falls that ever waited there, and the gauge and the
/// counter `INFO` reads of them.
fn owed(rig: &Rig, cell: usize) -> (usize, u64) {
    let shared = &rig.cells[cell].plane.shared;
    let mut owing = 0;
    shared.conns.borrow_mut().for_each_mut(|conn| owing += usize::from(conn.owes_fall()));
    assert_eq!(shared.falls.owed(), owing, "close-falls-owed: the count is not the slots'");
    (owing, shared.falls.deferred())
}

/// The crowd is gone, its falls all made and some of them late: the engagement of every test here.
fn all_fell(rig: &mut Rig, cell: usize, leg: &str) {
    let (owing, deferred) = owed(rig, cell);
    assert_eq!(owing, 0, "{leg}");
    assert!(deferred > 0, "VACUOUS: {leg}: no fall was owed");
    settle(rig);
    let node = &rig.cells[cell].plane.shared.node;
    let told = (node.close_falls_owed.get(), node.close_falls_deferred.get());
    assert_eq!(told, (0, deferred), "close-falls-gauges: {leg}");
}

/// What `PUBSUB NUMSUB` of `name` and a `PUBLISH` to it answered, in turn, from one client's wire.
fn counts_read(name: &[u8], read: &str) -> Vec<(i64, i64)> {
    let numsub = format!("*2\r\n{}:", bulk(name));
    let pairs = read.split(&numsub).skip(1).map(|pair| {
        let (listed, told) = pair.trim_end().split_once("\r\n:").expect("a count and a reply");
        (listed.parse().expect("a count"), told.parse().expect("a count"))
    });
    pairs.collect()
}

/// Sixteen clients of 5,000 names hang up between two rounds: three fall as their ends are read,
/// three in that turn's lap, and three in each later one. In every turn `NUMSUB` and `PUBLISH`
/// count the same clients: those whose slot has not fallen.
#[test]
fn hang_ups_in_one_turn_fall_a_budget_a_turn() {
    let mut rig = Rig::new(1);
    let mut asker = Client::connect(&mut rig, NEAR, 100, Protocol::Resp2);
    let mut crowd = Crowd::subscribe(&mut rig, NEAR, CROWD, &SIXTEEN);
    crowd.members.iter().for_each(|member| rig.eof(NEAR, member.fd));
    let (mut falls, mut standing) = (Vec::new(), Vec::new());
    while !crowd.counted.is_empty() {
        assert!(falls.len() < ROUNDS_MAX, "close-fall-owed: {falls:?}");
        asker.send(&rig, &[&[b"PUBSUB", b"NUMSUB", SHARED], &[b"PUBLISH", SHARED, b"m"]]);
        let fell = crowd.round(&mut rig, "16 of 5,000");
        falls.push(crowd.names(&fell));
        standing.push(crowd.counted.len() as i64);
    }
    assert_eq!(falls, SIXTEEN_FALLS, "close-names-turn");
    // A turn's commands run after its reap and before its lap.
    let turns = [13].into_iter().chain(standing);
    let want: Vec<(i64, i64)> = turns.take(falls.len()).map(|n| (n, n)).collect();
    settle(&mut rig);
    assert_eq!(counts_read(SHARED, &asker.taken(&rig)), want, "close-fall-counts");
    all_fell(&mut rig, NEAR, "16 of 5,000");
}

/// Three clients of 20,000 names, each past the budget alone: the first falls whole, and the turns
/// after pay for it before the next one does.
#[test]
fn a_fall_past_the_budget_is_paid_for() {
    let mut rig = Rig::new(1);
    let mut crowd = Crowd::subscribe(&mut rig, NEAR, CROWD, &[20_000; 3]);
    crowd.members.iter().for_each(|member| rig.eof(NEAR, member.fd));
    let falls = crowd.falls(&mut rig, "3 of 20,000");
    assert_eq!(falls, [20_000, 20_000, 0, 20_000], "close-names-debt");
    all_fell(&mut rig, NEAR, "3 of 20,000");
}

/// The descriptors `rig` closed on the near cell in the round after which each was, from the hang-up
/// on: of 100 clients that hold no name, a third each hanging up, quitting and killed.
fn nameless_ends(beside: &[usize]) -> Vec<(RawFd, usize)> {
    const NAMELESS: RawFd = 5_000;
    let mut rig = Rig::new(1);
    let asker = Client::connect(&mut rig, NEAR, 100, Protocol::Resp2);
    let crowd = Crowd::subscribe(&mut rig, NEAR, CROWD, beside);
    let nameless = Crowd::subscribe(&mut rig, NEAR, NAMELESS, &[0; 100]);
    crowd.members.iter().for_each(|member| rig.eof(NEAR, member.fd));
    for (nth, member) in nameless.members.iter().enumerate() {
        match nth % 3 {
            0 => rig.eof(NEAR, member.fd),
            1 => rig.send(NEAR, member.fd, &frame(&[b"QUIT"])),
            _ => {
                let id = member.id.to_string();
                asker.send(&rig, &[&[b"CLIENT", b"KILL", b"ID", id.as_bytes()]]);
            }
        }
    }
    let mut ends: Vec<(RawFd, usize)> = Vec::new();
    for round in 1..=SETTLE_ROUNDS {
        rig.rounds(1);
        let closed = rig.closed(NEAR).into_iter().filter(|&fd| fd >= NAMELESS);
        let new: Vec<RawFd> = closed.skip(ends.len()).collect();
        ends.extend(new.into_iter().map(|fd| (fd, round)));
        let (owing, _) = owed(&rig, NEAR);
        assert!(owing <= beside.len(), "close-nameless: {owing} slots owe a fall");
    }
    assert_eq!(ends.len(), nameless.members.len(), "every one of the hundred closed");
    if !beside.is_empty() {
        all_fell(&mut rig, NEAR, "a hundred of no name");
    }
    ends
}

/// A slot of no name never waits: a hundred that end beside three of 20,000 names are closed in the
/// rounds they are closed in alone.
#[test]
fn a_slot_of_no_name_never_waits() {
    assert_eq!(nameless_ends(&[20_000; 3]), nameless_ends(&[]), "close-nameless");
}

/// A slot that loses its last name to an `UNSUBSCRIBE` it had sent, while its fall is owed: the
/// next lap makes that fall, whatever the debt, and the slot goes.
#[test]
fn a_waiting_slot_that_loses_its_last_name_falls_in_the_next_lap() {
    const OWNER: usize = 1;
    let mut rig = Rig::new(2);
    let mut a = Client::connect(&mut rig, NEAR, 100, Protocol::Resp3);
    let key = rig.key_on(1, "k");
    exchange(&mut rig, &mut a, &[&[b"SUBSCRIBE", SHARED]]);
    rig.freeze(OWNER, true);
    a.send(&rig, &[&[b"GET", &key], &[b"UNSUBSCRIBE"]]);
    rig.rounds(2);
    rig.cells[NEAR].plane.shared.falls.charge_for_test(100 * CLOSE_NAMES_TURN);
    rig.eof(NEAR, a.fd);
    rig.rounds(4);
    assert_eq!(owed(&rig, NEAR), (1, 1), "engagement: its fall waits behind the debt");
    rig.freeze(OWNER, false);
    for _ in 0..SETTLE_ROUNDS {
        rig.rounds(1);
        let drift = rig.cells[NEAR].plane.pubsub_receiver_drift_for_sim();
        assert_eq!(drift, 0, "close-fall-drift: its last name gone");
    }
    assert_eq!(owed(&rig, NEAR).0, 0, "close-last-name: a fall of no name waited");
    assert_eq!(rig.cells[NEAR].plane.connections(), 0, "close-last-name: the slot is held");
}

/// A client of 20,000 names is killed and one `QUIT`s while a subscriber of one name hangs up in
/// every round: arrivals that fit keep neither from its fall past the fourth.
#[test]
fn a_fall_that_waits_is_made_whatever_arrives() {
    const CHURN: usize = 64;
    let mut rig = Rig::new(1);
    let asker = Client::connect(&mut rig, NEAR, 100, Protocol::Resp2);
    let each: Vec<usize> = [20_000; 2].into_iter().chain([1; CHURN]).collect();
    let mut crowd = Crowd::subscribe(&mut rig, NEAR, CROWD, &each);
    let (killed, quits) = (crowd.members[0], crowd.members[1]);
    let id = killed.id.to_string();
    asker.send(&rig, &[&[b"CLIENT", b"KILL", b"ID", id.as_bytes()]]);
    rig.send(NEAR, quits.fd, &frame(&[b"QUIT"]));
    let mut made = Vec::new();
    for round in 1..=CHURN {
        rig.eof(NEAR, crowd.members[1 + round].fd);
        let fell = crowd.round(&mut rig, "a churn of one name");
        let waits = fell.iter().filter(|&&fd| fd == killed.fd || fd == quits.fd);
        made.extend(waits.map(|&fd| (fd, round)));
    }
    assert_eq!(made.len(), 2, "close-lap: neither starves: {made:?}");
    assert!(made.iter().all(|&(_, round)| round <= 4), "close-lap: within four rounds: {made:?}");
    all_fell(&mut rig, NEAR, "a churn of one name");
}

/// The falls that wait go round the cell's slots. Of nine clients of 20,000 names the lowest slot
/// and the highest hang up in one round, and one more in each of the next: the highest falls
/// second, not behind the lower ones that came after it.
#[test]
fn the_falls_that_wait_go_round_the_slots() {
    const NINE: usize = 9;
    let mut rig = Rig::new(1);
    let mut crowd = Crowd::subscribe(&mut rig, NEAR, CROWD, &[20_000; NINE]);
    let fds: Vec<RawFd> = crowd.members.iter().map(|member| member.fd).collect();
    assert!(
        crowd.members.is_sorted_by_key(|member| member.key.slot),
        "engagement: the first is the lowest slot"
    );
    let (lowest, highest) = (fds[0], fds[NINE - 1]);
    let mut order = Vec::new();
    for round in 1..=ROUNDS_MAX {
        match round {
            1 => [lowest, highest].iter().for_each(|&fd| rig.eof(NEAR, fd)),
            2..NINE => rig.eof(NEAR, fds[round - 1]),
            _ => {}
        }
        order.extend(crowd.round(&mut rig, "nine of 20,000").into_iter().map(|fd| (fd, round)));
        if crowd.counted.is_empty() {
            break;
        }
    }
    assert_eq!(order.len(), NINE, "close-lap: every one of the nine fell: {order:?}");
    assert_eq!(order[..2], [(lowest, 1), (highest, 2)], "close-lap: {order:?}");
    all_fell(&mut rig, NEAR, "nine of 20,000");
}

/// What can move a connection's slot.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Mover {
    HangsUp,
    IsReset,
    SendFails,
    IsKilled,
    /// Its output, unread, is past a limit set now.
    PassesItsLimit,
    /// Bytes past its stopped reader, whose stash is refused.
    StashIsRefused,
    /// `QUIT`, and its replies read.
    Quits,
    /// A protocol error, and its replies read.
    BreaksProtocol,
    /// The node's stop, and its replies read.
    Stops,
}

impl Mover {
    const ALL: [Mover; 9] = [
        Mover::HangsUp,
        Mover::IsReset,
        Mover::SendFails,
        Mover::IsKilled,
        Mover::PassesItsLimit,
        Mover::StashIsRefused,
        Mover::Quits,
        Mover::BreaksProtocol,
        Mover::Stops,
    ];

    fn moves(self, rig: &mut Rig, asker: &Client, member: Member) {
        let Member { fd, id, .. } = member;
        match self {
            Mover::HangsUp => rig.eof(NEAR, fd),
            Mover::IsReset => rig.reset(NEAR, fd),
            Mover::SendFails => {
                rig.fail_sends(NEAR, fd);
                rig.hold_sends(NEAR, fd, false);
            }
            Mover::IsKilled => {
                asker.send(rig, &[&[b"CLIENT", b"KILL", b"ID", id.to_string().as_bytes()]]);
            }
            Mover::PassesItsLimit => {
                let limit: [&[u8]; 4] =
                    [b"CONFIG", b"SET", b"client-output-buffer-limit", b"pubsub 1 0 0"];
                asker.send(rig, &[&limit]);
            }
            Mover::StashIsRefused => {
                fault::arm(crate::fault::CONN_STASH_RESERVE_FAIL, FaultSpec::Always);
                rig.send(NEAR, fd, &[b'x'; 2 * 4096]);
            }
            Mover::Quits => {
                rig.send(NEAR, fd, &frame(&[b"QUIT"]));
                rig.hold_sends(NEAR, fd, false);
            }
            Mover::BreaksProtocol => {
                rig.send(NEAR, fd, b"*1\r\n$x\r\n");
                rig.hold_sends(NEAR, fd, false);
            }
            Mover::Stops => {
                rig.cells.iter_mut().for_each(|cell| cell.plane.request_stop());
                rig.hold_sends(NEAR, fd, false);
            }
        }
    }
}

/// What the slot of `key` shows after a round, but for whether it counts: its state, its output,
/// its queue and what it holds of its streams and names.
fn shown(rig: &Rig, key: ConnKey) -> String {
    let mut conns = rig.cells[NEAR].plane.shared.conns.borrow_mut();
    let Some(conn) = conns.get_mut(key) else { return "vacant".into() };
    let held = |by: &ClosedBy| match by {
        ClosedBy::Peer { reader, .. } => format!("a reader of {} bytes", reader.buffered()),
        ClosedBy::Plane => "no reader".into(),
    };
    let state = match conn.slot() {
        ConnSlot::Active { reader, .. } => format!("active, {} bytes", reader.buffered()),
        ConnSlot::Flushing { stream: PeerStream::Open, .. } => "flushing, open".into(),
        ConnSlot::Flushing { stream: PeerStream::Ended { by }, .. } => {
            format!("flushing, ended, {}", held(by))
        }
        ConnSlot::Closing { by } => format!("closing, {}", held(by)),
        ConnSlot::Draining { by } => format!("draining, {}", held(by)),
    };
    let (queued, names) = (conn.queue.len(), conn.cx.subscriptions.len());
    let out = conn.link_mut().map(|link| {
        (link.out_len(), link.send_inflight(), link.replies().charged(), link.cob_kill_sent)
    });
    format!("{state}; out {out:?}; {queued} queued; {names} names")
}

/// Every way a slot ends met by every other, `gap` rounds between the two, its fall owed behind
/// `debt` turns: what it shows after each round, the bytes its client read, the `Close` ops pushed
/// for it once its fall is made, and how many rounds it counted for after its first end.
fn two_ends(
    (first, then): (Mover, Mover),
    gap: usize,
    debt: usize,
) -> (Vec<String>, Vec<u8>, usize) {
    /// Rounds in which either mover's own steps are all taken.
    const STEPS: usize = 8;
    let leg = format!("{first:?} then {then:?}, {gap} rounds apart, a debt of {debt} turns");
    let mut rig = Rig::new(2);
    let asker = Client::connect(&mut rig, NEAR, 100, Protocol::Resp2);
    let crowd = Crowd::subscribe(&mut rig, NEAR, CROWD, &[3]);
    let member = crowd.members[0];
    let Member { fd, key, .. } = member;
    let head = rig.key_on(1, "head");
    rig.freeze(1, true);
    rig.hold_sends(NEAR, fd, true);
    rig.hold_closes(NEAR, fd);
    // One message in flight, unread, and one behind it.
    for _ in 0..2 {
        asker.send(&rig, &[&[b"PUBLISH", SHARED, b"m"]]);
        rig.rounds(2);
    }
    if [first, then].contains(&Mover::StashIsRefused) {
        // Its reader stops at the queue's mark, behind a head its frozen owner holds.
        let mut pipeline = frame(&[b"GET", &head]);
        let pings = frame(&[b"PING"]).repeat(CONN_QUEUE_ENTRIES_HIGH_WATER + 200);
        pipeline.extend_from_slice(&pings);
        rig.send(NEAR, fd, &pipeline);
        rig.rounds(2);
        let mut conns = rig.cells[NEAR].plane.shared.conns.borrow_mut();
        let reader = conns.get_mut(key).and_then(|conn| conn.slot_parts().reader());
        assert!(reader.is_some_and(|reader| !reader.is_open()), "engagement: its reader stopped");
    }
    let falls = |rig: &Rig| rig.cells[NEAR].plane.shared.falls.deferred();
    rig.cells[NEAR].plane.shared.falls.charge_for_test(debt * CLOSE_NAMES_TURN);
    let mut seen = Vec::new();
    first.moves(&mut rig, &asker, member);
    let (mut waited, mut fell) = (0, false);
    for round in 0..gap + STEPS + debt {
        if round == gap {
            then.moves(&mut rig, &asker, member);
        }
        rig.rounds(1);
        seen.push(shown(&rig, key));
        let drift = rig.cells[NEAR].plane.pubsub_receiver_drift_for_sim();
        assert_eq!(drift, 0, "close-fall-drift: {leg}, round {round}");
        let (owing, _) = owed(&rig, NEAR);
        waited += owing;
        fell |= owing == 0 && falls(&rig) > 0;
        let closes = rig.close_ops(NEAR, fd);
        assert!(owing == 0 || closes == 0, "close-before-fall: {leg}, round {round}");
        assert!(closes <= 1, "close-twice: {leg}, round {round}");
    }
    fault::disarm(crate::fault::CONN_STASH_RESERVE_FAIL);
    assert_eq!(fell, debt > 0, "engagement: {leg}: its fall was owed and made: {seen:#?}");
    // A client that reads its last bytes lets its flush end.
    rig.hold_sends(NEAR, fd, false);
    rig.rounds(4);
    assert_eq!(rig.close_ops(NEAR, fd), 1, "close-kept: {leg}: its one `Close`: {seen:#?}");
    let read = rig.written(NEAR, fd);
    rig.freeze(1, false);
    rig.deliver_closed(NEAR, fd);
    rig.rounds(4 * SETTLE_ROUNDS);
    assert_eq!(shown(&rig, key), "vacant", "close-kept: {leg}: its slot is vacated");
    let stands = rig.cells[NEAR].plane.shared.pubsub.borrow().members(|_| true);
    assert_eq!(stands, (0, 0), "{leg}: a list holds its name");
    (seen, read, waited)
}

/// Each way a slot ends, then each other one at the slot that owes its fall, in the same turn or
/// four later: the slot shows, round by round, what the same events leave of one that fell at once,
/// its client reads the same bytes, and its one `Close` goes out in no turn before the fall.
#[test]
fn a_slot_that_owes_moves_as_any_other() {
    const DEBT: usize = 16;
    for gap in [0, 4] {
        for first in Mover::ALL {
            for then in Mover::ALL {
                // The stop's mark ended the reader, so no stash is there to refuse, and the queue
                // waits for its frozen owner: nothing ends the count.
                if (first, then, gap) == (Mover::Stops, Mover::StashIsRefused, 4) {
                    continue;
                }
                let (late, late_read, waited) = two_ends((first, then), gap, DEBT);
                let (at_once, read, _) = two_ends((first, then), gap, 0);
                let leg = format!("close-state: {first:?} then {then:?}, {gap} rounds apart");
                assert!(waited > 0, "engagement: {leg}: no round saw the fall owed");
                assert_eq!(late[..at_once.len()], at_once, "{leg}");
                assert_eq!(late_read, read, "{leg}: what the client read");
            }
        }
    }
}
