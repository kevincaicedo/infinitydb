#![allow(
    clippy::disallowed_methods,
    reason = "test-only: whole listings of fixture directories (ADR-0202 D7)"
)]
//! M4-S12 recovery-unit crash rows (`m4.toml`, ADR-0057 D5/D6/D8): the
//! windows between tier flush, MANIFEST v2 publication, and recovery.
//! Each test injects its named failure, the process "dies" (state
//! drops), and recovery re-proves the never-none contract from whatever
//! manifest survived:
//!
//! - `unit-resolves` — the surviving manifest (old on an aborted swap,
//!   old-or-new on a dir-fsync crash) names a complete recovery unit:
//!   every manifested tier byte reads back exactly, un-manifested tier
//!   state (bytes *and* whole files) is dead-life garbage and is gone
//!   after recovery.
//! - `unsealed-removed` — as S11's rows, over a real epoch-2 MANIFEST
//!   read back from disk: the file with no valid footer is named by no
//!   unit and the open removes it (ADR-0247 D4.2).
//!
//! The sixth ADR-0057 D8 window — copy-forward emptying a file vs the
//! checkpoint that unpins it — lands here with M4-S15 (ADR-0059):
//!
//! - `serves-from-prior-unit` — the covering swap aborts after the
//!   file emptied: the old unit (still naming it) recovers and every
//!   manifested range reads back — the row that catches premature
//!   unlink.
//! - `reclaim-deferred-nonfatal` — a failed unlink of a retired file
//!   is typed, counted, and re-driven (retry and boot GC alike); the
//!   one deliberate non-fail-stop posture in the tier pipeline.

#[path = "../receipt.rs"]
mod receipt;

use std::path::Path;

use inf_foundation::fault::{self, FaultSpec};
use inf_log::fs::SegmentFs;
use inf_log::fs::mem::MemFs;
use inf_log::{
    Lsn, NsId, RecoveredUnit, SealReason, SegmentId, TIER_FRAME_BYTES, TierFlush, TierFlushConfig,
    TierIoMode, TierNames, UnitFixture, tier_extract, tier_frame_offset, tier_frame_span,
    write_unit,
};
use inf_store::KeyHasher;
use inf_store::{
    AddressSpaceConfig, CompactionWork, DemotionConfig, InstanceIssuer, LogicalAddr, TieredTable,
    recover_tiered_ns,
};

const NS: NsId = NsId(23);
const PAGE: u64 = 4 << 10;
const SHARD: &str = "shard-0";

fn flush_config() -> TierFlushConfig {
    TierFlushConfig {
        shard_dir: Path::new(SHARD).to_path_buf(),
        cell: 0,
        ns: NS,
        mode: TierIoMode::Buffered,
        // Small files so the windows span file boundaries.
        file_capacity: 24 << 10,
        slice_bytes: PAGE,
        record_len_max: 16 << 20,
    }
}

fn demote() -> DemotionConfig {
    // A tiny mutable fraction: everything written becomes seal debt, so
    // flush watermarks move on demand.
    DemotionConfig { mem_budget_bytes: 1 << 20, mutable_permille: 10, slice_bytes: PAGE }
}

fn space_config(origin: u64) -> AddressSpaceConfig {
    AddressSpaceConfig {
        reserve_bytes: demote().ring_reserve_bytes().expect("valid"),
        page_bytes: PAGE as usize,
        life_origin: LogicalAddr::from_raw(origin).expect("48-bit"),
    }
}

fn rig(fs: &MemFs) -> (TieredTable, TierFlush<MemFs>) {
    let census = inf_foundation::bounded::CapCensus::new(inf_foundation::CellId(0)).0;
    fs.create_dir_all(Path::new(SHARD)).expect("shard dir");
    let table = TieredTable::new(
        space_config(0),
        demote(),
        256,
        KeyHasher::default(),
        &census,
        &mut InstanceIssuer::new(),
    )
    .expect("ring");
    let flush = TierFlush::new(
        fs.clone(),
        flush_config(),
        0,
        &inf_foundation::bounded::CapCensus::new(inf_foundation::CellId(0)).0,
    );
    (table, flush)
}

