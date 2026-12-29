//! What clients of one cell read while commands of theirs wait for an extent
//! at another (ADR-0255 D1 to D3, D6): a connection's order, the turns of the
//! lane tasks, the lanes an origin may open, and the verdicts of `always`
//! writes. Two cells over the shipped mesh; every key is cell 0's.
//!
//! The device withholds what a test names, so each test states where a
//! command waits, and reads the wire.

#[cfg(test)]
mod model;

use super::*;
use crate::durable::late_write::pump_stands_for_room;
use crate::durable::{BootShape, SimPlane, boot_shaped, is_tier_file};
use inf_foundation::CellId;
use inf_server::StopPhase;
use inf_store::SlotRouter;

mod account;
mod cold_writes;
mod full_device;
mod full_in_place;
mod held_head;
mod lane_numbers;
mod origin;
mod own_order;
mod pump_state;
mod room_waits;
mod settings;
mod still_device;
mod thin_copy;
mod walk;
mod walk_cut;
mod walk_room;

const SEED: u64 = 0xC0_FFEE;
/// The cell that owns every key, and the one most clients are on.
const OWNER: usize = 0;
const ORIGIN: usize = 1;
const OK: &[u8] = b"+OK\r\n";
const EVERYSEC: &[u8] = b"everysec";
const ALWAYS: &[u8] = b"always";
/// Steps after which a burst has arrived, crossed and met what holds it.
const SETTLE_STEPS: usize = 24;
/// The simulated node's receive buffer.
const RECEIVE: usize = 1024;
/// Lanes an origin's `APPEND`s and `SETRANGE`s may hold open (ADR-0255 D3).
const JUDGED_LANES: usize = 128;
/// The refusal past them.
const REFUSED: &[u8] = b"-TRYAGAIN too many blob writes wait at this key's cell\r\n";

type Named = fn(&Path) -> bool;

/// One client and the replies it has read and not yet handed to its test.
struct Client {
    cell: usize,
    fd: std::os::fd::RawFd,
    rx: Vec<u8>,
    owed: usize,
    replies: Vec<Vec<u8>>,
    /// It reads what it is sent; one that does not keeps its replies in its
    /// connection's output.
    reads: bool,
}

/// A node, its instruments and its clients.
struct Rig {
    node: Option<Node>,
    rng: SplitMix64,
    clock: Rc<VirtualClock>,
    disk: SimDisk,
    observer: TraceObserver,
    harness: DurableScenario,
    shape: BootShape,
    clients: Vec<Client>,
}

impl Rig {
    /// A node of `cells` with the tiered namespace of `fsync` and `threshold`.
    fn new(cells: u16, fsync: &[u8], threshold: &[u8], maxclients: Option<u32>) -> Rig {
        let leg = if cells > 1 { ExtentWindowLeg::Peer } else { ExtentWindowLeg::Burst };
        let shape = BootShape { mesh: leg.mesh(), maxclients, ..BootShape::default() };
        Rig::of_cells(cells, leg, shape, fsync, threshold)
    }

    /// The same of a leg's cells, booted as `shape` says.
    fn shaped(leg: ExtentWindowLeg, shape: BootShape, fsync: &[u8], threshold: &[u8]) -> Rig {
        Rig::of_cells(leg.cells(), leg, shape, fsync, threshold)
    }

    /// The same of `cells`, whatever the leg has.
    fn of_cells(
        cells: u16,
        leg: ExtentWindowLeg,
        shape: BootShape,
        fsync: &[u8],
        threshold: &[u8],
    ) -> Rig {
        let mut harness = ExtentWindowScenario::m4_extent_window(SEED, leg).harness();
        harness.cells = cells;
        Rig::over(harness, shape, fsync, threshold)
    }

    /// The same of `cells` whose log's segments are `segment` bytes long.
    fn with_segments(
        cells: u16,
        leg: ExtentWindowLeg,
        segment: u32,
        shape: BootShape,
        fsync: &[u8],
    ) -> Rig {
        let mut harness = ExtentWindowScenario::m4_extent_window(SEED, leg).harness();
        (harness.cells, harness.segment_bytes) = (cells, segment);
        Rig::over(harness, shape, fsync, b"4kb")
    }

    /// Two cells whose cold queue reads `depth` at once.
    fn with_read_depth(fsync: &[u8], depth: &[u8]) -> Rig {
        let leg = ExtentWindowLeg::Peer;
        let shape = BootShape { mesh: leg.mesh(), ..BootShape::default() };
        let harness = ExtentWindowScenario::m4_extent_window(SEED, leg).harness();
        Rig::over_with(harness, shape, fsync, b"4kb", &[b"COLD-READ-QD", depth])
    }

    fn over(harness: DurableScenario, shape: BootShape, fsync: &[u8], threshold: &[u8]) -> Rig {
        Rig::over_with(harness, shape, fsync, threshold, &[])
    }

    /// The same, whose namespace has the settings `more` too.
    fn over_with(
        harness: DurableScenario,
        shape: BootShape,
        fsync: &[u8],
        threshold: &[u8],
        more: &[&[u8]],
    ) -> Rig {
        let clock = Rc::new(VirtualClock::new(Nanos(1)));
        let disk = build_disk(SEED, harness.stall.as_ref());
        let (observer, rng) = (TraceObserver::default(), SplitMix64::new(SEED ^ 0x1A7E));
        let clients = Vec::new();
        let mut rig = Rig { node: None, rng, clock, disk, observer, harness, shape, clients };
        rig.boot();
        let setup = rig.connect(OWNER);
        let create: [&[u8]; 17] = [
            b"INF.NS",
            b"CREATE",
            NS_NAME,
            b"MODE",
            b"durable",
            b"FSYNC",
            fsync,
            b"MEM-BUDGET",
            b"3mb",
            b"MUTABLE-FRACTION",
            b"100",
            b"MAINTAIN-SLICE",
            b"1mb",
            b"BLOB-THRESHOLD",
            threshold,
            b"TIER-IO-MODE",
            b"buffered",
        ];
        assert_eq!(rig.call(setup, &[&create, more].concat()), OK);
        rig
    }

    /// A life of the node, over what the disk holds.
    fn boot(&mut self) {
        let (shape, dir) = (self.shape, PathBuf::from("node"));
        let booted =
            boot_shaped(&self.harness, shape, dir, &self.disk, &self.clock, &self.observer);
        self.node = Some(booted.expect("the node boots"));
        for net in &self.node().nets {
            net.borrow_mut().deliver_whole();
        }
        for _ in 0..STALL_STEPS {
            if self.node().ready() {
                return;
            }
            self.step();
        }
        panic!("the node was not ready after {STALL_STEPS} steps");
    }

    /// Two seconds of steps, so an `everysec` write is durable, then a power
    /// cut, and the node's next life. Its clients are gone.
    fn cut_and_boot(&mut self) {
        let durable = self.clock.now().0 + 2_000_000_000;
        while self.clock.now().0 < durable {
            self.step();
        }
        self.clients.clear();
        self.node = None;
        self.disk.power_cut(SEED ^ 0xC07);
        self.boot();
    }

