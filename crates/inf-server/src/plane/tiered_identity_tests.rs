//! A tiered command waits on a cold read, and other owners run meanwhile.
//! What it asks the index afterwards is whether the record it read is still
//! the key's. Each test runs the plane's own command over a simulated disk,
//! holds a read in the driver's place, and moves records under it.
//!
//! The oracle is the reply a client is owed: the last value it wrote, or the
//! absence after its delete.

use std::pin::pin;
use std::task::{Context, Poll, Waker};

use inf_fabric::{Mesh, MeshConfig};
use inf_log::fs::sim::SimDisk;
use inf_log::{LogGeometry, SegmentConfig, SegmentRotor, StagingConfig};

use super::*;
use crate::tier_cell::TierCell;

pub(super) const NS: NsId = NsId(16);
/// Cold reads one command may issue here before it counts as endless. The
/// longest right answer takes three (a neighbour, the key, its blob), and a
/// write that gives up after its 32 restarts takes 99.
const READS_MAX: usize = 128;
const BLOB_BYTES: usize = 6_000;
/// The rig's `BLOB-THRESHOLD`: `BLOB_BYTES` is a blob, `LONG_BYTES` under the
/// second one is a record of two read windows.
pub(super) const BLOB_THRESHOLD: u32 = 4 << 10;
const LONG_THRESHOLD: u32 = 32 << 10;
const LONG_BYTES: usize = 20_000;

/// Swaps the grants a rig's tier cell runs on for those it lent.
type LendBack = Box<dyn FnMut(&mut TierCell<SimDisk>)>;

/// How a read's completion comes: its bytes as the disk has them, with a bit
/// flipped in the first frame, or the device's error.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Landed {
    Whole,
    Spoiled,
    Failed,
}

pub(super) struct Rig {
    pub(super) plane: ServerPlane<NoopObserver, SimDisk>,
    pub(super) disk: SimDisk,
    /// Drops the lent grants' lane at the rig's end.
    lend_back: LendBack,
}

impl Drop for Rig {
    fn drop(&mut self) {
        if let Some(tier) = self.plane.shared.tier.borrow_mut().as_mut() {
            (self.lend_back)(tier);
        }
    }
}

impl Rig {
    /// One cell with one tiered namespace: durable, no reconciler running.
    pub(super) fn new(blob_threshold_bytes: u32) -> Rig {
        let spec = inf_store::TierSpec {
            blob_threshold_bytes,
            ..inf_store::TierSpec::for_budget(4 << 20)
        };
        let ns = inf_store::NsSpec {
            id: NS,
            name: b"tiered".to_vec(),
            mode: NsMode::Durable,
            fsync: Some(FsyncClass::Everysec),
            policy: None,
            maxmemory: None,
            tier: Some(spec),
            path_entries_max: None,
        };
        let fabric = Mesh::new(1, MeshConfig::default()).into_iter().next().expect("one cell");
        let seed =
            KeyspaceSeed::Uncataloged { cfg: inf_store::StoreConfig::default(), specs: vec![ns] };
        let (node, admission) = NodeInfo::try_default().expect("fixture cache allocation");
        let (mut plane, _serve_mark, _timer_set, _executor) = ServerPlane::new(
            CellId(0),
            1,
            -1,
            seed,
            fabric,
            Rc::new(node),
            admission,
            NoopObserver,
            false,
        )
        .expect("the plane");
        let disk = SimDisk::new();
        let log = std::path::PathBuf::from("/data/shard-0/log");
        disk.create_dir_all(&log).expect("the log directory");
        disk.create_dir_all("/data/shard-0/ckpt".as_ref()).expect("the checkpoint directory");
        let geometry = LogGeometry::new(
            StagingConfig::with_capacity(1 << 20),
            SegmentConfig { segment_bytes: 4 << 20, ..Default::default() },
        )
        .expect("a legal geometry");
        let rotor =
            SegmentRotor::create_fresh_deferred(disk.clone(), log, geometry).expect("a segment");
        let cfg = crate::DurableConfig {
            data_dir: "/data".into(),
            geometry,
            ckpt: inf_log::CkptConfig::default(),
            recover: Default::default(),
            flush_bound: 1,
            fua_p50_us_probed: 0,
            device: Default::default(),
            fill: Default::default(),
            group: Default::default(),
            ack_wakes_per_turn: crate::limits::ACK_WAKES_PER_TURN,
        };
        plane.enable_durable(disk.clone(), &cfg, 0, rotor, None).expect("the durable cell");
        let mut lender = TierCell::standalone(
            disk.clone(),
            0,
            "/data/shard-0".into(),
            Rc::clone(&plane.shared.census),
        );
        {
            let mut tier = plane.shared.tier.borrow_mut();
            let tier = tier.as_mut().expect("enable_durable built tier state");
            tier.swap_grants(&mut lender);
            tier.create_ns(NS, &spec);
        }
        Rig { plane, disk, lend_back: Box::new(move |tier| tier.swap_grants(&mut lender)) }
    }

    pub(super) fn table<R>(&self, read: impl FnOnce(&mut TieredTable) -> R) -> R {
        let mut ks = self.plane.shared.store.borrow_mut();
        read(ks.tiered_store_mut(NS).expect("the tiered table"))
    }