/// Writes `keys` records (deterministic bytes per index) and drains the
/// demotion pipeline so they land in tier files.
fn fill_and_flush(table: &mut TieredTable, flush: &mut TierFlush<MemFs>, batch: u32, keys: u32) {
    for i in 0..keys {
        let key = format!("r:{batch}:{i:04}");
        let value = vec![0x30 + (i % 40) as u8; 120 + (i as usize % 60)];
        let hash = KeyHasher::default().hash(key.as_bytes());
        table.insert(key.as_bytes(), &value, hash).expect("fits");
    }
    loop {
        let sealed = table.seal_slice();
        let f = table.flush_slice(flush).expect("flush slice");
        let released = table.release_slice();
        if sealed + released + f.appended_bytes + u64::from(f.gaps_crossed) == 0 {
            break;
        }
    }
}

/// A commit's walk and its seals on the seam drive (ADR-0247 D3): the walk
/// of checkpoint `ckpt_id` latches its watermark, and every file that holds
/// an address below it is sealed, so the unit names each whole.
fn commit_seal(table: &mut TieredTable, flush: &mut TierFlush<MemFs>, ckpt_id: u64) {
    table.begin_ckpt_walk(ckpt_id);
    table.end_ckpt_walk();
    table.flush_commit_seal(flush).expect("the commit's seal");
}

/// Publishes the recovery unit for the current pipeline state: the commit's
/// seals, then the unit.
fn publish(
    fs: &MemFs,
    table: &mut TieredTable,
    flush: &mut TierFlush<MemFs>,
    ckpt_id: u64,
) -> inf_log::TierNsManifest {
    commit_seal(table, flush, ckpt_id);
    let section = table.tier_manifest(NS.0, flush);
    write_unit(
        fs,
        Path::new(SHARD),
        &UnitFixture {
            tiers: vec![section.clone()],
            ..UnitFixture::new(ckpt_id, Lsn::new(SegmentId(1), 64), KeyHasher::default().identity())
        },
    )
    .expect("manifest swap");
    section
}

/// Reads one manifested cold range through the recovered catalog and
/// CRC-verifies it (`tier_extract`).
fn read_manifested(
    fs: &MemFs,
    sealed: &[inf_log::TierFileMeta],
    addr: u64,
    len: usize,
) -> Option<Vec<u8>> {
    let meta = sealed
        .iter()
        .find(|m| addr >= m.base.to_raw() && addr + len as u64 <= m.base.to_raw() + m.data_len)?;
    let image = fs.contents(&meta.path)?;
    let (first, count, skip) = tier_frame_span(addr - meta.base.to_raw(), len);
    let from = tier_frame_offset(first) as usize;
    let to = from + count as usize * TIER_FRAME_BYTES;
    let mut out = Vec::new();
    tier_extract(image.get(from..to)?, skip, len, &mut out).ok()?;
    Some(out)
}