    /// A life's end, a graceful stop, at whose barrier each cell asserts that
    /// nothing of a peer's is held.
    fn stop(&mut self) {
        let cells = self.node().nets.len();
        let each = |rig: &mut Rig, act: fn(&mut SimPlane)| {
            let node = rig.node.as_mut().expect("a life");
            (0..cells).for_each(|cell| act(node.plane_mut(cell)));
        };
        let all = |rig: &Rig, phase: StopPhase| {
            (0..cells).all(|cell| rig.node().plane(cell).stop_phase() == phase)
        };
        each(self, SimPlane::request_stop);
        self.until("every cell's quiet", |rig| all(rig, StopPhase::Quiet));
        each(self, SimPlane::finish_stop);
        self.until("the drain", |rig| all(rig, StopPhase::Drained));
        self.node = None;
    }

    /// A stop, and the node's next life. Its clients are gone.
    fn finish_and_boot(&mut self) {
        self.stop();
        self.clients.clear();
        self.boot();
    }

    /// The end of the last life: no extent is open once its writers and readers
    /// are answered, and a census that read nothing.
    fn finish(mut self) {
        self.until("extent-open-at-rest", |rig| rig.disk.open_files_named(is_extent) == 0);
        self.stop();
        let census = self.observer.seal().census;
        assert!(census.violations.is_empty(), "{:?}", census.violations);
    }

    fn node(&self) -> &Node {
        self.node.as_ref().expect("a life")
    }

    /// A counter of the owner's cell.
    fn owner(&self, read: impl Fn(&inf_server::NodeInfo) -> u64) -> u64 {
        read(&self.node().nodes[OWNER])
    }

    /// Looks at which a tail of the owner's had no room for a write.
    fn owner_stalls(&self) -> u64 {
        self.node().plane(OWNER).keyspace().tiering_counters().tail_alloc_stalls
    }

    /// Operations the origin has sent the owner and not yet settled.
    fn sent(&self) -> u32 {
        let free = self.node().plane(ORIGIN).pair_credits_for_sim(CellId(OWNER as u16));
        self.shape.mesh.data_credits - free
    }

    fn step(&mut self) {
        let node = self.node.as_mut().expect("a life");
        node.step(&mut self.rng, &self.clock, &self.disk, STEP_NS_MAX).expect("a step");
        for client in &mut self.clients {
            if client.owed == 0 || !client.reads {
                continue;
            }
            client.rx.extend(node.nets[client.cell].borrow_mut().client_recv(client.fd));
            while let Some(n) = reply_len(&client.rx) {
                client.replies.push(client.rx.drain(..n).collect());
                client.owed -= 1;
            }
        }
    }

    fn settle(&mut self) {
        (0..SETTLE_STEPS).for_each(|_| self.step());
    }

    /// Steps until `done`; a test that waits for ever names what it waits for.
    fn until(&mut self, what: &str, done: impl Fn(&Rig) -> bool) {
        for _ in 0..STALL_STEPS {
            if done(self) {
                return;
            }
            self.step();
        }
        panic!("{what}: nothing after {STALL_STEPS} steps");
    }

    /// Steps until every client has every reply it is owed.
    fn drain(&mut self) {
        self.until("every reply", |rig| rig.clients.iter().all(|client| client.owed == 0));
    }

    fn connect(&mut self, cell: usize) -> usize {
        let fd = self.node().nets[cell].borrow_mut().connect();
        let (rx, replies) = (Vec::new(), Vec::new());
        self.clients.push(Client { cell, fd, rx, owed: 0, replies, reads: true });
        self.clients.len() - 1
    }

    /// `count` clients of `cell` that use the namespace.
    fn users(&mut self, cell: usize, count: usize) -> Vec<usize> {
        let users: Vec<usize> = (0..count).map(|_| self.connect(cell)).collect();
        users.iter().for_each(|&user| self.send(user, &[b"INF.NS", b"USE", NS_NAME]));
        self.until("the users", |rig| users.iter().all(|&user| rig.clients[user].owed == 0));
        users.iter().for_each(|&user| assert_eq!(self.replies(user), [OK]));
        users
    }

    fn send(&mut self, client: usize, argv: &[&[u8]]) {
        let Client { cell, fd, .. } = self.clients[client];
        self.node().nets[cell].borrow_mut().client_send(fd, &encode(argv));
        self.clients[client].owed += 1;
    }

    fn replies(&mut self, client: usize) -> Vec<Vec<u8>> {
        core::mem::take(&mut self.clients[client].replies)
    }

    /// One command and its reply; its client is owed no other.
    fn call(&mut self, client: usize, argv: &[&[u8]]) -> Vec<u8> {
        assert_eq!((self.clients[client].owed, self.clients[client].replies.len()), (0, 0));
        self.send(client, argv);
        self.until("a call's reply", |rig| rig.clients[client].owed == 0);
        self.replies(client).pop().expect("a reply")
    }

    /// The device withholds the barriers `barriers` names and the tier reads
    /// `reads` names, or none.
    fn withhold(&self, barriers: Option<Named>, reads: Option<Named>) {
        self.disk.hold_barriers(barriers);
        self.disk.hold_reads(reads);
    }

    /// Every one of `keys` leaves RAM behind filler that `writer` sends.
    fn make_cold(&mut self, writer: usize, keys: &[Vec<u8>]) {
        const FILLERS: usize = 256;
        const BATCHES: usize = 32;
        let hasher = crate::harness::node_hasher(SEED);
        for batch in 0..BATCHES {
            if cold::cold_count(self.node(), &hasher, keys) == keys.len() {
                return;
            }
            for n in 0..FILLERS {
                let filler = owned(&format!("f:{batch}"), n);
                self.send(writer, &[b"SET", &filler, &[b'f'; 4000]]);
            }
            self.drain();
            assert!(self.replies(writer).iter().all(|reply| reply == OK));
        }
        panic!("the keys stayed in RAM");
    }
}

/// The `n`th key of `stem` that [`OWNER`] holds on a node of two cells.
fn owned(stem: &str, n: usize) -> Vec<u8> {
    owned_by(2, OWNER, stem, n)
}

/// The `n`th key of `stem` that `cell` holds on a node of `cells`.
fn owned_by(cells: u16, cell: usize, stem: &str, n: usize) -> Vec<u8> {
    let router = SlotRouter::new_contiguous(cells);
    let mut names = (0u32..).map(|try_| format!("{stem}:{n}:{try_}").into_bytes());
    let owned = |name: &Vec<u8>| router.cell_of(SlotRouter::slot_of(name)) == CellId(cell as u16);
    names.find(owned).expect("one of a few names is the cell's")
}

fn blob(tag: u8) -> Vec<u8> {
    vec![tag; VALUE_LEN]
}

fn bulk(value: &[u8]) -> Vec<u8> {
    crate::durable::bulk(value)
}