    fn tail(&self) -> LogicalAddr {
        self.table(|table| table.space().tail())
    }

    /// Seals and flushes every record written so far. All of them stay in RAM.
    pub(super) fn flush(&self) {
        let end = self.tail();
        self.flush_to(end);
        // Only full frames are claimed durable while a file is open, and a
        // round's end is claimed whole: a second round fills the first's frame.
        for filler in 0..2u8 {
            let key = [b"filler:".as_slice(), &end.to_raw().to_le_bytes(), &[filler]].concat();
            self.ok(&[b"SET", &key, &[filler; 3_000]]);
        }
        self.flush_to(self.tail());
        self.table(|table| {
            let flushed = table.space().flushed();
            assert!(flushed >= end, "VACUOUS: on the disk up to {flushed:?}, not {end:?}");
        });
    }

    fn flush_to(&self, to: LogicalAddr) {
        self.table(|table| table.space_mut().advance_ro_boundary(to));
        let mut tier = self.plane.shared.tier.borrow_mut();
        let mut ks = self.plane.shared.store.borrow_mut();
        tier.as_mut().expect("tier state").flush_sealed(&mut ks);
    }

    /// Releases the RAM below `to`: the flushed records there are cold.
    fn demote_below(&self, to: LogicalAddr) {
        self.table(|table| table.space_mut().advance_head(to));
    }

    /// `argv` to its reply; `held(n)` runs while the command's `n`-th cold
    /// read is out, before its bytes land. A command that asks for more than
    /// [`READS_MAX`] reads does not end.
    fn run(&self, argv: &[&[u8]], held: impl FnMut(usize)) -> String {
        self.run_spoiled(argv, usize::MAX, held)
    }

    /// [`run`](Self::run) whose read `spoiled` lands with a bit flipped in its
    /// first frame, which then fails its check.
    fn run_spoiled(&self, argv: &[&[u8]], spoiled: usize, mut held: impl FnMut(usize)) -> String {
        let shared = &self.plane.shared;
        let origin = ExecOrigin::Conn(0, 0);
        let mut command =
            pin!(scatter::ns_run_local(shared, origin, Protocol::Resp2, 1, 0, NS, argv));
        let mut cx = Context::from_waker(Waker::noop());
        let cold = shared.tier.borrow().as_ref().and_then(|t| t.cold.clone()).expect("an engine");
        for read in 0..=READS_MAX {
            if let Poll::Ready(reply) = command.as_mut().poll(&mut cx) {
                return String::from_utf8_lossy(reply.bytes()).into_owned();
            }
            let mut ops = Vec::new();
            cold.drain(|op| ops.push(op));
            assert_eq!(ops.len(), 1, "the command waits on one cold read ({read} before it)");
            held(read);
            let landed = if read == spoiled { Landed::Spoiled } else { Landed::Whole };
            self.land(&cold, ops.pop().expect("one read"), landed);
        }
        format!("no reply after {READS_MAX} cold reads")
    }

    /// The bytes of the read `op` land, as the driver's completion does.
    pub(super) fn land(&self, cold: &inf_runtime::ColdReads, op: IoOp, landed: Landed) {
        let IoOp::TierRead { fd, offset, buf, token } = op else {
            panic!("a cold read drains as a tier read")
        };
        let mut bytes = vec![0u8; buf.len() as usize];
        self.disk.driver_read_at(fd, offset, &mut bytes).expect("a sim read");
        bytes[0] ^= u8::from(landed == Landed::Spoiled);
        crate::log_bytes::landing::land_read(&buf, &bytes);
        let ended = if landed == Landed::Failed { Err(5) } else { Ok(()) };
        assert_eq!(cold.record_completion(token, ended, 0), inf_runtime::ColdReceipt::Recorded);
        let mut turn = inf_runtime::ColdTurn::begin();
        let _ = cold.deliver_ready(turn.delivery(), 0);
    }

    fn reply(&self, argv: &[&[u8]]) -> String {
        self.run(argv, |_| {})
    }

    pub(super) fn ok(&self, argv: &[&[u8]]) {
        assert_eq!(self.reply(argv), "+OK\r\n", "the setup's write");
    }

    /// Every record so far leaves RAM.
    fn chill(&self) {
        let end = self.tail();
        self.flush();
        self.demote_below(end);
    }

    /// Rewrites `key`'s record at `at`, of `len` bytes, in the table alone, as
    /// another client's write does: while a read is held, that client's own
    /// command would wait for a read too. Returns the record's new address.
    fn rewrite_at(&self, key: &[u8], at: LogicalAddr, len: usize, value: &[u8]) -> LogicalAddr {
        self.table(|table| {
            let hash = table.hash_key(key);
            assert!(table.contains_pair(hash, at), "VACUOUS: no record of the key at {at:?}");
            let now = table.update(key, value, hash, at, record_len(key, len), 0).expect("room");
            assert_ne!(now, at, "VACUOUS: the record did not move");
            now
        })
    }

    /// The table's counts of begun-again writes and deletes, and of failed
    /// cold reads.
    fn counts(&self) -> (u64, u64) {
        self.table(|table| {
            let counters = table.space().counters();
            (counters.write_replans, counters.cold_read_errors)
        })
    }