/// `manifest_rename_fail` over an epoch-2 swap — the flush ↔ manifest
/// window (ADR-0057 D8): tier bytes durable and `flushed` advanced in
/// memory, but the covering swap dies at its commit point. The old unit
/// stays authoritative; recovery truncates every un-manifested tier
/// byte and deletes un-named files (`unit-resolves`).
#[test]
fn manifest_v2_rename_fail_keeps_old_unit() {
    let fs = MemFs::new();
    let (mut table, mut flush) = rig(&fs);
    fill_and_flush(&mut table, &mut flush, 0, 400);
    let old_tier = publish(&fs, &mut table, &mut flush, 1);
    let old = RecoveredUnit::read(&fs, Path::new(SHARD)).expect("read").expect("present");
    assert_eq!(old.tier(NS), Some(&TierNames::from(&old_tier)));
    assert!(old_tier.flushed > 0, "the old unit covers real tier bytes");

    // More durable tier bytes beyond the old unit, then the covering
    // swap dies at the rename (the commit point).
    fill_and_flush(&mut table, &mut flush, 1, 400);
    assert!(table.space().flushed().to_raw() > old_tier.flushed, "the window is real");
    commit_seal(&mut table, &mut flush, 2);
    fault::arm("manifest_rename_fail", FaultSpec::Nth(1));
    let tiers = vec![table.tier_manifest(NS.0, &flush)];
    let err = write_unit(
        &fs,
        Path::new(SHARD),
        &UnitFixture {
            tiers,
            ..UnitFixture::new(2, Lsn::new(SegmentId(2), 64), KeyHasher::default().identity())
        },
    )
    .expect_err("the swap dies at its commit point");
    assert!(err.to_string().contains("manifest_rename_fail"), "typed + named: {err}");
    assert!(fault::fired("manifest_rename_fail") >= 1, "the row is not vacuous");
    fault::disarm_all();
    drop((table, flush)); // crash

    // Recovery: the old manifest is the unit; un-manifested state dies.
    let manifest = RecoveredUnit::read(&fs, Path::new(SHARD)).expect("read").expect("present");
    assert_eq!(manifest.image(), Some(1), "the aborted swap left the old unit");
    let tier = manifest.tier(NS).expect("tier section").clone();
    assert_eq!(tier, TierNames::from(&old_tier));
    let recovered = recover_tiered_ns(
        fs.clone(),
        &tier,
        manifest.image().expect("an image"),
        flush_config(),
        space_config(0),
        demote(),
        256,
        KeyHasher::default(),
        &inf_foundation::bounded::CapCensus::new(inf_foundation::CellId(0)).0,
        &mut InstanceIssuer::new(),
    )
    .expect("recovery");
    assert_eq!(
        recovered.table.space().life_origin().to_raw(),
        old_tier.flushed,
        "the new life starts at the OLD watermark"
    );
    // Every manifested range reads back whole and CRC-clean…
    for range in &old_tier.files {
        let len = usize::try_from(range.durable_len.min(2048)).expect("fits");
        assert!(
            read_manifested(&fs, recovered.replay.sealed(), range.base, len).is_some(),
            "manifested range {}..{} readable",
            range.base,
            range.end()
        );
    }
    // …and every surviving cold file is exactly a manifested one (the
    // batch-1 files beyond the old unit are gone; each file the old
    // unit names is sealed and stays whole, ADR-0247 D3).
    let survivors: Vec<String> = fs
        .list_dir(&Path::new(SHARD).join("cold"))
        .expect("cold dir")
        .into_iter()
        .filter(|name| inf_log::parse_tier_file_name(name).is_some())
        .collect();
    assert_eq!(
        survivors.len(),
        tier.files.len(),
        "exactly the manifested files survive: {survivors:?}"
    );
    assert!(recovered.stats.files_removed > 0, "the window actually created garbage");
    receipt::verified("manifest_rename_fail", "unit-resolves");
}

/// `dir_fsync_fail` at the epoch-2 swap's step 6 — the checkpoint ↔
/// truncation window: the rename landed, the name's durability barrier
/// died. Old-or-new are both complete units; whichever the boot reads
/// resolves (`unit-resolves`). MemFs kill semantics surface the NEW
/// name; the old-name half of the ambiguity is exactly the
/// rename-failure row above.
#[test]
fn manifest_v2_dir_fsync_crash_resolves_new_unit() {
    let fs = MemFs::new();
    let (mut table, mut flush) = rig(&fs);
    fill_and_flush(&mut table, &mut flush, 0, 400);
    publish(&fs, &mut table, &mut flush, 1);
    fill_and_flush(&mut table, &mut flush, 1, 400);
    commit_seal(&mut table, &mut flush, 2);
    fault::arm("dir_fsync_fail", FaultSpec::Nth(1));
    let new_tier = table.tier_manifest(NS.0, &flush);
    let (tiers, new_flushed) = (vec![new_tier.clone()], new_tier.flushed);
    let err = write_unit(
        &fs,
        Path::new(SHARD),
        &UnitFixture {
            tiers,
            ..UnitFixture::new(2, Lsn::new(SegmentId(2), 64), KeyHasher::default().identity())
        },
    )
    .expect_err("the barrier after the rename dies");
    assert!(err.to_string().contains("dir_fsync_fail"), "typed + named: {err}");
    assert!(fault::fired("dir_fsync_fail") >= 1, "the row is not vacuous");
    fault::disarm_all();
    drop((table, flush)); // crash

    let manifest = RecoveredUnit::read(&fs, Path::new(SHARD)).expect("read").expect("present");
    assert_eq!(manifest.image(), Some(2), "the renamed unit is visible after this crash shape");
    let tier = manifest.tier(NS).expect("tier section").clone();
    assert_eq!(tier, TierNames::from(&new_tier), "the new unit's names");
    let recovered = recover_tiered_ns(
        fs.clone(),
        &tier,
        manifest.image().expect("an image"),
        flush_config(),
        space_config(0),
        demote(),
        256,
        KeyHasher::default(),
        &inf_foundation::bounded::CapCensus::new(inf_foundation::CellId(0)).0,
        &mut InstanceIssuer::new(),
    )
    .expect("recovery");
    assert_eq!(recovered.table.space().life_origin().to_raw(), new_flushed);
    // A trailing file with nothing confirmed is legally un-named by the
    // unit (durable_len 0 entries are never manifested) and is removed
    // as dead-life garbage; everything named survives.
    assert!(recovered.stats.files_removed <= 1, "only a zero-confirmed trailing file may go");
    for range in &new_tier.files {
        let len = usize::try_from(range.durable_len.min(2048)).expect("fits");
        assert!(read_manifested(&fs, recovered.replay.sealed(), range.base, len).is_some());
    }
    receipt::verified("dir_fsync_fail", "unit-resolves");
}