/// One connection's pipeline behind a blob write reads what the same pipeline
/// reads on a node of one cell, which has no lane. Other blob writes hold the
/// window's units, so the write waits, and what is behind it must wait for it:
/// the small write, the read of the blob's key and the count. The pipeline is a
/// whole number of receives, so its last one holds the blob's end and all that
/// follows, and the origin sends three at once. The count asks both cells, so
/// it stays at its connection until the three are answered (ADR-0255 D3).
#[test]
fn a_pipeline_around_a_blob_reads_as_on_one_cell() {
    let (k, j) = (owned("k", 0), owned("j", 0));
    let behind: [&[&[u8]]; 3] = [&[b"SET", &j, b"1"], &[b"GET", &k], &[b"DBSIZE"]];
    let after: usize = behind.iter().map(|argv| encode(argv).len()).sum();
    let mut second = blob(b'2');
    let sent = encode(&[b"SET", &k, &second]).len() + after;
    second.resize(VALUE_LEN + sent.next_multiple_of(RECEIVE) - sent, b'2');
    let replies = |cells: u16| {
        let mut rig = Rig::new(cells, ALWAYS, b"4kb", None);
        let cell = usize::from(cells) - 1;
        // Not the cell's first connection, whose number a send of none has too.
        let client = rig.users(cell, 2)[1];
        assert_eq!(rig.call(client, &[b"SET", &k, &blob(b'1')]), OK);
        let writers = rig.users(cell, WINDOW_ENTRIES);
        rig.withhold(Some(is_extent), None);
        for (n, &writer) in writers.iter().enumerate() {
            rig.send(writer, &[b"SET", &owned("w", n), &blob(b'w')]);
        }
        rig.settle();
        rig.send(client, &[b"SET", &k, &second]);
        behind.iter().for_each(|argv| rig.send(client, argv));
        if cells > 1 {
            let three = WINDOW_ENTRIES as u32 + 3;
            rig.until("VACUOUS: the pipeline at the owner", |rig| rig.sent() == three);
            rig.settle();
            assert!(rig.sent() <= three, "the count left before its connection's own");
        }
        rig.settle();
        rig.withhold(None, None);
        rig.drain();
        let replies = rig.replies(client);
        rig.finish();
        replies
    };
    let one_cell = replies(1);
    let count = format!(":{}\r\n", WINDOW_ENTRIES + 2).into_bytes();
    assert_eq!(one_cell, [OK, OK, &bulk(&second), &count], "one cell");
    assert!(replies(2) == one_cell, "pipeline-reordered: the lane's replies are not one cell's");
}

/// `MSET a 1 b <blob>` beside another connection's `SET a 2`, whose reply
/// comes before the blob's barrier: a key each effect of which was read once
/// never reads the older one again. `busy` other blob writes hold the units,
/// and past the units the lane tasks, so the `MSET` waits between its pairs
/// or before the first. Returns what a third connection read between the two.
fn beside_an_mset(busy: usize) -> Vec<u8> {
    let mut rig = Rig::new(2, EVERYSEC, b"4kb", None);
    let (a, b) = (owned("a", 0), owned("b", 0));
    let writers = rig.users(ORIGIN, busy);
    let [mset, reader, set] = rig.users(ORIGIN, 3)[..] else { unreachable!("three users") };
    rig.withhold(Some(is_extent), None);
    for (n, &writer) in writers.iter().enumerate() {
        rig.send(writer, &[b"SET", &owned("w", n), &blob(b'w')]);
    }
    rig.settle();
    rig.send(mset, &[b"MSET", &a, b"1", &b, &blob(b'b')]);
    rig.settle();
    let between = rig.call(reader, &[b"GET", &a]);
    assert_eq!(rig.call(set, &[b"SET", &a, b"2"]), OK, "before the blob's barrier");
    assert_eq!(rig.clients[mset].owed, 1, "the MSET waits for a unit");
    rig.withhold(None, None);
    rig.drain();
    assert_eq!(rig.replies(mset), [OK]);
    let last = rig.call(reader, &[b"GET", &a]);
    if between == bulk(b"1") {
        assert_eq!(last, bulk(b"2"), "mset-pair-twice: a pair that was overwritten came back");
    }
    assert_eq!(rig.call(reader, &[b"GET", &b]), bulk(&blob(b'b')));
    rig.cut_and_boot();
    let reader = rig.users(ORIGIN, 1)[0];
    assert_eq!(rig.call(reader, &[b"GET", &a]), last, "after a restart");
    assert_eq!(rig.call(reader, &[b"GET", &b]), bulk(&blob(b'b')), "after a restart");
    rig.finish();
    between
}

/// The units are out and lane tasks are free: the `MSET` applies its first
/// pair on its lane and waits at the second.
#[test]
fn a_pair_applied_before_a_wait_keeps_its_place() {
    assert_eq!(beside_an_mset(WINDOW_ENTRIES), bulk(b"1"));
}

/// The units and the lane tasks are out: the `MSET` left its pump whole, so
/// none of it is seen until its lane runs.
#[test]
fn an_mset_leaves_its_pump_before_its_first_pair() {
    assert_eq!(beside_an_mset(WINDOW_ENTRIES + LANE_TASKS), b"$-1\r\n");
}

/// `BLOB-THRESHOLD` lowered under an `MSET`'s second pair, which waits for a
/// cold read with the first staged: the command keeps the threshold it began
/// with, so it ends on its pump and each pair is applied once. A boot takes
/// what it logged.
#[test]
fn a_lowered_threshold_does_not_move_a_command_half_done() {
    let mut rig = Rig::new(2, EVERYSEC, b"8kb", None);
    let (a, b, c) = (owned("a", 0), owned("b", 0), owned("c", 0));
    let [client, reader] = rig.users(ORIGIN, 2)[..] else { unreachable!("two users") };
    let admin = rig.connect(OWNER);
    assert_eq!(rig.call(client, &[b"SET", &b, b"old"]), OK);
    rig.make_cold(client, core::slice::from_ref(&b));
    let (first, second) = ([b'1'; 5000], [b'2'; 5000]);
    rig.withhold(None, Some(is_tier_file));
    rig.send(client, &[b"MSET", &a, &first, &b, &second]);
    rig.settle();
    // The reader is of the owner's cell: a peer's would wait behind the MSET.
    let near = rig.users(OWNER, 1)[0];
    assert_eq!(rig.call(near, &[b"GET", &a]), bulk(&first), "the first pair is staged");
    assert_eq!(rig.clients[client].owed, 1, "the second waits for its cold read");
    let set: [&[u8]; 5] = [b"INF.NS", b"SET", NS_NAME, b"BLOB-THRESHOLD", b"4kb"];
    assert_eq!(rig.call(admin, &set), OK);
    rig.withhold(None, None);
    rig.drain();
    assert_eq!(rig.replies(client), [OK]);
    let counts = |rig: &Rig| {
        let made = rig.owner(|node| node.blob_extents_made.get());
        (rig.owner(|node| node.blob_lanes_opened.get()), made)
    };
    assert_eq!(counts(&rig), (0, 0), "threshold-reread: lanes opened and extents made");
    assert_eq!(rig.call(reader, &[b"GET", &a]), bulk(&first));
    assert_eq!(rig.call(reader, &[b"GET", &b]), bulk(&second));
    assert_eq!(rig.call(client, &[b"SET", &c, &first]), OK);
    assert_eq!(counts(&rig), (1, 1), "the next command reads the new threshold");
    // The second value was logged in its record under the lowered threshold,
    // and a boot asks a stored record no setting (ADR-0062 D3).
    rig.cut_and_boot();
    let reader = rig.users(ORIGIN, 1)[0];
    for (key, value) in [(&a, &first), (&b, &second), (&c, &first)] {
        assert_eq!(rig.call(reader, &[b"GET", key]), bulk(value), "after a restart");
    }
    rig.finish();
}

