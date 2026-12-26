//! The step cursor alone (ADR-0249 D3): its set of connection slots against a plain set, and the
//! order of its turns.

use std::collections::BTreeSet;

use inf_foundation::rng::{Entropy, SplitMix64};

use super::*;

const PEER: CellId = CellId(1);

fn cursor(slots: u32) -> StepCursor {
    StepCursor::new(3, CellId(0), slots)
}

/// The two levels read as one set over every order of inserts, removes and searches, at sizes on
/// each side of a word of slots and of a word of words.
#[test]
fn the_slots_found_are_the_ones_held() {
    for slots in [1u32, 63, 64, 65, 4_096, 4_097, 10_000] {
        let mut draws = SplitMix64::new(u64::from(slots));
        let mut draw =
            |bound: u32| u32::try_from(draws.next_u64() % u64::from(bound)).expect("under a u32");
        let (mut set, mut held) = (SlotSet::new(slots), BTreeSet::new());
        for _ in 0..4_000 {
            let slot = draw(slots);
            if held.len() < 12 && draw(2) == 0 {
                set.insert(slot);
                held.insert(slot);
            } else if let Some(&slot) = held.range(slot..).next() {
                set.remove(slot);
                held.remove(&slot);
            }
            let from = draw(slots + 1);
            let want = held.range(from..).next().copied();
            assert_eq!(set.at_or_after(from), want, "{slots} slots, from {from}: {held:?}");
            assert_eq!(set.is_empty(), held.is_empty());
        }
        assert!(set.words.len() + set.held.len() <= slots as usize / 64 + 5, "{slots}: two levels");
    }
}

/// While a connection's step waits, each other connection takes one turn toward the peer at the
/// most (Q9), each wanting again as its turn ends; and another peer's turns move nothing here.
#[test]
fn no_connection_takes_a_second_turn_past_one_that_waits() {
    const CONNECTIONS: u32 = 200;
    let mut cursor = cursor(4_100);
    let slot_of = |connection: u32| connection * 20 + 63;
    for connection in 0..CONNECTIONS {
        cursor.want(slot_of(connection), Owes::for_test(PEER));
        cursor.want(slot_of(connection), Owes::for_test(CellId(2)));
    }
    let mut turns = Vec::new();
    for _ in 0..3 * CONNECTIONS {
        turns.push(cursor.turn(PEER).expect("every connection wants a step"));
        let _ = cursor.turn(CellId(2));
    }
    for lap in turns.chunks(CONNECTIONS as usize) {
        let served: BTreeSet<u32> = lap.iter().copied().collect();
        assert_eq!(served.len(), CONNECTIONS as usize, "one-turn-a-lap: a connection took two");
    }
    let left = slot_of(7);
    for connection in 0..CONNECTIONS {
        if slot_of(connection) != left {
            cursor.done(PEER, slot_of(connection));
        }
    }
    assert_eq!([cursor.turn(PEER), cursor.turn(PEER)], [Some(left); 2], "the one that is left");
    cursor.done(PEER, left);
    assert_eq!(cursor.turn(PEER), None, "nothing wanted, no turn");
}

/// A pass is owed by a step wanted and by a credit returned beside one, never by a credit alone,
/// and is owed no more once it began, whatever steps still wait.
#[test]
fn a_pass_is_owed_by_a_step_and_by_a_credit_beside_one() {
    let mut cursor = cursor(64);
    cursor.credit_returned(PEER);
    assert!(!cursor.owed(), "a credit with no step to stage owes no pass");
    cursor.want(5, Owes::for_test(PEER));
    assert!(cursor.begin(), "a step wanted owes the pass");
    assert!(!cursor.owed(), "pass-owed-over-a-spent-credit: the cell would never park");
    cursor.credit_returned(CellId(2));
    assert!(!cursor.owed(), "another peer's credit stages no step here");
    cursor.credit_returned(PEER);
    assert!(cursor.begin(), "credit-owes-its-pass: a returned credit's step is never staged");
}

/// The bits of a cell of 10,000 connections are within 1.3 KiB a peer, and a cell has none toward
/// itself.
#[test]
fn the_cursors_bits_are_within_their_budget() {
    let bytes = |cells: u16| StepCursor::new(cells, CellId(0), 10_000).bytes();
    let entry = size_of::<PeerTurns>();
    assert_eq!(bytes(1), entry, "a node of one cell has no peer to step toward");
    assert_eq!(bytes(4) - bytes(3), entry + (157 + 3) * 8, "two levels of bits a peer");
}