/// `tier_torn_frame` driven end-to-end through MANIFEST v2: the unit
/// names the files its commit sealed, and the appends after it tear in a
/// file no unit names. The open removes that file and writes no tier
/// byte; every named range reads back clean (`unsealed-removed`).
#[test]
fn tier_torn_frame_unsealed_removed_under_manifest_v2() {
    let fs = MemFs::new();
    let (mut table, mut flush) = rig(&fs);
    fill_and_flush(&mut table, &mut flush, 0, 400);
    let section = publish(&fs, &mut table, &mut flush, 1);
    let manifest = RecoveredUnit::read(&fs, Path::new(SHARD)).expect("read").expect("present");
    let tier = manifest.tier(NS).expect("tier section").clone();
    assert_eq!(tier, TierNames::from(&section), "the unit names what its commit stated");

    // Un-manifested appends after publication, one of which tears (the
    // lying-disk shape: the call succeeds).
    fault::arm("tier_torn_frame", FaultSpec::Nth(1));
    for i in 0..200u32 {
        let key = format!("torn:{i:04}");
        let hash = KeyHasher::default().hash(key.as_bytes());
        table.insert(key.as_bytes(), &[0x77; 200], hash).expect("fits");
    }
    loop {
        let sealed = table.seal_slice();
        let f = match table.flush_slice(&mut flush) {
            Ok(f) => f,
            Err(_) => break, // a torn write may also surface typed later
        };
        if sealed + f.appended_bytes + u64::from(f.gaps_crossed) == 0 {
            break;
        }
    }
    assert!(fault::fired("tier_torn_frame") >= 1, "the row is not vacuous");
    fault::disarm_all();
    let is_named = |id: u32| tier.names(id);
    let (_, _, _, _, torn) = flush.active().expect("engagement: the torn file is active");
    let torn = torn.to_path_buf();
    let named: Vec<_> = flush.sealed().iter().filter(|m| is_named(m.id)).cloned().collect();
    assert_eq!(named.len(), tier.files.len(), "engagement: every named file is sealed");
    let named_bytes: Vec<_> = named.iter().map(|m| fs.contents(&m.path)).collect();
    drop((table, flush)); // crash

    // The open, from the durable unit alone.
    let open = || {
        recover_tiered_ns(
            fs.clone(),
            &tier,
            manifest.image().expect("an image"),
            flush_config(),
            space_config(0),
            demote(),
            256,
            KeyHasher::default(),
            &inf_foundation::bounded::CapCensus::new(inf_foundation::CellId(0)).0,
            &mut InstanceIssuer::new(),
        )
        .expect("recovery")
    };
    let recovered = open();
    assert!(fs.contents(&torn).is_none(), "the file with no footer is no object: removed");
    assert!(recovered.stats.files_removed >= 1, "its removal is counted");
    assert_eq!(recovered.stats.files_sealed as usize, tier.files.len());
    // The catalog carries exactly the named files, each at its own
    // length, and every one reads back CRC-clean.
    assert_eq!(recovered.replay.sealed().len(), tier.files.len());
    for (range, meta) in section.files.iter().zip(recovered.replay.sealed()) {
        assert_eq!((meta.id, meta.data_len), (range.id, range.durable_len));
        assert_ne!(meta.reason, SealReason::Recovered, "no file is recovered unsealed");
        let len = usize::try_from(range.durable_len.min(2048)).expect("fits");
        assert!(read_manifested(&fs, recovered.replay.sealed(), range.base, len).is_some());
    }
    let after: Vec<_> = named.iter().map(|m| fs.contents(&m.path)).collect();
    assert_eq!(after, named_bytes, "the open wrote no tier byte");
    // The open again, over the same durable state, finds nothing to remove.
    drop(recovered);
    assert_eq!(open().stats.files_removed, 0, "the second open removes nothing");
    receipt::verified("tier_torn_frame", "unsealed-removed");
}