/// An `MSET` and a `DEL` of three keys, each of two connections, wait for a
/// cold read in their lanes while a third connection's `always` write goes
/// from its arrival to its reply (ADR-0255 D6): a verdict's slot is taken
/// where its apply settles, so an apply in progress holds none.
#[test]
fn a_cold_read_in_a_lane_holds_no_verdict_of_another() {
    let mut rig = Rig::new(2, ALWAYS, b"4kb", None);
    let [setter, deleter, other] = rig.users(ORIGIN, 3)[..] else { unreachable!("three users") };
    let keys: Vec<Vec<u8>> = (0..6).map(|n| owned("cold", n)).collect();
    for key in &keys {
        assert_eq!(rig.call(other, &[b"SET", key, b"old"]), OK);
    }
    rig.make_cold(other, &keys);
    rig.withhold(None, Some(is_tier_file));
    // Each is behind a blob write of its connection, so it joins a lane.
    rig.send(setter, &[b"SET", &owned("s", 0), &blob(b's')]);
    rig.send(setter, &[b"MSET", &keys[0], b"0", &keys[1], b"1", &keys[2], b"2"]);
    rig.send(deleter, &[b"SET", &owned("d", 0), &blob(b'd')]);
    rig.send(deleter, &[b"DEL", &keys[3], &keys[4], &keys[5]]);
    rig.settle();
    assert_eq!(rig.call(other, &[b"SET", &owned("o", 0), b"1"]), OK, "beside both");
    let waiting = [setter, deleter].map(|client| rig.clients[client].owed);
    assert_eq!(waiting, [1, 1], "the MSET and the DEL wait for their cold reads");
    rig.withhold(None, None);
    rig.drain();
    assert_eq!(rig.replies(setter), [OK, OK]);
    assert_eq!(rig.replies(deleter), [OK, b":3\r\n"]);
    let read = |rig: &mut Rig| -> Vec<Vec<u8>> {
        let reader = rig.users(ORIGIN, 1)[0];
        keys.iter().map(|key| rig.call(reader, &[b"GET", key])).collect()
    };
    let want = [bulk(b"0"), bulk(b"1"), bulk(b"2")];
    let want: Vec<Vec<u8>> = want.into_iter().chain(vec![b"$-1\r\n".to_vec(); 3]).collect();
    assert_eq!(read(&mut rig), want);
    rig.cut_and_boot();
    assert_eq!(read(&mut rig), want, "after a restart");
    rig.finish();
}

/// The owner's cold reads that were a key's first touch, and its promotions,
/// as `near`, a client of the owner's cell, reads them.
fn touches(rig: &mut Rig, near: usize) -> [u64; 2] {
    let info = rig.call(near, &[b"INFO", b"tiering"]);
    let info = String::from_utf8_lossy(&info);
    ["tiering_promote_first_touch:", "tiering_promotions:"].map(|field| {
        let value = info.lines().find_map(|line| line.strip_prefix(field));
        value.and_then(|value| value.trim_end().parse().ok()).expect(field)
    })
}

/// A blob's `GET` from a peer reads its cold record on the pump, leaves, and
/// reads it again in its lane. That is one touch, as a `GET` at the owner is, so
/// the second `GET` of a key promotes it and no first does (ADR-0085 D2).
#[test]
fn a_blob_read_from_a_peer_is_one_touch() {
    let mut rig = Rig::new(2, EVERYSEC, b"4kb", None);
    let (near, far) = (rig.users(OWNER, 1)[0], rig.users(ORIGIN, 1)[0]);
    let keys = [owned("near", 0), owned("far", 0)];
    for key in &keys {
        assert_eq!(rig.call(near, &[b"SET", key, &blob(b'v')]), OK);
    }
    let small = owned("small", 0);
    assert_eq!(rig.call(near, &[b"SET", &small, b"1"]), OK);
    rig.make_cold(near, &[keys.as_slice(), core::slice::from_ref(&small)].concat());
    let touches = |rig: &mut Rig| touches(rig, near);
    assert_eq!(touches(&mut rig), [0, 0]);
    // A write's read of the old value is no touch: the write places it anew.
    assert_eq!(rig.call(far, &[b"APPEND", &small, b"2"]), b":2\r\n");
    assert_eq!(touches(&mut rig), [0, 0], "a peer's write offered what it replaced");
    for (n, (client, key)) in [near, far].into_iter().zip(&keys).enumerate() {
        let [firsts, promoted] = [n as u64 + 1, n as u64];
        assert_eq!(rig.call(client, &[b"GET", key]), bulk(&blob(b'v')));
        assert_eq!(touches(&mut rig), [firsts, promoted], "touched-twice: the first GET of {n}");
        assert_eq!(rig.call(client, &[b"GET", key]), bulk(&blob(b'v')));
        assert_eq!(touches(&mut rig), [firsts, promoted + 1], "the second GET of {n}");
    }
    rig.finish();
}

/// An `MGET` from a peer that meets a blob behind an inline value reads the
/// inline one twice, on the pump and in its lane, and offers it once: one
/// command is one touch of each key, and the second promotes both. One that
/// ends on its pump offers every key it read there, as a `GETRANGE` does its
/// one (ADR-0085 D2).
#[test]
fn an_mget_from_a_peer_touches_each_key_once() {
    let mut rig = Rig::new(2, EVERYSEC, b"4kb", None);
    let (near, far) = (rig.users(OWNER, 1)[0], rig.users(ORIGIN, 1)[0]);
    let keys @ [inline, big, other, last, ranged] =
        &["inline", "big", "other", "last", "ranged"].map(|stem| owned(stem, 0));
    assert_eq!(rig.call(near, &[b"MSET", inline, b"1", big, &blob(b'v')]), OK);
    assert_eq!(rig.call(near, &[b"MSET", other, b"2", last, b"3", ranged, b"cold"]), OK);
    rig.make_cold(near, keys);
    assert_eq!(touches(&mut rig, near), [0, 0]);
    let both = [b"*2\r\n".to_vec(), bulk(b"1"), bulk(&blob(b'v'))].concat();
    for (n, want) in [[2, 0], [2, 2]].into_iter().enumerate() {
        assert_eq!(rig.call(far, &[b"MGET", inline, big]), both);
        assert_eq!(touches(&mut rig, near), want, "touched-twice: MGET {n} over a lane");
    }
    let both = [b"*2\r\n".to_vec(), bulk(b"2"), bulk(b"3")].concat();
    for (n, want) in [[4, 2], [4, 4]].into_iter().enumerate() {
        assert_eq!(rig.call(far, &[b"MGET", other, last]), both);
        assert_eq!(touches(&mut rig, near), want, "touched-twice: MGET {n} on the pump");
    }
    assert_eq!(rig.call(far, &[b"GETRANGE", ranged, b"1", b"2"]), bulk(b"ol"));
    assert_eq!(touches(&mut rig, near), [5, 4], "a GETRANGE is a touch");
    rig.finish();
}

