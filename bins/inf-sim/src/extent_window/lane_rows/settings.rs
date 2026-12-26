//! A write that waits for the tail while `INF.NS SET` lowers the budget and the
//! threshold under it (ADR-0255 A2): the settings in force make its record long
//! (ADR-0257 D1), so it can never be placed as it was judged. The device
//! withholds the tier files' barriers, so nothing gives the tail room until a
//! row says so, and each row runs at the key's own cell and from another.

use super::*;

const NS: &[u8] = b"long";
/// An inline record under the first threshold, longer than the lowered budget's
/// ring takes.
pub(super) const LONG: usize = 5 << 19;
/// A record both budgets' rings take, for which the tail has no room.
pub(super) const FITS: usize = 600 << 10;
/// The same, at the lowered threshold and past it.
pub(super) const AT_THE_NEW: usize = 3 << 19;
const STALLED: &[u8] =
    b"-STALLED tiered write timed out waiting for flush progress (TAIL-STALL-TIMEOUT)\r\n";
/// The first settings, and the lowered ones.
pub(super) const HIGHER: [&[u8]; 4] = [b"MEM-BUDGET", b"7mb", b"BLOB-THRESHOLD", b"3mb"];
pub(super) const LOWER: [&[u8]; 4] = [b"MEM-BUDGET", b"3mb", b"BLOB-THRESHOLD", b"1mb"];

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
        let leg = ExtentWindowLeg::Peer;
        let shape =
            BootShape { mesh: leg.mesh(), receive_bytes: 512 << 10, ..BootShape::default() };
        let mut rig = Rig::with_segments(2, leg, 16 << 20, shape, EVERYSEC);
        let admin = rig.connect(OWNER);
        let [budget, high_budget, threshold, high_threshold] = HIGHER;
        let create: [&[u8]; 19] = [
            b"INF.NS",
            b"CREATE",
            NS,
            b"MODE",
            b"durable",
            b"FSYNC",
            EVERYSEC,
            budget,
            high_budget,
            b"MAINTAIN-SLICE",
            b"1mb",
            threshold,
            high_threshold,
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

    /// The first record below the tail leaves RAM, behind others the device now
    /// takes. Returns its key.
    fn make_first_cold(&mut self) -> Vec<u8> {
        let (key, hasher) = (owned("fill", 0), crate::harness::node_hasher(SEED));
        let is_cold = |rig: &Rig| {
            let ks = rig.node().plane(OWNER).keyspace();
            ks.tiered_namespaces().any(|(_, table)| {
                let found = table.lookup(&key, hasher.hash(&key), &[]);
                matches!(found, inf_store::TieredLookup::Cold(_))
            })
        };
        self.rig.withhold(None, None);
        for n in 0..64 {
            if is_cold(&self.rig) {
                return key;
            }
            let filler = owned("more", n);
            assert_eq!(self.rig.call(self.near, &[b"SET", &filler, &[b'm'; FITS]]), OK);
        }
        panic!("the key stayed in RAM");
    }

    /// The device withholds the tier files' barriers, and a client of its own
    /// writes until the tail has no room for a value of [`FITS`].
    fn stuff(&mut self) {
        self.rig.withhold(Some(is_tier_file), None);
        let filler = self.rig.connect(OWNER);
        assert_eq!(self.rig.call(filler, &[b"INF.NS", b"USE", NS]), OK);
        for n in 0..64 {
            let before = self.rig.owner_stalls();
            self.rig.send(filler, &[b"SET", &owned("stuff", n), &[b's'; FITS]]);
            self.rig.until("a reply or a wait", |rig| {
                rig.clients[filler].owed == 0 || rig.owner_stalls() > before
            });
            if self.rig.clients[filler].owed == 1 {
                return;
            }
            assert_eq!(self.rig.replies(filler), [OK]);
        }
        panic!("the tail took every value");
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
/// its own cell it goes the blob's way, on a pump it leaves for its lane. Its
/// value is in one extent, made once the tail has room for the reference,
/// however often it looked before.
#[test]
fn a_set_made_long_while_it_waits_is_judged_again() {
    for from in [OWNER, ORIGIN] {
        let mut full = Full::new(from);
        let (key, value) = (owned("k", 0), vec![b'l'; LONG]);
        full.park(&[b"SET", &key, &value]);
        assert_eq!(full.counts(), (0, 0), "from {from}: it waits as it was judged");
        full.set(&LOWER);
        let looks = full.rig.owner_stalls();
        full.rig.settle();
        assert!(full.rig.owner_stalls() > looks + 1, "VACUOUS: it looked for room no more");
        assert_eq!(full.rig.disk.names_where(is_extent).len(), 0, "from {from}: extents in vain");
        full.answers_ok();
        assert_eq!(full.counts(), (left(from), 1), "from {from}: lanes opened, extents made");
        assert_eq!(full.rig.disk.names_where(is_extent).len(), 1, "from {from}: extents left");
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

/// A write whose records the tail still takes keeps the threshold it began
/// with, though the one in force would give them extents: alone, and as an
/// `MSET`'s second pair while its first waits (ADR-0255 D2).
#[test]
fn a_write_the_tail_still_takes_keeps_its_threshold() {
    let (a, b) = (owned("a", 0), owned("b", 0));
    let (fits, past) = (vec![b's'; FITS], vec![b'n'; AT_THE_NEW]);
    let set: [&[u8]; 3] = [b"SET", &b, &past];
    let mset: [&[u8]; 5] = [b"MSET", &a, &fits, &b, &past];
    for from in [OWNER, ORIGIN] {
        for write in [&set[..], &mset[..]] {
            let mut full = Full::new(from);
            full.park(write);
            full.set(&LOWER);
            full.rig.settle();
            full.answers_ok();
            assert_eq!(full.counts(), (0, 0), "from {from}: lanes opened, extents made");
            assert!(full.get(&b) == bulk(&past), "from {from}: the write's value");
            full.rig.finish();
        }
    }
}

/// An `MSET` with none of its pairs applied is judged again whole, whichever
/// pair is long: the one that waits, or any after it, while the one that waits
/// still fits. Each ends with every pair.
#[test]
fn an_mset_made_long_before_its_first_pair_is_judged_again_whole() {
    let (long, fits) = (vec![b'l'; LONG], vec![b's'; FITS]);
    for from in [OWNER, ORIGIN] {
        for at in 0..3 {
            let mut full = Full::new(from);
            let keys = ["a", "b", "c"].map(|stem| owned(stem, 0));
            let value = |n: usize| if n == at { &long } else { &fits };
            let mut mset: Vec<&[u8]> = vec![b"MSET"];
            keys.iter().enumerate().for_each(|(n, key)| mset.extend([&key[..], value(n)]));
            full.park(&mset);
            full.set(&LOWER);
            full.rig.settle();
            assert_eq!(full.counts().0, left(from), "from {from}: it waits as it was judged");
            full.answers_ok();
            for (n, key) in keys.iter().enumerate() {
                assert!(full.get(key) == bulk(value(n)), "from {from}: pair {n}, long at {at}");
            }
            full.rig.finish();
        }
    }
}

/// A write judged again waits its whole `TAIL-STALL-TIMEOUT` anew, at its own
/// cell as in the lane that one on a pump leaves for (ADR-0255 A2).
#[test]
fn a_write_judged_again_times_its_wait_anew() {
    const TIMEOUT: u64 = 1_000_000_000;
    let value = vec![b'l'; LONG];
    for from in [OWNER, ORIGIN] {
        let mut full = Full::new(from);
        full.set(&[b"TAIL-STALL-TIMEOUT", b"1000"]);
        let began = full.rig.clock.now().0;
        full.park(&[b"SET", &owned("k", 0), &value]);
        while full.rig.clock.now().0 < began + TIMEOUT * 3 / 4 {
            full.rig.step();
        }
        assert_eq!(full.rig.clients[full.client].owed, 1, "VACUOUS: the write has ended");
        let since = full.rig.clock.now().0;
        full.set(&LOWER);
        full.rig.drain();
        let waited = full.rig.clock.now().0 - since;
        assert_eq!(full.rig.replies(full.client), [STALLED], "from {from}");
        assert!((TIMEOUT..TIMEOUT * 5 / 4).contains(&waited), "from {from}: {waited} ns");
        assert_eq!(full.rig.disk.names_where(is_extent).len(), 0, "from {from}: extents in vain");
        full.rig.withhold(None, None);
        full.rig.finish();
    }
}

/// The same where the settings move while the first pair waits for a cold read
/// of its key, and where a shadow write, which reads nothing, waits for the
/// tail: each may take effect in the step that wakes it.
#[test]
fn an_mset_is_judged_whole_in_the_step_of_its_first_effect() {
    let (long, fits) = (vec![b'l'; LONG], vec![b's'; FITS]);
    for from in [OWNER, ORIGIN] {
        for shadow in [false, true] {
            let mut full = Full::new(from);
            let (a, b) = (full.make_first_cold(), owned("b", 0));
            if shadow {
                let yes: [&[u8]; 4] = [b"CONFIG", b"SET", b"tiered-shadow-overwrite", b"yes"];
                assert_eq!(full.rig.call(full.admin, &yes), OK);
                full.stuff();
                full.park(&[b"MSET", &a, &fits, &b, &long]);
            } else {
                full.rig.withhold(None, Some(is_tier_file));
                full.rig.send(full.client, &[b"MSET", &a, &fits, &b, &long]);
                full.rig.settle();
                assert_eq!(full.rig.clients[full.client].owed, 1, "VACUOUS: no cold read");
            }
            full.set(&LOWER);
            full.answers_ok();
            assert_eq!(full.counts().0, left(from), "from {from}: the lanes it opened");
            assert!(full.get(&a) == bulk(&fits), "from {from}: the first pair");
            assert!(full.get(&b) == bulk(&long), "from {from}: the second pair");
            full.rig.finish();
        }
    }
}

/// A write judged again leaves its pump as one that began now would. A `SET`,
/// whose arguments size it, is never refused, whatever lanes stand; an `APPEND`,
/// which only the owner sizes, is one of the lanes such writes may hold open for
/// its origin, and past them it is refused, untouched (ADR-0255 D3).
#[test]
fn a_write_made_long_beside_the_judged_lanes_is_judged_as_one_that_begins() {
    let (old, value) = (vec![b'f'; LONG], vec![b'l'; LONG]);
    let (k, filled) = (owned("k", 0), owned("fill", 0));
    let appended = [&old[..], b"+"].concat();
    let length = format!(":{}\r\n", LONG + 1).into_bytes();
    let set: [&[u8]; 3] = [b"SET", &k, &value];
    let append: [&[u8]; 3] = [b"APPEND", &filled, b"+"];
    for (count, write, reply, now) in [
        (JUDGED_LANES, &set, OK, &value),
        (JUDGED_LANES - 1, &append, &length[..], &appended),
        (JUDGED_LANES, &append, REFUSED, &old),
    ] {
        let mut full = Full::new(ORIGIN);
        let users = full.rig.users(ORIGIN, count);
        let keys: Vec<Vec<u8>> = (0..count).map(|n| owned("a", n)).collect();
        for (&user, key) in users.iter().zip(&keys) {
            assert_eq!(full.rig.call(user, &[b"SET", key, &blob(b'a')]), OK);
        }
        full.rig.withhold(Some(is_tier_file), Some(is_extent));
        let blobs = full.counts().0;
        for (&user, key) in users.iter().zip(&keys) {
            full.rig.send(user, &[b"APPEND", key, b"+"]);
            full.rig.step();
        }
        full.rig.settle();
        let before = full.counts().0;
        assert_eq!(before - blobs, count as u64, "VACUOUS: the judged lanes do not stand");
        full.park(write);
        full.set(&LOWER);
        full.rig.settle();
        let opened = u64::from(reply != REFUSED);
        assert_eq!(full.counts().0 - before, opened, "beside {count} lanes: one more");
        full.rig.withhold(None, None);
        full.rig.drain();
        let replies = full.rig.replies(full.client);
        assert_eq!(replies, [reply], "beside {count} lanes");
        assert!(full.get(write[1]) == bulk(now), "beside {count} lanes: the key");
        users.iter().for_each(|&user| drop(full.rig.replies(user)));
        full.rig.finish();
    }
}

/// An `MSET` whose first pair is applied is not judged again: its second pair,
/// long now, answers at once what it answers when its wait runs out, with the
/// first pair kept, and it never leaves its pump. The client's next try is
/// judged whole under the settings in force.
#[test]
fn an_mset_made_long_past_its_first_pair_ends_as_its_wait_would() {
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

/// Every write whose reply or condition comes from the old record, made long
/// while it waits: it is judged again from its start, so its reply is of the one
/// time that it took effect, its key has one record, and it is served once.
#[test]
fn a_write_that_asks_its_old_record_is_judged_again_whole() {
    let (filled, absent) = (owned("fill", 0), owned("k", 0));
    let (old, value) = (vec![b'f'; LONG], vec![b'l'; LONG]);
    let offset = LONG.to_string().into_bytes();
    let longer = [&old[..], b"end"].concat();
    let length = format!(":{}\r\n", LONG + 3).into_bytes();
    type Row<'a> = (&'a [&'a [u8]], &'a [u8], &'a [u8], i64);
    let rows: [Row<'_>; 5] = [
        (&[b"SETNX", &absent, &value], b":1\r\n", &value, 4),
        (&[b"SET", &absent, &value, b"NX"], OK, &value, 4),
        (&[b"SET", &filled, &value, b"XX", b"GET"], &bulk(&old), &value, 3),
        (&[b"GETSET", &filled, &value], &bulk(&old), &value, 3),
        (&[b"SETRANGE", &filled, &offset, b"end"], &length, &longer, 3),
    ];
    for from in [OWNER, ORIGIN] {
        for (write, reply, now, keys) in rows {
            let name = String::from_utf8_lossy(write[0]);
            let mut full = Full::new(from);
            full.rig.observer.arm_feed();
            full.park(write);
            full.set(&LOWER);
            full.rig.settle();
            assert_eq!(full.counts().0, left(from), "{name} from {from}: the lanes it opened");
            full.rig.withhold(None, None);
            full.rig.drain();
            assert!(full.rig.replies(full.client) == [reply], "{name} from {from}: its reply");
            let served = full.rig.observer.take_applied();
            let served = served.iter().filter(|applied| applied.argv[0] == write[0]).count();
            assert_eq!(served, 1, "{name} from {from}: times it was served");
            assert!(full.get(write[1]) == bulk(now), "{name} from {from}: the value");
            let count = format!(":{keys}\r\n").into_bytes();
            assert_eq!(full.rig.call(full.near, &[b"DBSIZE"]), count, "{name} from {from}");
            full.rig.finish();
        }
    }
}

/// A shadow write, which reads nothing of the cold record it overwrites, is made
/// long while it waits for the tail: judged again it is a blob write, which
/// displaces that record, and no ticket is left open for it.
#[test]
fn a_shadow_write_made_long_is_judged_again() {
    let value = vec![b'l'; LONG];
    for from in [OWNER, ORIGIN] {
        let mut full = Full::new(from);
        let key = full.make_first_cold();
        let yes: [&[u8]; 4] = [b"CONFIG", b"SET", b"tiered-shadow-overwrite", b"yes"];
        assert_eq!(full.rig.call(full.admin, &yes), OK);
        full.stuff();
        full.park(&[b"SET", &key, &value]);
        full.set(&LOWER);
        full.answers_ok();
        assert_eq!(full.counts().0, left(from), "from {from}: the lanes it opened");
        assert!(full.get(&key) == bulk(&value), "from {from}: the write's value");
        let names = ["fill", "more", "stuff"].map(|name| (0..64).map(move |n| owned(name, n)));
        let names: Vec<Vec<u8>> = names.into_iter().flatten().collect();
        let exists: Vec<&[u8]> =
            [&b"EXISTS"[..]].into_iter().chain(names.iter().map(Vec::as_slice)).collect();
        let keys = full.rig.call(full.near, &exists);
        assert_eq!(full.rig.call(full.near, &[b"DBSIZE"]), keys, "from {from}: a record a key");
        full.rig.finish();
    }
}

/// An `MSET` that left its pump by its first value waits in its lane for a unit
/// of the extent window while its second pair turns long. It is judged again
/// there, or at its own cell, with the turn it was given, and ends with both.
#[test]
fn an_mset_that_waits_for_a_unit_is_judged_again_where_it_runs() {
    let (first, long) = (vec![b'b'; 3 << 20], vec![b'l'; LONG]);
    for from in [OWNER, ORIGIN] {
        let mut full = Full::new(from);
        let writers = full.rig.users(OWNER, WINDOW_ENTRIES);
        full.rig.withhold(Some(|path| is_tier_file(path) || is_extent(path)), None);
        for (n, &writer) in writers.iter().enumerate() {
            full.rig.send(writer, &[b"SET", &owned("w", n), &blob(b'w')]);
        }
        full.rig.settle();
        let units = WINDOW_ENTRIES as u64;
        assert_eq!(full.counts(), (0, units), "VACUOUS: a unit is free");
        let (a, b) = (owned("a", 0), owned("b", 0));
        full.rig.send(full.client, &[b"MSET", &a, &first, &b, &long]);
        full.rig.settle();
        assert_eq!(full.counts(), (left(from), units), "from {from}: it waits for a unit");
        full.set(&LOWER);
        let looks = full.rig.owner_stalls();
        full.rig.withhold(Some(is_tier_file), None);
        full.rig.until("VACUOUS: the MSET to wait for its reference's room", |rig| {
            rig.owner_stalls() > looks
        });
        full.answers_ok();
        assert_eq!(full.counts(), (left(from), units + 2), "from {from}: lanes, extents made");
        assert!(full.get(&a) == bulk(&first), "from {from}: the first pair");
        assert!(full.get(&b) == bulk(&long), "from {from}: the second pair");
        full.rig.finish();
    }
}

/// A client that leaves while its write waits to be judged again, or once it was
/// and waits for its reference's room, leaves a write that runs to its end, as
/// every command read before the close does.
#[test]
fn a_write_judged_again_runs_though_its_client_left() {
    let (key, value) = (owned("k", 0), vec![b'l'; LONG]);
    for from in [OWNER, ORIGIN] {
        for end in ["half-close", "reset", "kill"] {
            for judged in [false, true] {
                let mut full = Full::new(from);
                let id = full.rig.call(full.client, &[b"CLIENT", b"ID"]);
                full.park(&[b"SET", &key, &value]);
                if judged {
                    full.set(&LOWER);
                    full.rig.settle();
                }
                let Client { cell, fd, .. } = full.rig.clients[full.client];
                match end {
                    "half-close" => full.rig.node().nets[cell].borrow_mut().client_close(fd),
                    "reset" => full.rig.node().nets[cell].borrow_mut().client_reset(fd),
                    _ => {
                        let killer = full.rig.connect(cell);
                        let kill: [&[u8]; 4] = [b"CLIENT", b"KILL", b"ID", &id[1..id.len() - 2]];
                        assert_eq!(full.rig.call(killer, &kill), b":1\r\n");
                    }
                }
                full.rig.clients[full.client].owed = 0;
                full.rig.settle();
                if !judged {
                    full.set(&LOWER);
                    full.rig.settle();
                }
                full.rig.withhold(None, None);
                full.rig.until("the write of a client that left", |rig| {
                    rig.owner(|node| node.blob_extents_made.get()) > 0
                });
                assert!(full.get(&key) == bulk(&value), "{end} from {from}: the write's value");
                assert_eq!(full.counts(), (left(from), 1), "{end} from {from}: lanes, extents");
                full.rig.finish();
            }
        }
    }
}

/// A stop waits for a write judged again as for any other: its client has the
/// reply, and the next life the value. The budget is raised before it ends, by
/// less than gives the write room, for a boot refuses the records that the
/// lowered one made long (ADR-0257 D2).
#[test]
fn a_stop_waits_for_a_write_judged_again() {
    let (key, value) = (owned("k", 0), vec![b'l'; LONG]);
    for from in [OWNER, ORIGIN] {
        let mut full = Full::new(from);
        full.park(&[b"SET", &key, &value]);
        full.set(&LOWER);
        full.rig.settle();
        full.set(&[b"MEM-BUDGET", b"4mb"]);
        full.rig.settle();
        assert_eq!(full.rig.clients[full.client].owed, 1, "VACUOUS: the write has ended");
        full.rig.withhold(None, None);
        full.rig.stop();
        assert_eq!(full.rig.replies(full.client), [OK], "from {from}");
        assert_eq!(full.rig.disk.names_where(is_extent).len(), 1, "from {from}: extents left");
        full.rig.clients.clear();
        full.rig.boot();
        full.near = full.rig.connect(OWNER);
        assert_eq!(full.rig.call(full.near, &[b"INF.NS", b"USE", NS]), OK);
        assert!(full.get(&key) == bulk(&value), "from {from}: the value after a boot");
        full.rig.finish();
    }
}

/// Its namespace dropped while it waits for its reference's room, a write judged
/// again answers that and leaves no extent.
#[test]
fn a_write_judged_again_in_a_dropped_namespace_answers_the_drop() {
    const DROPPED: &[u8] = b"-ERR the selected namespace was dropped (INF.NS USE again)\r\n";
    for from in [OWNER, ORIGIN] {
        let mut full = Full::new(from);
        full.park(&[b"SET", &owned("k", 0), &[b'l'; LONG]]);
        full.set(&LOWER);
        full.rig.settle();
        assert_eq!(full.counts().0, left(from), "from {from}: it waits as it was judged");
        full.rig.send(full.admin, &[b"INF.NS", b"DROP", NS]);
        full.rig.withhold(None, None);
        full.rig.drain();
        assert_eq!(full.rig.replies(full.client), [DROPPED], "from {from}");
        assert_eq!(full.rig.replies(full.admin), [OK], "from {from}");
        assert_eq!(full.rig.disk.names_where(is_extent).len(), 0, "from {from}: extents left");
        full.rig.finish();
    }
}

/// A blob write past what its namespace's disk budget has left is refused with
/// no extent made, at every try and at once, though the tail has no room for its
/// reference either; and it is taken once the budget is raised.
#[test]
fn a_blob_write_over_the_disk_budget_makes_no_extent() {
    let (key, value) = (owned("k", 0), vec![b'v'; 5 << 20]);
    let refused = b"-DISKFULL tiered namespace disk budget exhausted";
    for from in [OWNER, ORIGIN] {
        for settings in [&HIGHER, &LOWER] {
            let mut full = Full::new(from);
            full.set(&[&settings[..], &[b"DISK-BUDGET", b"12mb"]].concat());
            let looks = full.rig.owner_stalls();
            for _ in 0..3 {
                full.rig.settle();
                let reply = full.rig.call(full.client, &[b"SET", &key, &value]);
                assert!(reply.starts_with(refused), "{}", String::from_utf8_lossy(&reply));
            }
            assert_eq!(full.rig.owner_stalls(), looks, "from {from}: it waited for room");
            let files = full.rig.disk.names_where(is_extent).len();
            assert_eq!((full.counts().1, files), (0, 0), "from {from}: extents in vain");
            full.set(&[b"DISK-BUDGET", b"64mb"]);
            full.rig.withhold(None, None);
            assert_eq!(full.rig.call(full.client, &[b"SET", &key, &value]), OK, "from {from}");
            assert!(full.get(&key) == bulk(&value), "from {from}: the write's value");
            full.rig.finish();
        }
    }
}