/// `tier_fsync_err` with a published unit — the fatal class freezes the
/// watermark, and a manifest built from the frozen state never names a
/// byte past it (publication cannot outrun a frozen watermark).
#[test]
fn tier_fsync_frozen_watermark_bounds_manifest() {
    let fs = MemFs::new();
    let (mut table, mut flush) = rig(&fs);
    fill_and_flush(&mut table, &mut flush, 0, 400);
    commit_seal(&mut table, &mut flush, 1);
    let frozen = table.space().flushed().to_raw();
    for i in 0..32u32 {
        let key = format!("f:{i:04}");
        let hash = KeyHasher::default().hash(key.as_bytes());
        table.insert(key.as_bytes(), &[0x55; 200], hash).expect("fits");
    }
    table.seal_slice();
    fault::arm("tier_fsync_err", FaultSpec::Nth(1));
    let err = table.flush_slice(&mut flush).expect_err("the barrier dies");
    assert!(err.is_fatal(), "the §8.4 class");
    assert!(fault::fired("tier_fsync_err") >= 1, "the row is not vacuous");
    fault::disarm_all();
    assert_eq!(table.space().flushed().to_raw(), frozen, "watermark frozen");
    let section = table.tier_manifest(NS.0, &flush);
    assert_eq!(section.flushed, frozen);
    assert!(!section.files.is_empty(), "the commit before the failure named its files");
    assert!(
        section.files.iter().all(|f| f.end() <= frozen),
        "no manifested range outruns the frozen watermark"
    );
    receipt::verified("tier_fsync_err", "fail-stop");
}

/// Deletes a fraction of file 0's cold records through the live path
/// (index + accounting only, §3.3 — lengths read from the manifested
/// bytes' headers, the caller's verified view).
fn kill_cold_prefix(
    fs: &MemFs,
    table: &mut TieredTable,
    flush: &TierFlush<MemFs>,
    keys: u32,
    fraction_pct: u32,
) -> u32 {
    let file = table.live_set().files()[0].clone();
    let mut killed = 0u32;
    let target = u64::from(fraction_pct) * file.data_len / 100;
    let mut dead = 0u64;
    for i in 0..keys {
        if dead >= target {
            break;
        }
        let key = format!("r:0:{i:04}");
        let hash = KeyHasher::default().hash(key.as_bytes());
        let inf_store::TieredLookup::Cold(addr) = table.lookup(key.as_bytes(), hash, &[]) else {
            continue;
        };
        if addr.to_raw() >= file.base + file.data_len {
            continue;
        }
        let head =
            read_manifested(fs, flush.sealed(), addr.to_raw(), TieredTable::RECORD_HEADER_LEN)
                .expect("record header readable");
        let len = TieredTable::record_len_from_header(&head);
        table.delete(hash, addr, len);
        dead += len as u64;
        killed += 1;
    }
    assert!(killed > 0, "the kill pass found cold records in file 0");
    killed
}

/// Runs copy-forward to completion over whatever is eligible, feeding
/// chunks from the manifested bytes.
fn compact_to_idle(fs: &MemFs, table: &mut TieredTable, flush: &TierFlush<MemFs>) -> u64 {
    let mut relocated = 0u64;
    let mut budget = PAGE * 2;
    while let CompactionWork::Read { file_id, addr, len } =
        table.compaction_work(flush, false, budget)
    {
        let chunk = read_manifested(fs, flush.sealed(), addr.to_raw(), len as usize)
            .expect("scan chunk readable");
        let applied = table.compaction_apply(file_id, addr, &chunk);
        relocated += u64::from(applied.relocated);
        budget = if applied.need > 0 { applied.need } else { PAGE * 2 };
        assert!(!applied.stalled, "this workload never fills the window");
    }
    relocated
}