/// Sixteen connections with eight `SETRANGE`s of a blob each at the owner have
/// every lane task, and a seventeenth's one write is answered after at most one
/// more of each: a lane that waited for the device goes behind the one that
/// waits. A `SETRANGE` is small, so one receive holds a pipeline of them.
#[test]
fn a_lane_gives_its_task_up_to_one_that_waits() {
    const DEPTH: usize = 8;
    let mut rig = Rig::new(2, EVERYSEC, b"4kb", None);
    let writers = rig.users(ORIGIN, LANE_TASKS);
    let last = rig.users(ORIGIN, 1)[0];
    for (n, &writer) in writers.iter().enumerate() {
        assert_eq!(rig.call(writer, &[b"SET", &owned("w", n), &blob(b'w')]), OK);
    }
    // Each has one write answered, one that waits on its task for a unit and
    // six behind it.
    rig.withhold(Some(is_extent), None);
    for (n, &writer) in writers.iter().enumerate() {
        (0..DEPTH).for_each(|_| rig.send(writer, &[b"SETRANGE", &owned("w", n), b"0", b"x"]));
    }
    rig.settle();
    let answered = |rig: &Rig| -> Vec<usize> {
        writers.iter().map(|&writer| rig.clients[writer].replies.len()).collect()
    };
    let at_owner = |rig: &Rig| (answered(rig), rig.sent() as usize);
    let waiting = LANE_TASKS * (DEPTH - 1);
    assert_eq!(at_owner(&rig), (vec![1; LANE_TASKS], waiting), "VACUOUS: no deep lane waits");
    rig.send(last, &[b"SET", &owned("last", 0), &blob(b'l')]);
    rig.settle();
    assert_eq!(at_owner(&rig), (vec![1; LANE_TASKS], waiting + 1), "VACUOUS: no lane waits");
    rig.withhold(None, None);
    // Read before each step: what is answered with it is not ahead of it.
    let mut after = Vec::new();
    while rig.clients[last].owed > 0 {
        after = answered(&rig);
        rig.step();
    }
    assert!(
        after.iter().all(|&n| n <= 2),
        "lane-kept-task: answered by the seventeenth: {after:?}"
    );
    rig.drain();
    assert_eq!(rig.replies(last), [OK]);
    let whole = vec![format!(":{VALUE_LEN}\r\n").into_bytes(); DEPTH];
    writers.iter().for_each(|&writer| assert_eq!(rig.replies(writer), whole));
    rig.finish();
}

/// The same with units free, so no command suspends: sixteen connections with
/// eight blob writes each at the owner get one of the window's units apiece,
/// for a command that made its extent by calls has waited for the device too.
#[test]
fn a_lane_that_made_an_extent_without_a_wait_takes_its_turn() {
    const DEPTH: usize = 8;
    let mut rig = Rig::new(2, EVERYSEC, b"4kb", None);
    let writers = rig.users(ORIGIN, WINDOW_ENTRIES);
    rig.withhold(Some(is_extent), None);
    // A write past the end of a key that is not there: a blob, and no read.
    let offset = VALUE_LEN.to_string();
    for (n, &writer) in writers.iter().enumerate() {
        for m in 0..DEPTH {
            let key = owned("p", n * DEPTH + m);
            rig.send(writer, &[b"SETRANGE", &key, offset.as_bytes(), b"x"]);
        }
    }
    rig.settle();
    let answered: Vec<usize> = writers.iter().map(|&w| rig.clients[w].replies.len()).collect();
    assert_eq!(answered.iter().sum::<usize>(), WINDOW_ENTRIES, "VACUOUS: a unit is free");
    assert_eq!(answered, [1; WINDOW_ENTRIES], "lane-kept-task: units taken by each lane");
    rig.withhold(None, None);
    rig.drain();
    let whole = vec![format!(":{}\r\n", VALUE_LEN + 1).into_bytes(); DEPTH];
    writers.iter().for_each(|&writer| assert_eq!(rig.replies(writer), whole));
    rig.finish();
}

/// `count` connections each `APPEND` to a blob of their own with the extents'
/// reads withheld: 128 lanes are opened, and the next is refused with its key
/// untouched. What a blob's own argument sizes, and a blob's `GET`, are not
/// counted there: each is served.
#[test]
fn an_append_past_the_lanes_of_an_origin_is_refused_untouched() {
    for count in [JUDGED_LANES - 1, JUDGED_LANES, JUDGED_LANES + 1] {
        let mut rig = Rig::new(2, EVERYSEC, b"4kb", None);
        let users = rig.users(ORIGIN, count);
        let keys: Vec<Vec<u8>> = (0..count).map(|n| owned("a", n)).collect();
        for (&user, key) in users.iter().zip(&keys) {
            rig.send(user, &[b"SET", key, &blob(b'a')]);
        }
        rig.drain();
        users.iter().for_each(|&user| assert_eq!(rig.replies(user), [OK]));
        rig.withhold(Some(is_extent), Some(is_extent));
        for (&user, key) in users.iter().zip(&keys) {
            rig.send(user, &[b"APPEND", key, b"+"]);
            rig.step();
        }
        rig.settle();
        let refused: Vec<usize> =
            (0..count).filter(|&n| rig.clients[users[n]].replies == [REFUSED]).collect();
        let past = JUDGED_LANES..count.max(JUDGED_LANES);
        assert_eq!(refused, past.clone().collect::<Vec<_>>(), "{count} connections: refused");
        assert_eq!(rig.owner(|node| node.blob_writes_refused.get()), past.len() as u64);
        let answered = users.iter().filter(|&&user| rig.clients[user].owed == 0).count();
        assert_eq!(answered, past.len(), "the others wait for their extents");
        for &n in &refused {
            assert_eq!(rig.replies(users[n]), [REFUSED]);
            refused_as_often_as_credits(&mut rig, users[n], &keys[n]);
        }
        let [set, append, patch, get] = rig.users(ORIGIN, 4)[..] else { unreachable!() };
        rig.send(set, &[b"SET", &owned("s", 0), &blob(b's')]);
        rig.send(append, &[b"APPEND", &owned("s", 1), &blob(b's')]);
        rig.send(patch, &[b"SETRANGE", &owned("s", 2), b"0", &blob(b's')]);
        rig.send(get, &[b"GET", &keys[0]]);
        rig.settle();
        rig.withhold(None, None);
        rig.drain();
        assert_eq!(rig.replies(set), [OK]);
        let whole = format!(":{VALUE_LEN}\r\n").into_bytes();
        assert_eq!([rig.replies(append), rig.replies(patch)], [[whole.clone()], [whole]]);
        let grown = [blob(b'a'), b"+".to_vec()].concat();
        let read = rig.replies(get).pop().expect("the GET's reply");
        assert!(read == bulk(&grown) || read == bulk(&blob(b'a')), "a whole value");
        for (n, &user) in users.iter().enumerate() {
            let (reply, value) = match refused.contains(&n) {
                true => (vec![], blob(b'a')),
                false => (vec![format!(":{}\r\n", grown.len()).into_bytes()], grown.clone()),
            };
            assert_eq!(rig.replies(user), reply, "connection {n}");
            assert!(rig.call(get, &[b"GET", &keys[n]]) == bulk(&value), "key {n}");
        }
        rig.finish();
    }
}

