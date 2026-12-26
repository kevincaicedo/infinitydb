//! The extents a boot writes (ADR-0257 D2, D3), under kills, power cuts, a
//! full disk and a refused directory sync: the shipped recovery driver over
//! the simulated disk, stepped to its end or to the cut.
//!
//! A client's map is the oracle: each start serves every value of it, and
//! after each the value files on the disk are the ones the table names, no
//! more and no fewer. The disk has room for one set of them, so a file a dead
//! start left behind is a boot that refuses.
//!
//! A record is long by the ring its start derives: the first life runs with
//! room for all of them, the lives after under a lowered `MEM-BUDGET`.
#![allow(
    clippy::disallowed_methods,
    reason = "test-only: a life's own unit, a fixture's whole listing and a file set aside by hand"
)]

use std::collections::{BTreeMap, BTreeSet};
use std::io;
use std::path::PathBuf;

use crash_matrix::{CELL, anchor, config, now};
use inf_foundation::bounded::CapCensus;
use inf_foundation::fault::{self, FaultSpec};
use inf_log::blob::{
    ExtentId, ExtentWriter, LifeExtentId, StartExtentIds, extent_device_bytes, list_extent_ids,
    list_quarantined_extent_ids, open_extent, quarantine_extent_file,
};
use inf_log::ckpt::SyncIckWriter;
use inf_log::fs::sim::SimDisk;
use inf_log::fs::{SegmentFile, SegmentFs};
use inf_log::{
    BLOB_CHUNK_BYTES, CkptConfig, LogGeometry, Lsn, MutationEffect, NsId, RecordView,
    SegmentConfig, SegmentRotor, StagingConfig, StagingRing, TierIoMode, UnitFixture,
    create_cell_dirs, write_unit,
};
use inf_server::{DurableConfig, Recovery, RecoveryProgress};
use inf_store::{
    ExtentRef, FsyncClass, Keyspace, NoSpill, NsMode, NsSpec, StoreConfig, TierSpec, TieredLookup,
};

#[path = "../receipt.rs"]
mod receipt;

const NS: NsId = NsId(17);
const MIB: usize = 1 << 20;
/// Budgets whose rings take a record of 16, 8, 4 and 2 MiB at most.
const HIGH: u64 = 30 << 20;
const MID: u64 = 12 << 20;
const LOW: u64 = 6 << 20;
const LOWEST: u64 = 3 << 20;
/// Small, for each cut copies the disk: half of it holds the longest record.
const SEGMENT_BYTES: u32 = 32 << 20;
/// A value just past the bound of the lowest budget.
const LONG: usize = 2 * MIB + 5;
/// A step's budget, below one extent's price: a step is one record.
const STEP_BYTES: u64 = 256 << 10;

type Model = BTreeMap<Vec<u8>, Vec<u8>>;

fn cfg() -> DurableConfig {
    let segment = SegmentConfig { segment_bytes: SEGMENT_BYTES, ..Default::default() };
    let staging = StagingConfig::with_capacity(inf_log::max_staging_capacity_bytes(segment));
    let geometry = LogGeometry::new(staging, segment).expect("a geometry");
    DurableConfig { geometry, ..config(SEGMENT_BYTES) }
}

fn shard() -> PathBuf {
    cfg().data_dir.join(format!("shard-{CELL}"))
}

fn ns_dir() -> PathBuf {
    shard().join(format!("ns-{}", NS.0))
}

fn keyspace(budget: u64) -> Keyspace {
    let census = CapCensus::new(inf_foundation::CellId(CELL)).0;
    let mut ks = Keyspace::new(StoreConfig::default(), &census);
    let spec = NsSpec {
        id: NS,
        name: b"t".to_vec(),
        mode: NsMode::Durable,
        fsync: Some(FsyncClass::Always),
        policy: None,
        maxmemory: None,
        tier: Some(TierSpec::for_budget(budget)),
        path_entries_max: None,
    };
    ks.ns_create(spec, &census).expect("the namespace");
    ks
}

