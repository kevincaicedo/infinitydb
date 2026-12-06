//! A connection's receive is armed only below both of its queue's high
//! waters (ADR-0212 D7). PARSE disarms it at a high water, the pump's pop at
//! both low waters makes it due, and RESPOND arms it. A buffer the receive
//! completed before its disarm landed can be parsed between that pop and
//! RESPOND and refill the queue: RESPOND reads the queue again, leaves the
//! receive disarmed and counts the withdrawal, and the next pop at both low
//! waters makes it due again. The loop reaches that order by two routes, a
//! test each: the remote-first executor pass, which pops before PARSE, and a
//! `DEBUG SLEEP` stall that starts in the pass that popped, which RESPOND
//! waits out while PARSE runs first at its end. A RESPOND that arms without
//! reading the queue arms the receive over the mark in both.

use inf_foundation::time::Clock;

use super::wire_rig::{Rig, frame};
use super::*;

/// The one client, on cell 0.
const CLIENT: RawFd = 41;

/// The `PING`s behind each pipeline's remote head: past the count's high
/// water by more than the pump's window, so the queue stays at its high
/// water once the pump has taken a window and waits on the head.
const PINGS: usize = PENDING_HIGH_WATER + PENDING_REPLIES_MAX + 64;

/// Scheduler rounds the drain may take before the test calls it stalled.
const ROUNDS_MAX: usize = 64;

/// A `GET` of `head`, a key of cell 1, then `pings` `PING`s: the remote head
/// holds the pump, so PARSE queues every command behind it.
fn pipeline(head: &[u8], pings: usize) -> Vec<u8> {
    let mut bytes = frame(&[b"GET", head]);
    for _ in 0..pings {
        bytes.extend_from_slice(&frame(&[b"PING"]));
    }
    bytes
}

/// Cell 0's connection: its receive arm and its queued entries.
fn receive(rig: &Rig) -> (RecvArm, usize) {
    let mut read = None;
    rig.cells[0].plane.shared.conns.borrow_mut().for_each_mut(|conn| {
        let queued = conn.queue.len();
        if let SlotMut::Active { recv, .. } = conn.slot_parts() {
            read = Some((*recv, queued));
        }
    });
    read.expect("one active connection on cell 0")
}

/// The `PONG`s cell 0 sent the client.
fn pongs(rig: &Rig) -> usize {
    let written = rig.written(0, CLIENT);
    written.windows(7).filter(|window| *window == b"+PONG\r\n").count()
}

/// The due re-arms cell 0's RESPOND withdrew.
fn withdrawn(rig: &Rig) -> u64 {
    rig.cells[0].plane.shared.node.conn_rearms_withdrawn.get()
}

/// The pipeline `first`, then the tail: one more pipeline, delivered after
/// PARSE disarmed the receive, as a buffer the receive completed before its
/// disarm landed (the rig's driver applies no disarm).
fn disarmed_by_first(rig: &mut Rig, head: &[u8]) -> usize {
    rig.accept(0, CLIENT);
    let arms = rig.recv_arms(0, CLIENT);
    rig.send(0, CLIENT, &pipeline(head, PINGS));
    rig.rounds(1);
    let (recv, queued) = receive(rig);
    assert_eq!(recv, RecvArm::Disarmed, "engagement: the first pipeline disarms the receive");
    assert!(queued > PENDING_LOW_WATER, "engagement: the pump holds the rest behind its head");
    assert!(rig.cells[0].plane.shared.node.conn_recv_disarms.get() > 0, "the disarm counted");
    arms
}

/// After the withdrawal: the receive disarmed with its queue at the count's
/// high water and no arm pushed; then the node drains the tail, and the pop
/// at both low waters re-arms it once.
fn withdrawn_then_rearmed(rig: &mut Rig, arms: usize) {
    let (recv, queued) = receive(rig);
    assert_eq!(rig.recv_arms(0, CLIENT), arms, "a receive armed with its queue at a high water");
    assert_eq!(withdrawn(rig), 1, "engagement: RESPOND read a due receive over the mark");
    assert!(queued >= PENDING_HIGH_WATER, "engagement: the tail refilled the queue: {queued}");
    assert_eq!(recv, RecvArm::Disarmed, "a withdrawn re-arm leaves the receive disarmed");
    for _ in 0..ROUNDS_MAX {
        if pongs(rig) == 2 * PINGS {
            break;
        }
        rig.rounds(1);
    }
    assert_eq!(pongs(rig), 2 * PINGS, "rearm-stalled: the tail drained");
    assert_eq!(receive(rig), (RecvArm::Armed, 0), "the next pop at low water re-arms it");
    assert_eq!(rig.recv_arms(0, CLIENT), arms + 1, "re-armed once");
}

/// Route one: with the loop's remote-first ordering, the head's reply wakes
/// the pump in the pass before PARSE, which drains the first pipeline to
/// both low waters, so the receive is due; PARSE then takes the tail, which
/// refills the queue past the count's high water, and the pump takes one
/// window of it and waits on the tail's own head before RESPOND reads the
/// receive.
#[test]
fn a_tail_parsed_after_a_remote_first_pop_withdraws_the_rearm() {
    let mut rig = Rig::remote_first(2);
    let head = rig.key_on(1, "rearm");
    let arms = disarmed_by_first(&mut rig, &head);
    rig.send(0, CLIENT, &pipeline(&head, PINGS));
    rig.rounds(1);
    withdrawn_then_rearmed(&mut rig, arms);
}

/// Route two: a `DEBUG SLEEP` near the first pipeline's end starts a stall in
/// the pass whose pops drain it to both low waters, so the receive is due
/// and RESPOND returns at once. The tail arrives during the stall and waits
/// in the inbox; at the stall's end PARSE takes it first, and the pump takes
/// one window of it and waits on its head before RESPOND reads the receive.
#[test]
fn a_tail_parsed_at_a_stalls_end_withdraws_the_rearm() {
    const AFTER_SLEEP: usize = 2 * PENDING_LOW_WATER;
    let mut rig = Rig::new(2);
    let head = rig.key_on(1, "rearm");
    rig.accept(0, CLIENT);
    let arms = rig.recv_arms(0, CLIENT);
    let mut first = pipeline(&head, PINGS - AFTER_SLEEP);
    first.extend_from_slice(&frame(&[b"DEBUG", b"SLEEP", b"1"]));
    for _ in 0..AFTER_SLEEP {
        first.extend_from_slice(&frame(&[b"PING"]));
    }
    rig.send(0, CLIENT, &first);
    rig.rounds(1);
    assert_eq!(receive(&rig).0, RecvArm::Disarmed, "engagement: the pipeline disarms");
    rig.rounds(1);
    let stalled = rig.cells[0].plane.shared.stall_until.get();
    assert!(stalled > rig.clock.now(), "engagement: DEBUG SLEEP stalls the cell");
    assert_eq!(receive(&rig), (RecvArm::RearmDue, 0), "engagement: the stalled pass's pops");
    rig.send(0, CLIENT, &pipeline(&head, PINGS));
    rig.rounds(1);
    assert!(!rig.cells[0].plane.inbox.is_empty(), "engagement: the tail waits in the inbox");
    rig.clock.advance(Nanos::from_secs(2));
    rig.rounds(1);
    withdrawn_then_rearmed(&mut rig, arms);
}