/// `client`'s `APPEND` is refused as often as the pair has credits, so once
/// more than the origin's pool has free slots: a refusal gives its slot back.
fn refused_as_often_as_credits(rig: &mut Rig, client: usize, key: &[u8]) {
    const DEPTH: usize = 16;
    for _ in 0..inf_server::limits::FABRIC_CREDITS_PER_PEER as usize / DEPTH {
        (0..DEPTH).for_each(|_| rig.send(client, &[b"APPEND", key, b"+"]));
        rig.until("a refusal's reply", |rig| rig.clients[client].owed == 0);
        assert_eq!(rig.replies(client), [REFUSED; DEPTH], "refusal-kept-its-slot");
    }
}

/// The same for lanes that make no extent: each of their `GET`s waits for its
/// blob's bytes.
#[test]
fn a_lane_of_reads_gives_its_task_up_to_one_that_waits() {
    const DEPTH: usize = 8;
    let mut rig = Rig::new(2, EVERYSEC, b"4kb", None);
    let readers = rig.users(ORIGIN, LANE_TASKS);
    let last = rig.users(ORIGIN, 1)[0];
    assert_eq!(rig.call(last, &[b"SET", &owned("r", 0), &blob(b'r')]), OK);
    rig.withhold(None, Some(is_extent));
    for &reader in &readers {
        (0..DEPTH).for_each(|_| rig.send(reader, &[b"GET", &owned("r", 0)]));
    }
    rig.settle();
    rig.send(last, &[b"GET", &owned("r", 0)]);
    rig.settle();
    let sent = LANE_TASKS * DEPTH + 1;
    assert_eq!(rig.sent() as usize, sent, "VACUOUS: a read was answered, or none waits");
    rig.withhold(None, None);
    let mut after = Vec::new();
    while rig.clients[last].owed > 0 {
        after = readers.iter().map(|&reader| rig.clients[reader].replies.len()).collect();
        rig.step();
    }
    assert!(after.iter().all(|&n| n <= 1), "lane-kept-task: answered by the last: {after:?}");
    rig.drain();
    let want = vec![bulk(&blob(b'r')); DEPTH];
    readers.iter().for_each(|&reader| assert_eq!(rig.replies(reader), want));
    rig.finish();
}

/// A lane gives a turn for a command that waited for the device and for no
/// other: three lanes a task, two small writes behind the blob write of each,
/// and at most one turn a lane, where one always waits.
#[test]
fn a_lane_gives_no_turn_for_a_command_that_did_not_wait() {
    let mut rig = Rig::new(2, EVERYSEC, b"4kb", None);
    let writers = rig.users(ORIGIN, 3 * LANE_TASKS);
    for (n, &writer) in writers.iter().enumerate() {
        assert_eq!(rig.call(writer, &[b"SET", &owned("w", n), &blob(b'w')]), OK);
    }
    let turns = |rig: &Rig| rig.owner(|node| node.blob_lane_turns.get());
    assert_eq!(turns(&rig), 0, "VACUOUS: a turn was given before");
    rig.withhold(Some(is_extent), None);
    for (n, &writer) in writers.iter().enumerate() {
        rig.send(writer, &[b"SETRANGE", &owned("w", n), b"0", b"x"]);
        rig.send(writer, &[b"SET", &owned("s", n), b"1"]);
        rig.send(writer, &[b"SET", &owned("s", n), b"2"]);
    }
    rig.settle();
    rig.withhold(None, None);
    rig.drain();
    let turns = turns(&rig);
    assert!(turns > 0, "VACUOUS: no lane gave a turn");
    assert!(turns <= writers.len() as u64, "turn-unowed: {turns} turns of {}", writers.len());
    let want = [format!(":{VALUE_LEN}\r\n").as_bytes(), OK, OK].map(<[u8]>::to_vec);
    writers.iter().for_each(|&writer| assert_eq!(rig.replies(writer), want));
    rig.finish();
}

/// `INFO` answers the lanes' and the extents' counts, each under its name.
#[test]
fn info_names_the_lanes_and_the_extents_counts() {
    let mut rig = Rig::new(2, EVERYSEC, b"4kb", None);
    let node = &rig.node().nodes[OWNER];
    let lines = [
        ("blob_lanes_opened", &node.blob_lanes_opened, 1_001),
        ("blob_lane_turns", &node.blob_lane_turns, 1_002),
        ("blob_writes_refused", &node.blob_writes_refused, 1_003),
        ("read_lanes_opened", &node.read_lanes_opened, 1_006),
        ("read_lanes_full", &node.read_lanes_full, 1_007),
        ("blob_extents_made", &node.blob_extents_made, 1_004),
        ("blob_extents_read", &node.blob_extents_read, 1_005),
    ]
    .map(|(name, count, value)| {
        count.set(value);
        format!("\r\n{name}:{value}\r\n")
    });
    let near = rig.users(OWNER, 1)[0];
    let info = rig.call(near, &[b"INFO", b"tripwires"]);
    let info = String::from_utf8_lossy(&info).into_owned();
    for line in lines {
        assert_eq!(info.matches(&line).count(), 1, "{line:?} of {info}");
    }
    rig.finish();
}

/// Connections 1 and 32,769 of a cell have one lane number: the second's
/// command waits for the first's lane, as one connection's own would, and
/// another connection's does not. Both are answered, each with its own value.
#[test]
fn two_connections_of_one_lane_number_wait_for_each_other() {
    /// Connections of one lane number are this many slots apart.
    const NUMBERS: usize = 1 << 15;
    let mut rig = Rig::new(2, EVERYSEC, b"4kb", Some(2 * (NUMBERS as u32 + 8)));
    let users = rig.users(ORIGIN, NUMBERS + 1);
    let (first, other, twin) = (users[0], users[1], users[NUMBERS]);
    let (held, small) = (owned("held", 0), owned("small", 0));
    assert_eq!(rig.call(first, &[b"SET", &held, &blob(b'h')]), OK);
    rig.withhold(None, Some(is_extent));
    rig.send(first, &[b"APPEND", &held, b"+"]);
    rig.settle();
    rig.send(twin, &[b"SET", &small, b"twin"]);
    assert_eq!(rig.call(other, &[b"SET", &owned("other", 0), b"1"]), OK, "a number of its own");
    rig.settle();
    assert_eq!(rig.clients[twin].owed, 1, "the twin waits in the first's lane");
    rig.withhold(None, None);
    rig.drain();
    assert_eq!(rig.replies(first), [format!(":{}\r\n", VALUE_LEN + 1).into_bytes()]);
    assert_eq!(rig.replies(twin), [OK]);
    assert_eq!(rig.call(other, &[b"GET", &small]), bulk(b"twin"));
    rig.finish();
}