/// `len` bytes that no other key, generation or offset shares.
fn value(key: &str, generation: u8, len: usize) -> Vec<u8> {
    let seed = key.bytes().fold(u64::from(generation) + 1, |seed, byte| {
        seed.wrapping_mul(257).wrapping_add(u64::from(byte))
    });
    (0..len as u64).map(|at| (seed.wrapping_add(at / 7).wrapping_mul(31) >> 3) as u8).collect()
}

/// One life of the node: its table, the log it appends to and the disk.
struct Life {
    disk: SimDisk,
    ks: Keyspace,
    rotor: SegmentRotor<SimDisk>,
    ring: StagingRing,
}

impl Life {
    /// The first life, on a disk with nothing on it.
    fn first(disk: &SimDisk) -> Life {
        let (cfg, disk) = (cfg(), disk.clone());
        let dirs = create_cell_dirs(&disk, &shard()).expect("dirs");
        let rotor = SegmentRotor::create_fresh(disk.clone(), dirs.log, cfg.geometry);
        let (rotor, ring) = (rotor.expect("rotor"), StagingRing::new(cfg.geometry));
        Life { disk, ks: keyspace(HIGH), rotor, ring }
    }

    /// A start under `budget`: ready, or what it refused with. Its directory
    /// syncs are deferred as the node's loop defers them, and never run: what
    /// a start owes ahead of its readiness it pays itself.
    fn start(disk: &SimDisk, budget: u64) -> io::Result<Life> {
        let (cfg, mut ks) = (cfg(), keyspace(budget));
        let census = CapCensus::new(inf_foundation::CellId(CELL)).0;
        let boot = Recovery::unpinned(disk.clone(), CELL, &cfg, anchor(), now(), census);
        let mut boot = boot.deferred_boot_sync();
        // Bound: every step makes progress.
        while boot.step(&mut ks, STEP_BYTES)? != RecoveryProgress::Complete {}
        drop(boot.take_boot_barrier_dirs());
        let done = boot.finish();
        let demotes = done.stats.tier_replay.counters.demote_steps;
        assert_eq!(demotes, 0, "the records fit: a checkpoint here images every one");
        let mut ring = StagingRing::new(cfg.geometry);
        ring.set_frame_epoch(done.rotor.resume_epoch());
        Ok(Life { disk: disk.clone(), ks, rotor: done.rotor, ring })
    }

    /// One record, durable in the log and applied to the table.
    fn log(&mut self, effect: &MutationEffect<'_>) -> Lsn {
        let at = self.ring.stage(effect).expect("stage");
        self.rotor.maintain(0).expect("maintain");
        let slot = self.rotor.begin_frame(self.ring.pending_frame_len(), 0).expect("reserve");
        let covered = slot.base().to_u64();
        let lease = self.ring.seal(slot.first_record_lsn(), covered, slot.layout());
        let frame = self.ring.leased_frame(&lease).to_vec();
        self.rotor.commit_frame(slot, &frame).expect("commit");
        let lsn = lease.lsn_of(at);
        self.ring.release(lease);
        let log_dir = shard().join("log");
        for name in self.disk.list_dir(&log_dir).expect("log dir") {
            let mut file = self.disk.open_write(&log_dir.join(name)).expect("open");
            file.sync_data().expect("sync");
        }
        self.disk.sync_dir(&log_dir).expect("sync log dir");
        let view = effect.record();
        if !matches!(view, RecordView::CkptBegin { .. }) {
            let _ = self.ks.apply_record(&view, now(), anchor(), &mut NoSpill).expect("applies");
        }
        lsn
    }

    /// A client's inline `SET`, acknowledged.
    fn set(&mut self, model: &mut Model, key: &str, value: Vec<u8>) {
        self.log(&MutationEffect::StringSet { ns: NS, key: key.as_bytes(), value: &value });
        model.insert(key.as_bytes().to_vec(), value);
    }

    /// A client's `SET` past the blob threshold, acknowledged; its extent.
    fn set_blob(&mut self, model: &mut Model, key: &str, value: Vec<u8>) -> LifeExtentId {
        let table = self.ks.tiered_store_mut(NS).expect("tiered");
        let extent_id = table.allocate_extent_id();
        write_extent(&self.disk, extent_id.id(), &value);
        let len = value.len() as u64;
        let key_bytes = key.as_bytes();
        let effect =
            MutationEffect::StringSetExtent { ns: NS, key: key_bytes, extent_id, offset: 0, len };
        self.log(&effect);
        model.insert(key_bytes.to_vec(), value);
        extent_id
    }

