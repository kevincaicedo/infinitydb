#![allow(
    clippy::disallowed_methods,
    reason = "test-only: whole listings of fixture directories (ADR-0202 D7)"
)]
//! M4-S17 blob-extent crash rows (ADR-0061 D3/D5/D9) — carried at the
//! node tier per `m4.toml`:
//!
//! - `blob-write-fails-typed` — a short device write (the append fails)
//!   or a failed fdatasync (`finish` fails) abandons the extent typed: no
//!   `SealedExtent` is returned, so `TieredTable::insert_extent`, which
//!   takes one, cannot reference the extent, and the debris file is the
//!   sweep's to reclaim. Never fail-stop (the ADR-0061 D3 narrower
//!   behavior), never a dangling reference.
//! - `orphan-reclaimed-never-served` — the AC1 cut, both halves: an
//!   extent whose bytes are durable but whose referencing frame never
//!   made the log recovers as an orphan (no reference anywhere, swept,
//!   unlinked, never resolved by any read), while its referenced twin —
//!   written through exactly the same path with its frame in the tail —
//!   serves byte-exact through the CRC-verified reader.
//! - `reclaim-deferred-nonfatal` — a failed extent unlink is counted
//!   and re-offered; the file outlives the failure, disk returns on the
//!   retry, and a crash instead of a retry hands it to the boot sweep.

#[path = "../receipt.rs"]
mod receipt;

#[path = "../boot_seam.rs"]
mod boot_seam;

use std::path::Path;

use inf_foundation::fault::{self, FaultSpec};
use inf_log::blob::{
    ExtentId, ExtentWriter, LifeExtentId, list_extent_ids, open_extent, unlink_extent_file,
};
use inf_log::fs::SegmentFs;
use inf_log::fs::mem::MemFs;
use inf_log::{
    CkptConfig, LogGeometry, Lsn, MutationEffect, NsId, RecordView, RecoveredUnit, SegmentId,
    StagingRing, SyncIckWriter, TierFlushConfig, TierIoMode, UnitFixture, decode_record,
    read_ick_hybrid, write_unit,
};
use inf_store::{
    AddressSpaceConfig, DemotionConfig, ExtentRef, InstanceIssuer, LogicalAddr, ReplayError,
    TieredTable, apply_blob_ref_section, apply_live_set_section, apply_ref_section,
    recover_tiered_ns,
};

use boot_seam::{ANCHOR, Lent, NOW};

use inf_store::KeyHasher;

const NS: NsId = NsId(29);
const PAGE: u64 = 4 << 10;
const SHARD: &str = "shard-0";

fn flush_config() -> TierFlushConfig {
    TierFlushConfig {
        shard_dir: Path::new(SHARD).to_path_buf(),
        cell: 0,
        ns: NS,
        mode: TierIoMode::Buffered,
        file_capacity: 24 << 10,
        slice_bytes: PAGE,
        record_len_max: 16 << 20,
    }
}

fn demote() -> DemotionConfig {
    DemotionConfig { mem_budget_bytes: 1 << 20, mutable_permille: 500, slice_bytes: PAGE }
}

fn table(origin: u64) -> TieredTable {
    let census = inf_foundation::bounded::CapCensus::new(inf_foundation::CellId(0)).0;
    let space = AddressSpaceConfig {
        reserve_bytes: demote().ring_reserve_bytes().expect("valid"),
        page_bytes: PAGE as usize,
        life_origin: LogicalAddr::from_raw(origin).expect("48-bit"),
    };
    let mut t = TieredTable::new(
        space,
        demote(),
        256,
        KeyHasher::default(),
        &census,
        &mut InstanceIssuer::new(),
    )
    .expect("ring");
    t.set_blob_config(inf_store::BlobConfig { threshold_bytes: 64, max_bytes: 1 << 20 });
    t
}

fn value(len: usize, seed: u8) -> Vec<u8> {
    (0..len).map(|i| (i as u8).wrapping_mul(43).wrapping_add(seed)).collect()
}

/// Writes one whole extent through the chunked writer; the caller owns
/// the id (already allocated from the table).
fn write_extent(fs: &MemFs, id: u64, bytes: &[u8]) -> inf_log::SealedExtent {
    let mut w = ExtentWriter::create(
        fs,
        Path::new(SHARD),
        ExtentId(id),
        0,
        NS,
        bytes.len() as u64,
        TierIoMode::Buffered,
    )
    .expect("create");
    for chunk in bytes.chunks(900) {
        w.append_chunk(chunk).expect("append");
    }
    w.finish().expect("finish")
}