/// Every general credit of the pair is an `always` write whose verdict waits
/// for one withheld barrier, some of them blob writes settled on a lane among
/// the pump's: the origin's deque holds them all, and none is lost. Each of
/// the pump's is its connection's first, which needs one free credit alone.
#[test]
fn every_credit_of_an_origin_may_be_a_gated_verdict() {
    let general =
        inf_server::limits::FABRIC_CREDITS_PER_PEER - inf_server::limits::FAN_RESERVE_PER_PEER;
    let mut rig = Rig::new(2, ALWAYS, b"4kb", None);
    let blobs = rig.users(ORIGIN, 1)[0];
    let users = rig.users(ORIGIN, general as usize);
    rig.withhold(Some(|_: &Path| true), None);
    for n in 0..WINDOW_ENTRIES {
        rig.send(blobs, &[b"SET", &owned("b", n), &blob(b'b')]);
    }
    rig.settle();
    for (n, &user) in users.iter().enumerate() {
        rig.send(user, &[b"SET", &owned("u", n), b"1"]);
    }
    let row = |rig: &Rig| rig.node().plane(OWNER).cap_census().row("gated").expect("the row");
    rig.until("the gated deque full", |rig| row(rig).high_water >= general);
    rig.settle();
    assert_eq!(row(&rig).high_water, general, "gated-verdicts-over");
    assert!(rig.owner(|node| node.blob_extents_made.get()) > 0, "VACUOUS: no lane settled one");
    assert!(rig.clients.iter().all(|client| client.replies.is_empty()), "answered undurable");
    rig.withhold(None, None);
    rig.drain();
    let sent = [(blobs, WINDOW_ENTRIES)].into_iter().chain(users.iter().map(|&u| (u, 1)));
    for (user, count) in sent.collect::<Vec<_>>() {
        assert_eq!(rig.replies(user), vec![OK; count]);
    }
    rig.finish();
}

/// An inline write that finds no staging room parks its origin's pump (ADR-0083
/// D1), and a small `everysec` write of another connection waits behind it. The
/// pump says so while it stands there, which is what a late write's cause is
/// read from; one that waits for a cold record, or for nothing, does not, nor
/// does it once it has had its room.
#[test]
fn a_pump_that_waits_for_staging_room_says_so() {
    let mut rig = Rig::new(2, ALWAYS, b"4kb", None);
    let room = |rig: &Rig| pump_stands_for_room(rig.node(), ORIGIN, &owned("small", 0));
    let (loader, cold) = (rig.users(OWNER, 1)[0], [owned("cold", 0), owned("cold", 1)]);
    for key in &cold {
        assert_eq!(rig.call(loader, &[b"SET", key, &[b'c'; 1000]]), OK);
    }
    rig.make_cold(loader, &cold);
    let small = rig.connect(ORIGIN);
    let create: [&[u8]; 5] = [b"INF.NS", b"CREATE", b"s", b"MODE", b"durable"];
    assert_eq!(rig.call(small, &create), OK);
    assert_eq!(rig.call(small, &[b"INF.NS", b"USE", b"s"]), OK);
    let reader = rig.users(ORIGIN, 1)[0];
    rig.withhold(None, Some(|_: &Path| true));
    rig.send(reader, &[b"GET", &cold[0]]);
    rig.settle();
    assert!(rig.clients[reader].owed == 1 && !room(&rig), "a cold read is no staging park");
    rig.withhold(Some(|_: &Path| true), None);
    rig.until("the cold read", |rig| rig.clients[reader].owed == 0);

    let writers = rig.users(ORIGIN, 1_000);
    let mut sent = 0;
    while !room(&rig) {
        assert!(sent < writers.len(), "pump-room-unsaid: {sent} writes met no staging park");
        rig.send(writers[sent], &[b"SET", &owned("w", sent), &[b'w'; 3000]]);
        rig.settle();
        sent += 1;
    }
    rig.send(small, &[b"SET", &owned("small", 0), b"1"]);
    rig.send(reader, &[b"GET", &cold[1]]);
    rig.settle();
    assert!(rig.clients[small].owed == 1 && room(&rig), "VACUOUS: nothing waits behind the pump");
    rig.withhold(None, Some(|_: &Path| true));
    rig.until("the small write", |rig| rig.clients[small].owed == 0);
    assert_eq!(rig.clients[reader].owed, 1, "VACUOUS: no cold read behind the room");
    assert!(!room(&rig), "pump-room-kept: it has its room, and waits for a cold record");
    rig.withhold(None, None);
    rig.drain();
    assert!(!room(&rig));
    assert_eq!(rig.replies(small), [OK]);
    rig.finish();
}

/// Twenty clients whose socket is reset while the device withholds what their
/// commands wait for, more than there are lane tasks: other clients that
/// connect meanwhile are answered at once, a stop waits for what the lanes
/// hold, and every command the gone clients sent has taken effect, in order.
#[test]
fn a_stop_waits_for_the_lanes_of_clients_that_left() {
    const GONE: usize = LANE_TASKS + 4;
    let mut rig = Rig::new(2, EVERYSEC, b"4kb", None);
    let (blobs, small) = (|n| owned("g", n), |n| owned("s", n));
    let users = rig.users(ORIGIN, GONE);
    for (n, &user) in users.iter().enumerate() {
        assert_eq!(rig.call(user, &[b"SET", &blobs(n), &blob(b'a')]), OK);
    }
    rig.withhold(Some(is_extent), Some(is_extent));
    for (n, &user) in users.iter().enumerate() {
        rig.send(user, &[b"APPEND", &blobs(n), b"+"]);
        rig.send(user, &[b"SET", &small(n), b"1"]);
        rig.send(user, &[b"SET", &small(n), b"2"]);
    }
    rig.settle();
    assert_eq!(rig.sent(), 3 * GONE as u32, "VACUOUS: the commands are not at the owner");
    for &user in &users {
        let Client { cell, fd, .. } = rig.clients[user];
        rig.node().nets[cell].borrow_mut().client_reset(fd);
        rig.clients[user].owed = 0;
    }
    rig.settle();
    for (n, newcomer) in rig.users(ORIGIN, GONE).into_iter().enumerate() {
        assert_eq!(rig.call(newcomer, &[b"GET", &small(n)]), b"$-1\r\n", "behind its lane");
    }
    let node = rig.node.as_mut().expect("a life");
    (0..2).for_each(|cell| node.plane_mut(cell).request_stop());
    (0..4 * SETTLE_STEPS).for_each(|_| rig.step());
    let quiet = (0..2).all(|cell| rig.node().plane(cell).stop_phase() == StopPhase::Quiet);
    assert!(!quiet && rig.sent() == 3 * GONE as u32, "stopped-over-a-lane");
    rig.withhold(None, None);
    rig.finish_and_boot();
    let reader = rig.users(ORIGIN, 1)[0];
    for n in 0..GONE {
        let want = [blob(b'a'), b"+".to_vec()].concat();
        assert_eq!(rig.call(reader, &[b"GET", &blobs(n)]), bulk(&want));
        assert_eq!(rig.call(reader, &[b"GET", &small(n)]), bulk(b"2"));
    }
    rig.finish();
}