    /// Checkpoint `id`: an image of every key and the MANIFEST that names it.
    fn checkpoint(&mut self, model: &Model, id: u64) -> io::Result<()> {
        let begin = self.log(&MutationEffect::CkptBegin { ckpt_id: id });
        self.publish(model, id, begin)
    }

    /// The image of the checkpoint whose marker stands at `begin`, and the
    /// MANIFEST that names it.
    fn publish(&mut self, model: &Model, id: u64, begin: Lsn) -> io::Result<()> {
        let ckpt = CkptConfig { section_bytes: 16 << 20, ..cfg().ckpt };
        let (dir, disk) = (shard().join("ckpt"), self.disk.clone());
        let mut writer = SyncIckWriter::create_v3(disk, &dir, &ckpt, CELL, id, begin, &[NS.0])?;
        for (key, value) in model {
            match self.reference(key) {
                Some(ExtentRef { extent_id, offset, len }) => writer
                    .append(&RecordView::StringExtentRef { ns: NS, key, extent_id, offset, len }),
                None => writer.append(&RecordView::StringPostImage { ns: NS, key, value }),
            }?;
        }
        writer.finish()?;
        let unit = UnitFixture::new(id, begin, self.ks.hasher().identity());
        write_unit(&self.disk, &shard(), &unit)
    }

    /// The extent `key` names, `None` for an inline record.
    fn reference(&self, key: &[u8]) -> Option<ExtentRef> {
        let table = self.ks.tiered_store(NS).expect("tiered");
        let TieredLookup::Ram(addr) = table.lookup(key, self.ks.hasher().hash(key), &[]) else {
            panic!("{} is in RAM", String::from_utf8_lossy(key));
        };
        table.record(addr).extent_ref()
    }

    /// The extents the table names.
    fn named(&self) -> BTreeSet<u64> {
        let table = self.ks.tiered_store(NS).expect("tiered");
        table.extent_references().map(|(_, id, _)| id).collect()
    }

    /// Every value of the client's map, and no file beside the ones they are
    /// in.
    fn assert_serves(&self, model: &Model, when: &str) {
        for (key, value) in model {
            let name = String::from_utf8_lossy(key);
            let got = match self.reference(key) {
                Some(ext) => read_extent(&self.disk, ext, &format!("{when}: {name}")),
                None => {
                    let table = self.ks.tiered_store(NS).expect("tiered");
                    let hash = self.ks.hasher().hash(key);
                    let TieredLookup::Ram(addr) = table.lookup(key, hash, &[]) else { panic!() };
                    table.record(addr).value.to_vec()
                }
            };
            assert!(&got == value, "{when}: {name} serves another value of {} bytes", got.len());
        }
        assert_eq!(files(&self.disk), self.named(), "{when}: the files are the table's");
        let aside = list_quarantined_extent_ids(&self.disk, &ns_dir()).expect("lists");
        assert_eq!(aside, Vec::new(), "{when}: nothing set aside");
    }

    /// Records this start gave an extent.
    fn moved(&self) -> u64 {
        self.ks.tiered_store(NS).expect("tiered").extent_stats().long_to_extent
    }
}

fn write_extent(disk: &SimDisk, id: ExtentId, value: &[u8]) {
    let len = value.len() as u64;
    let dir = ns_dir();
    let writer = ExtentWriter::create(disk, &dir, id, 0, NS, len, TierIoMode::Buffered);
    let mut writer = writer.expect("an extent");
    writer.append_chunk(value).expect("its bytes");
    writer.finish().expect("synced");
}