    /// The slots of the pair's hashes, RAM and cold: its records.
    fn records_of(&self, pair: &Pair) -> usize {
        self.table(|table| {
            let hashes = [table.hash_key(&pair.front), table.hash_key(&pair.behind)];
            let mut slots = Vec::new();
            let _ = table.scan_slots(0, usize::MAX, |hash, addr| {
                if hashes.contains(&hash) {
                    slots.push(addr);
                }
            });
            slots.len()
        })
    }
}

/// The bytes of `key`'s record around a value of `len`.
fn record_len(key: &[u8], len: usize) -> usize {
    TieredTable::RECORD_HEADER_LEN + key.len() + len
}

fn bulk(value: &[u8]) -> String {
    format!("${}\r\n{}\r\n", value.len(), String::from_utf8_lossy(value))
}

/// A reply cut to its first bytes, for a failure's line.
fn seen(reply: &str) -> String {
    format!("{:?} ({} bytes)", reply.chars().take(40).collect::<String>(), reply.len())
}

/// Two keys the index offers one slot for: `front` is written first, so its
/// slot is probed first, and every later write of a key keeps its slot.
struct Pair {
    front: Vec<u8>,
    behind: Vec<u8>,
}

/// What a pair's two keys share.
#[derive(Copy, Clone, PartialEq, Debug)]
enum Shares {
    /// The whole hash: a pair no client makes.
    Hash,
    /// The index's filter and the home group: one pair of keys in 2²² there.
    Filter,
}

const KINDS: [Shares; 2] = [Shares::Hash, Shares::Filter];

fn pair(rig: &Rig, kind: Shares) -> Pair {
    let (front, behind) = match kind {
        Shares::Hash => {
            let (front, behind) = inf_store::forced_collision_pair(7);
            (front.to_vec(), behind.to_vec())
        }
        Shares::Filter => {
            inf_store::filter_collision_pairs(&rig.plane.shared.hasher, 7, 1).remove(0)
        }
    };
    rig.table(|table| {
        let same = table.hash_key(&front) == table.hash_key(&behind);
        assert_eq!(same, kind == Shares::Hash, "VACUOUS: not a pair of its kind");
    });
    Pair { front, behind }
}

/// One command on a cold key of a cold pair, nothing moving: `words` with the
/// key after the first, the reply it is owed and the value a `GET` finds.
struct AtRest<'a> {
    what: &'a str,
    value: &'a [u8],
    words: &'a [&'a [u8]],
    want: String,
    after: String,
}

