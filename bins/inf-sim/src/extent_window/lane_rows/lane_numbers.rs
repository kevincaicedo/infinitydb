//! Two connections of one lane number, 32,768 apart at their cell, on two
//! namespaces: what one has in the other's lane keeps its order.

use super::*;

/// The files of the clients' own cell.
fn of_origin(path: &Path) -> bool {
    path.components().any(|part| part.as_os_str() == "shard-1")
}

/// A flat durable write that queued behind its origin's pump joins the lane its
/// number has open. The same connection's next write to that cell, which left
/// late behind a local one that waited for staging room, finds the pump idle:
/// it goes the same way and not past the first, so the key keeps its value.
#[test]
fn a_flat_write_behind_its_own_in_a_lane_keeps_its_order() {
    const NUMBERS: usize = 1 << 15;
    const FILLS: usize = 1_000;
    const FLAT: &[u8] = b"flat";
    let mut rig = Rig::new(2, EVERYSEC, b"4kb", Some(2 * (NUMBERS + FILLS + 8) as u32));
    let setup = rig.connect(OWNER);
    let create: [&[u8]; 7] =
        [b"INF.NS", b"CREATE", FLAT, b"MODE", b"durable", b"FSYNC", b"everysec"];
    assert_eq!(rig.call(setup, &create), OK);
    let near = rig.users(OWNER, 1)[0];
    let (held, cold, a) = (owned("held", 0), owned("cold", 0), owned("a", 0));
    assert_eq!(rig.call(near, &[b"SET", &held, &blob(b'h')]), OK);
    assert_eq!(rig.call(near, &[b"SET", &cold, b"old"]), OK);
    rig.make_cold(near, std::slice::from_ref(&cold));

    // The clients' own cell has no staging room for the local write below. Its
    // writers come first: a step costs by the clients there are.
    rig.withhold(Some(of_origin), None);
    let writers = rig.users(ORIGIN, FILLS);
    let mut fills = writers.iter().enumerate();
    for len in [3_900, 300, 1] {
        let full = fills.any(|(n, &writer)| {
            rig.send(writer, &[b"SET", &owned_by(2, ORIGIN, "fill", n), &vec![b'f'; len]]);
            rig.settle();
            rig.clients[writer].owed > 0
        });
        assert!(full, "VACUOUS: the staging was never full for {len} bytes");
    }
    let users = rig.users(ORIGIN, NUMBERS + 1);
    let (first, reader, twin) = (users[0], users[1], users[NUMBERS]);
    assert_eq!(rig.call(twin, &[b"INF.NS", b"USE", FLAT]), OK);

    // The lane of the number, and the pump behind a cold read.
    rig.withhold(Some(of_origin), Some(|_: &Path| true));
    rig.send(first, &[b"GET", &held]);
    rig.settle();
    rig.send(reader, &[b"GET", &cold]);
    rig.settle();
    rig.send(twin, &[b"SET", &a, b"1"]);
    rig.send(twin, &[b"SET", &owned_by(2, ORIGIN, "local", 0), &[b'l'; 400]]);
    rig.send(twin, &[b"SET", &a, b"2"]);
    rig.settle();
    assert_eq!(rig.sent(), 3, "VACUOUS: the later write did not wait at its origin");
    // The first write joins the lane, the pump goes idle, the later one leaves.
    rig.withhold(Some(of_origin), Some(is_extent));
    rig.until("the pump's cold read", |rig| rig.clients[reader].owed == 0);
    rig.settle();
    assert_eq!(rig.sent(), 2, "VACUOUS: the first write is in no lane");
    rig.withhold(None, Some(is_extent));
    rig.settle();
    assert_eq!(rig.clients[first].owed, 1, "VACUOUS: the lane has closed");
    rig.withhold(None, None);
    rig.drain();
    assert_eq!(rig.replies(twin), [OK, OK, OK]);
    assert_eq!(rig.call(twin, &[b"GET", &a]), bulk(b"2"), "later-write-lost");
    rig.finish();
}
