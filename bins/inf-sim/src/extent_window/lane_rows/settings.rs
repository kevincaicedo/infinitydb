//! A write that waits for the tail while `INF.NS SET` lowers the budget and the
//! threshold under it (ADR-0255 A2): the settings in force make its record long
//! (ADR-0257 D1), so it can never be placed as it was judged. The device
//! withholds the tier files' barriers, so nothing gives the tail room until a
//! row says so, and each row runs at the key's own cell and from another.

use super::*;

const NS: &[u8] = b"long";
/// An inline record under the first threshold, longer than the lowered budget's
/// ring takes.
const LONG: usize = 5 << 19;
/// A record both budgets' rings take, for which the tail has no room.
const FITS: usize = 600 << 10;
const STALLED: &[u8] =
    b"-STALLED tiered write timed out waiting for flush progress (TAIL-STALL-TIMEOUT)\r\n";
const LOWER: [&[u8]; 4] = [b"MEM-BUDGET", b"3mb", b"BLOB-THRESHOLD", b"1mb"];

/// A node whose tail has 512 KiB before the ring's top and nothing after it.
struct Full {
    rig: Rig,
    admin: usize,
    /// The connection whose write waits.
    client: usize,
    /// One of the owner's cell, which no pump stands before.
    near: usize,
}

impl Full {
    fn new(from: usize) -> Full {
        let shape = BootShape { receive_bytes: 512 << 10, ..BootShape::default() };
        let mut rig = Rig::with_segments(2, 16 << 20, shape);
        let admin = rig.connect(OWNER);
        let create: [&[u8]; 19] = [
            b"INF.NS",
            b"CREATE",
            NS,
            b"MODE",
            b"durable",
            b"FSYNC",
            EVERYSEC,
            b"MEM-BUDGET",
            b"7mb",
            b"MAINTAIN-SLICE",
            b"1mb",
            b"BLOB-THRESHOLD",
            b"3mb",
            b"TAIL-STALL-TIMEOUT",
            b"60000",
            b"TIER-IO-MODE",
            b"buffered",
            b"MUTABLE-FRACTION",
            b"100",
        ];
        assert_eq!(rig.call(admin, &create), OK);
        let [client, near] = [from, OWNER].map(|cell| {
            let user = rig.connect(cell);
            assert_eq!(rig.call(user, &[b"INF.NS", b"USE", NS]), OK);
            user
        });
        rig.withhold(Some(is_tier_file), None);
        for n in 0..3 {
            assert_eq!(rig.call(near, &[b"SET", &owned("fill", n), &[b'f'; LONG]]), OK);
        }
        Full { rig, admin, client, near }
    }

    fn set(&mut self, keys: &[&[u8]]) {
        let named: [&[u8]; 3] = [b"INF.NS", b"SET", NS];
        let set = [&named[..], keys].concat();
        assert_eq!(self.rig.call(self.admin, &set), OK);
    }

    /// Sends the write and returns once the tail refused it room.
    fn park(&mut self, argv: &[&[u8]]) {
        let before = self.rig.owner_stalls();
        self.rig.send(self.client, argv);
        self.rig
            .until("VACUOUS: the write to wait for the tail", |rig| rig.owner_stalls() > before);
        self.rig.settle();
        assert_eq!(self.rig.clients[self.client].owed, 1, "VACUOUS: the write has ended");
    }

    /// Lanes opened at the owner and extents made there.
    fn counts(&self) -> (u64, u64) {
        let made = self.rig.owner(|node| node.blob_extents_made.get());
        (self.rig.owner(|node| node.blob_lanes_opened.get()), made)
    }

    fn get(&mut self, key: &[u8]) -> Vec<u8> {
        self.rig.call(self.near, &[b"GET", key])
    }

    /// The device answers, and the write its client is owed ends with `+OK`.
    fn answers_ok(&mut self) {
        self.rig.withhold(None, None);
        self.rig.drain();
        assert_eq!(self.rig.replies(self.client), [OK]);
    }
}

/// How many lanes a command that left its pump opened: none at its own cell.
fn left(from: usize) -> u64 {
    u64::from(from == ORIGIN)
}

