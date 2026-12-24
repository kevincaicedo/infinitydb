//! The names that stop counting in one turn are bounded (ADR-0196 A2): a closing connection past
//! `CLOSE_NAMES_TURN` counts on until a later turn's lap. Each test hangs whole crowds of
//! subscribers up between two rounds of a node on one thread, and reads after each round which of
//! them a `PUBLISH` still counts, by their slots and by the wire's own `NUMSUB`. The budget's level
//! is never read. Work is counted in names and rounds, never timed (ADR-0240).

use std::collections::BTreeSet;

use super::push_order_tests::Client;
use super::wire_rig::{Rig, frame};
use super::*;

const NEAR: usize = 0;

/// The first of a crowd's descriptors.
const CROWD: RawFd = 1_000;

/// Names a `SUBSCRIBE` of a crowd carries.
const COMMAND_NAMES: usize = 1_000;

/// The channel each member of a crowd holds beside its own names.
const SHARED: &[u8] = b"shared";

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

    /// The names that stopped counting, round by round, from the next one until every member's did.
    fn falls(&mut self, rig: &mut Rig, leg: &str) -> Vec<usize> {
        let mut falls = Vec::new();
        while !self.counted.is_empty() {
            assert!(falls.len() < ROUNDS_MAX, "close-fall-owed: {leg}: {falls:?}");
            let fell = self.round(rig, leg);
            let names = self.members.iter().filter(|member| fell.contains(&member.fd));
            falls.push(names.map(|member| member.names).sum());
        }
        falls
    }
}

/// Sixteen clients of 5,000 names hang up between two rounds: three fall as their ends are read,
/// three in that turn's lap, and three in each later one.
#[test]
#[ignore = "red: every hang-up of a turn falls in it"]
fn hang_ups_in_one_turn_fall_a_budget_a_turn() {
    let mut rig = Rig::new(1);
    let mut crowd = Crowd::subscribe(&mut rig, NEAR, CROWD, &[5_000; 16]);
    crowd.members.iter().for_each(|member| rig.eof(NEAR, member.fd));
    let falls = crowd.falls(&mut rig, "16 of 5,000");
    assert_eq!(falls, [30_000, 15_000, 15_000, 15_000, 5_000], "close-names-turn");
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
}

/// The falls that wait go round the cell's slots. Of nine clients of 20,000 names the lowest slot
/// and the highest hang up in one round, and one more in each of the next: the highest falls
/// second, not behind the lower ones that came after it.
#[test]
#[ignore = "red: every hang-up of a turn falls in it"]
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
}