/// A namespace dropped while commands wait in its lanes, more than there are
/// tasks, for a barrier, a unit and an extent's read: each is answered, a write
/// that had taken effect or a read by its reply, any other by the refusal. No
/// read calls a key missing: neither one that begins after the drop nor an
/// `MGET` whose second key is looked up after it.
#[test]
fn a_namespace_dropped_under_its_lanes_answers_each_command() {
    const USERS: usize = 40;
    const DROPPED: &[u8] = b"-ERR the selected namespace was dropped (INF.NS USE again)\r\n";
    let mut rig = Rig::new(2, EVERYSEC, b"4kb", None);
    let admin = rig.connect(OWNER);
    let users = rig.users(ORIGIN, USERS);
    let key = |n| owned("g", n);
    for (n, &user) in users.iter().enumerate() {
        assert_eq!(rig.call(user, &[b"SET", &key(n), &blob(b'a')]), OK);
    }
    rig.withhold(Some(is_extent), Some(is_extent));
    for (n, &user) in users.iter().enumerate() {
        match n % 5 {
            0 => rig.send(user, &[b"APPEND", &key(n), b"+"]),
            1 => rig.send(user, &[b"SET", &key(n), &blob(b'b')]),
            2 => rig.send(user, &[b"GET", &key(n)]),
            3 => rig.send(user, &[b"MGET", &key(n), &key(0)]),
            _ => rig.send(user, &[b"MSET", &key(n), &blob(b'b'), &owned("m", n), b"1"]),
        }
        rig.send(user, &[b"SET", &owned("s", n), b"1"]);
        rig.send(user, &[b"GET", &key(n)]);
    }
    rig.settle();
    rig.send(admin, &[b"INF.NS", b"DROP", NS_NAME]);
    rig.settle();
    rig.withhold(None, None);
    rig.drain();
    assert_eq!(rig.replies(admin), [OK]);
    let (mut served, mut dropped) = (0, 0);
    for (n, &user) in users.iter().enumerate() {
        let mut replies = rig.replies(user);
        assert_eq!(replies.pop().as_deref(), Some(DROPPED), "dropped-reads-nil: GET {n}");
        for reply in replies {
            if reply == DROPPED {
                dropped += 1;
                continue;
            }
            let whole = if n % 5 == 2 { bulk(&blob(b'a')) } else { OK.to_vec() };
            let length = format!(":{}\r\n", VALUE_LEN + 1).into_bytes();
            assert_ne!(n % 5, 3, "dropped-reads-nil: MGET {n}");
            assert!(reply == whole || (n % 5 == 0 && reply == length), "command {n}");
            served += 1;
        }
    }
    assert_eq!(served + dropped, 2 * USERS);
    assert!(dropped > USERS, "VACUOUS: {dropped} commands met the drop");
    rig.finish();
}

/// `INF.NS USE` waits for its connection's command in a lane, and so does what
/// is sent behind it: a flat namespace's writes run inline at the owner, past
/// every lane, so nothing else holds that order (ADR-0255 D1). Another
/// connection's flat write is answered meanwhile.
#[test]
fn a_change_of_namespace_waits_for_its_connections_lane() {
    const FLAT: &[u8] = b"flat";
    let mut rig = Rig::new(2, EVERYSEC, b"4kb", None);
    let setup = rig.connect(OWNER);
    let create: [&[u8]; 7] =
        [b"INF.NS", b"CREATE", FLAT, b"MODE", b"durable", b"FSYNC", b"everysec"];
    assert_eq!(rig.call(setup, &create), OK);
    let [client, other] = rig.users(ORIGIN, 2)[..] else { unreachable!("two users") };
    let near = rig.connect(OWNER);
    for user in [near, other] {
        assert_eq!(rig.call(user, &[b"INF.NS", b"USE", FLAT]), OK);
    }
    let (k, x, y) = (owned("k", 0), owned("x", 0), owned("y", 0));
    assert_eq!(rig.call(client, &[b"SET", &k, &blob(b'a')]), OK);
    rig.withhold(None, Some(is_extent));
    rig.send(client, &[b"APPEND", &k, b"+"]);
    rig.settle();
    rig.send(client, &[b"INF.NS", b"USE", FLAT]);
    rig.send(client, &[b"SET", &x, b"1"]);
    rig.settle();
    assert_eq!(rig.call(other, &[b"SET", &y, b"1"]), OK, "another connection's write");
    assert_eq!(rig.sent(), 1, "use-passed-the-lane: the APPEND alone is at the owner");
    assert_eq!(rig.call(near, &[b"GET", &x]), b"$-1\r\n", "use-passed-the-lane");
    rig.withhold(None, None);
    rig.drain();
    let length = format!(":{}\r\n", VALUE_LEN + 1).into_bytes();
    assert_eq!(rig.replies(client), [length.as_slice(), OK, OK]);
    assert_eq!(rig.call(near, &[b"GET", &x]), bulk(b"1"));
    rig.finish();
}

/// A blob written from a peer over a record a checkpoint names cold: the marker
/// its write stages takes that record away at the next boot (ADR-0057 D4),
/// which else finds the key twice and reads the old one to settle the pair
/// (ADR-0093). One `DEL` leaves nothing of the key.
#[test]
fn a_blob_over_a_checkpointed_cold_record_leaves_one_record_after_a_cut() {
    const KEYS: usize = 8;
    let mut rig = Rig::new(2, EVERYSEC, b"4kb", None);
    let keys: Vec<Vec<u8>> = (0..KEYS).map(|n| owned("c", n)).collect();
    let client = rig.users(ORIGIN, 1)[0];
    for key in &keys {
        assert_eq!(rig.call(client, &[b"SET", key, b"old"]), OK);
    }
    rig.make_cold(client, &keys);
    let admin = rig.connect(OWNER);
    assert_eq!(rig.call(admin, &[b"INF.CKPT", b"WAIT"]), OK);
    let hasher = crate::harness::node_hasher(SEED);
    assert_eq!(cold::cold_count(rig.node(), &hasher, &keys), KEYS, "VACUOUS: a key is in RAM");
    for key in &keys {
        assert_eq!(rig.call(client, &[b"SET", key, &blob(b'n')]), OK);
    }
    assert_eq!(rig.owner(|node| node.blob_extents_made.get()), KEYS as u64);
    rig.cut_and_boot();
    let admin = rig.connect(OWNER);
    let info = String::from_utf8(rig.call(admin, &[b"INFO", b"all"])).expect("text");
    assert!(info.contains("tiering_shadow_created:0\r\n"), "marker-lost: a pair at the boot");
    let client = rig.users(ORIGIN, 1)[0];
    for key in &keys {
        assert_eq!(rig.call(client, &[b"GET", key]), bulk(&blob(b'n')), "old-record-kept");
        assert_eq!(rig.call(client, &[b"DEL", key]), b":1\r\n");
        assert_eq!(rig.call(client, &[b"GET", key]), b"$-1\r\n", "old-record-kept: past a DEL");
    }
    rig.finish();
}