/// A `SET` that nothing gives room is judged again once its record is long: at
/// its own cell it goes the blob's way, on a pump it leaves for its lane.
#[test]
fn a_set_made_long_while_it_waits_is_judged_again() {
    for from in [OWNER, ORIGIN] {
        let mut full = Full::new(from);
        let (key, value) = (owned("k", 0), vec![b'l'; LONG]);
        full.park(&[b"SET", &key, &value]);
        assert_eq!(full.counts(), (0, 0), "from {from}: it waits as it was judged");
        full.set(&LOWER);
        full.answers_ok();
        assert_eq!(full.counts().0, left(from), "from {from}: the lanes it opened");
        assert!(full.counts().1 > 0, "from {from}: its value is in no extent");
        assert!(full.get(&key) == bulk(&value), "from {from}: the write's value");
        full.rig.finish();
    }
}

/// The same of a write that only the owner sizes.
#[test]
fn an_append_made_long_while_it_waits_is_judged_again() {
    for from in [OWNER, ORIGIN] {
        let mut full = Full::new(from);
        let key = owned("fill", 0);
        full.park(&[b"APPEND", &key, b"end"]);
        full.set(&LOWER);
        full.rig.withhold(None, None);
        full.rig.drain();
        let length = format!(":{}\r\n", LONG + 3).into_bytes();
        assert_eq!(full.rig.replies(full.client), [length], "from {from}");
        assert_eq!(full.counts().0, left(from), "from {from}: the lanes it opened");
        let value = [&[b'f'; LONG][..], b"end"].concat();
        assert!(full.get(&key) == bulk(&value), "from {from}: the write's value");
        full.rig.finish();
    }
}

/// An `MSET` with none of its pairs applied is judged again whole, whichever
/// pair is long: the one that waits, or one after it, while the one that waits
/// still fits. Each ends with every pair.
#[test]
fn an_mset_made_long_before_its_first_pair_is_judged_again_whole() {
    let (long, fits) = (vec![b'l'; LONG], vec![b's'; FITS]);
    for from in [OWNER, ORIGIN] {
        for [first, second] in [[&long, &fits], [&fits, &long]] {
            let mut full = Full::new(from);
            let (a, b) = (owned("a", 0), owned("b", 0));
            full.park(&[b"MSET", &a, first, &b, second]);
            full.set(&LOWER);
            full.rig.settle();
            assert_eq!(full.counts().0, left(from), "from {from}: it waits as it was judged");
            full.answers_ok();
            assert!(full.get(&a) == bulk(first), "from {from}: the first pair");
            assert!(full.get(&b) == bulk(second), "from {from}: the second pair");
            full.rig.finish();
        }
    }
}

/// An `MSET` whose first pair is applied is not judged again: its second pair,
/// long now, answers at once what it answers when its wait runs out, with the
/// first pair kept, and it never leaves its pump. The client's next try is
/// judged whole under the settings in force.
#[test]
fn an_mset_made_long_past_its_first_pair_ends_as_its_wait_would() {
    // nextest-clock: provokes the stall of a write that nothing gives room
    let run_out: [&[u8]; 2] = [b"TAIL-STALL-TIMEOUT", b"1"];
    for from in [OWNER, ORIGIN] {
        for ends in [&run_out[..], &LOWER[..]] {
            let mut full = Full::new(from);
            let (a, b, value) = (owned("a", 0), owned("b", 0), vec![b'l'; LONG]);
            let mset: [&[u8]; 5] = [b"MSET", &a, b"1", &b, &value];
            full.park(&mset);
            assert_eq!(full.get(&a), bulk(b"1"), "VACUOUS: the first pair is not applied");
            full.set(ends);
            let since = full.rig.clock.now().0;
            full.rig.drain();
            assert_eq!(full.rig.replies(full.client), [STALLED], "from {from}");
            let waited = full.rig.clock.now().0 - since;
            assert!(waited < 1_000_000_000, "from {from}: it waited {waited} ns for its timeout");
            assert_eq!(full.counts(), (0, 0), "from {from}: lanes opened and extents made");
            assert_eq!(full.get(&a), bulk(b"1"), "from {from}: the first pair");
            assert_eq!(full.get(&b), b"$-1\r\n", "from {from}: the second pair");
            full.set(&[&LOWER[..], &[b"TAIL-STALL-TIMEOUT", b"60000"]].concat());
            full.rig.withhold(None, None);
            assert_eq!(full.rig.call(full.client, &mset), OK, "from {from}: the next try");
            assert!(full.get(&b) == bulk(&value), "from {from}: the next try's value");
            full.rig.finish();
        }
    }
}
