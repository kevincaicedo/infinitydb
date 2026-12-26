#![allow(
    clippy::disallowed_methods,
    reason = "test-only: whole listings of fixture directories (ADR-0202 D7) and a fixture's unit"
)]
//! A boot over records longer than half a lowered ring (ADR-0257 D2, D3): the
//! extents it names by the checkpoint it read, and a boot the device refuses,
//! which says what stood when it stopped and takes back what it made.

use std::path::{Path, PathBuf};

use inf_foundation::CellId;
use inf_foundation::bounded::CapCensus;
use inf_foundation::fault::{self, FaultSpec};
use inf_log::blob::{ExtentId, StartExtentIds, list_extent_ids};
use inf_log::ckpt::SyncIckWriter;
use inf_log::fs::mem::MemFs;
use inf_log::{
    FRAME_HEADER_LEN, Lsn, MutationEffect, NsId, SegmentConfig, UnitFixture, write_unit,
};
use inf_server::DurableConfig;
use inf_store::{FsyncClass, Keyspace, NsMode, NsSpec, TierSpec, TieredLookup};

mod support;
use support::*;

/// Half the ring of `MEM_BUDGET` takes a record of 2 MiB.
const MEM_BUDGET: u64 = 3 << 20;
const LONG: usize = (2 << 20) + 1;

fn log_cfg() -> DurableConfig {
    cfg_with(SegmentConfig { segment_bytes: 8 << 20, ..Default::default() })
}

fn shard() -> PathBuf {
    Path::new("data").join(format!("shard-{CELL}"))
}

/// A keyspace of tiered namespaces, each named by its id.
fn tiered(namespaces: &[u32]) -> Keyspace {
    let census = CapCensus::new(CellId(0)).0;
    let mut ks = fresh_keyspace();
    for ns in namespaces {
        let spec = NsSpec {
            id: NsId(*ns),
            name: format!("t{ns}").into_bytes(),
            mode: NsMode::Durable,
            fsync: Some(FsyncClass::Always),
            policy: None,
            maxmemory: None,
            tier: Some(TierSpec::for_budget(MEM_BUDGET)),
            path_entries_max: None,
        };
        ks.ns_create(spec, &census).expect("a tiered namespace");
    }
    ks
}

/// A log of one long record a key.
fn log_of(fs: &MemFs, records: &[(u32, &[u8])]) -> Lsn {
    let mut log = LogBuilder::new(fs, &log_cfg());
    let value = vec![0x5A; LONG];
    let begin = log.frame(&[MutationEffect::CkptBegin { ckpt_id: 1 }]).1[0];
    for (ns, key) in records {
        log.frame(&[MutationEffect::StringSet { ns: NsId(*ns), key, value: &value }]);
    }
    begin
}

fn extents(fs: &MemFs, ns: u32) -> Vec<ExtentId> {
    let mut ids = list_extent_ids(fs, &shard().join(format!("ns-{ns}"))).unwrap_or_default();
    ids.sort_unstable();
    ids
}

/// A boot of `namespaces` whose `nth` call at `point` the device refuses: the
/// refusal's text.
fn refused(fs: &MemFs, namespaces: &[u32], point: &'static str, nth: u64) -> String {
    fault::arm(point, FaultSpec::Nth(nth));
    let booted = recover_with(fs, &mut tiered(namespaces), &log_cfg()).map(drop);
    fault::disarm_all();
    booted.expect_err("the device refused").to_string()
}