/// The sixth ADR-0057 D8 window, abort half (`manifest_rename_fail`
/// over the *covering* swap — `serves-from-prior-unit`): copy-forward
/// empties a file and the checkpoint that would cover its retirement
/// dies at the commit point. The old unit — which still names the
/// file — stays authoritative, and every one of its manifested ranges
/// (the emptied file included) reads back exactly. An unlink before
/// the landed swap would brick exactly this boot; the deferred
/// pipeline never unlinks here because commit never runs.
#[test]
fn s15_covering_swap_abort_serves_from_prior_unit() {
    let fs = MemFs::new();
    let (mut table, mut flush) = rig(&fs);
    fill_and_flush(&mut table, &mut flush, 0, 400);
    let section = publish(&fs, &mut table, &mut flush, 1);
    let old_tier = {
        let manifest = RecoveredUnit::read(&fs, Path::new(SHARD)).expect("read").expect("present");
        manifest.tier(NS).expect("tier section").clone()
    };
    assert_eq!(old_tier, TierNames::from(&section), "the unit names what its commit stated");

    // Empty file 0: 60% by user deletes, the rest by copy-forward.
    kill_cold_prefix(&fs, &mut table, &flush, 400, 60);
    let relocated = compact_to_idle(&fs, &mut table, &flush);
    assert!(relocated > 0, "the survivors relocated");
    let first = table.live_set().files()[0].clone();
    assert!(first.is_dead() && first.is_byte_exact(), "file 0 emptied and finalized");

    // The covering checkpoint begins after the last removal, marks the
    // file retiring — and its swap dies at the commit point.
    commit_seal(&mut table, &mut flush, 2);
    assert_eq!(table.retire_scan(2, &flush), 1);
    fault::arm("manifest_rename_fail", FaultSpec::Nth(1));
    let err = write_unit(
        &fs,
        Path::new(SHARD),
        &UnitFixture {
            tiers: vec![table.tier_manifest(NS.0, &flush)],
            ..UnitFixture::new(2, Lsn::new(SegmentId(1), 64), KeyHasher::default().identity())
        },
    )
    .expect_err("the covering swap dies at its commit point");
    assert!(err.to_string().contains("manifest_rename_fail"), "typed + named: {err}");
    assert!(fault::fired("manifest_rename_fail") >= 1, "the row is not vacuous");
    fault::disarm_all();
    table.abort_retirement();
    drop((table, flush)); // crash — nothing was unlinked

    // The old unit recovers; the emptied file is still named, still
    // present, and every manifested byte still serves.
    let manifest = RecoveredUnit::read(&fs, Path::new(SHARD)).expect("read").expect("present");
    assert_eq!(manifest.image(), Some(1), "the aborted swap left the old unit");
    let tier = manifest.tier(NS).expect("tier section").clone();
    assert_eq!(tier, old_tier, "the old unit still names the emptied file");
    let recovered = recover_tiered_ns(
        fs.clone(),
        &tier,
        manifest.image().expect("an image"),
        flush_config(),
        space_config(0),
        demote(),
        256,
        KeyHasher::default(),
        &inf_foundation::bounded::CapCensus::new(inf_foundation::CellId(0)).0,
        &mut InstanceIssuer::new(),
    )
    .expect("recovery");
    for range in &section.files {
        let len = usize::try_from(range.durable_len.min(2048)).expect("fits");
        assert!(
            read_manifested(&fs, recovered.replay.sealed(), range.base, len).is_some(),
            "manifested range of file {} reads back",
            range.id
        );
    }
    receipt::verified("manifest_rename_fail", "serves-from-prior-unit");
}