/// Runs each row on the key in front of its neighbour and on the key behind.
fn at_rest(rows: &[AtRest<'_>]) {
    let mut failed = Vec::new();
    let sides = [false, true].into_iter().flat_map(|behind| KINDS.map(|kind| (behind, kind)));
    for row in rows {
        for (behind, kind) in sides.clone() {
            let rig = Rig::new(BLOB_THRESHOLD);
            let pair = pair(&rig, kind);
            rig.ok(&[b"SET", &pair.front, row.value]);
            rig.ok(&[b"SET", &pair.behind, row.value]);
            let end = rig.tail();
            rig.flush();
            rig.demote_below(end);
            let (key, other) =
                if behind { (&pair.behind, &pair.front) } else { (&pair.front, &pair.behind) };
            let mut argv: Vec<&[u8]> = vec![row.words[0], key];
            argv.extend(&row.words[1..]);
            assert!(neighbour_first(&rig, &pair), "VACUOUS: the two keys have two slots");
            let what = format!("{}, behind its neighbour: {behind}, one {kind:?}", row.what);
            let (reply, after) = (rig.reply(&argv), rig.reply(&[b"GET", key]));
            if (&reply, &after) != (&row.want, &row.after) {
                failed.push(format!("{what}: {}, then GET {}", seen(&reply), seen(&after)));
            }
            assert_eq!(rig.reply(&[b"GET", other]), bulk(row.value), "{what}: the neighbour");
        }
    }
    assert!(failed.is_empty(), "a cold key took its neighbour for itself:\n{}", failed.join("\n"));
}

/// Both keys cold and nothing moving: either is deleted at once.
#[test]
fn a_cold_key_behind_its_neighbour_is_deleted() {
    let blob = vec![b'b'; BLOB_BYTES];
    let small: &[u8] = b"small";
    let gone = || "$-1\r\n".to_owned();
    at_rest(&[
        AtRest {
            what: "DEL",
            value: small,
            words: &[b"DEL"],
            want: ":1\r\n".into(),
            after: gone(),
        },
        AtRest {
            what: "GETDEL",
            value: small,
            words: &[b"GETDEL"],
            want: bulk(small),
            after: gone(),
        },
        AtRest {
            what: "GETDEL of a blob",
            value: &blob,
            words: &[b"GETDEL"],
            want: bulk(&blob),
            after: gone(),
        },
    ]);
}

/// Both keys cold blobs and nothing moving: a write that reads the old value
/// lands on either.
#[test]
fn a_cold_blob_behind_its_neighbour_is_rewritten() {
    let blob = vec![b'b'; BLOB_BYTES];
    let grown = [blob.as_slice(), b"!"].concat();
    at_rest(&[
        AtRest {
            what: "APPEND to a blob",
            value: &blob,
            words: &[b"APPEND", b"!"],
            want: format!(":{}\r\n", grown.len()),
            after: bulk(&grown),
        },
        AtRest {
            what: "GETSET of a blob",
            value: &blob,
            words: &[b"GETSET", b"new"],
            want: bulk(&blob),
            after: bulk(b"new"),
        },
        AtRest {
            what: "SET of a blob",
            value: &blob,
            words: &[b"SET", b"new"],
            want: "+OK\r\n".into(),
            after: bulk(b"new"),
        },
    ]);
}

/// A cold key and its neighbour in RAM, whose slot is probed first. Returns
/// the pair and the tail below which the neighbour lies too.
fn cold_key_warm_neighbour(rig: &Rig, kind: Shares, value: &[u8]) -> (Pair, LogicalAddr) {
    let pair = pair(rig, kind);
    rig.ok(&[b"SET", &pair.front, b"n"]);
    rig.ok(&[b"SET", &pair.behind, value]);
    let key_end = rig.tail();
    // Another length: the neighbour moves to the tail, its slot stays first.
    rig.ok(&[b"SET", &pair.front, b"neighbour"]);
    let neighbour_end = rig.tail();
    rig.flush();
    rig.demote_below(key_end);
    (pair, neighbour_end)
}

/// Whether the cold slot the index offers first for each key is the same one.
fn neighbour_first(rig: &Rig, pair: &Pair) -> bool {
    rig.table(|table| {
        let first = |key: &[u8]| match KeySearch::new(key, table.hash_key(key)).probe(table) {
            Probed::Cold(candidate) => Some(candidate.at(0)),
            Probed::Ram(_) | Probed::Miss => None,
        };
        first(&pair.front).is_some_and(|front| first(&pair.behind) == Some(front))
    })
}

/// The key is cold and its neighbour in RAM. While the key's bytes are read
/// the neighbour goes cold, and its slot is probed first: the key's record
/// has not moved, so its value is the answer and its slot the one written.
#[test]
fn a_neighbour_that_goes_cold_inside_the_read_hides_no_key() {
    let blob = vec![b'b'; BLOB_BYTES];
    let small: &[u8] = b"small";
    let gone = || "$-1\r\n".to_owned();
    type Row<'a> = (&'a str, &'a [u8], &'a [&'a [u8]], String, String, usize);
    // What it is, the value, the command, its reply, the value after, the pair's records after.
    let rows: [Row<'_>; 9] = [
        ("GET", small, &[b"GET", b"K"], bulk(small), bulk(small), 2),
        ("GET of a blob", &blob, &[b"GET", b"K"], bulk(&blob), bulk(&blob), 2),
        ("MGET", small, &[b"MGET", b"K"], format!("*1\r\n{}", bulk(small)), bulk(small), 2),
        ("EXISTS", small, &[b"EXISTS", b"K"], ":1\r\n".into(), bulk(small), 2),
        ("DEL", small, &[b"DEL", b"K"], ":1\r\n".into(), gone(), 1),
        ("GETDEL of a blob", &blob, &[b"GETDEL", b"K"], bulk(&blob), gone(), 1),
        ("SET", small, &[b"SET", b"K", b"new"], "+OK\r\n".into(), bulk(b"new"), 2),
        ("SETNX", small, &[b"SETNX", b"K", b"new"], ":0\r\n".into(), bulk(small), 2),
        ("APPEND", small, &[b"APPEND", b"K", b"!"], ":6\r\n".into(), bulk(b"small!"), 2),
    ];
    let mut failed = Vec::new();
    let rows = rows.iter().flat_map(|row| KINDS.map(|kind| (row, kind)));
    for ((what, value, words, want, after, records), kind) in rows {
        let what = format!("{what}, one {kind:?}");
        let rig = Rig::new(BLOB_THRESHOLD);
        let (pair, neighbour_end) = cold_key_warm_neighbour(&rig, kind, value);
        assert!(!neighbour_first(&rig, &pair), "VACUOUS: {what}: the neighbour is cold already");
        let argv: Vec<&[u8]> =
            words.iter().map(|&word| if word == b"K" { &pair.behind[..] } else { word }).collect();
        let mut hidden = false;
        let reply = rig.run(&argv, |read| {
            if read == 0 {
                rig.demote_below(neighbour_end);
                hidden = neighbour_first(&rig, &pair);
            }
        });
        assert!(hidden, "VACUOUS: {what}: no cold neighbour stands first inside the read");
        let (value, held) = (rig.reply(&[b"GET", &pair.behind]), rig.records_of(&pair));
        if (&reply, &value, &held) != (want, after, records) {
            failed.push(format!(
                "{what}: {}, then GET {}, {held} records of the pair",
                seen(&reply),
                seen(&value)
            ));
        }
        assert_eq!(rig.reply(&[b"GET", &pair.front]), bulk(b"neighbour"), "{what}: the neighbour");
    }
    assert!(failed.is_empty(), "the key was hidden:\n{}", failed.join("\n"));
}

/// A record longer than one read window: a neighbour that goes cold between
/// its windows moved nothing, so the record is read once.
#[test]
fn a_long_record_is_read_once_when_a_neighbour_goes_cold_between_its_windows() {
    let long = vec![b'l'; LONG_BYTES];
    for kind in KINDS {
        let rig = Rig::new(LONG_THRESHOLD);
        let (pair, neighbour_end) = cold_key_warm_neighbour(&rig, kind, &long);
        let (mut reads, mut hidden) = (0, false);
        let reply = rig.run(&[b"GET", &pair.behind], |read| {
            reads = read + 1;
            if read == 1 {
                rig.demote_below(neighbour_end);
                hidden = neighbour_first(&rig, &pair);
            }
        });
        assert!(hidden, "VACUOUS: no cold neighbour stands first between the windows");
        assert_eq!(reply, bulk(&long), "one {kind:?}");
        assert_eq!(reads, 2, "two windows hold the record, one {kind:?}");
    }
}

/// `key` holds `2222` in RAM over its cold record, a twin no one has read.
fn cold_twin(rig: &Rig, key: &[u8]) {
    rig.ok(&[b"SET", key, b"1111"]);
    let end = rig.tail();
    rig.flush();
    rig.demote_below(end);
    rig.table(|table| table.set_shadow_enabled(true));
    rig.ok(&[b"SET", key, b"2222"]);
    assert_eq!(rig.table(|table| table.shadow_unverified()), 1, "VACUOUS: no cold twin to read");
}

/// `GETDEL` reads its value, then waits for the read of a cold twin. A write
/// of the key at the same length meanwhile keeps the record's address: the
/// value it answers is the one its delete ends.
#[test]
fn getdel_answers_the_value_its_delete_ends() {
    let rig = Rig::new(BLOB_THRESHOLD);
    let key: &[u8] = b"twin";
    cold_twin(&rig, key);
    let mut rewritten = false;
    let reply = rig.run(&[b"GETDEL", key], |read| {
        assert_eq!(read, 0, "the twin's read alone");
        let tail = rig.tail();
        rig.ok(&[b"SET", key, b"3333"]);
        rewritten = rig.tail() == tail;
    });
    assert!(rewritten, "VACUOUS: the write did not keep the record's address");
    assert_eq!(reply, bulk(b"3333"), "an acknowledged value was deleted unread");
    assert_eq!(rig.reply(&[b"GET", key]), "$-1\r\n", "deleted");
}

/// Reads a command makes when each one's record moves inside it.
const MOVED_READS: usize = 1 + KEY_RESTARTS_MAX as usize;

/// The key's cold record moves, and is cold again, inside every read of it:
/// past [`KEY_RESTARTS_MAX`] restarts the resolve answers the typed retry.
#[test]
fn a_record_that_moves_inside_every_read_is_a_typed_retry() {
    let rig = Rig::new(BLOB_THRESHOLD);
    let key: &[u8] = b"moving";
    let value = |turn: usize| [b'a' + turn as u8; 100];
    let chill = || {
        let end = rig.tail();
        rig.flush();
        rig.demote_below(end);
    };
    rig.ok(&[b"SET", key, &value(0)]);
    chill();
    let mut reads = 0;
    let reply = rig.run(&[b"GET", key], |read| {
        reads = read + 1;
        // Moved in the table: a client's `SET` would wait for the read held.
        rig.table(|table| {
            let hash = table.hash_key(key);
            let Probed::Cold(record) = KeySearch::new(key, hash).probe(table) else {
                panic!("VACUOUS: the record is not cold");
            };
            let len = TieredTable::RECORD_HEADER_LEN + key.len() + value(0).len();
            table.update(key, &value(reads), hash, record.at(0), len, 0).expect("room");
        });
        chill();
    });
    assert_eq!((reply, reads), (format!("-{ERR_KEY_KEPT_CHANGING}\r\n"), MOVED_READS));
    assert_eq!(rig.reply(&[b"GET", key]), bulk(&value(reads)), "the last value stands");
}

/// The key is rewritten at another length while its cold twin is read, so its
/// record moves: the delete begins again, once and counted, on the new record.
#[test]
fn a_delete_begins_again_when_its_record_moves_inside_the_twins_read() {
    let key: &[u8] = b"twin";
    let new: &[u8] = b"a longer value";
    for (verb, want) in [(b"DEL".as_slice(), ":1\r\n".to_owned()), (b"GETDEL", bulk(new))] {
        let what = String::from_utf8_lossy(verb);
        let rig = Rig::new(BLOB_THRESHOLD);
        cold_twin(&rig, key);
        let mut reads = 0;
        let reply = rig.run(&[verb, key], |read| {
            reads = read + 1;
            rig.ok(&[b"SET", key, new]);
        });
        assert_eq!((reply, reads), (want, 1), "{what}: the twin is read once");
        let replans = rig.table(|table| table.space().counters().write_replans);
        assert_eq!(replans, 1, "{what}: counted in tiering_write_replans");
        assert_eq!(rig.reply(&[b"GET", key]), "$-1\r\n", "{what}: deleted");
    }
}

/// A record of two read windows moves between them: what a write or a delete
/// acts on is the record that stands then, in RAM or cold again, and never the
/// address whose first window named the key.
#[test]
fn a_long_record_that_moves_between_its_windows_is_not_written_at_its_old_address() {
    let (old, new) = (vec![b'o'; LONG_BYTES], vec![b'n'; LONG_BYTES]);
    let grown = [new.as_slice(), b"!"].concat();
    let key: &[u8] = b"long";
    let rows: [(&[&[u8]], String, String); 3] = [
        (&[b"APPEND", key, b"!"], format!(":{}\r\n", grown.len()), bulk(&grown)),
        (&[b"GETSET", key, b"set"], bulk(&new), bulk(b"set")),
        (&[b"GETDEL", key], bulk(&new), "$-1\r\n".to_owned()),
    ];
    for (argv, want, after) in &rows {
        for cold_again in [false, true] {
            let what = format!("{}, cold again: {cold_again}", String::from_utf8_lossy(argv[0]));
            let rig = Rig::new(LONG_THRESHOLD);
            let at = rig.tail();
            rig.ok(&[b"SET", key, &old]);
            rig.chill();
            let mut reads = 0;
            let reply = rig.run(argv, |read| {
                reads = read + 1;
                if read == 1 {
                    rig.rewrite_at(key, at, LONG_BYTES, &new);
                    if cold_again {
                        rig.chill();
                    }
                }
            });
            assert_eq!(
                (seen(&reply), reads),
                (seen(want), if cold_again { 4 } else { 2 }),
                "{what}"
            );
            assert_eq!(&rig.reply(&[b"GET", key]), after, "{what}: the value after");
        }
    }
}

/// A record passed over stays passed over: the key behind its neighbour moves
/// inside its own read, and the search that begins again reads it next.
#[test]
fn a_search_that_begins_again_reads_no_neighbour_twice() {
    for kind in KINDS {
        let rig = Rig::new(BLOB_THRESHOLD);
        let pair = pair(&rig, kind);
        rig.ok(&[b"SET", &pair.front, b"n"]);
        let at = rig.tail();
        rig.ok(&[b"SET", &pair.behind, b"old"]);
        rig.chill();
        assert!(neighbour_first(&rig, &pair), "VACUOUS: the two keys have two slots");
        let mut reads = 0;
        let reply = rig.run(&[b"GET", &pair.behind], |read| {
            reads = read + 1;
            if read == 1 {
                rig.rewrite_at(&pair.behind, at, b"old".len(), b"moved");
                rig.chill();
            }
        });
        assert_eq!((reply, reads), (bulk(b"moved"), 3), "one {kind:?}");
    }
}

/// A frame that fails its check ends the command typed and counted, in either
/// window of a record that stands. One of a record that moved says nothing.
#[test]
fn a_spoiled_window_is_a_read_error_only_of_a_record_that_stands() {
    let (old, new) = (vec![b'o'; LONG_BYTES], vec![b'n'; LONG_BYTES]);
    let key: &[u8] = b"long";
    for (spoiled, moves) in [(0, false), (1, false), (0, true), (1, true)] {
        let what = format!("window {spoiled}, the record moves: {moves}");
        let rig = Rig::new(LONG_THRESHOLD);
        let at = rig.tail();
        rig.ok(&[b"SET", key, &old]);
        rig.chill();
        let mut reads = 0;
        let reply = rig.run_spoiled(&[b"GET", key], spoiled, |read| {
            reads = read + 1;
            if moves && read == spoiled {
                rig.rewrite_at(key, at, LONG_BYTES, &new);
            }
        });
        let want = if moves { bulk(&new) } else { format!("-{ERR_COLD_IO}\r\n") };
        assert_eq!((seen(&reply), reads), (seen(&want), spoiled + 1), "{what}");
        assert_eq!(rig.counts(), (0, u64::from(!moves)), "{what}: the failed read counted");
    }
}

/// The key's blob record moves inside each read of its extent, `moves` times
/// or at every one: a write and a delete that answer the old value begin again on the record that
/// stands, each time counted, and past [`KEY_RESTARTS_MAX`] answer the typed
/// retry with nothing changed.
#[test]
fn a_blob_that_moves_inside_its_extents_read_is_begun_again_a_bounded_number_of_times() {
    let new = vec![b'n'; BLOB_BYTES];
    let grown = [new.as_slice(), b"!"].concat();
    let key: &[u8] = b"hot";
    let busy = format!("-{ERR_KEY_KEPT_CHANGING}\r\n");
    let rows: [(&[&[u8]], String, String); 3] = [
        (&[b"APPEND", key, b"!"], format!(":{}\r\n", grown.len()), bulk(&grown)),
        (&[b"GETSET", key, b"set"], bulk(&new), bulk(b"set")),
        (&[b"GETDEL", key], bulk(&new), "$-1\r\n".to_owned()),
    ];
    for (argv, want, after) in &rows {
        for moves in [1, KEY_RESTARTS_MAX as usize, usize::MAX] {
            let ends = moves <= KEY_RESTARTS_MAX as usize;
            let what = format!("{}, {moves} moves", String::from_utf8_lossy(argv[0]));
            let rig = Rig::new(BLOB_THRESHOLD);
            let mut at = rig.tail();
            rig.ok(&[b"SET", key, &vec![b'o'; BLOB_BYTES]]);
            let sealed = sealed_extent(&rig, &new);
            let mut reads = 0;
            let reply = rig.run(argv, |read| {
                reads = read + 1;
                if read < moves {
                    at = rig.table(|table| {
                        let hash = table.hash_key(key);
                        let len = record_len(key, inf_store::EXTENT_REF_LEN);
                        table.update_extent(key, hash, &sealed, at, len, 0).expect("room")
                    });
                }
            });
            let begun = moves.min(MOVED_READS);
            let want = if ends { want } else { &busy };
            assert_eq!(
                (seen(&reply), reads),
                (seen(want), begun + usize::from(ends)),
                "{what}: one read of the extent a turn"
            );
            assert_eq!(rig.counts(), (begun as u64, 0), "{what}: each counted");
            let after = if ends { after } else { &bulk(&new) };
            assert_eq!(&rig.reply(&[b"GET", key]), after, "{what}: the value after");
        }
    }
}

/// A command that needs none of a blob's bytes opens no extent (ADR-0255 D2):
/// not a write or a delete that displaces it, and not a reader of its length,
/// its type or its presence. One that answers or extends the value reads it
/// once.
#[test]
fn a_command_that_needs_no_byte_of_a_blob_reads_no_extent() {
    let key: &[u8] = b"hot";
    let old = vec![b'o'; BLOB_BYTES];
    let blob = vec![b'n'; BLOB_BYTES];
    let grown = format!(":{}\r\n", BLOB_BYTES + 1);
    let length = format!(":{BLOB_BYTES}\r\n");
    let rows: [(&[&[u8]], &str, usize); 17] = [
        (&[b"SET", key, b"small"], "+OK\r\n", 0),
        (&[b"SET", key, &blob], "+OK\r\n", 0),
        (&[b"SET", key, &blob, b"XX"], "+OK\r\n", 0),
        (&[b"SET", key, &blob, b"NX"], "$-1\r\n", 0),
        (&[b"SETNX", key, b"small"], ":0\r\n", 0),
        (&[b"MSET", key, &blob, b"other", b"1"], "+OK\r\n", 0),
        (&[b"DEL", key], ":1\r\n", 0),
        (&[b"UNLINK", key], ":1\r\n", 0),
        (&[b"STRLEN", key], &length, 0),
        (&[b"SETRANGE", key, b"0", b""], &length, 0),
        (&[b"EXISTS", key], ":1\r\n", 0),
        (&[b"TYPE", key], "+string\r\n", 0),
        (&[b"TTL", key], ":-1\r\n", 0),
        (&[b"APPEND", key, b"!"], &grown, 1),
        (&[b"SETRANGE", key, b"0", b"x"], &length, 1),
        (&[b"GETRANGE", key, b"0", b"2"], "$3\r\nooo\r\n", 1),
        (&[b"INCR", key], "-ERR value is not an integer or out of range\r\n", 1),
    ];
    for (argv, want, extents) in rows {
        let what = argv.iter().map(|a| String::from_utf8_lossy(&a[..a.len().min(9)]));
        let what = what.collect::<Vec<_>>().join(" ");
        let rig = Rig::new(BLOB_THRESHOLD);
        rig.ok(&[b"SET", key, &old]);
        let mut reads = 0;
        let reply = rig.run(argv, |read| reads = read + 1);
        assert_eq!((seen(&reply), reads), (seen(want), extents), "{what}");
        assert_eq!(rig.plane.shared.node.blob_extents_read.get(), extents as u64, "{what}");
    }
}

/// The answers beside a blob's: of a key that is absent, of one whose record is
/// cold, and of one whose cold read fails, which is an error and never "not
/// there", the whole answer of an `MGET` that has a key after it.
#[test]
fn an_absent_a_cold_and_an_unreadable_key_have_their_own_answers() {
    let key: &[u8] = b"hot";
    let failed = format!("-{ERR_COLD_IO}\r\n");
    let value = bulk(b"old");
    let pair = |first: &str| format!("*2\r\n{first}$1\r\n1\r\n");
    let rows: [(&[&[u8]], &str, &str); 8] = [
        (&[b"GET", key], "$-1\r\n", &value),
        (&[b"GETEX", key], "$-1\r\n", &value),
        (&[b"MGET", key, b"other"], &pair("$-1\r\n"), &pair(&value)),
        (&[b"STRLEN", key], ":0\r\n", ":3\r\n"),
        (&[b"TYPE", key], "+none\r\n", "+string\r\n"),
        (&[b"TTL", key], ":-2\r\n", ":-1\r\n"),
        (&[b"SET", key, b"new", b"XX"], "$-1\r\n", "+OK\r\n"),
        (&[b"SET", key, b"new", b"NX"], "+OK\r\n", "$-1\r\n"),
    ];
    for (argv, absent, cold) in rows {
        for (stands, spoiled, want) in
            [(false, usize::MAX, absent), (true, usize::MAX, cold), (true, 0, failed.as_str())]
        {
            let what = argv.iter().map(|a| String::from_utf8_lossy(a)).collect::<Vec<_>>();
            let what = format!("{}, stands: {stands}, spoiled: {spoiled}", what.join(" "));
            let rig = Rig::new(BLOB_THRESHOLD);
            if stands {
                rig.ok(&[b"SET", key, b"old"]);
                rig.chill();
            }
            rig.ok(&[b"SET", b"other", b"1"]);
            let mut reads = 0;
            let reply = rig.run_spoiled(argv, spoiled, |read| reads = read + 1);
            assert_eq!((reply.as_str(), reads), (want, usize::from(stands)), "{what}");
            assert_eq!(rig.counts(), (0, u64::from(spoiled == 0)), "{what}: the failure counted");
        }
    }
    let rig = Rig::new(BLOB_THRESHOLD);
    let refused: [(&[&[u8]], &str); 2] = [
        (&[b"GETEX", key, b"EX", b"5"], ERR_NO_EXPIRY),
        (&[b"MSET", key, b"1", b"other"], "ERR wrong number of arguments for 'mset' command"),
    ];
    for (argv, want) in refused {
        assert_eq!(rig.reply(argv), format!("-{want}\r\n"));
    }
}

/// The shadow arm takes a `SET` that asks nothing of the old record and stores
/// its value inline (ADR-0093 D1). Over a cold record every other `SET` reads
/// it and leaves no ticket.
#[test]
fn a_set_that_asks_or_stores_a_blob_takes_no_ticket() {
    let key: &[u8] = b"hot";
    let blob = vec![b'n'; BLOB_BYTES];
    let old = bulk(b"old");
    let rows: [(&[&[u8]], &str, usize, usize); 5] = [
        (&[b"SET", key, b"new"], "+OK\r\n", 1, 0),
        (&[b"SET", key, b"new", b"XX"], "+OK\r\n", 0, 1),
        (&[b"SET", key, b"new", b"NX"], "$-1\r\n", 0, 1),
        (&[b"SET", key, b"new", b"GET"], &old, 0, 1),
        (&[b"SET", key, &blob], "+OK\r\n", 0, 1),
    ];
    for (argv, want, tickets, cold_reads) in rows {
        let rig = Rig::new(BLOB_THRESHOLD);
        rig.ok(&[b"SET", key, b"old"]);
        rig.chill();
        rig.table(|table| table.set_shadow_enabled(true));
        let mut reads = 0;
        let reply = rig.run(argv, |read| reads = read + 1);
        let held = rig.table(|table| table.shadow_unverified());
        let what = argv.last().map(|a| String::from_utf8_lossy(&a[..a.len().min(9)]));
        assert_eq!((reply.as_str(), held, reads), (want, tickets, cold_reads), "{what:?}");
    }
}

/// A blob whose extent fails its check answers the typed error, counted once.
#[test]
fn a_spoiled_extent_is_a_counted_read_error() {
    let rig = Rig::new(BLOB_THRESHOLD);
    rig.ok(&[b"SET", b"hot", &vec![b'o'; BLOB_BYTES]]);
    for (failures, argv) in [(1, [b"GET".as_slice(), b"hot"]), (2, [b"MGET", b"hot"])] {
        let reply = rig.run_spoiled(&argv, 0, |_| {});
        assert_eq!(reply, format!("-{ERR_BLOB_READ}\r\n"));
        assert_eq!(rig.counts(), (0, failures));
    }
}

/// A sealed extent of the rig's namespace that holds `value`.
fn sealed_extent(rig: &Rig, value: &[u8]) -> inf_log::blob::SealedExtent {
    let id = rig.table(TieredTable::allocate_extent_id);
    let tier = rig.plane.shared.tier.borrow();
    let tier = tier.as_ref().expect("tier state");
    let ns = tier.ns(NS).expect("the namespace's");
    let mut writer = inf_log::blob::ExtentWriter::create(
        tier.fs(),
        &ns.dir,
        inf_log::blob::ExtentId(id),
        tier.cell_index(),
        NS,
        value.len() as u64,
        ns.io_mode,
    )
    .expect("an extent");
    writer.append_chunk(value).expect("its bytes");
    writer.finish().expect("sealed")
}

/// The reconciler settles the winner's ticket while a delete reads the same
/// twin: the delete begins again, once and counted, with no twin left to read.
#[test]
fn a_delete_whose_ticket_is_settled_inside_the_twins_read_begins_again() {
    let key: &[u8] = b"twin";
    for (verb, want) in [(b"DEL".as_slice(), ":1\r\n".to_owned()), (b"GETDEL", bulk(b"2222"))] {
        let what = String::from_utf8_lossy(verb);
        let rig = Rig::new(BLOB_THRESHOLD);
        let at = rig.tail();
        rig.ok(&[b"SET", key, b"1111"]);
        let twin =
            rig.table(|table| table.space().bytes(at, record_len(key, b"1111".len())).to_vec());
        assert_eq!(TieredTable::decode_record(&twin).key, key, "VACUOUS: not the twin's bytes");
        rig.chill();
        rig.table(|table| table.set_shadow_enabled(true));
        rig.ok(&[b"SET", key, b"2222"]);
        let mut reads = 0;
        let reply = rig.run(&[verb, key], |read| {
            reads = read + 1;
            rig.table(|table| {
                let verdict = table.resolve_shadow(table.hash_key(key), at, &twin);
                assert_eq!(verdict, inf_store::ShadowVerdict::SameKey, "VACUOUS: not settled");
            });
        });
        assert_eq!((reply, reads), (want, 1), "{what}: the twin is read once");
        assert_eq!(rig.counts(), (1, 0), "{what}: one restart, counted");
        assert_eq!(rig.reply(&[b"GET", key]), "$-1\r\n", "{what}: deleted");
    }
}