/// Three long records in two namespaces, the second and the third refused:
/// the count is the cell's, the remedy is a full disk's alone, and every
/// namespace's files are gone, so the start after it finds the disk as the
/// first one did.
#[test]
fn a_refused_boot_counts_what_stood_and_takes_it_back() {
    let fs = MemFs::new();
    log_of(&fs, &[(17, b"a"), (18, b"b"), (18, b"c")]);
    let both = [17, 18];
    // The writes of an extent: every one of a boot's, of three alike.
    fault::arm(inf_log::fault::BLOB_WRITE_NOSPACE, FaultSpec::Nth(u64::MAX));
    let first = recover_with(&fs, &mut tiered(&both), &log_cfg()).map(drop);
    let writes = fault::occurrences(inf_log::fault::BLOB_WRITE_NOSPACE) / 3;
    fault::disarm_all();
    first.expect("a device that refuses nothing");
    assert_eq!((extents(&fs, 17).len(), extents(&fs, 18).len()), (1, 2));

    let stopped = |stood: &str| format!("{stood} when it stopped.");
    let remedy = "Free space under data/shard-0 and start again.";
    for (nth, stood) in [
        (1, "0 such records had taken 0.0 MiB"),
        (2, "1 such record had taken 2.0 MiB"),
        (3, "2 such records had taken 4.0 MiB"),
    ] {
        let full = refused(&fs, &both, inf_log::fault::BLOB_WRITE_NOSPACE, (nth - 1) * writes + 1);
        assert!(full.contains(&format!("{} {remedy}", stopped(stood))), "{full}");
        let broken = refused(&fs, &both, inf_log::fault::BLOB_FSYNC_ERR, nth);
        assert!(broken.ends_with(&stopped(stood)), "{broken}");
        assert!(broken.contains(if nth == 1 { "ns t17: " } else { "ns t18: " }), "{broken}");
        assert_eq!((extents(&fs, 17), extents(&fs, 18)), (vec![], vec![]), "record {nth}");
    }

    let mut ks = tiered(&both);
    recover_with(&fs, &mut ks, &log_cfg()).expect("a device that takes them");
    for (ns, key) in [(17, b"a"), (18, b"b"), (18, b"c")] {
        let hash = ks.hasher().hash(key);
        let table = ks.tiered_store(NsId(ns)).expect("tiered");
        let TieredLookup::Ram(addr) = table.lookup(key, hash, &[]) else { panic!("in RAM") };
        let len = table.record(addr).extent_ref().expect("a reference").len;
        assert_eq!(len, LONG as u64);
    }
}

/// A start names its extents by the checkpoint it read, and a refused one
/// takes back those, whatever the start before it in this process read.
#[test]
fn a_start_makes_and_takes_back_extents_of_its_own_checkpoint() {
    let (bare, imaged) = (MemFs::new(), MemFs::new());
    log_of(&bare, &[(17, b"a")]);
    let begin = log_of(&imaged, &[(17, b"a"), (17, b"b")]);
    assert_eq!(begin.offset, FRAME_HEADER_LEN as u32, "the log's first record");
    let ckpt = log_cfg().ckpt;
    SyncIckWriter::create(imaged.clone(), &shard().join("ckpt"), &ckpt, CELL, 1, begin, &[17])
        .and_then(SyncIckWriter::finish)
        .expect("an image of nothing");
    let unit = UnitFixture::new(1, begin, tiered(&[17]).hasher().identity());
    write_unit(&imaged, &shard(), &unit).expect("the manifest");

    let made = |ckpt_id, count: u32| {
        let ids = StartExtentIds::of(ckpt_id).expect("31 bits");
        (1..=count).map(|n| ids.id(n)).collect::<Vec<_>>()
    };
    recover_with(&bare, &mut tiered(&[17]), &log_cfg()).expect("no checkpoint");
    assert_eq!(extents(&bare, 17), made(0, 1));
    refused(&imaged, &[17], inf_log::fault::BLOB_FSYNC_ERR, 2);
    assert_eq!(extents(&imaged, 17), [], "the first of the two is taken back");
    recover_with(&bare, &mut tiered(&[17]), &log_cfg()).expect("no checkpoint");
    recover_with(&imaged, &mut tiered(&[17]), &log_cfg()).expect("the checkpoint's");
    assert_eq!(extents(&imaged, 17), made(1, 2));
}