/// Row: `blob_short_write` + `blob_fsync_err` → blob-write-fails-typed.
/// Either failure abandons the extent: typed error, no token, and the
/// debris is reclaimable — the node never stops and never references.
#[test]
fn blob_write_faults_abandon_the_extent_typed() {
    let fs = MemFs::new();
    fs.create_dir_all(Path::new(SHARD)).expect("shard dir");
    let mut t = table(0);

    // Short write mid-append: the id was allocated, the write refuses.
    // The value spans more than one full batch window so a device write
    // happens mid-append (the funnel the point covers).
    let short_id = t.allocate_extent_id().id().0;
    let big = value(inf_log::BLOB_CHUNK_BYTES + 4096, 1);
    fault::arm("blob_short_write", FaultSpec::Nth(1));
    let mut w = ExtentWriter::create(
        &fs,
        Path::new(SHARD),
        ExtentId(short_id),
        0,
        NS,
        big.len() as u64,
        TierIoMode::Buffered,
    )
    .expect("create");
    let refused = w.append_chunk(&big);
    assert!(refused.is_err(), "short write fails the append whole (typed)");
    fault::disarm_all();
    drop(w);

    // Fsync failure at finish: typed abort, no SealedExtent.
    let abort_id = t.allocate_extent_id().id().0;
    let small = value(4 << 10, 2);
    fault::arm("blob_fsync_err", FaultSpec::Nth(1));
    let mut w = ExtentWriter::create(
        &fs,
        Path::new(SHARD),
        ExtentId(abort_id),
        0,
        NS,
        small.len() as u64,
        TierIoMode::Buffered,
    )
    .expect("create");
    w.append_chunk(&small).expect("append");
    let aborted = w.finish();
    assert!(aborted.is_err(), "fsync failure is a typed abort, never fail-stop");
    assert_eq!(fault::occurrences("blob_fsync_err"), 1, "the point fired");
    fault::disarm_all();

    // Both ids are abandoned (never reissued) and both debris files are
    // exactly what the sweep disposes of: seed it as a boot would. Under
    // ADR-0096 a header-valid debris file quarantines on its first boot
    // (rename — the bytes survive one life) and unlinks on the next
    // boot's second verdict.
    let next = t.allocate_extent_id().id().0;
    assert!(next > abort_id, "abandoned ids are never reissued");
    let listed: Vec<u64> =
        list_extent_ids(&fs, Path::new(SHARD)).expect("listing").iter().map(|i| i.0).collect();
    assert!(listed.contains(&short_id) && listed.contains(&abort_id), "debris is on disk");
    assert!(t.extent_sweep_seed(&listed, &[]).is_empty(), "nothing to revive");
    let quarantined = drain_boot_disposals(&fs, &mut t);
    assert!(
        quarantined.contains(&short_id) && quarantined.contains(&abort_id),
        "debris quarantined on the first boot"
    );
    assert_eq!(list_extent_ids(&fs, Path::new(SHARD)).expect("listing"), Vec::<ExtentId>::new());
    // The second boot's verdict: still unreferenced ⇒ the twins unlink.
    assert!(t.extent_sweep_seed(&[], &quarantined).is_empty(), "nothing to revive");
    let quarantined_again = drain_boot_disposals(&fs, &mut t);
    assert!(quarantined_again.is_empty(), "the second verdict unlinks, never re-quarantines");
    assert!(
        inf_log::list_quarantined_extent_ids(&fs, Path::new(SHARD)).expect("listing").is_empty(),
        "debris reclaimed after its second verdict"
    );
    receipt::verified("blob_short_write", "blob-write-fails-typed");
    receipt::verified("blob_fsync_err", "blob-write-fails-typed");
}