fn read_extent(disk: &SimDisk, ext: ExtentRef, what: &str) -> Vec<u8> {
    let opened = open_extent(disk, &ns_dir(), ExtentId(ext.extent_id), TierIoMode::Buffered);
    let mut reader = opened.unwrap_or_else(|e| panic!("{what}: {e}"));
    let mut value = Vec::new();
    for at in (ext.offset..ext.offset + ext.len).step_by(BLOB_CHUNK_BYTES) {
        let take = (ext.len - at).min(BLOB_CHUNK_BYTES as u64) as usize;
        let read = reader.read(at, take, &mut value).unwrap_or_else(|e| panic!("{what}: {e}"));
        read.unwrap_or_else(|e| panic!("{what}: {e:?}"));
    }
    value
}

/// The value files of the namespace, by id.
fn files(disk: &SimDisk) -> BTreeSet<u64> {
    let ids = list_extent_ids(disk, &ns_dir()).expect("lists");
    ids.into_iter().map(|id| id.0).collect()
}

/// The device bytes of one extent for each of `lens`: the disk's room.
fn room(lens: &[usize]) -> Option<u64> {
    Some(lens.iter().map(|&len| extent_device_bytes(len as u64)).sum())
}

/// The process ends here and nothing it wrote is lost: the page cache is the
/// next start's.
fn killed(disk: &SimDisk) {
    disk.cut_after_ops(u64::MAX);
}

/// Three long values, one of them in the checkpoint and written again after
/// it, and two short: a directory whose every name and byte is durable.
fn stranded() -> (SimDisk, Model) {
    let (disk, mut model) = (SimDisk::default(), Model::new());
    let mut life = Life::first(&disk);
    for key in ["a", "b"] {
        life.set(&mut model, key, value(key, 0, LONG));
    }
    life.set(&mut model, "short", value("short", 0, 900));
    life.checkpoint(&model, 1).expect("the first checkpoint");
    life.set(&mut model, "b", value("b", 1, LONG + 1));
    life.set(&mut model, "c", value("c", 0, LONG));
    life.set(&mut model, "last", value("last", 0, 40));
    drop(life);
    (disk.cut_copy(0), model)
}

/// The room the stranded directory's values take, and one extent more: a
/// record written again has its new extent before the old one goes.
fn one_set() -> Option<u64> {
    room(&[LONG, LONG + 1, LONG, LONG + 1])
}

/// What a cut leaves of the cache is drawn: so many draws a cut.
const LOSSES: u64 = 4;

/// A power cut at each file effect of a converting boot, under several
/// draws of what the cache loses: the next start serves every value and
/// leaves no file of the one that was cut, and past its checkpoint a second
/// cut takes neither an extent's bytes nor its name.
// nextest-long: 44 s
#[test]
fn a_power_cut_at_each_file_effect_of_a_converting_boot_loses_nothing() {
    let (base, model) = stranded();
    let mut cuts = 0;
    // Bound: the boot's file effects.
    for effects in 0.. {
        let ended = base.cut_copy(0);
        ended.set_cold_capacity(one_set());
        ended.cut_after_ops(effects);
        let whole = Life::start(&ended, LOWEST).is_ok();
        for loss in 0..LOSSES {
            let disk = ended.cut_copy(loss);
            let when = format!("cut after {effects} effects, loss {loss}");
            let mut life = Life::start(&disk, LOWEST).unwrap_or_else(|e| panic!("{when}: {e}"));
            assert_eq!(life.moved(), 4, "{when}: a, b twice and c");
            life.assert_serves(&model, &when);
            life.checkpoint(&model, 2).expect("the next checkpoint");
            drop(life);
            disk.power_cut(loss);
            let when = format!("{when}, and after its checkpoint");
            let life = Life::start(&disk, LOWEST).unwrap_or_else(|e| panic!("{when}: {e}"));
            assert_eq!(life.moved(), 0, "{when}: the checkpoint names the references");
            life.assert_serves(&model, &when);
        }
        if whole {
            break;
        }
        cuts += 1;
    }
    assert!(cuts > 30, "VACUOUS: {cuts} file effects");
}