/// The sixth window, landed half (`dir_fsync_fail` over the covering
/// swap — `unit-resolves`): the rename lands but the barrier fails.
/// The new unit — which excludes the retired file — resolves; boot
/// GC deletes the on-disk orphan (the swap ↔ unlink crash cover), and
/// every named range reads back.
#[test]
fn s15_covering_swap_dir_fsync_resolves_and_boot_gc_reclaims() {
    let fs = MemFs::new();
    let (mut table, mut flush) = rig(&fs);
    fill_and_flush(&mut table, &mut flush, 0, 400);
    publish(&fs, &mut table, &mut flush, 1);

    kill_cold_prefix(&fs, &mut table, &flush, 400, 60);
    compact_to_idle(&fs, &mut table, &flush);
    let first = table.live_set().files()[0].clone();
    let first_path = flush.sealed()[0].path.clone();
    assert!(first.is_dead());

    commit_seal(&mut table, &mut flush, 2);
    assert_eq!(table.retire_scan(2, &flush), 1);
    fault::arm("dir_fsync_fail", FaultSpec::Nth(1));
    let section = table.tier_manifest(NS.0, &flush);
    let _err = write_unit(
        &fs,
        Path::new(SHARD),
        &UnitFixture {
            tiers: vec![section.clone()],
            ..UnitFixture::new(2, Lsn::new(SegmentId(1), 64), KeyHasher::default().identity())
        },
    )
    .expect_err("the barrier fails after the rename");
    assert!(fault::fired("dir_fsync_fail") >= 1, "the row is not vacuous");
    fault::disarm_all();
    // The plane cannot know the rename landed: it aborts (marks roll
    // back, nothing unlinks) and the process dies.
    table.abort_retirement();
    drop((table, flush)); // crash — the retired file is still on disk

    let manifest = RecoveredUnit::read(&fs, Path::new(SHARD)).expect("read").expect("present");
    assert_eq!(manifest.image(), Some(2), "the renamed unit resolves after this crash shape");
    let tier = manifest.tier(NS).expect("tier section").clone();
    assert!(!tier.names(first.id), "the new unit excludes the file");
    assert_eq!(tier, TierNames::from(&section), "the unit names what its commit stated");
    let recovered = recover_tiered_ns(
        fs.clone(),
        &tier,
        manifest.image().expect("an image"),
        flush_config(),
        space_config(0),
        demote(),
        256,
        KeyHasher::default(),
        &inf_foundation::bounded::CapCensus::new(inf_foundation::CellId(0)).0,
        &mut InstanceIssuer::new(),
    )
    .expect("recovery");
    assert!(recovered.stats.files_removed >= 1, "boot GC reclaimed the un-named file");
    assert!(fs.contents(&first_path).is_none(), "the orphan's bytes are gone");
    for range in &section.files {
        let len = usize::try_from(range.durable_len.min(2048)).expect("fits");
        assert!(read_manifested(&fs, recovered.replay.sealed(), range.base, len).is_some());
    }
    receipt::verified("dir_fsync_fail", "unit-resolves");
}

/// `tier_unlink_fail` (`reclaim-deferred-nonfatal`): the unlink of a
/// retired, detached file fails typed — nothing else changes, and both
/// re-drives work (the in-life retry and the boot GC).
#[test]
fn s15_unlink_failure_is_nonfatal_and_redriven() {
    let fs = MemFs::new();
    let (mut table, mut flush) = rig(&fs);
    fill_and_flush(&mut table, &mut flush, 0, 400);
    publish(&fs, &mut table, &mut flush, 1);

    // Fully dead by user deletes alone — no relocation involved (the
    // stamp generalization: any slot-removal stamps, ADR-0059 D3).
    kill_cold_prefix(&fs, &mut table, &flush, 400, 100);
    let first = table.live_set().files()[0].clone();
    assert!(first.is_dead());
    commit_seal(&mut table, &mut flush, 2);
    assert_eq!(table.retire_scan(2, &flush), 1);
    publish(&fs, &mut table, &mut flush, 2); // the covering swap lands
    let ids = table.commit_retirement();
    assert_eq!(ids, vec![first.id]);
    let meta = flush.detach_sealed(first.id).expect("detach");

    fault::arm("tier_unlink_fail", FaultSpec::Nth(1));
    let err = inf_log::flush::unlink_tier_file(&fs, &meta).expect_err("unlink fails typed");
    assert!(err.to_string().contains("tier_unlink_fail"), "typed + named: {err}");
    assert!(fault::fired("tier_unlink_fail") >= 1, "the row is not vacuous");
    fault::disarm_all();
    assert!(fs.contents(&meta.path).is_some(), "the failure changed nothing on disk");

    // Re-drive 1: the in-life retry.
    inf_log::flush::unlink_tier_file(&fs, &meta).expect("the retry succeeds");
    assert!(fs.contents(&meta.path).is_none(), "space returned");

    // Re-drive 2: a crash before any retry — boot GC (the manifest no
    // longer names the file, ADR-0057 D6-1) — is proven by
    // `s15_covering_swap_dir_fsync_resolves_and_boot_gc_reclaims`.
    receipt::verified("tier_unlink_fail", "reclaim-deferred-nonfatal");
}