/// One boot's disposal drain, dispatched exactly as the plane's reclaim
/// slice is (ADR-0096): deaths and probe-failures unlink, header-valid
/// boot orphans quarantine, second verdicts unlink the twin. Returns
/// the ids quarantined this drain.
fn drain_boot_disposals(fs: &MemFs, t: &mut TieredTable) -> Vec<u64> {
    let mut quarantined = Vec::new();
    loop {
        let work = t.extent_reclaim_work(0, 8);
        if work.is_empty() {
            return quarantined;
        }
        for candidate in work {
            let id = ExtentId(candidate.extent_id);
            match candidate.origin {
                inf_store::ReclaimOrigin::Death => {
                    unlink_extent_file(fs, Path::new(SHARD), id).expect("unlink");
                    t.extent_reclaim_done(id.0);
                }
                inf_store::ReclaimOrigin::BootOrphan => {
                    let path =
                        Path::new(SHARD).join("cold").join(inf_log::blob::extent_file_name(id));
                    match inf_log::probe_extent_file(fs, &path) {
                        Ok(header) if header.extent_id == id => {
                            inf_log::quarantine_extent_file(fs, Path::new(SHARD), id)
                                .expect("quarantine");
                            t.extent_reclaim_quarantined(id.0);
                            quarantined.push(id.0);
                        }
                        _ => {
                            unlink_extent_file(fs, Path::new(SHARD), id).expect("unlink");
                            t.extent_reclaim_done(id.0);
                        }
                    }
                }
                inf_store::ReclaimOrigin::Quarantined => {
                    inf_log::unlink_quarantined_file(fs, Path::new(SHARD), id)
                        .expect("unlink twin");
                    t.extent_reclaim_done(id.0);
                }
            }
        }
    }
}

/// Row: `blob_write_nospace` → blob-write-fails-typed (M4-S21,
/// ADR-0063 D4): a persistent ENOSPC refuses the extent write typed —
/// abandoned, quarantined, sweep-reclaimable, exactly the short-write
/// posture — with **no latch** (per-op refusal is the blob admission),
/// and the first attempt after space frees is its own recovery probe.
#[test]
fn blob_write_nospace_fails_typed_and_next_attempt_recovers() {
    let fs = MemFs::new();
    fs.create_dir_all(Path::new(SHARD)).expect("shard dir");
    let mut t = table(0);

    // The disk stays full: every device write refuses `StorageFull`.
    let refused_id = t.allocate_extent_id().id().0;
    let bytes = value(4 << 10, 7);
    fault::arm("blob_write_nospace", FaultSpec::FromNth(1));
    let mut w = ExtentWriter::create(
        &fs,
        Path::new(SHARD),
        ExtentId(refused_id),
        0,
        NS,
        bytes.len() as u64,
        TierIoMode::Buffered,
    )
    .expect("create precedes the data write");
    w.append_chunk(&bytes).expect("a sub-window chunk only stages");
    let err = w.finish().expect_err("the tail-frame write refuses");
    assert!(err.is_storage_full(), "classified as space exhaustion: {err}");
    assert!(fault::fired("blob_write_nospace") >= 1, "the row is not vacuous");
    fault::disarm_all();

    // Space freed: the retry is a fresh id (allocate-once) and lands;
    // the refused id's debris is exactly what the sweep reclaims.
    let retry_id = t.allocate_extent_id().id().0;
    assert!(retry_id > refused_id, "abandoned ids are never reissued");
    let sealed = write_extent(&fs, retry_id, &bytes);
    assert_eq!(sealed.data_len(), bytes.len() as u64);
    let listed: Vec<u64> =
        list_extent_ids(&fs, Path::new(SHARD)).expect("listing").iter().map(|i| i.0).collect();
    assert!(listed.contains(&refused_id), "debris is on disk for the sweep");
    assert!(t.extent_sweep_seed(&listed, &[]).is_empty(), "nothing to revive");
    let quarantined = drain_boot_disposals(&fs, &mut t);
    // The refused extent's debris leaves the reachable namespace on the
    // first boot (quarantined if its header verifies, unlinked if not)
    // and is fully reclaimed by the second verdict either way.
    assert!(
        !list_extent_ids(&fs, Path::new(SHARD)).expect("listing").contains(&ExtentId(refused_id)),
        "the refused extent's debris left the listing"
    );
    assert!(t.extent_sweep_seed(&[], &quarantined).is_empty(), "nothing to revive");
    let _ = drain_boot_disposals(&fs, &mut t);
    assert!(
        inf_log::list_quarantined_extent_ids(&fs, Path::new(SHARD)).expect("listing").is_empty(),
        "the refused extent's debris reclaimed"
    );
    receipt::verified("blob_write_nospace", "blob-write-fails-typed");
}