/// Six starts killed at one step, at every step there is: each takes the
/// last one's files, so a disk with room for one set never fills.
#[test]
fn starts_killed_in_a_row_leave_one_starts_files_at_most() {
    let (base, model) = stranded();
    // Bound: the boot's file effects.
    for effects in 0.. {
        let disk = base.cut_copy(0);
        disk.set_cold_capacity(one_set());
        let mut whole = false;
        for _ in 0..6 {
            disk.cut_after_ops(effects);
            let refused = Life::start(&disk, LOWEST).err();
            whole = refused.is_none();
            if let Some(e) = refused {
                let cut = e.to_string().contains("power lost");
                assert!(cut, "a start refused by no cut, after {effects} effects: {e}");
            }
            killed(&disk);
            assert!(files(&disk).len() <= 4, "after {effects} effects: {:?}", files(&disk));
        }
        let when = format!("six starts killed after {effects} effects");
        let life = Life::start(&disk, LOWEST).unwrap_or_else(|e| panic!("{when}: {e}"));
        life.assert_serves(&model, &when);
        if whole {
            assert!(effects > 30, "VACUOUS: {effects} file effects");
            break;
        }
    }
}

/// A client's own blob write in a life whose start wrote extents, and the
/// life ended before its checkpoint: the next start of the same checkpoint
/// takes the start's extents and never the client's.
#[test]
fn a_clients_extent_outlives_the_start_whose_life_wrote_it() {
    for cut in [false, true] {
        let (disk, mut model) = stranded();
        let mut life = Life::start(&disk, LOWEST).expect("starts");
        let ids: Vec<u64> = (0..2u8)
            .map(|n| life.set_blob(&mut model, &format!("mine:{n}"), value("mine", n, 70_000)))
            .map(|id| id.id().0)
            .collect();
        drop(life);
        if cut {
            disk.power_cut(9)
        } else {
            killed(&disk)
        }
        let mut life = Life::start(&disk, LOWEST).expect("starts again");
        life.assert_serves(&model, &format!("cut {cut}"));
        assert!(ids.iter().all(|id| files(&disk).contains(id)), "the client's extents: {ids:?}");
        let more = life.set_blob(&mut model, "mine:2", value("mine", 2, 70_000)).id().0;
        assert!(!ids.contains(&more), "the cursor passed over what the log names");
        life.assert_serves(&model, &format!("cut {cut}, written again"));
    }
}

/// The budget lowered three times, a checkpoint and two starts under each:
/// the listing takes the files of dead starts of its own checkpoint, and an
/// older checkpoint's extents, which this one names, stay.
#[test]
fn extents_of_older_checkpoints_outlive_every_later_lowering() {
    let (disk, mut model) = (SimDisk::default(), Model::new());
    let mut life = Life::first(&disk);
    for (key, len) in [("a", 9 * MIB), ("b", 5 * MIB), ("c", 3 * MIB), ("d", 900)] {
        life.set(&mut model, key, value(key, 0, len));
    }
    life.checkpoint(&model, 1).expect("the first checkpoint");
    drop(life);
    disk.power_cut(0);
    for (nth, budget) in [(1u64, MID), (2, LOW), (3, LOWEST), (4, LOWEST)] {
        let long = u64::from(nth < 4);
        for again in [false, true] {
            let when = format!("lowering {nth}, again {again}");
            let life = Life::start(&disk, budget).unwrap_or_else(|e| panic!("{when}: {e}"));
            assert_eq!(life.moved(), long, "{when}: one value a lowering");
            life.assert_serves(&model, &when);
            drop(life);
            if again { disk.power_cut(nth) } else { killed(&disk) }
        }
        let mut life = Life::start(&disk, budget).expect("starts");
        life.checkpoint(&model, nth + 1).expect("the next checkpoint");
        drop(life);
        disk.power_cut(nth + 10);
    }
}

/// The checkpoint the MANIFEST names.
fn named_checkpoint(disk: &SimDisk) -> u64 {
    let unit = inf_log::RecoveredUnit::read(disk, &shard()).expect("reads").expect("a unit");
    unit.image().expect("an image")
}