/// `ckpt_commit_seal_cut` (ADR-0247 D7): the kill after a commit's last
/// seal barrier and before its unit. The unit before is the open's: it
/// removes the sealed file no unit names and writes no tier byte, its
/// origin is that unit's greatest named end, and the next commit names a
/// file whole (`sealed-unnamed-removed`). The row asserts its own
/// engagement: a sealed, un-named file stood in the directory at the kill.
/// This rig holds no tail: that every acknowledged record serves from one
/// is `tests/replay.rs`'s rows and the DST's `m4-recovery`.
#[test]
fn ckpt_commit_seal_cut_removes_the_sealed_unnamed_file() {
    let fs = MemFs::new();
    let (mut table, mut flush) = rig(&fs);
    fill_and_flush(&mut table, &mut flush, 0, 400);
    let section = publish(&fs, &mut table, &mut flush, 1);
    let unit = RecoveredUnit::read(&fs, Path::new(SHARD)).expect("read").expect("present");
    let named = unit.tier(NS).expect("tier section").clone();
    let named_bytes: Vec<_> = flush.sealed().iter().map(|m| fs.contents(&m.path)).collect();
    fill_and_flush(&mut table, &mut flush, 1, 400);
    table.begin_ckpt_walk(2);
    table.end_ckpt_walk();
    fault::arm(inf_log::fault::CKPT_COMMIT_SEAL_CUT, FaultSpec::Nth(1));
    let err = table.flush_commit_seal(&mut flush).expect_err("the kill after the last seal");
    assert!(err.to_string().contains("ckpt_commit_seal_cut"), "typed + named: {err}");
    assert!(fault::fired(inf_log::fault::CKPT_COMMIT_SEAL_CUT) >= 1, "the row is not vacuous");
    fault::disarm_all();
    let is_named = |id: u32| named.names(id);
    let unnamed: Vec<_> = flush.sealed().iter().filter(|m| !is_named(m.id)).cloned().collect();
    assert!(!unnamed.is_empty(), "engagement: the commit sealed a file no unit names");
    for meta in &unnamed {
        let (_, footer) = inf_log::tier::probe_tier_file(&fs, &meta.path).expect("probe");
        assert!(footer.is_some(), "engagement: {} was sealed at the kill", meta.path.display());
    }
    let kept: Vec<_> = flush.sealed().iter().filter(|m| is_named(m.id)).cloned().collect();
    drop((table, flush)); // the kill

    let manifest = RecoveredUnit::read(&fs, Path::new(SHARD)).expect("read").expect("present");
    assert_eq!(manifest.image(), Some(1), "the unit before the commit is the open's");
    let tier = manifest.tier(NS).expect("tier section").clone();
    let recovered = recover_tiered_ns(
        fs.clone(),
        &tier,
        manifest.image().expect("an image"),
        flush_config(),
        space_config(0),
        demote(),
        256,
        KeyHasher::default(),
        &inf_foundation::bounded::CapCensus::new(inf_foundation::CellId(0)).0,
        &mut InstanceIssuer::new(),
    )
    .expect("recovery");
    for meta in &unnamed {
        assert!(fs.contents(&meta.path).is_none(), "{} outlived the open", meta.path.display());
    }
    assert!(recovered.stats.files_removed as usize >= unnamed.len(), "each removal is counted");
    let origin = recovered.table.space().life_origin().to_raw();
    assert_eq!(Some(origin), section.files.last().map(inf_log::TierFileRange::end));
    assert_eq!(tier, TierNames::from(&section), "the unit names what its commit stated");
    let after: Vec<_> = kept.iter().map(|m| fs.contents(&m.path)).collect();
    assert_eq!(after, named_bytes, "the open wrote no tier byte");

    // The next commit names a file whole.
    let mut table = recovered.table;
    let mut flush = recovered.replay.hand_over(&mut table).expect("hands over").handed.flush;
    fill_and_flush(&mut table, &mut flush, 2, 400);
    let next = publish(&fs, &mut table, &mut flush, 2);
    let unit = RecoveredUnit::read(&fs, Path::new(SHARD)).expect("read").expect("present");
    assert_eq!(
        unit.tier(NS),
        Some(&TierNames::from(&next)),
        "the unit names what its commit stated"
    );
    assert!(next.files.len() > tier.files.len(), "the next commit names what it sealed");
    for (file, meta) in next.files.iter().zip(flush.sealed().iter().filter(|m| m.data_len > 0)) {
        let (_, footer) = inf_log::tier::probe_tier_file(&fs, &meta.path).expect("probe");
        assert_eq!(footer.map(|f| f.data_len), Some(file.durable_len), "tier file {}", file.id);
    }
    receipt::verified("ckpt_commit_seal_cut", "sealed-unnamed-removed");
}
