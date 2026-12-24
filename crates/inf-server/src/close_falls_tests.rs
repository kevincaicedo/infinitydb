//! The names that stop counting in one turn are bounded (ADR-0196 A2): a closing connection past
//! `CLOSE_NAMES_TURN` counts on until a later turn's lap. Each test hangs whole crowds of
//! subscribers up between two rounds of a node on one thread, and reads after each round which of
//! them a `PUBLISH` still counts, by their slots and by the wire's own `NUMSUB`. The budget's level
//! is never read. Work is counted in names and rounds, never timed (ADR-0240).

use std::collections::{BTreeMap, BTreeSet};

use inf_foundation::fault::{self, FaultSpec};
use inf_foundation::rng::{Entropy, SplitMix64};
use inf_foundation::time::Clock;
use inf_runtime::LoopConfig;

use super::push_order_tests::{Client, SETTLE_ROUNDS, bulk, exchange, settle};
use super::wire_rig::{Rig, Route, frame};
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
        Crowd::subscribe_with(rig, cell, first, each, SHARED)
    }

    /// The same, `name` in place of [`SHARED`].
    fn subscribe_with(
        rig: &mut Rig,
        cell: usize,
        first: RawFd,
        each: &[usize],
        name: &[u8],
    ) -> Crowd {
        for (fd, &names) in (first..).zip(each) {
            rig.accept(cell, fd);
            rig.send(cell, fd, &frame(&[b"HELLO", b"3"]));
            let own = (1..names).map(|n| format!("{fd}:{n:05}").into_bytes());
            let shared = (names > 0).then(|| name.to_vec());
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
        self.fallen(rig, leg)
    }

    /// The members whose fall the last round made.
    fn fallen(&mut self, rig: &Rig, leg: &str) -> Vec<RawFd> {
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

    /// Each member's own descriptor closed, once, and no other's.
    fn each_closed_once(&self, rig: &Rig, leg: &str) {
        let mut closed = rig.closed(self.cell);
        closed.sort_unstable();
        let own: Vec<RawFd> = self.members.iter().map(|member| member.fd).collect();
        assert_eq!(closed, own, "close-kept: {leg}: each descriptor closed once");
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
        let (owing, deferred) = owed(&rig, NEAR);
        let node = &rig.cells[NEAR].plane.shared.node;
        let told = (node.close_falls_owed.get(), node.close_falls_deferred.get());
        assert_eq!(told, (owing as u64, deferred), "close-falls-gauges: after a turn");
        standing.push(crowd.counted.len() as i64);
    }
    assert_eq!(falls, SIXTEEN_FALLS, "close-names-turn");
    // A turn's commands run after its reap and before its lap.
    let turns = [13].into_iter().chain(standing);
    let want: Vec<(i64, i64)> = turns.take(falls.len()).map(|n| (n, n)).collect();
    settle(&mut rig);
    assert_eq!(counts_read(SHARED, &asker.taken(&rig)), want, "close-fall-counts");
    all_fell(&mut rig, NEAR, "16 of 5,000");
    let info = exchange(&mut rig, &mut asker, &[&[b"INFO", b"all"]]);
    let (_, deferred) = owed(&rig, NEAR);
    for line in ["close_falls_owed:0".into(), format!("close_falls_deferred:{deferred}")] {
        assert!(info.lines().any(|told| told == line), "close-falls-gauges: `INFO` has no {line}");
    }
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

/// A hundred clients that hold no name end in one turn beside `beside`, each third hanging up,
/// quitting or killed: their descriptors as each closed, with the round it did in.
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

/// A subscriber of [`SHARED`] ends with `queued` behind a `GET` its frozen owner holds, its fall
/// owed behind a debt no test here outlives; then the owner answers, and `queued` runs. The node
/// with the slot as it stands `rounds` later, its lists judged after each.
fn ended_with_queued(queued: &[&[u8]], rounds: usize) -> Rig {
    const OWNER: usize = 1;
    let mut rig = Rig::new(2);
    let mut a = Client::connect(&mut rig, NEAR, 100, Protocol::Resp3);
    let key = rig.key_on(1, "k");
    exchange(&mut rig, &mut a, &[&[b"SUBSCRIBE", SHARED]]);
    rig.freeze(OWNER, true);
    a.send(&rig, &[&[b"GET", &key], queued]);
    rig.rounds(2);
    rig.cells[NEAR].plane.shared.falls.charge_for_test(100 * CLOSE_NAMES_TURN);
    rig.eof(NEAR, a.fd);
    rig.rounds(4);
    assert_eq!(owed(&rig, NEAR), (1, 1), "engagement: its fall waits behind the debt");
    rig.freeze(OWNER, false);
    for round in 0..rounds {
        rig.rounds(1);
        for node in &rig.cells {
            let drift = node.plane.pubsub_receiver_drift_for_sim();
            assert_eq!(drift, 0, "close-fall-drift: a command run in the slot, round {round}");
        }
    }
    rig
}

/// A slot that loses its last name to an `UNSUBSCRIBE` it had sent, while its fall is owed: the
/// next lap makes that fall, whatever the debt, and the slot goes.
#[test]
fn a_waiting_slot_that_loses_its_last_name_falls_in_the_next_lap() {
    let rig = ended_with_queued(&[b"UNSUBSCRIBE"], SETTLE_ROUNDS);
    assert_eq!(owed(&rig, NEAR).0, 0, "close-last-name: a fall of no name waited");
    assert_eq!(rig.cells[NEAR].plane.connections(), 0, "close-last-name: the slot is held");
}

/// A name gained by a `SUBSCRIBE` it had sent, while its fall is owed, counts with the others and
/// falls with them.
#[test]
fn a_waiting_slot_that_gains_a_name_counts_it_until_its_fall() {
    let gained: &[&[u8]] = &[b"SUBSCRIBE", b"late"];
    let list = |rig: &Rig| rig.cells[NEAR].plane.pubsub_list_for_sim(b"late");
    let mut rig = ended_with_queued(gained, 16);
    assert_eq!(owed(&rig, NEAR).0, 1, "engagement: the fall is owed still");
    assert_eq!(list(&rig), (1, 0), "close-late-name: one member, counted");
    // The debt is paid in turns with nothing else to do.
    for _ in 0..100 + SETTLE_ROUNDS {
        rig.rounds(1);
        let drift = rig.cells[NEAR].plane.pubsub_receiver_drift_for_sim();
        assert_eq!(drift, 0, "close-fall-drift: a name gained late");
    }
    assert_eq!(list(&rig), (0, 0), "close-late-name: held past the fall");
    assert_eq!(rig.cells[NEAR].plane.connections(), 0, "close-late-name: the slot is held");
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

/// A lap begins with the fall the last one refused, not with one refused before it: of five
/// clients, each a turn's budget, the fourth hangs up in the turn that will make the fifth's fall,
/// and waits behind it though its slot is the lower.
#[test]
fn a_lap_begins_with_the_fall_refused_last() {
    let mut rig = Rig::new(1);
    let mut crowd = Crowd::subscribe(&mut rig, NEAR, CROWD, &[CLOSE_NAMES_TURN; 5]);
    let fds: Vec<RawFd> = crowd.members.iter().map(|member| member.fd).collect();
    assert!(
        crowd.members.is_sorted_by_key(|member| member.key.slot),
        "engagement: the first is the lowest slot"
    );
    let mut order = Vec::new();
    for round in 1..=4 {
        match round {
            1 => [0, 1, 2, 4].iter().for_each(|&nth: &usize| rig.eof(NEAR, fds[nth])),
            3 => rig.eof(NEAR, fds[3]),
            _ => {}
        }
        order.push(crowd.round(&mut rig, "five budgets"));
    }
    let want = [vec![fds[0], fds[1]], vec![fds[2]], vec![fds[4]], vec![fds[3]]];
    assert_eq!(order, want, "close-lap: by round");
    all_fell(&mut rig, NEAR, "five budgets");
}

/// A subscriber's own `PUBLISH`, sent before its end of stream and run in the slot that owes its
/// fall: it is counted once and reads its own message, as in a slot whose count has ended,
/// whichever cell owns the name.
#[test]
fn a_waiting_slots_own_publish_is_answered_as_any_ended_ones() {
    const PEER: usize = 1;
    for owner in [0, 1] {
        let read = |debt: usize| {
            let mut rig = Rig::new(2);
            let mut a = Client::connect(&mut rig, NEAR, 100, Protocol::Resp3);
            let (key, name) = (rig.key_on(1, "k"), rig.key_on(owner, "own"));
            exchange(&mut rig, &mut a, &[&[b"SUBSCRIBE", &name]]);
            rig.freeze(PEER, true);
            a.send(&rig, &[&[b"GET", &key], &[b"PUBLISH", &name, b"mine"]]);
            rig.rounds(2);
            rig.cells[NEAR].plane.shared.falls.charge_for_test(debt * CLOSE_NAMES_TURN);
            rig.eof(NEAR, a.fd);
            rig.rounds(4);
            let waits = usize::from(debt > 0);
            assert_eq!(owed(&rig, NEAR).0, waits, "engagement: owner {owner}, debt {debt}");
            rig.freeze(PEER, false);
            rig.rounds(SETTLE_ROUNDS);
            assert_eq!(owed(&rig, NEAR).0, waits, "engagement: the publish ran before the fall");
            a.taken(&rig)
        };
        let (late, at_once) = (read(200), read(0));
        assert!(at_once.contains("mine") && at_once.contains(":1\r\n"), "engagement: {at_once}");
        assert_eq!(late, at_once, "close-own-publish: owner {owner}");
    }
}

/// A debt is paid by the turns that pass, though nothing waits for it: a client of 20,000 names
/// that hangs up two turns after another like it falls in the round its end is read.
#[test]
fn a_debt_is_paid_while_no_fall_waits() {
    let mut rig = Rig::new(1);
    let mut crowd = Crowd::subscribe(&mut rig, NEAR, CROWD, &[20_000; 2]);
    let ends = [crowd.members[0].fd, crowd.members[1].fd];
    let mut falls = Vec::new();
    for fd in ends {
        rig.eof(NEAR, fd);
        falls.extend((0..2).map(|_| crowd.round(&mut rig, "one after another")));
    }
    let want = [vec![ends[0]], vec![], vec![ends[1]], vec![]];
    assert_eq!(falls, want, "close-names-debt: by round");
    assert_eq!(owed(&rig, NEAR), (0, 0), "close-names-debt: neither waited");
}

/// A lap stops at the first fall it has no room for, and the next begins with it: a client of
/// 20,000 names with smaller ones in the slots after it falls in the second round, not once they
/// all have.
#[test]
fn a_lap_stops_at_the_first_fall_it_has_no_room_for() {
    let mut rig = Rig::new(1);
    let each: Vec<usize> = [vec![5_000; 4], vec![20_000], vec![5_000; 6]].concat();
    let mut crowd = Crowd::subscribe(&mut rig, NEAR, CROWD, &each);
    crowd.members.iter().for_each(|member| rig.eof(NEAR, member.fd));
    // Three as their ends are read and one in the lap; the large one; then what its debt leaves.
    let falls = crowd.falls(&mut rig, "one of 20,000 among ten of 5,000");
    assert_eq!(falls, [20_000, 20_000, 10_000, 15_000, 5_000], "close-lap");
    all_fell(&mut rig, NEAR, "one of 20,000 among ten of 5,000");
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

/// Sixteen clients of 5,000 names each ended in one turn by `mover`: the names that fell in each
/// turn, from the first in which any did.
fn sixteen_ended_by(mover: Mover) -> Vec<usize> {
    let leg = format!("16 of 5,000: {mover:?}");
    let mut rig = Rig::new(2);
    let asker = Client::connect(&mut rig, NEAR, 100, Protocol::Resp2);
    let mut crowd = Crowd::subscribe(&mut rig, NEAR, CROWD, &SIXTEEN);
    if mover == Mover::StashIsRefused {
        let mut pipeline = frame(&[b"GET", &rig.key_on(1, "head")]);
        pipeline.extend(frame(&[b"PING"]).repeat(CONN_QUEUE_ENTRIES_HIGH_WATER + 200));
        rig.freeze(1, true);
        for member in &crowd.members {
            rig.send(NEAR, member.fd, &pipeline);
            rig.rounds(1);
        }
    }
    crowd.members.iter().for_each(|&member| mover.moves(&mut rig, &asker, member));
    let falls = crowd.falls(&mut rig, &leg);
    if mover == Mover::StashIsRefused {
        let refused = fault::fired(crate::fault::CONN_STASH_RESERVE_FAIL);
        fault::disarm(crate::fault::CONN_STASH_RESERVE_FAIL);
        assert_eq!(refused, 16, "engagement: {leg}: every stash was refused");
        rig.freeze(1, false);
    }
    all_fell(&mut rig, NEAR, &leg);
    for _ in 0..ROUNDS_MAX {
        rig.rounds(1);
    }
    crowd.each_closed_once(&rig, &leg);
    falls.into_iter().skip_while(|&names| names == 0).collect()
}

/// Sixteen kills swept in one turn fall as sixteen hang-ups do.
#[test]
fn kills_of_one_turn_fall_a_budget_a_turn() {
    assert_eq!(sixteen_ended_by(Mover::IsKilled), SIXTEEN_FALLS, "close-names-turn: kills");
}

/// So do sixteen resets.
#[test]
fn resets_of_one_turn_fall_a_budget_a_turn() {
    assert_eq!(sixteen_ended_by(Mover::IsReset), SIXTEEN_FALLS, "close-names-turn: resets");
}

/// So do sixteen stopped readers whose stashes take no more, closed by PARSE.
#[test]
fn refused_stashes_of_one_turn_fall_a_budget_a_turn() {
    let falls = sixteen_ended_by(Mover::StashIsRefused);
    assert_eq!(falls, SIXTEEN_FALLS, "close-names-turn: stashes");
}

/// Sixteen `QUIT`s end their flushes in RESPOND, after the lap: three fall there, and three in each
/// later turn's lap.
#[test]
fn quits_of_one_turn_fall_a_budget_a_turn() {
    let falls = sixteen_ended_by(Mover::Quits);
    let want = [15_000, 15_000, 15_000, 15_000, 15_000, 5_000];
    assert_eq!(falls, want, "close-names-turn: quits");
}

/// With falls owed and nothing else to do, no client sending and no close completing, every turn
/// polls: the cell makes them all without a park, and parks once they are made.
#[test]
fn a_cell_that_owes_a_fall_does_not_park() {
    let config = LoopConfig { spin_iters: 0, ..LoopConfig::default() };
    let mut rig: Rig = Rig::with_config(1, &[], config, None, Route::Natural);
    let crowd = Crowd::subscribe(&mut rig, NEAR, CROWD, &[40_000, 20_000, 20_000]);
    crowd.members.iter().for_each(|member| {
        rig.hold_closes(NEAR, member.fd);
        rig.eof(NEAR, member.fd);
    });
    let (mut idle_owing, mut parks) = (0, 0);
    for round in 0..ROUNDS_MAX {
        let (owing, _) = owed(&rig, NEAR);
        let cell = &mut rig.cells[NEAR];
        let ran = cell.reactor.run_iteration(&mut cell.plane).expect("the script never fails");
        assert!(owing == 0 || !ran.parked, "close-fall-parks: round {round}: {owing} falls owed");
        idle_owing += usize::from(owing > 0 && !ran.had_work);
        parks += usize::from(ran.parked && round > 0);
    }
    assert!(idle_owing > 0, "engagement: a fall was owed in a turn with no other work");
    assert!(parks > 0, "engagement: the cell parks once nothing is owed");
    all_fell(&mut rig, NEAR, "an idle cell");
}

/// `DEBUG SLEEP` holds PARSE and RESPOND, not the falls: sixteen hang-ups fall under it as they do
/// without it.
#[test]
fn a_stalled_cell_makes_the_falls_it_owes() {
    let mut rig = Rig::new(1);
    let asker = Client::connect(&mut rig, NEAR, 100, Protocol::Resp2);
    let mut crowd = Crowd::subscribe(&mut rig, NEAR, CROWD, &SIXTEEN);
    asker.send(&rig, &[&[b"DEBUG", b"SLEEP", b"1"]]);
    rig.rounds(2);
    crowd.members.iter().for_each(|member| rig.eof(NEAR, member.fd));
    let falls = crowd.falls(&mut rig, "16 of 5,000 under a stall");
    let shared = &rig.cells[NEAR].plane.shared;
    assert!(shared.stall_until.get() > rig.clock.now(), "engagement: the cell is stalled still");
    assert_eq!(falls, SIXTEEN_FALLS, "close-names-turn: stalled");
    rig.clock.advance(Nanos::from_secs(2));
    all_fell(&mut rig, NEAR, "16 of 5,000 under a stall");
}

/// The counts one client was answered, each with the most and the fewest subscribers that stood
/// from the round it asked in to the round it read the answer in.
struct Counted {
    client: Client,
    read: String,
    /// The subscribers standing as each question was sent.
    sent: Vec<usize>,
    answers: Vec<usize>,
}

impl Counted {
    fn by(client: Client) -> Counted {
        Counted { client, read: String::new(), sent: Vec::new(), answers: Vec::new() }
    }

    fn ask(&mut self, rig: &Rig, question: &[&[u8]], stood: usize) {
        self.client.send(rig, &[question]);
        self.sent.push(stood);
    }

    /// Reads what came: every answer is a count some instant between its question and now had.
    fn answered(&mut self, rig: &Rig, stand: usize, leg: &str) {
        self.read += &self.client.taken(rig);
        let ends = self.read.split_inclusive("\r\n").filter_map(|line| line.strip_prefix(':'));
        let answers = ends.map(|n| n.trim_end().parse().expect("a count"));
        for count in answers.skip(self.answers.len()).collect::<Vec<usize>>() {
            let stood = self.sent[self.answers.len()];
            let between = (stand..=stood).contains(&count);
            assert!(between, "close-fall-counts: {leg}: {count}, not {stand} to {stood}");
            self.answers.push(count);
        }
    }
}

/// The wire's two counts of a name whose subscribers hang up on `crowds` cells at once, asked by
/// two clients of a further cell in every round: each is one that stood while it was asked, they
/// come down, and they end at the one subscriber that stands. What both answered is returned.
fn counts_across_cells(cells: u16, crowds: usize, owner: u16) -> [Vec<usize>; 2] {
    let leg = format!("{cells} cells, {crowds} crowds, owner {owner}");
    let asked = usize::from(cells) - 1;
    let mut rig = Rig::new(cells);
    let name = rig.key_on(owner, "all");
    let mut stands = Client::connect(&mut rig, NEAR, 99, Protocol::Resp3);
    exchange(&mut rig, &mut stands, &[&[b"SUBSCRIBE", &name]]);
    let mut numsub = Counted::by(Client::connect(&mut rig, asked, 100, Protocol::Resp2));
    let mut publish = Counted::by(Client::connect(&mut rig, asked, 101, Protocol::Resp2));
    let mut crowds: Vec<Crowd> = (0..crowds)
        .map(|cell| {
            let first = CROWD * (1 + cell as RawFd);
            Crowd::subscribe_with(&mut rig, cell, first, &SIXTEEN, &name)
        })
        .collect();
    for crowd in &crowds {
        crowd.members.iter().for_each(|member| rig.eof(crowd.cell, member.fd));
    }
    let standing =
        |crowds: &[Crowd]| 1 + crowds.iter().map(|crowd| crowd.counted.len()).sum::<usize>();
    let mut waited = 0;
    for round in 0..2 * SETTLE_ROUNDS {
        let stood = standing(&crowds);
        if round < SETTLE_ROUNDS {
            numsub.ask(&rig, &[b"PUBSUB", b"NUMSUB", &name], stood);
            publish.ask(&rig, &[b"PUBLISH", &name, b"m"], stood);
        }
        rig.rounds(1);
        for crowd in &mut crowds {
            crowd.fallen(&rig, &leg);
            waited += owed(&rig, crowd.cell).0;
        }
        let stand = standing(&crowds);
        numsub.answered(&rig, stand, &leg);
        publish.answered(&rig, stand, &leg);
    }
    assert!(waited > 0, "engagement: {leg}: no round saw a fall owed");
    for counts in [&numsub, &publish] {
        let Counted { answers, sent, .. } = counts;
        assert_eq!(answers.len(), sent.len(), "close-fall-counts: {leg}: every one answered");
        assert!(answers.is_sorted_by(|a, b| a >= b), "close-fall-counts: {leg}: {answers:?}");
        assert_eq!(answers.last(), Some(&1), "close-fall-counts: {leg}: {answers:?}");
        let between = answers.iter().filter(|&&n| n > 1 && n < sent[0]).count();
        assert!(between > 1, "engagement: {leg}: no count of slots that waited: {answers:?}");
    }
    for crowd in &mut crowds {
        all_fell(&mut rig, crowd.cell, &leg);
    }
    [numsub.answers, publish.answers]
}

/// Two cells, the asker on the one that holds no subscriber: `NUMSUB` and `PUBLISH` agree in every
/// round of the falls, whichever cell owns the name.
#[test]
fn both_counts_agree_from_another_cell() {
    for owner in [0, 1] {
        let [numsub, publish] = counts_across_cells(2, 1, owner);
        assert_eq!(numsub, publish, "close-fall-counts: owner {owner}");
    }
}

/// Four cells, three of them with a crowd on the one name, which each paces for itself. `NUMSUB`
/// reads the cells and a `PUBLISH` goes by the name's owner, a hop later, so the two are of
/// different turns: each is a sum that stood while it was asked.
#[test]
fn a_count_over_cells_that_pace_apart_is_one_that_stood() {
    counts_across_cells(4, 3, 1);
}

/// A clean stop with sixteen of 5,000 names subscribed, and one asked while their falls are owed:
/// no cell is `Quiet` while a slot stands, and every one is in the end.
#[test]
fn a_stop_waits_for_the_falls_it_owes() {
    for hung_up in [false, true] {
        let leg = format!("a stop, hung up first: {hung_up}");
        let mut rig = Rig::new(2);
        let mut crowd = Crowd::subscribe(&mut rig, NEAR, CROWD, &SIXTEEN);
        if hung_up {
            crowd.members.iter().for_each(|member| rig.eof(NEAR, member.fd));
            crowd.round(&mut rig, &leg);
            assert_eq!(owed(&rig, NEAR).0, 10, "engagement: {leg}: falls are owed");
        }
        rig.cells.iter_mut().for_each(|cell| cell.plane.request_stop());
        crowd.falls(&mut rig, &leg);
        for _ in 0..32 * ROUNDS_MAX {
            let quiet = rig.cells[NEAR].plane.stop_phase() == StopPhase::Quiet;
            assert!(!quiet || rig.cells[NEAR].plane.connections() == 0, "close-stop-quiet: {leg}");
            if quiet {
                break;
            }
            rig.rounds(1);
        }
        let quiet = |cell: &super::wire_rig::RigCell| cell.plane.stop_phase() == StopPhase::Quiet;
        assert!(rig.cells.iter().all(quiet), "close-stop-hangs: {leg}");
        all_fell(&mut rig, NEAR, &leg);
        crowd.each_closed_once(&rig, &leg);
    }
}

/// At `maxclients`, all but one of whose slots wait for their falls: an accept is refused while
/// every slot stands, then admitted once one is vacant, its names all ended. The connection that
/// takes the slot of one that waited counts as itself while it stands, and not after it hung up
/// beside those still owed.
#[test]
fn a_slot_that_waited_is_taken_by_another_client() {
    const LATE: RawFd = 7_000;
    let mut rig = Rig::with_maxclients(1, 17);
    let asker = Client::connect(&mut rig, NEAR, 100, Protocol::Resp2);
    let mut crowd = Crowd::subscribe(&mut rig, NEAR, CROWD, &SIXTEEN);
    // Ten budgets of debt, so no slot falls for ten turns.
    rig.cells[NEAR].plane.shared.falls.charge_for_test(10 * CLOSE_NAMES_TURN);
    for member in &crowd.members {
        let id = member.id.to_string();
        asker.send(&rig, &[&[b"CLIENT", b"KILL", b"ID", id.as_bytes()]]);
    }
    crowd.round(&mut rig, "at maxclients");
    assert_eq!(owed(&rig, NEAR).0, 16, "engagement: every slot of the crowd waits");
    rig.offer(NEAR, LATE);
    rig.rounds(1);
    assert_eq!(rig.written(NEAR, LATE), MAXCLIENTS_REFUSAL, "close-admission: at the cap");
    assert_eq!(rig.closed(NEAR), [LATE], "engagement: no slot of the crowd closed yet");
    while owed(&rig, NEAR).0 == 16 {
        crowd.round(&mut rig, "at maxclients");
    }
    // The first fell; the others wait while its names are ended, a slice a turn.
    rig.cells[NEAR].plane.shared.falls.charge_for_test(32 * CLOSE_NAMES_TURN);
    for _ in 0..ROUNDS_MAX {
        if rig.cells[NEAR].plane.connections() < 17 {
            break;
        }
        crowd.round(&mut rig, "at maxclients");
    }
    let still = owed(&rig, NEAR).0;
    assert!(still > 0, "engagement: none of the crowd waits still");
    let late = LATE + 1;
    rig.accept(NEAR, late);
    rig.send(NEAR, late, &frame(&[b"SUBSCRIBE", SHARED]));
    rig.rounds(1);
    let slot = {
        let mut conns = rig.cells[NEAR].plane.shared.conns.borrow_mut();
        let mut found = None;
        conns.for_each_keyed_mut(|key, conn| {
            if conn.link_mut().is_some_and(|link| link.fd == late) {
                assert!(conn.side() == Side::Counted && !conn.owes_fall(), "close-reuse");
                found = Some(key.slot);
            }
        });
        found.expect("the late client's slot")
    };
    let waited = crowd.members.iter().any(|member| member.key.slot == slot);
    assert!(waited, "engagement: it took a slot that waited");
    rig.eof(NEAR, late);
    while !crowd.counted.is_empty() {
        crowd.round(&mut rig, "beside a late client");
    }
    all_fell(&mut rig, NEAR, "at maxclients");
    rig.rounds(ROUNDS_MAX);
    assert_eq!(rig.cells[NEAR].plane.connections(), 1, "the asker alone stands");
    let stands = rig.cells[NEAR].plane.shared.pubsub.borrow().state_bytes();
    assert_eq!(stands, 0, "close-reuse: a list holds a name of a slot that is gone");
}

/// Every count and list of the wire holds the names of a client whose fall is owed, `CHANNELS` and
/// `NUMPAT` as `NUMSUB` and `PUBLISH`, and none once it fell. A killed one keeps its connection and
/// its row of `CLIENT LIST` until then.
#[test]
fn every_count_holds_a_client_whose_fall_is_owed() {
    let mut rig = Rig::new(2);
    let mut asker = Client::connect(&mut rig, NEAR, 100, Protocol::Resp2);
    let mut killed = Client::connect(&mut rig, NEAR, 101, Protocol::Resp3);
    exchange(&mut rig, &mut killed, &[&[b"SUBSCRIBE", SHARED], &[b"PSUBSCRIBE", b"zz*"]]);
    let shared = &rig.cells[NEAR].plane.shared;
    shared.falls.charge_for_test(100 * CLOSE_NAMES_TURN);
    let mut id = 0;
    shared.conns.borrow_mut().for_each_mut(|conn| id = id.max(conn.cx.id));
    let id = id.to_string();
    let kill = exchange(&mut rig, &mut asker, &[&[b"CLIENT", b"KILL", b"ID", id.as_bytes()]]);
    assert_eq!(kill, ":1\r\n");
    let mut asked = |rig: &mut Rig, holds: usize| {
        assert_eq!(owed(rig, NEAR).0, holds, "engagement: before the questions");
        let read = exchange(
            rig,
            &mut asker,
            &[
                &[b"PUBSUB", b"NUMSUB", SHARED],
                &[b"PUBLISH", SHARED, b"m"],
                &[b"PUBSUB", b"CHANNELS"],
                &[b"PUBSUB", b"NUMPAT"],
            ],
        );
        let list = if holds > 0 { format!("*1\r\n{}", bulk(SHARED)) } else { "*0\r\n".into() };
        let numsub = format!("*2\r\n{}:{holds}\r\n", bulk(SHARED));
        assert_eq!(read, format!("{numsub}:{holds}\r\n{list}:{holds}\r\n"), "close-fall-counts");
        let rows = exchange(rig, &mut asker, &[&[b"CLIENT", b"LIST"]]);
        assert_eq!(owed(rig, NEAR).0, holds, "engagement: after the questions");
        let row = rows.lines().filter(|row| row.contains(&format!("id={id} "))).count();
        assert_eq!((row, rig.closed(NEAR).len()), (holds, 1 - holds), "close-kill-row: {rows}");
    };
    asked(&mut rig, 1);
    rig.rounds(100);
    asked(&mut rig, 0);
    assert_eq!(killed.taken(&rig), "", "it was written nothing after its kill");
}

/// A mass close and a publish that meet in one turn: eight members hang up, eight are killed ahead
/// of the publish in its own feed. It counts each that has not fallen, by a kill's mark (ADR-0249
/// D10) as by an owed fall, holds the message of none, and so does every publish until the last
/// fall; the one subscriber that stays is written each message once.
#[test]
fn a_publish_that_meets_a_mass_close_counts_who_stands_and_writes_who_stays() {
    let mut rig = Rig::new(1);
    let mut asker = Client::connect(&mut rig, NEAR, 100, Protocol::Resp2);
    let mut stays = Client::connect(&mut rig, NEAR, 101, Protocol::Resp3);
    exchange(&mut rig, &mut stays, &[&[b"SUBSCRIBE", SHARED]]);
    let mut crowd = Crowd::subscribe(&mut rig, NEAR, CROWD, &SIXTEEN);
    let (hung_up, killed) = crowd.members.split_at(8);
    hung_up.iter().for_each(|member| rig.eof(NEAR, member.fd));
    for member in killed {
        let id = member.id.to_string();
        asker.send(&rig, &[&[b"CLIENT", b"KILL", b"ID", id.as_bytes()]]);
    }
    let node = Rc::clone(&rig.cells[NEAR].plane.shared.node);
    // Three of the eight hung up fall as their ends are read, before the publish; every kill's mark
    // stands when it runs.
    let mut stood = vec![13];
    while !crowd.counted.is_empty() {
        assert!(stood.len() < ROUNDS_MAX, "close-fall-owed: {stood:?}");
        asker.send(&rig, &[&[b"PUBSUB", b"NUMSUB", SHARED], &[b"PUBLISH", SHARED, b"late"]]);
        crowd.round(&mut rig, "hung up and killed");
        stood.push(crowd.counted.len());
    }
    stood.pop();
    settle(&mut rig);
    let want: Vec<(i64, i64)> = stood.iter().map(|&n| (n as i64 + 1, n as i64 + 1)).collect();
    assert_eq!(counts_read(SHARED, &asker.taken(&rig)), want, "close-fall-counts");
    // Beside those counted, the three that fell as their ends were read drop the first message:
    // they flush still, and count no more.
    let dropped = node.flushing_deliveries_dropped.get();
    let counted: usize = stood.iter().sum();
    assert_eq!(dropped, counted as u64 + 3, "close-push-held: a message is held for who is gone");
    for member in &crowd.members {
        let read = rig.written(NEAR, member.fd);
        assert!(!read.windows(4).any(|some| some == b"late"), "close-written-late: {}", member.fd);
    }
    let messages = stays.taken(&rig).matches("late").count();
    assert_eq!(messages, stood.len(), "a client that stays reads each message once");
    all_fell(&mut rig, NEAR, "hung up and killed");
    rig.rounds(ROUNDS_MAX);
    crowd.each_closed_once(&rig, "hung up and killed");
}

/// `PUBSUB CHANNELS` read in pages while a lap makes falls: a name whose client counted until the
/// answer ended is listed, and one whose client had stopped counting before the question is not.
#[test]
fn a_list_read_across_a_lap_holds_every_name_that_stands() {
    /// The turn of each list whose lap pays for falls; the level stands past the budget in every
    /// other, so three clients fall under each list.
    const FALLS_IN: usize = 20;
    let mut rig = Rig::new(2);
    let mut asker = Client::connect(&mut rig, NEAR, 100, Protocol::Resp2);
    let mut crowd = Crowd::subscribe(&mut rig, NEAR, CROWD, &[5_000; 8]);
    let charge = |rig: &Rig| {
        rig.cells[NEAR].plane.shared.falls.charge_for_test(CLOSE_NAMES_TURN);
    };
    charge(&rig);
    crowd.members.iter().for_each(|member| rig.eof(NEAR, member.fd));
    let mut stood_after = Vec::new();
    while !crowd.counted.is_empty() {
        let before = crowd.counted.clone();
        asker.send(&rig, &[&[b"PUBSUB", b"CHANNELS"], &[b"PING"]]);
        let mut read = String::new();
        for turn in 0.. {
            assert!(turn < 8 * ROUNDS_MAX, "the list is answered");
            if turn != FALLS_IN {
                charge(&rig);
            }
            crowd.round(&mut rig, "a list across a lap");
            read += &asker.taken(&rig);
            if read.ends_with("+PONG\r\n") {
                assert!(turn > FALLS_IN, "engagement: the list goes on past the falls");
                break;
            }
        }
        let listed: BTreeSet<&str> = read.lines().filter(|line| line.contains(':')).collect();
        for member in &crowd.members {
            let own = |n: usize| format!("{}:{n:05}", member.fd);
            let seen = (1..member.names).filter(|&n| listed.contains(own(n).as_str())).count();
            let all = member.names - 1;
            let (stood, stands) = (before.contains(&member.fd), crowd.counted.contains(&member.fd));
            assert!(!stands || seen == all, "close-list: {}: {seen} of {all}", member.fd);
            assert!(stood || seen == 0, "close-list: {}: {seen} of a client gone", member.fd);
        }
        stood_after.push(crowd.counted.len());
    }
    assert_eq!(stood_after, [5, 2, 0], "engagement: three fell under each list");
    all_fell(&mut rig, NEAR, "a list across a lap");
}

/// The budget at its edges: what fits a level, what one turn pays, and what a fall of more than a
/// budget leaves.
#[test]
fn the_level_admits_to_the_budget_and_no_further() {
    const B: usize = CLOSE_NAMES_TURN;
    for (level, names, admitted) in [
        (0, 0, true),
        (0, 1, true),
        (0, B, true),
        (0, B + 1, true),
        (0, 100 * B, true),
        (1, B - 1, true),
        (1, B, false),
        (B - 1, 1, true),
        (B - 1, 2, false),
        (B, 0, true),
        (B, 1, false),
        (100 * B, 0, true),
        (100 * B, 1, false),
    ] {
        let falls = Falls::new();
        falls.charge_for_test(level);
        assert_eq!(falls.admits(names), admitted, "close-level: {names} at {level}");
    }
    let falls = Falls::new();
    assert!(!falls.pay(), "a turn with no debt has nothing to pay");
    falls.charge_for_test(2 * B + 1);
    assert_eq!([falls.pay(), falls.admits(B - 1), falls.admits(1)], [true, false, false]);
    assert_eq!([falls.pay(), falls.admits(B - 1), falls.admits(B)], [true, true, false]);
    assert_eq!([falls.pay(), falls.admits(B), falls.pay()], [true, true, false]);
}

/// A client of a [`Churn`].
struct Churned {
    fd: RawFd,
    id: u64,
    /// The round it was first ended in, and what its descriptor's earlier clients had read.
    ended: Option<usize>,
    read_before: usize,
    /// Whether its sends were ever held: its descriptor is not taken again, whose wire they may
    /// still reach.
    held: bool,
}

/// Clients of one cell that come, gain and lose names and end, in an order the seed draws, while
/// debts, unread output and a frozen peer hold their falls and their queues back. A slot and a
/// descriptor are taken again as soon as they are free.
struct Churn {
    leg: String,
    entropy: SplitMix64,
    rig: Rig,
    asker: Client,
    killer: Client,
    clients: Vec<Churned>,
    free: Vec<RawFd>,
    /// How often each descriptor was closed, all by the ends of its clients.
    closes: BTreeMap<RawFd, usize>,
    descriptors: usize,
    round: usize,
}

impl Churn {
    const CLIENTS: usize = 12;
    const ROUNDS: usize = 300;

    /// One cell for an even seed, where both counts are read in one step; two for an odd one, whose
    /// second cell freezes.
    fn new(seed: u64) -> Churn {
        let mut rig = Rig::new(if seed.is_multiple_of(2) { 1 } else { 2 });
        Churn {
            leg: format!("churn seed {seed}"),
            entropy: SplitMix64::new(seed),
            asker: Client::connect(&mut rig, NEAR, 100, Protocol::Resp2),
            killer: Client::connect(&mut rig, NEAR, 101, Protocol::Resp2),
            rig,
            clients: Vec::new(),
            free: Vec::new(),
            closes: BTreeMap::new(),
            descriptors: 0,
            round: 0,
        }
    }

    fn draw(&mut self, below: usize) -> usize {
        usize::try_from(self.entropy.next_u64() % below as u64).expect("below a usize")
    }

    fn freeze_the_peer(&mut self, frozen: bool) {
        if self.rig.cells.len() > 1 {
            self.rig.freeze(1, frozen);
        }
    }

    /// A client more, of up to four names.
    fn admit(&mut self) {
        let fd = self.free.pop().unwrap_or_else(|| {
            self.descriptors += 1;
            CROWD + RawFd::try_from(self.descriptors).expect("few descriptors")
        });
        let read_before = self.rig.written(NEAR, fd).len();
        self.rig.accept(NEAR, fd);
        self.rig.send(NEAR, fd, &frame(&[b"HELLO", b"3"]));
        let names = [SHARED, b"a", b"b", b"c"];
        let held = self.draw(names.len() + 1);
        if held > 0 {
            let argv = [&[&b"SUBSCRIBE"[..]], &names[..held]].concat();
            self.rig.send(NEAR, fd, &frame(&argv));
        }
        let mut id = 0;
        self.rig.cells[NEAR].plane.shared.conns.borrow_mut().for_each_mut(|conn| {
            if conn.link_mut().is_some_and(|link| link.fd == fd) {
                id = conn.cx.id;
            }
        });
        self.clients.push(Churned { fd, id, ended: None, read_before, held: false });
    }

    /// One client's next step, ended already or not: commands, some behind a `GET` of the last
    /// cell's key; its reading; or an end.
    fn step(&mut self) {
        if self.clients.is_empty() {
            return;
        }
        let nth = self.draw(self.clients.len());
        let step = self.draw(16);
        let owner = u16::try_from(self.rig.cells.len() - 1).expect("a cell");
        let head = self.rig.key_on(owner, "head");
        let Churned { fd, id, ended, held, .. } = &mut self.clients[nth];
        let (fd, id) = (*fd, id.to_string());
        let get: &[&[u8]] = &[b"GET", &head];
        let pipeline: &[&[&[u8]]] = match step {
            0 => &[&[b"SUBSCRIBE", b"late", b"later"]],
            1 => &[&[b"UNSUBSCRIBE"]],
            2 => &[get, &[b"PSUBSCRIBE", b"zz*"]],
            3 => &[get, &[b"UNSUBSCRIBE", SHARED], &[b"PUBLISH", SHARED, b"own"]],
            4 => &[&[b"QUIT"]],
            _ => &[],
        };
        self.rig.send(NEAR, fd, &pipeline.iter().flat_map(|argv| frame(argv)).collect::<Vec<u8>>());
        match step {
            0..=4 => {}
            5 | 6 => {
                *held |= step == 5;
                self.rig.hold_sends(NEAR, fd, step == 5);
            }
            7 | 8 => {
                self.killer.send(&self.rig, &[&[b"CLIENT", b"KILL", b"ID", id.as_bytes()]]);
            }
            9 => self.rig.send(NEAR, fd, b"*1\r\n$x\r\n"),
            10 | 11 => self.rig.reset(NEAR, fd),
            _ => self.rig.eof(NEAR, fd),
        }
        if step == 4 || step > 6 {
            ended.get_or_insert(self.round);
        }
    }

    /// A round of the node, both counts asked in it, and what it left.
    fn turn(&mut self) {
        let payload = format!("round {:06}", self.round);
        let publish: [&[u8]; 3] = [b"PUBLISH", SHARED, payload.as_bytes()];
        self.asker.send(&self.rig, &[&[b"PUBSUB", b"NUMSUB", SHARED], &publish]);
        self.rig.rounds(1);
        self.round += 1;
        let leg = format!("{}, round {}", self.leg, self.round);
        for node in &self.rig.cells {
            assert_eq!(node.plane.pubsub_receiver_drift_for_sim(), 0, "close-fall-drift: {leg}");
        }
        owed(&self.rig, NEAR);
        let mut closed = BTreeMap::new();
        for fd in self.rig.closed(NEAR) {
            *closed.entry(fd).or_insert(0) += 1;
        }
        let clients = core::mem::take(&mut self.clients).into_iter();
        let standing = clients.filter_map(|client| self.judged(client, &closed, &leg)).collect();
        self.clients = standing;
        assert_eq!(self.closes, closed, "close-wrong-owner: {leg}: a descriptor of no client");
    }

    /// `client`, or nothing once its descriptor closed: once, after an end of its own and after its
    /// fall, no message published since its end written to it.
    fn judged(
        &mut self,
        client: Churned,
        closed: &BTreeMap<RawFd, usize>,
        leg: &str,
    ) -> Option<Churned> {
        let Churned { fd, id, ended, read_before, held } = client;
        let before = self.closes.get(&fd).copied().unwrap_or(0);
        let closes = closed.get(&fd).copied().unwrap_or(0);
        if closes == before {
            return Some(client);
        }
        assert_eq!(closes, before + 1, "close-twice: {leg}: {fd}");
        let ended = ended.unwrap_or_else(|| panic!("close-wrong-owner: {leg}: {fd} never ended"));
        let mut owes = false;
        let shared = &self.rig.cells[NEAR].plane.shared;
        shared.conns.borrow_mut().for_each_mut(|conn| owes |= conn.cx.id == id && conn.owes_fall());
        assert!(!owes, "close-before-fall: {leg}: {fd}");
        let read = String::from_utf8_lossy(&self.rig.written(NEAR, fd)[read_before..]).into_owned();
        // Its end is read in the round after the one it is asked in, a kill's swept in that round.
        let late = (ended + 2..=self.round).find(|late| read.contains(&format!("round {late:06}")));
        assert_eq!(late, None, "close-written-late: {leg}: {fd}, ended in round {ended}");
        self.closes.insert(fd, closes);
        if held {
            self.rig.hold_sends(NEAR, fd, false);
        } else {
            self.free.push(fd);
        }
        None
    }

    /// The churn, then every client's end and its slot's. The falls that waited, and the
    /// descriptors that were taken again.
    fn run(mut self) -> (u64, usize) {
        for _ in 0..Churn::ROUNDS {
            if self.clients.len() < Churn::CLIENTS && self.draw(2) == 0 {
                self.admit();
            }
            for _ in 0..self.draw(4) {
                self.step();
            }
            match self.draw(12) {
                0..=3 => {
                    let debt = self.draw(3 * CLOSE_NAMES_TURN);
                    self.rig.cells[NEAR].plane.shared.falls.charge_for_test(debt);
                }
                4 => self.freeze_the_peer(true),
                5 | 6 => self.freeze_the_peer(false),
                _ => {}
            }
            self.turn();
        }
        self.freeze_the_peer(false);
        for Churned { fd, ended, .. } in &mut self.clients {
            self.rig.hold_sends(NEAR, *fd, false);
            self.rig.eof(NEAR, *fd);
            ended.get_or_insert(self.round);
        }
        // Slots end their names on after their descriptors closed; the two that ask stand.
        let standing = |churn: &Churn| churn.rig.cells[NEAR].plane.connections();
        let last = self.round + 4 * Churn::ROUNDS;
        while self.round < last && standing(&self) > 2 {
            self.turn();
        }
        assert_eq!(self.clients.len(), 0, "close-kept: {}", self.leg);
        assert_eq!(standing(&self), 2, "close-kept: {}: a slot is held", self.leg);
        self.rig.rounds(8 * Churn::ROUNDS);
        let held = self.rig.cells[NEAR].plane.shared.pubsub.borrow().state_bytes();
        assert_eq!(held, 0, "{}: a list holds a name", self.leg);
        let counts = counts_read(SHARED, &self.asker.taken(&self.rig));
        assert_eq!(counts.len(), self.round, "engagement: {}: every question answered", self.leg);
        let agree = counts.iter().all(|(listed, told)| listed == told);
        assert!(agree || self.rig.cells.len() > 1, "close-fall-counts: {}: {counts:?}", self.leg);
        let (_, deferred) = owed(&self.rig, NEAR);
        (deferred, self.closes.values().filter(|&&closes| closes > 1).count())
    }
}

/// Whatever the order in which clients come and end, each falls once, its descriptor closes once,
/// after its fall and never for another client's end, no message published after its end reaches
/// it, and both counts agree in every round.
#[test]
fn a_churn_loses_no_fall_and_doubles_none() {
    let (mut deferred, mut taken_again) = (0, 0);
    for seed in 0..16 {
        let (waited, again) = Churn::new(seed).run();
        deferred += waited;
        taken_again += again;
    }
    assert!(deferred > 100, "VACUOUS: {deferred} falls waited");
    assert!(taken_again > 100, "VACUOUS: {taken_again} descriptors were taken again");
}