/// Row: `blob_fsync_err` → orphan-reclaimed-never-served — the AC1 cut.
/// One recovery unit holds a referenced blob (extent durable, frame in
/// the tail) and an orphan (extent durable, frame lost to the crash):
/// recovery serves the first byte-exact and sweeps the second without
/// any read ever resolving it.
#[test]
fn orphan_cut_reclaims_never_serves_and_the_referenced_twin_serves() {
    let fs = MemFs::new();
    fs.create_dir_all(Path::new(SHARD)).expect("shard dir");
    let mut t = table(0);
    let mut ring = StagingRing::new(LogGeometry::default());
    let mut tail: Vec<u8> = Vec::new();

    // The referenced twin: extent → fdatasync → token → record + frame.
    let live_value = value(9 << 10, 7);
    let live_id = t.allocate_extent_id().id().0;
    let sealed = write_extent(&fs, live_id, &live_value);
    let key = b"blob:live".to_vec();
    let hash = KeyHasher::default().hash(&key);
    let effect = MutationEffect::StringSetExtent {
        ns: NS,
        key: &key,
        extent_id: LifeExtentId::of(sealed.extent_id()).expect("a life's"),
        offset: 0,
        len: sealed.data_len(),
    };
    t.stage_wal(&mut ring, &effect).expect("staged");
    effect.record().encode_into(&mut tail);
    t.insert_extent(&key, hash, &sealed).expect("fits");

    // A checkpoint so the recovery unit exists (empty walk is fine —
    // the record is RAM-resident and rides the tail).
    let ckpt_id = 1u64;
    let w = t.begin_ckpt_walk(ckpt_id);
    let begin_lsn = Lsn::new(SegmentId(1), 64);
    let mut writer = SyncIckWriter::create_v2(
        fs.clone(),
        Path::new(SHARD),
        &CkptConfig::default(),
        0,
        ckpt_id,
        begin_lsn,
        &[NS.0],
    )
    .expect("create ick");
    // Refs first, then images (ADR-0174 R2), as the reactor writer walks.
    let mut cursor = 0u64;
    loop {
        let mut refs: Vec<(u64, u64)> = Vec::new();
        cursor = t.ckpt_walk_slice(cursor, 64, |h, a| refs.push((h, a.to_raw())), |_| {});
        for (h, a) in refs {
            writer.append_ref(NS.0, w.to_raw(), h, a).expect("ref");
        }
        if cursor == 0 {
            break;
        }
    }
    loop {
        let mut images: Vec<(Vec<u8>, Vec<u8>, Option<ExtentRef>)> = Vec::new();
        cursor = t.ckpt_walk_slice(
            cursor,
            64,
            |_, _| {},
            |parts| images.push((parts.key.to_vec(), parts.value.to_vec(), parts.extent_ref())),
        );
        for (k, v, ext) in images {
            match ext {
                Some(ext) => writer
                    .append(&RecordView::StringExtentRef {
                        ns: NS,
                        key: &k,
                        extent_id: ext.extent_id,
                        offset: ext.offset,
                        len: ext.len,
                    })
                    .expect("extent image"),
                None => writer
                    .append(&RecordView::StringPostImage { ns: NS, key: &k, value: &v })
                    .expect("image"),
            }
        }
        if cursor == 0 {
            break;
        }
    }
    for (addr, extent_id, len) in t.extent_ckpt_entries().collect::<Vec<_>>() {
        writer.append_blob_ref(NS.0, addr, extent_id, len).expect("0x05");
    }
    writer.finish().expect("finish ick");
    t.end_ckpt_walk();
    let flush = inf_log::TierFlush::new(
        fs.clone(),
        flush_config(),
        0,
        &inf_foundation::bounded::CapCensus::new(inf_foundation::CellId(0)).0,
    );
    let manifest = UnitFixture {
        tiers: vec![t.tier_manifest(NS.0, &flush)],
        ..UnitFixture::new(ckpt_id, begin_lsn, KeyHasher::default().identity())
    };
    write_unit(&fs, Path::new(SHARD), &manifest).expect("swap");

    // The cut: a second extent reaches durability — and the process
    // dies before its referencing frame ever stages. Nothing durable
    // names it.
    let orphan_value = value(6 << 10, 9);
    let orphan_id = t.allocate_extent_id().id().0;
    let _token_lost_to_the_crash = write_extent(&fs, orphan_id, &orphan_value);
    drop((t, ring)); // crash

    // Boot.
    let stored = RecoveredUnit::read(&fs, Path::new(SHARD)).expect("manifest").expect("present");
    let tier = stored.tier(NS).expect("section").clone();
    let recovered = recover_tiered_ns(
        fs.clone(),
        &tier,
        stored.image().expect("an image"),
        flush_config(),
        AddressSpaceConfig {
            reserve_bytes: demote().ring_reserve_bytes().expect("valid"),
            page_bytes: PAGE as usize,
            life_origin: LogicalAddr::ZERO,
        },
        demote(),
        256,
        KeyHasher::default(),
        &inf_foundation::bounded::CapCensus::new(inf_foundation::CellId(0)).0,
        &mut InstanceIssuer::new(),
    )
    .expect("recovery");
    assert!(recovered.extents_listed.contains(&orphan_id), "the listing saw the orphan");
    // The recovery driver's shape: the recovered table inside the keyspace,
    // the machine lent through the seam, every image and tail record
    // through `Keyspace::apply_record`.
    let mut ks = boot_seam::keyspace_with(NS, recovered.table);
    let mut spill = Lent { ns: NS, machine: recovered.replay };
    let ick =
        Path::new(SHARD).join(inf_log::ckpt::ick_file_name(stored.image().expect("an image")));
    let parts = std::cell::RefCell::new((&mut ks, &mut spill));
    read_ick_hybrid(
        &fs,
        &ick,
        inf_log::ckpt::IckReaderConfig::default(),
        |record| {
            let mut guard = parts.borrow_mut();
            let (ks, spill) = &mut *guard;
            inf_store::drive_record(ks, &record, NOW, ANCHOR, &mut **spill, u64::MAX).map(|_| ())
        },
        |section| {
            let mut guard = parts.borrow_mut();
            let t = guard.0.tiered_store_mut(NS).expect("materialized");
            apply_ref_section(t, &section).expect("refs");
            Ok::<(), ReplayError>(())
        },
        |section| {
            let mut guard = parts.borrow_mut();
            apply_live_set_section(guard.0.tiered_store_mut(NS).expect("materialized"), &section);
            Ok(())
        },
        |section| {
            let mut guard = parts.borrow_mut();
            apply_blob_ref_section(guard.0.tiered_store_mut(NS).expect("materialized"), &section);
            Ok(())
        },
        |_| panic!("no index-sidecar sections in this image"),
    )
    .expect("hybrid load");
    spill.machine.end_of_checkpoint(ks.tiered_store_mut(NS).expect("materialized"));
    // Tail replay: the referenced twin's frame survived the crash.
    let mut rest: &[u8] = &tail;
    while !rest.is_empty() {
        let (record, consumed) = decode_record(rest).expect("tail decodes");
        inf_store::drive_record(&mut ks, &record, NOW, ANCHOR, &mut spill, u64::MAX)
            .expect("replays");
        rest = &rest[consumed..];
    }
    assert_eq!(ks.displace_register_len(), 0, "every marker met its mutation");
    let recovered_table = ks.tiered_store_mut(NS).expect("materialized");
    let Lent { mut machine, .. } = spill;
    machine.end_of_replay(recovered_table);
    machine.hand_over(recovered_table).expect("a fitting boot hands over");
    let mut t = std::mem::replace(recovered_table, table(0));

    // Never served: no reference to the orphan exists anywhere.
    assert_eq!(t.extent_refcount(orphan_id), 0, "nothing references the orphan");
    assert!(
        t.extent_references().all(|(_, ext, _)| ext != orphan_id),
        "no read path can resolve the orphan"
    );
    // The referenced twin serves byte-exact through the verified reader.
    assert_eq!(t.extent_refcount(live_id), 1, "the referenced twin survived");
    let mut reader =
        open_extent(&fs, Path::new(SHARD), ExtentId(live_id), TierIoMode::Buffered).expect("open");
    let mut got = Vec::new();
    let mut offset = 0u64;
    while (offset as usize) < live_value.len() {
        let take = (live_value.len() - offset as usize).min(1000);
        reader.read(offset, take, &mut got).expect("io").expect("crc");
        offset += take as u64;
    }
    assert_eq!(got, live_value, "the referenced blob serves its exact bytes");
    // Disposed: the sweep hands out exactly the orphan; ADR-0096
    // quarantines the header-valid file on this boot (the bytes leave
    // the listing but survive the life) and unlinks the twin only on
    // the next boot's second verdict.
    let listed = recovered.extents_listed.to_vec();
    assert!(t.extent_sweep_seed(&listed, &[]).is_empty(), "nothing to revive");
    let work = t.extent_reclaim_work(0, 8);
    assert_eq!(
        work,
        vec![inf_store::ReclaimCandidate {
            extent_id: orphan_id,
            origin: inf_store::ReclaimOrigin::BootOrphan
        }],
        "the sweep hands out exactly the orphan, typed"
    );
    inf_log::quarantine_extent_file(&fs, Path::new(SHARD), ExtentId(orphan_id))
        .expect("quarantine");
    t.extent_reclaim_quarantined(orphan_id);
    assert_eq!(
        list_extent_ids(&fs, Path::new(SHARD)).expect("listing"),
        vec![ExtentId(live_id)],
        "post-sweep: the live extent alone remains listed"
    );
    assert!(t.extent_sweep_seed(&[], &[orphan_id]).is_empty(), "an orphan never revives");
    let _ = drain_boot_disposals(&fs, &mut t);
    assert!(
        inf_log::list_quarantined_extent_ids(&fs, Path::new(SHARD)).expect("listing").is_empty(),
        "the second verdict reclaimed the orphan's twin"
    );
    receipt::verified("blob_fsync_err", "orphan-reclaimed-never-served");
}