/// A checkpoint whose rename stands in the page cache alone, a start that
/// reads it, killed at each file effect while it converts, and a power cut
/// that may take the rename back: the start of the older checkpoint finds no
/// file it cannot name, for the rename is durable before the first extent.
// nextest-long: 33 s
#[test]
fn a_checkpoint_a_cut_takes_back_strands_no_extent() {
    let (disk, mut model) = (SimDisk::default(), Model::new());
    let mut life = Life::first(&disk);
    life.set(&mut model, "a", value("a", 0, LONG));
    life.checkpoint(&model, 1).expect("the first checkpoint");
    life.set(&mut model, "last", value("last", 0, 40));
    drop(life);
    let base = disk.cut_copy(0);
    // The second checkpoint, its life killed after `effects` of it.
    let killed_after = |effects: u64| {
        let disk = base.cut_copy(0);
        let mut life = Life::start(&disk, HIGH).expect("the checkpoint's life");
        let begin = life.log(&MutationEffect::CkptBegin { ckpt_id: 2 });
        disk.cut_after_ops(effects);
        let whole = life.publish(&model, 2, begin).is_ok();
        drop(life);
        killed(&disk);
        (disk, whole)
    };
    let cached = |disk: &SimDisk| {
        let after = (0..16).map(|seed| named_checkpoint(&disk.cut_copy(seed)));
        named_checkpoint(disk) == 2 && after.collect::<BTreeSet<_>>() == BTreeSet::from([1, 2])
    };
    // Bound: the file effects of a checkpoint.
    let mut in_cache = (0..).map(|effects| (effects, killed_after(effects)));
    let (renamed, _) = in_cache
        .find(|(_, (disk, whole))| {
            assert!(!whole, "VACUOUS: no kill leaves the rename in the cache alone");
            cached(disk)
        })
        .expect("bounded by the assertion");
    let mut read = BTreeSet::new();
    // Bound: the file effects of a converting boot.
    for effects in 0.. {
        let (ended, _) = killed_after(renamed);
        ended.set_cold_capacity(room(&[LONG]));
        ended.cut_after_ops(effects);
        let whole = Life::start(&ended, LOWEST).is_ok();
        for seed in 0..6 {
            let disk = ended.cut_copy(seed);
            read.insert(named_checkpoint(&disk));
            let when = format!("a start killed after {effects} effects, then cut by {seed}");
            let life = Life::start(&disk, LOWEST).unwrap_or_else(|e| panic!("{when}: {e}"));
            assert_eq!(life.moved(), 1, "{when}");
            life.assert_serves(&model, &when);
        }
        if whole {
            break;
        }
    }
    assert_eq!(read, BTreeSet::from([1, 2]), "VACUOUS: a cut takes the rename back, or does not");
}

/// A disk that fills in the second extent: the boot refuses in the operator's
/// words, gives back what it took, and starts once there is room.
#[test]
fn a_disk_that_fills_refuses_the_boot_and_is_given_back() {
    let (disk, model) = stranded();
    disk.set_cold_capacity(room(&[LONG, LONG / 2]));
    let refused = Life::start(&disk, LOWEST).err().expect("no room").to_string();
    for said in [
        "ns t: a stored record of 2097166 bytes is longer than half its ring and its extent \
         could not be written: the disk is full. 1 such record had taken 2.0 MiB when it stopped.",
        "Free space under data/shard-0 and start again.",
    ] {
        assert!(refused.contains(said), "{refused}");
    }
    assert_eq!(files(&disk), BTreeSet::new(), "the disk is given back");
    disk.set_cold_capacity(one_set());
    Life::start(&disk, LOWEST).expect("room").assert_serves(&model, "with room");
}

