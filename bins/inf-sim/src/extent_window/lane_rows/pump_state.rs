//! A pump's state is its own to write: a command that waits for staging room
//! in a lane says nothing of its origin's pump.

use super::*;

/// One connection pipelines a read of an extent, which opens its lane, and a
/// `COPY` that a tiered namespace refuses only past the staging check, so it
/// waits for staging room in the lane. Its origin's pump has parked idle
/// meanwhile, and is still woken for the origin's next command.
#[test]
fn a_wait_for_room_in_a_lane_leaves_its_origins_pump_alone() {
    let mut rig = Rig::new(2, EVERYSEC, b"4kb", None);
    let near = rig.users(OWNER, 1_000);
    let (held, small, long) = (owned("held", 0), owned("k", 0), owned(&"k".repeat(400), 0));
    assert_eq!(rig.call(near[0], &[b"SET", &held, &blob(b'h')]), OK);
    let [client, other] = rig.users(ORIGIN, 2)[..] else { unreachable!("two users") };
    let room = |rig: &Rig| pump_stands_for_room(rig.node(), ORIGIN, &small);

    rig.withhold(Some(|_: &Path| true), Some(is_extent));
    rig.send(client, &[b"GET", &held]);
    rig.send(client, &[b"COPY", &long, &long]);
    rig.settle();
    assert_eq!((rig.clients[client].owed, rig.sent()), (2, 2), "VACUOUS: no lane holds both");
    // Writes of the owner's own cell, which stand on no pump: once one of a byte
    // waits too, the staging has no room for the COPY's keys.
    let mut fills = near.iter().enumerate();
    for len in [3_000, 300, 1] {
        let full = fills.any(|(n, &writer)| {
            rig.send(writer, &[b"SET", &owned("fill", n), &vec![b'f'; len]]);
            rig.settle();
            rig.clients[writer].owed > 0
        });
        assert!(full, "VACUOUS: the staging was never full for {len} bytes");
    }
    rig.withhold(Some(|_: &Path| true), None);
    rig.until("the held read", |rig| rig.clients[client].owed == 1);
    rig.settle();
    assert_eq!(rig.clients[client].owed, 1, "VACUOUS: the COPY met no full staging");
    let said = room(&rig);
    rig.withhold(None, None);
    rig.until("the COPY", |rig| rig.clients[client].owed == 0);
    rig.send(other, &[b"SET", &small, b"1"]);
    rig.until("pump-never-woken", |rig| rig.clients[other].owed == 0);
    assert!(!said, "a lane's wait was said of the pump");
    assert_eq!(rig.replies(other), [OK]);
    rig.drain();
    rig.finish();
}