/// Row: `blob_unlink_fail` → reclaim-deferred-nonfatal. The failure is
/// typed and counted; the candidate re-offers; the retry returns disk.
#[test]
fn blob_unlink_failure_defers_nonfatally_and_the_retry_reclaims() {
    let fs = MemFs::new();
    fs.create_dir_all(Path::new(SHARD)).expect("shard dir");
    let mut t = table(0);
    let mut ring = StagingRing::new(LogGeometry::default());
    let bytes = value(2 << 10, 3);
    let id = t.allocate_extent_id().id().0;
    let sealed = write_extent(&fs, id, &bytes);
    let key = b"blob:doomed".to_vec();
    let hash = KeyHasher::default().hash(&key);
    t.stage_wal(
        &mut ring,
        &MutationEffect::StringSetExtent {
            ns: NS,
            key: &key,
            extent_id: LifeExtentId::of(sealed.extent_id()).expect("a life's"),
            offset: 0,
            len: sealed.data_len(),
        },
    )
    .expect("staged");
    let addr = t.insert_extent(&key, hash, &sealed).expect("fits");
    // Kill it; stamp at the next staging (the delete's own effect).
    t.stage_wal(&mut ring, &MutationEffect::Delete { ns: NS, key: &key }).expect("staged");
    let len = t.record(addr).encoded_len;
    t.delete(hash, addr, len);
    t.stage_wal(&mut ring, &MutationEffect::CkptBegin { ckpt_id: 9 }).expect("stamp carrier");
    let durable = t.wal_epoch();
    let death =
        inf_store::ReclaimCandidate { extent_id: id, origin: inf_store::ReclaimOrigin::Death };
    assert_eq!(t.extent_reclaim_work(durable, 8), vec![death]);

    // The unlink fails typed — counted, deferred, nothing else changes.
    fault::arm("blob_unlink_fail", FaultSpec::Nth(1));
    let deferred = unlink_extent_file(&fs, Path::new(SHARD), ExtentId(id));
    assert!(deferred.is_err(), "the armed unlink fails typed");
    fault::disarm_all();
    t.extent_reclaim_deferred(id);
    assert_eq!(t.extent_stats().reclaim_deferred, 1, "the failure is counted");
    assert!(
        list_extent_ids(&fs, Path::new(SHARD)).expect("listing").contains(&ExtentId(id)),
        "the file outlives the failed unlink"
    );
    // Re-offered; the retry returns the disk.
    assert_eq!(t.extent_reclaim_work(durable, 8), vec![death], "the candidate re-offers");
    unlink_extent_file(&fs, Path::new(SHARD), ExtentId(id)).expect("retry succeeds");
    t.extent_reclaim_done(id);
    assert_eq!(list_extent_ids(&fs, Path::new(SHARD)).expect("listing"), Vec::<ExtentId>::new());
    receipt::verified("blob_unlink_fail", "reclaim-deferred-nonfatal");
}