/// Each call a converting boot makes for its extents, refused by the device
/// in turn: the boot refuses, leaves none of them, and the next start serves
/// every value.
#[test]
fn a_fault_in_a_boots_extents_refuses_the_boot_and_loses_nothing() {
    let (base, model) = stranded();
    // The least calls of each: a sync of the manifest's directory, of `cold/`
    // and of the namespace's; a write and a sync an extent; the removal of
    // the one whose record was written again.
    let points = [
        ("dir_fsync_fail", 3),
        ("blob_short_write", 4),
        ("blob_write_nospace", 4),
        ("blob_fsync_err", 4),
        ("blob_unlink_fail", 1),
    ];
    for (point, least) in points {
        fault::arm(point, FaultSpec::Nth(u64::MAX));
        Life::start(&base.cut_copy(0), LOWEST).expect("no call is refused");
        let calls = fault::occurrences(point);
        fault::disarm_all();
        assert!(calls >= least, "VACUOUS: {point}: {calls} calls");
        for nth in (1..calls).step_by((calls / 8 + 1) as usize).chain([calls]) {
            let when = format!("{point}, call {nth} of {calls}");
            let disk = base.cut_copy(0);
            fault::arm(point, FaultSpec::Nth(nth));
            let refused = Life::start(&disk, LOWEST).err();
            fault::disarm_all();
            let refused = refused.unwrap_or_else(|| panic!("{when}: the boot went on"));
            assert_eq!(files(&disk), BTreeSet::new(), "{when}: {refused}");
            // Room is asked for where the disk has none, and nowhere else.
            let asks = refused.to_string().contains("Free space under");
            assert_eq!(asks, point == "blob_write_nospace", "{when}: {refused}");
            killed(&disk);
            let life = Life::start(&disk, LOWEST).unwrap_or_else(|e| panic!("{when}: {e}"));
            life.assert_serves(&model, &when);
        }
        receipt::verified(point, "boot-refuses-typed");
    }
}

/// A file set aside under an id of this checkpoint goes at the listing: a new
/// extent of the same id is never mistaken for it.
#[test]
fn a_file_set_aside_under_this_checkpoint_is_not_revived_over_a_new_extent() {
    let (disk, model) = stranded();
    let ids = StartExtentIds::of(1).expect("31 bits");
    for count in 1..=4 {
        write_extent(&disk, ids.id(count), &vec![0xEE; LONG + usize::from(count == 3)]);
        quarantine_extent_file(&disk, &ns_dir(), ids.id(count)).expect("set aside");
    }
    let life = Life::start(&disk, LOWEST).expect("starts");
    life.assert_serves(&model, "past the ones set aside");
}

/// One key written long twelve times in the tail, on a disk with room for
/// two: an extent goes when the record after it takes its key.
#[test]
fn a_key_written_long_over_and_over_stands_once() {
    let (disk, mut model) = (SimDisk::default(), Model::new());
    let mut life = Life::first(&disk);
    for generation in 0..12 {
        life.set(&mut model, "a", value("a", generation, LONG));
    }
    drop(life);
    let disk = disk.cut_copy(0);
    disk.set_cold_capacity(room(&[LONG, LONG]));
    let life = Life::start(&disk, LOWEST).expect("two at a time");
    assert_eq!((life.moved(), files(&disk).len()), (12, 1));
    life.assert_serves(&model, "the last");
}

/// The log names a client's extent whose file is gone, on either side of a
/// long record: the start names its own in a space the log has no name of,
/// so no id stands for two files, through a second lowering too.
#[test]
fn a_starts_extent_never_takes_a_name_the_log_holds() {
    let (disk, mut model) = (SimDisk::default(), Model::new());
    let mut life = Life::first(&disk);
    let mut logged = BTreeSet::new();
    let mut gone = |life: &mut Life, model: &mut Model, key: &str| {
        let id = life.set_blob(model, key, value(key, 0, 70_000)).id();
        life.set(model, key, value(key, 1, 10));
        #[allow(
            clippy::disallowed_methods,
            reason = "unlink: test-only: the killing record is synced"
        )]
        inf_log::blob::unlink_extent_file(&life.disk, &ns_dir(), id).expect("reclaimed");
        logged.insert(id.0);
    };
    gone(&mut life, &mut model, "before");
    life.set(&mut model, "a", value("a", 0, 5 * MIB));
    gone(&mut life, &mut model, "between");
    life.set(&mut model, "b", value("b", 0, 3 * MIB));
    for n in 0..120 {
        gone(&mut life, &mut model, &format!("after:{n}"));
    }
    drop(life);
    disk.power_cut(0);
    for (budget, long) in [(LOW, 1), (LOWEST, 2)] {
        let life = Life::start(&disk, budget).expect("starts");
        life.assert_serves(&model, "beside the log's own");
        let named = life.named();
        assert_eq!(named.len(), long);
        assert!(named.is_disjoint(&logged), "one id, two files: {named:?}");
        drop(life);
        killed(&disk);
    }
}
