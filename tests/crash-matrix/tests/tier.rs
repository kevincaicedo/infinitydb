//! M4-S11 tier-file crash rows (`m4.toml`, ADR-0056 D6; ADR-0247 D4, D7):
//! each named tier fault point injects its documented failure, the
//! process "dies" (the writer/pipeline drops), and the open re-proves the
//! contract: a file with no valid footer is no object. No unit names it,
//! the open removes it and writes no tier byte, and what it held replays
//! from the tail.
//!
//! The claim rule makes the torn-tail argument structural: `flushed`
//! (hence the manifested watermark) only ever covers full, final frames
//! while a file is unsealed, and the partial tail frame — the only frame
//! ever rewritten — is claimable strictly at seal. A torn write can
//! therefore never land under the watermark, and a unit names a file only
//! once its footer is durable (ADR-0247 D3).

#[path = "../receipt.rs"]
mod receipt;

use std::path::Path;

use inf_foundation::fault::{self, FaultSpec};
use inf_log::fs::mem::MemFs;
use inf_log::fs::sim::SimDisk;
use inf_log::fs::{SegmentFile, SegmentFs};
use inf_log::manifest::{TierFileRange, TierNsManifest};
use inf_log::{
    NsId, SealReason, TIER_FOOTER_BYTES, TIER_FRAME_BYTES, TIER_FRAME_DATA, TierDecodeError,
    TierDrive, TierFlush, TierFlushConfig, TierIoMode, TierWriter, inspect_tier_bytes,
    probe_tier_file,
};
use inf_store::KeyHasher;
use inf_store::{AddressSpaceConfig, DemotionConfig, Keyspace, LogicalAddr, StoreConfig};

const NS: NsId = NsId(21);
const PAGE: u64 = 4 << 10;

fn writer(fs: &MemFs, id: u32) -> TierWriter<MemFs> {
    TierWriter::create(fs, Path::new("shard-0"), id, 0, NS, LogicalAddr::ZERO, TierIoMode::Buffered)
        .expect("create tier file")
}

/// A small tiered table + pipeline pair for the pipeline-level rows.
fn table_and_flush(fs: &MemFs) -> (Keyspace, TierFlush<MemFs>) {
    let census = inf_foundation::bounded::CapCensus::new(inf_foundation::CellId(0)).0;
    let demote = DemotionConfig::for_budget(4 << 20, PAGE);
    let ring = demote.ring_reserve_bytes().expect("valid budget");
    let mut ks = Keyspace::new(
        StoreConfig::default(),
        &inf_foundation::bounded::CapCensus::new(inf_foundation::CellId(0)).0,
    );
    assert!(
        ks.materialize_tiered(
            NS,
            AddressSpaceConfig {
                reserve_bytes: ring,
                page_bytes: PAGE as usize,
                life_origin: LogicalAddr::ZERO,
            },
            demote,
            128,
            &census,
        )
        .is_ok()
    );
    let flush = TierFlush::new(
        fs.clone(),
        TierFlushConfig {
            shard_dir: Path::new("shard-0").to_path_buf(),
            cell: 0,
            ns: NS,
            mode: TierIoMode::Buffered,
            file_capacity: 1 << 20,
            slice_bytes: PAGE,
            record_len_max: 16 << 20,
        },
        0,
        &inf_foundation::bounded::CapCensus::new(inf_foundation::CellId(0)).0,
    );
    (ks, flush)
}

fn fill(ks: &mut Keyspace, keys: u32) {
    fill_batch(ks, keys, 0);
}

fn fill_batch(ks: &mut Keyspace, keys: u32, batch: u32) {
    let table = ks.tiered_store_mut(NS).expect("materialized");
    for i in 0..keys {
        let key = format!("crash:{batch}:{i:04}");
        let value = vec![0x61 + (i % 20) as u8; 100 + (i as usize % 60)];
        let hash = KeyHasher::default().hash(key.as_bytes());
        table.insert(key.as_bytes(), &value, hash).expect("fits");
    }
    let tail = table.space().tail();
    table.space_mut().advance_ro_boundary(tail);
}

/// `tier_short_write` — the write is cut short and the append FAILS
/// typed; the flushed watermark does not move (`append-fails-typed`).
#[test]
fn tier_short_write_append_fails_typed() {
    let fs = MemFs::new();
    let (mut ks, mut flush) = table_and_flush(&fs);
    fill(&mut ks, 64);
    fault::arm("tier_short_write", FaultSpec::Nth(1));
    let table = ks.tiered_store_mut(NS).expect("materialized");
    let flushed_before = table.space().flushed();
    let err = table.flush_slice(&mut flush).expect_err("short write fails the slice");
    assert!(!err.is_fatal(), "a short write is the I/O class, not the fsync class");
    assert!(err.to_string().contains("tier_short_write"), "typed + named: {err}");
    assert_eq!(table.space().flushed(), flushed_before, "watermark unmoved on failure");
    assert!(fault::fired("tier_short_write") >= 1, "the row is not vacuous");
    fault::disarm_all();
    receipt::verified("tier_short_write", "append-fails-typed");
}

/// `tier_torn_frame` — a prefix lands and the call SUCCEEDS (lying-disk
/// physics); the file was never sealed, so no unit names it: after the
/// crash the open removes it and names nothing (`unsealed-removed`).
/// Seeds vary which append tears.
#[test]
fn tier_torn_frame_unsealed_removed() {
    for seed in 0..crash_matrix::seed_count(3) {
        let fs = MemFs::new();
        let mut w = writer(&fs, 0);
        // Manifested prefix: three full frames, synced — the claim rule
        // means the manifested watermark covers only these.
        let manifested = 3 * TIER_FRAME_DATA as u64;
        w.append(LogicalAddr::ZERO, &vec![0x11; manifested as usize]).expect("append");
        w.sync().expect("sync");
        assert_eq!(w.confirmable_len(), manifested);
        // Un-manifested appends, one of which tears (seed-picked) — the
        // call succeeds, the disk lies.
        fault::arm("tier_torn_frame", FaultSpec::Nth(seed + 1));
        let mut at = manifested;
        // Per-append barriers so each staged batch reaches the device as
        // its own write: the seed-picked one tears, and a later clean
        // write extends the image past it — the torn frame sits inside
        // the whole-block span (CRC-detectable, not just truncated),
        // the lying-disk shape where later writes land around the tear.
        for _ in 0..seed + 2 {
            w.append(LogicalAddr::from_raw(at).expect("fits"), &[0x22; TIER_FRAME_DATA])
                .expect("append");
            w.sync().expect("torn write still reports success");
            at += TIER_FRAME_DATA as u64;
        }
        assert!(fault::fired("tier_torn_frame") >= 1, "the row is not vacuous");
        fault::disarm_all();
        let path = w.path().to_path_buf();
        drop(w); // crash
        // Pre-recovery: the torn frame is CRC-detectable in the image.
        let image = fs.contents(&path).expect("file exists");
        let summary = inspect_tier_bytes(&image).expect("unsealed image parses");
        assert!(summary.sealed.is_none(), "no footer — the file is unsealed");
        assert!(
            summary.first_bad_frame.is_some_and(|f| f >= 3),
            "the torn frame is beyond the manifested prefix (claim rule) and CRC-detected"
        );
        // The open: no unit names an unsealed file, and it is removed.
        let opened = crash_matrix::open_naming_no_tier_file(
            fs.clone(),
            Path::new("shard-0"),
            NS,
            TierIoMode::Buffered,
        );
        assert!(fs.contents(&path).is_none(), "a file with no valid footer is no object");
        assert_eq!((opened.stats.files_removed, opened.stats.files_sealed), (1, 0));
        assert_eq!(opened.table.space().life_origin(), LogicalAddr::ZERO, "nothing is named");
    }
    receipt::verified("tier_torn_frame", "unsealed-removed");
}

/// `tier_fsync_err` — the barrier fails: the fatal typed class surfaces,
/// and the flushed watermark freezes at the last good barrier
/// (`fail-stop`).
#[test]
fn tier_fsync_err_fail_stop() {
    let fs = MemFs::new();
    let (mut ks, mut flush) = table_and_flush(&fs);
    fill(&mut ks, 64);
    let table = ks.tiered_store_mut(NS).expect("materialized");
    // One clean slice establishes a good barrier.
    let outcome = table.flush_slice(&mut flush).expect("clean slice");
    assert!(outcome.appended_bytes > 0);
    let frozen = table.space().flushed();
    // A second sealed batch gives the failing slice real work.
    fill_batch(&mut ks, 64, 1);
    let table = ks.tiered_store_mut(NS).expect("materialized");
    fault::arm("tier_fsync_err", FaultSpec::Nth(1));
    let err = table.flush_slice(&mut flush).expect_err("fsync fails the slice");
    assert!(err.is_fatal(), "the §8.4 class");
    assert!(err.to_string().contains("FATAL"), "the message says stop: {err}");
    assert_eq!(table.space().flushed(), frozen, "watermark frozen at the last good barrier");
    assert!(fault::fired("tier_fsync_err") >= 1, "the row is not vacuous");
    fault::disarm_all();
    receipt::verified("tier_fsync_err", "fail-stop");
}

/// `tier_footer_torn` — crash between data durability and footer
/// durability: the file reads as unsealed, no unit names it, and the open
/// removes it, torn footer block and all (`unsealed-removed`).
#[test]
fn tier_footer_torn_unsealed_removed() {
    let fs = MemFs::new();
    let mut w = writer(&fs, 0);
    let manifested = 2 * TIER_FRAME_DATA as u64;
    w.append(LogicalAddr::ZERO, &vec![0x33; (manifested + 500) as usize]).expect("append");
    w.sync().expect("sync");
    assert_eq!(w.confirmable_len(), manifested, "partial tail frame not claimable");
    fault::arm("tier_footer_torn", FaultSpec::Nth(1));
    let path = w.path().to_path_buf();
    let err = w.seal(SealReason::Shutdown).expect_err("the seal dies mid-footer");
    assert!(err.to_string().contains("tier_footer_torn"), "typed + named: {err}");
    assert!(fault::fired("tier_footer_torn") >= 1, "the row is not vacuous");
    fault::disarm_all();
    // Pre-recovery: the footer block landed with its CRC cover torn (a
    // whole legal block — F-L04-14): the verification decoder refuses it
    // typed, and the product probe reads the file as unsealed (its
    // CRC-refuse branch — the sub-block prefix of old never reached it).
    let image = fs.contents(&path).expect("file exists");
    assert_eq!(image.len(), 4096 + 3 * TIER_FRAME_BYTES + TIER_FOOTER_BYTES, "block landed");
    assert_eq!(inspect_tier_bytes(&image), Err(TierDecodeError::BadCrc));
    let (_, footer) = probe_tier_file(&fs, &path).expect("header intact");
    assert!(footer.is_none(), "a torn footer never reads as sealed");
    // The open: a torn footer is no footer, and the file is removed.
    let opened = crash_matrix::open_naming_no_tier_file(
        fs.clone(),
        Path::new("shard-0"),
        NS,
        TierIoMode::Buffered,
    );
    assert!(fs.contents(&path).is_none(), "a file with no valid footer is no object");
    assert_eq!((opened.stats.files_removed, opened.stats.files_sealed), (1, 0));
    assert_eq!(opened.table.space().life_origin(), LogicalAddr::ZERO, "nothing is named");
    receipt::verified("tier_footer_torn", "unsealed-removed");
}

/// `tier_write_nospace` — the M4-S21 ENOSPC row
/// (`diskfull-typed-then-automatic-recovery`, ADR-0063 D4): the disk
/// stays full (`FromNth`), the slice fails typed **non-fatal** with the
/// watermark frozen, foreground admission latches `DISKFULL (Device)`,
/// and once space frees the ordinary MAINTAIN retry relands the
/// retained backlog, clears the latch, and admission resumes — no
/// operator step.
#[test]
fn tier_write_nospace_diskfull_typed_then_automatic_recovery() {
    let fs = MemFs::new();
    let (mut ks, mut flush) = table_and_flush(&fs);
    fill(&mut ks, 64);
    fault::arm("tier_write_nospace", FaultSpec::FromNth(1));
    let table = ks.tiered_store_mut(NS).expect("materialized");
    let flushed_before = table.space().flushed();
    let err = table.flush_slice(&mut flush).expect_err("ENOSPC fails the slice");
    assert!(!err.is_fatal(), "write-time exhaustion is the graceful leg (M2 precedent)");
    assert!(err.is_storage_full(), "classified: {err}");
    assert_eq!(table.space().flushed(), flushed_before, "watermark frozen on failure");
    assert_eq!(
        table.disk_full(),
        Some(inf_store::DiskFullCause::Device),
        "foreground latches DISKFULL instead of an opaque stall"
    );
    let refusal = table
        .insert(b"crash:more", &[0x33; 128], KeyHasher::default().hash(b"crash:more"))
        .expect_err("foreground refuses while latched");
    assert!(matches!(refusal, inf_store::OpError::DiskFull(inf_store::DiskFullCause::Device)));
    assert!(fault::fired("tier_write_nospace") >= 1, "the row is not vacuous");
    // Space frees: the same MAINTAIN retry is the recovery probe — the
    // latch-probe barrier rewrites the retained frames at their own
    // offsets. (This rig's coarse single-chunk shape leaves the one
    // recorded chunk end inside the partial tail frame, so `flushed`
    // itself advances at the seal — the ADR-0056 D5 holdback.)
    fault::disarm_all();
    let _ = table.flush_slice(&mut flush).expect("the retry succeeds");
    assert!(table.disk_full().is_none(), "the latch cleared — admission resumed");
    table
        .insert(b"crash:more", &[0x33; 128], KeyHasher::default().hash(b"crash:more"))
        .expect("writes resume with no operator step");
    // The relanded backlog is durable: the shutdown drain seals, and the
    // watermark advances over every sealed byte.
    let ro = table.space().ro_boundary().to_raw();
    table.flush_drain(&mut flush).expect("drain");
    assert_eq!(table.space().flushed().to_raw(), ro, "the whole backlog became durable");
    receipt::verified("tier_write_nospace", "diskfull-typed-then-automatic-recovery");
}

/// `tier_write_nospace` — the kill-mid-exhaustion row
/// (`unsealed-removed`): ENOSPC adds no new crash shape, because nothing
/// a refused write touched was ever claimable, and the file it was
/// refused in was never sealed — after the kill the open removes it.
#[test]
fn tier_write_nospace_kill_unsealed_removed() {
    for seed in 0..crash_matrix::seed_count(3) {
        let fs = MemFs::new();
        let mut w = writer(&fs, 0);
        let manifested = 3 * TIER_FRAME_DATA as u64;
        w.append(LogicalAddr::ZERO, &vec![0x11; manifested as usize]).expect("append");
        w.sync().expect("sync");
        assert_eq!(w.confirmable_len(), manifested);
        // The disk fills at a seed-picked write; every later attempt
        // refuses too (exhaustion persists until the crash).
        fault::arm("tier_write_nospace", FaultSpec::FromNth(seed + 1));
        let mut at = manifested;
        for _ in 0..seed + 2 {
            match w.append(LogicalAddr::from_raw(at).expect("fits"), &[0x22; TIER_FRAME_DATA]) {
                Ok(()) => {
                    at += TIER_FRAME_DATA as u64;
                    if w.sync().is_err() {
                        break;
                    }
                }
                Err(_) => break,
            }
        }
        assert!(fault::fired("tier_write_nospace") >= 1, "the row is not vacuous");
        fault::disarm_all();
        let path = w.path().to_path_buf();
        drop(w); // crash with the device still full
        let opened = crash_matrix::open_naming_no_tier_file(
            fs.clone(),
            Path::new("shard-0"),
            NS,
            TierIoMode::Buffered,
        );
        assert!(fs.contents(&path).is_none(), "a file with no valid footer is no object");
        assert_eq!((opened.stats.files_removed, opened.stats.files_sealed), (1, 0));
        assert_eq!(opened.table.space().life_origin(), LogicalAddr::ZERO, "nothing is named");
    }
    receipt::verified("tier_write_nospace", "unsealed-removed");
}

// ---- M4.5-S31 reactor-drive cut windows (ADR-0084 D4) ----
//
// The two windows the driver-op conversion opens are cut-timing
// windows, not fault points, so they carry as named power-cut tests
// (the `documents.rs` precedent) rather than `[[row]]` entries — the
// row schema requires a declared fault point. m4.toml documents the
// pair next to the tier rows.

fn reactor_pipeline(disk: &SimDisk) -> TierFlush<SimDisk> {
    let mut flush = TierFlush::new(
        disk.clone(),
        TierFlushConfig {
            shard_dir: Path::new("shard-0").to_path_buf(),
            cell: 0,
            ns: NS,
            mode: TierIoMode::Buffered,
            file_capacity: 1 << 20,
            slice_bytes: PAGE,
            record_len_max: 16 << 20,
        },
        0,
        &inf_foundation::bounded::CapCensus::new(inf_foundation::CellId(0)).0,
    );
    flush.set_drive(TierDrive::Reactor);
    flush
}

/// Plans and stages one round of `bytes` at `addr` (a span, then the gap
/// ending at `gap_end` when given), the store's way.
fn stage_span(
    flush: &mut TierFlush<SimDisk>,
    addr: LogicalAddr,
    bytes: &[u8],
    gap_end: Option<u64>,
) -> Result<(), inf_log::TierFlushError> {
    let len = std::num::NonZeroU64::new(bytes.len() as u64).expect("a span holds a byte");
    match flush.plan_round(Some(inf_log::flush::Selection::Span { addr, len, gap_end })) {
        inf_log::flush::Planned::Round(plan) => {
            flush.stage_round(plan, bytes);
            Ok(())
        }
        inf_log::flush::Planned::Refused(err) => Err(err),
        inf_log::flush::Planned::Nothing => panic!("a selection plans a round or a refusal"),
    }
}

/// Executes the staged round's writes; barriers only when `sync_too`.
fn run_reactor_round(disk: &SimDisk, flush: &mut TierFlush<SimDisk>, sync_too: bool) {
    let writes = flush.round_write_count();
    for index in 0..writes {
        let op = flush.round_op(index);
        disk.driver_write_at(op.fd, op.offset, op.bytes).expect("driver write");
    }
    if sync_too {
        for index in writes..flush.round_op_count() {
            let op = flush.round_op(index);
            disk.driver_fdatasync(op.fd).expect("driver barrier");
        }
    }
}

fn apply_effects(flush: &mut TierFlush<SimDisk>) {
    for effect in flush.finish_round() {
        match effect {
            inf_log::RoundEffect::DurableTo { data_len } => flush.confirm_durable_to(data_len),
            inf_log::RoundEffect::SealCommit => drop(flush.commit_oldest_seal()),
            inf_log::RoundEffect::GapCross { .. } => {}
        }
    }
}

fn sim_image(disk: &SimDisk, path: &Path) -> Vec<u8> {
    let file = disk.open_read(path).expect("file exists");
    let size = file.file_size().expect("size") as usize;
    let mut bytes = vec![0u8; size];
    let mut read = 0;
    while read < size {
        let n = file.read_at(read as u64, &mut bytes[read..]).expect("read");
        assert!(n > 0, "no EOF inside the image");
        read += n;
    }
    bytes
}

/// Window 1: the seal's footer **write** completed but its fdatasync
/// never did — the cut lands between a sealing round's writes and its
/// barriers. On disk a plausible (never-synced) footer may survive the
/// cut; the catalog never committed and no unit names the file, so the
/// open removes it, footer or none (ADR-0247 D4.2, D4.3): what it held
/// replays from the tail.
#[test]
fn reactor_seal_barrier_lost_leaves_a_file_the_open_removes() {
    for seed in 0..crash_matrix::seed_count(3) {
        let disk = SimDisk::new();
        let mut flush = reactor_pipeline(&disk);
        // Round 1 completes whole: two full frames + a partial tail are
        // durable; the claimable end is the full-frame floor.
        let round1 = vec![0x11u8; 2 * TIER_FRAME_DATA + 500];
        stage_span(&mut flush, LogicalAddr::ZERO, &round1, None).expect("stage");
        run_reactor_round(&disk, &mut flush, true);
        apply_effects(&mut flush);
        let path = flush.active().expect("the file is active").4.to_path_buf();
        let manifested = flush.confirmable_end().expect("round 1 confirmed");
        assert_eq!(manifested, (2 * TIER_FRAME_DATA) as u64, "full-frame claim floor");
        // Round 2 stages more bytes and a gap seal — footer included —
        // and the cut lands after the writes, before any barrier.
        let at = LogicalAddr::from_raw(round1.len() as u64).expect("fits");
        stage_span(&mut flush, at, &[0x22u8; 700], Some(90_000)).expect("stage");
        assert_eq!(flush.pending_seal_count(), 1, "the seal is staged, not committed");
        run_reactor_round(&disk, &mut flush, false);
        disk.power_cut(0x51EA_1000 ^ seed);

        assert!(disk.contents(&path).is_some(), "engagement: the file stood at the cut");
        let opened = crash_matrix::open_naming_no_tier_file(
            disk.clone(),
            Path::new("shard-0"),
            NS,
            TierIoMode::Buffered,
        );
        assert!(disk.contents(&path).is_none(), "no unit names it: removed (seed {seed})");
        assert_eq!((opened.stats.files_removed, opened.stats.files_sealed), (1, 0));
        assert_eq!(opened.table.space().life_origin(), LogicalAddr::ZERO, "nothing is named");
    }
}

/// `tier_dir_open_fail` (`creation-retried-round-owned`): the rotation from
/// file A to file B is planned and
/// B's creation is refused at its directory hold. The plan stages nothing
/// (ADR-0155 D2): no op names a handle nobody owns, A stays active with
/// every byte its own round made durable, and a power cut right after
/// finds no B; the retry rotates, its round owns every op, and A seals at
/// its full length.
#[test]
fn tier_dir_open_fail_stages_nothing_and_the_sealed_file_recovers() {
    for seed in 0..crash_matrix::seed_count(3) {
        let disk = SimDisk::new();
        let mut flush = TierFlush::new(
            disk.clone(),
            TierFlushConfig {
                shard_dir: Path::new("shard-0").to_path_buf(),
                cell: 0,
                ns: NS,
                mode: TierIoMode::Buffered,
                file_capacity: 1000,
                slice_bytes: PAGE,
                record_len_max: 16 << 20,
            },
            0,
            &inf_foundation::bounded::CapCensus::new(inf_foundation::CellId(0)).0,
        );
        flush.set_drive(TierDrive::Reactor);
        stage_span(&mut flush, LogicalAddr::ZERO, &[0xA0; 600], None).expect("stage A");
        run_reactor_round(&disk, &mut flush, true);
        apply_effects(&mut flush);
        let a1 = LogicalAddr::ZERO.advanced(600).expect("fits");
        fault::arm("tier_dir_open_fail", FaultSpec::Nth(1));
        let err = stage_span(&mut flush, a1, &[0xA1; 600], None).expect_err("B's hold is refused");
        assert!(err.to_string().contains("tier_dir_open_fail"), "typed + named: {err}");
        assert!(fault::fired("tier_dir_open_fail") >= 1, "the row is not vacuous");
        assert!(!flush.round_active(), "seed {seed}: the refused plan staged nothing");
        assert_eq!(flush.pending_seal_count(), 0, "A's seal is not staged");
        assert_eq!(flush.active().map(|(id, _, data, ..)| (id, data)), Some((0, 600)));
        disk.power_cut(0xD1F0_0000 ^ seed);
        assert!(
            disk.open_read(&Path::new("shard-0").join("cold").join("tier-000001.itier")).is_err(),
            "B never existed on the device"
        );
        // The retry rotates: its round owns every op, and A seals whole.
        stage_span(&mut flush, a1, &[0xA1; 600], None).expect("the retry creates B");
        assert!(flush.round_handles_owned());
        assert_eq!(flush.pending_seal_count(), 1, "A's seal rides the retry's round");
        run_reactor_round(&disk, &mut flush, true);
        apply_effects(&mut flush);
        assert_eq!(flush.sealed()[0].data_len, 600);
        let image = sim_image(&disk, &flush.sealed()[0].path);
        let summary = inspect_tier_bytes(&image).expect("A is sealed");
        assert_eq!(summary.sealed.expect("footer").data_len, 600);
        assert_eq!(summary.first_bad_frame, None);
        assert_eq!(flush.active().map(|(id, ..)| id), Some(1));
        fault::disarm_all();
    }
    receipt::verified("tier_dir_open_fail", "creation-retried-round-owned");
}

/// A tier-file creation refused before its file exists: the refused
/// rotation stages nothing and spends no file id, its name is owned by the
/// pipeline's residue slot (held, due at once), so the next create is
/// deferred until its unlink answers, and nothing of it is on the disk, then
/// or after a cut.
#[test]
fn tier_create_fail_stages_nothing_and_leaves_no_file() {
    let full = 2 * TIER_FRAME_DATA + 400;
    let config = TierFlushConfig {
        shard_dir: Path::new("shard-0").to_path_buf(),
        cell: 0,
        ns: NS,
        mode: TierIoMode::Buffered,
        file_capacity: full as u64,
        slice_bytes: PAGE,
        record_len_max: 16 << 20,
    };
    let residue = Path::new("shard-0").join("cold").join("tier-000001.itier");
    for seed in 0..crash_matrix::seed_count(3) {
        let disk = SimDisk::new();
        let census = inf_foundation::bounded::CapCensus::new(inf_foundation::CellId(0)).0;
        let mut flush = TierFlush::new(disk.clone(), config.clone(), 0, &census);
        flush.set_drive(TierDrive::Reactor);
        stage_span(&mut flush, LogicalAddr::ZERO, &vec![0xC0; full], None).expect("stage A");
        run_reactor_round(&disk, &mut flush, true);
        apply_effects(&mut flush);
        fault::arm("tier_create_fail", FaultSpec::Nth(1));
        let at = LogicalAddr::from_raw(full as u64).expect("fits");
        let err = stage_span(&mut flush, at, &[0xC1; 600], None).expect_err("B's create fails");
        assert!(err.to_string().contains("tier_create_fail"), "typed + named: {err}");
        assert!(fault::fired("tier_create_fail") >= 1, "the row is not vacuous");
        assert!(!flush.round_active(), "seed {seed}: the refused plan staged nothing");
        assert_eq!(flush.next_file_id(), 1, "seed {seed}: no file id is spent");
        assert!(
            matches!(flush.residue(), inf_log::flush::ResidueState::Held(_)),
            "seed {seed}: the failed create's name is owned"
        );
        let deferred = stage_span(&mut flush, at, &[0xC1; 600], None).expect_err("deferred");
        assert!(deferred.to_string().contains("deferred"), "seed {seed}: {deferred}");
        assert!(disk.open_read(&residue).is_err(), "seed {seed}: no file was made");
        disk.power_cut(0xC4EA_7F00 ^ seed);
        assert!(disk.open_read(&residue).is_err(), "seed {seed}: no file after the cut");
        fault::disarm_all();
    }
    receipt::verified("tier_create_fail", "residue-held-no-file");
}

/// A tier-file creation that fails after its file exists (the create made
/// and named the file, then a later step of the same call failed): the
/// refused rotation stages nothing and spends no file id, and the file it
/// left is named by no MANIFEST. Once a later dirent barrier in the same
/// directory (a blob extent's create syncs it) makes its name durable, a
/// cut keeps it on the device, and the boot's sweep of unnamed tier files
/// removes it before the namespace serves, with the active file no unit
/// names (ADR-0247 D4.2).
#[test]
fn tier_create_post_fail_leaves_an_unnamed_file_the_boot_sweep_removes() {
    let full = 2 * TIER_FRAME_DATA + 400;
    let config = TierFlushConfig {
        shard_dir: Path::new("shard-0").to_path_buf(),
        cell: 0,
        ns: NS,
        mode: TierIoMode::Buffered,
        file_capacity: full as u64,
        slice_bytes: PAGE,
        record_len_max: 16 << 20,
    };
    let cold = Path::new("shard-0").join("cold");
    let residue = cold.join("tier-000001.itier");
    for seed in 0..crash_matrix::seed_count(3) {
        let disk = SimDisk::new();
        let census = inf_foundation::bounded::CapCensus::new(inf_foundation::CellId(0)).0;
        let mut flush = TierFlush::new(disk.clone(), config.clone(), 0, &census);
        flush.set_drive(TierDrive::Reactor);
        stage_span(&mut flush, LogicalAddr::ZERO, &vec![0xC0; full], None).expect("stage A");
        run_reactor_round(&disk, &mut flush, true);
        apply_effects(&mut flush);
        // A is active, so no unit names it (ADR-0247 D3): the unit the
        // open reads names no file of the namespace.
        let manifest = TierNsManifest { ns: NS.0, flushed: 0, files: Vec::new() };
        // The rotation's create of B fails after B exists.
        fault::arm("tier_create_post_fail", FaultSpec::Nth(1));
        let at = LogicalAddr::from_raw(full as u64).expect("fits");
        let err = stage_span(&mut flush, at, &[0xC1; 600], None).expect_err("B's create fails");
        assert!(err.to_string().contains("tier_create_post_fail"), "typed + named: {err}");
        assert!(fault::fired("tier_create_post_fail") >= 1, "the row is not vacuous");
        assert!(!flush.round_active(), "seed {seed}: the refused plan staged nothing");
        assert_eq!(flush.pending_seal_count(), 0, "A's seal is not staged");
        assert_eq!(flush.next_file_id(), 1, "seed {seed}: no file id is spent");
        assert_eq!(flush.active().map(|(id, _, data, ..)| (id, data)), Some((0, full as u64)));
        assert!(disk.open_read(&residue).is_ok(), "the failed create left its file");
        disk.sync_dir(&cold).expect("a later dirent barrier in the directory");
        disk.power_cut(0xC4EA_7E00 ^ seed);
        assert!(disk.open_read(&residue).is_ok(), "seed {seed}: the cut kept the file's name");
        drop(flush); // the dead life's pipeline
        let recovered = inf_store::recover_tiered_ns(
            disk.clone(),
            &manifest,
            1,
            config.clone(),
            AddressSpaceConfig {
                reserve_bytes: DemotionConfig::for_budget(4 << 20, PAGE)
                    .ring_reserve_bytes()
                    .expect("valid budget"),
                page_bytes: PAGE as usize,
                life_origin: LogicalAddr::ZERO,
            },
            DemotionConfig::for_budget(4 << 20, PAGE),
            128,
            KeyHasher::default(),
            &inf_foundation::bounded::CapCensus::new(inf_foundation::CellId(0)).0,
            &mut inf_store::InstanceIssuer::new(),
        )
        .expect("recovery");
        assert_eq!(recovered.stats.files_removed, 2, "seed {seed}: the file, and A unsealed");
        assert!(disk.open_read(&residue).is_err(), "seed {seed}: no file of the failed create");
        assert_eq!(recovered.stats.files_sealed, 0, "A was never sealed: no unit names it");
        fault::disarm_all();
    }
    receipt::verified("tier_create_post_fail", "residue-swept-at-boot");
}

/// A retired tier file's final close refused by `tier_close_fail`: the
/// close reports `EIO` after the handle's fd left the disk's open table, so
/// nothing can close the number again, and the file stays named, as a
/// retired file is until its unlink. A cut then leaves a file no MANIFEST
/// names, and the boot's sweep of unnamed tier files removes it before the
/// namespace serves, with the active file no unit names (ADR-0247 D4.2).
#[test]
fn tier_close_fail_releases_the_handle_and_the_boot_sweep_removes_the_file() {
    let full = 2 * TIER_FRAME_DATA + 400;
    let config = TierFlushConfig {
        shard_dir: Path::new("shard-0").to_path_buf(),
        cell: 0,
        ns: NS,
        mode: TierIoMode::Buffered,
        file_capacity: full as u64,
        slice_bytes: PAGE,
        record_len_max: 16 << 20,
    };
    let cold = Path::new("shard-0").join("cold");
    let retired = cold.join("tier-000001.itier");
    let tier = |path: &Path| path.extension().is_some_and(|ext| ext == "itier");
    for seed in 0..crash_matrix::seed_count(3) {
        let disk = SimDisk::new();
        let census = inf_foundation::bounded::CapCensus::new(inf_foundation::CellId(0)).0;
        let mut flush = TierFlush::new(disk.clone(), config.clone(), 0, &census);
        flush.set_drive(TierDrive::Reactor);
        stage_span(&mut flush, LogicalAddr::ZERO, &vec![0xC0; full], None).expect("stage A");
        run_reactor_round(&disk, &mut flush, true);
        apply_effects(&mut flush);
        // A is active, so no unit names it (ADR-0247 D3): the unit the
        // open reads names no file of the namespace.
        let manifest = TierNsManifest { ns: NS.0, flushed: 0, files: Vec::new() };
        // A file no MANIFEST names, its one handle closed as a retired
        // file's is: the close refused, the handle gone either way.
        let handle = disk.create_tier(&retired, TierIoMode::Buffered).expect("the file");
        let open = disk.open_files_named(tier);
        fault::arm("tier_close_fail", FaultSpec::Nth(1));
        let err = handle.close_reporting().expect_err("the armed close reports");
        // EIO is 5 on Linux and macOS alike.
        assert_eq!(err.raw_os_error(), Some(5), "seed {seed}: EIO, Linux's report");
        assert!(fault::fired("tier_close_fail") >= 1, "the row is not vacuous");
        assert_eq!(disk.open_files_named(tier), open - 1, "seed {seed}: its fd is released");
        assert!(disk.open_read(&retired).is_ok(), "a close unlinks nothing");
        disk.sync_dir(&cold).expect("a later dirent barrier in the directory");
        disk.power_cut(0xC105_E000 ^ seed);
        assert!(disk.open_read(&retired).is_ok(), "seed {seed}: the cut kept the file's name");
        drop(flush); // the dead life's pipeline
        let recovered = inf_store::recover_tiered_ns(
            disk.clone(),
            &manifest,
            1,
            config.clone(),
            AddressSpaceConfig {
                reserve_bytes: DemotionConfig::for_budget(4 << 20, PAGE)
                    .ring_reserve_bytes()
                    .expect("valid budget"),
                page_bytes: PAGE as usize,
                life_origin: LogicalAddr::ZERO,
            },
            DemotionConfig::for_budget(4 << 20, PAGE),
            128,
            KeyHasher::default(),
            &inf_foundation::bounded::CapCensus::new(inf_foundation::CellId(0)).0,
            &mut inf_store::InstanceIssuer::new(),
        )
        .expect("recovery");
        assert_eq!(recovered.stats.files_removed, 2, "seed {seed}: the file, and A unsealed");
        assert!(disk.open_read(&retired).is_err(), "seed {seed}: the retired file is gone");
        assert_eq!(recovered.stats.files_sealed, 0, "A was never sealed: no unit names it");
        fault::disarm_all();
    }
    receipt::verified("tier_close_fail", "handle-released-file-swept-at-boot");
}

/// Window 2: the seal **completed** (footer durable, catalog committed)
/// but no unit ever named it — the cut lands between the round's
/// completion and the next commit. The file is sealed and un-named: the
/// open removes it (ADR-0247 D4.3) and starts the new life at the named
/// files' greatest end, here 0; the tail still covers its records, so
/// replay appends them again.
#[test]
fn reactor_sealed_file_no_unit_names_is_removed() {
    let disk = SimDisk::new();
    let mut flush = reactor_pipeline(&disk);
    // Round 1 completes with the file active: a unit at this instant
    // names no file of the namespace.
    let round1 = vec![0x33u8; 2 * TIER_FRAME_DATA + 400];
    stage_span(&mut flush, LogicalAddr::ZERO, &round1, None).expect("stage");
    run_reactor_round(&disk, &mut flush, true);
    apply_effects(&mut flush);
    // Round 2 seals the file whole — durable on disk, committed to the
    // in-memory catalog — and the cut lands before any commit names it.
    let at = LogicalAddr::from_raw(round1.len() as u64).expect("fits");
    stage_span(&mut flush, at, &[0x44u8; 600], Some(90_000)).expect("stage");
    run_reactor_round(&disk, &mut flush, true);
    apply_effects(&mut flush);
    let sealed = flush.sealed()[0].path.clone();
    disk.power_cut(0x51EA_2000);
    let (_, footer) = probe_tier_file(&disk, &sealed).expect("engagement: the file stands");
    assert!(footer.is_some(), "engagement: the cut kept a sealed file");

    let opened = crash_matrix::open_naming_no_tier_file(
        disk.clone(),
        Path::new("shard-0"),
        NS,
        TierIoMode::Buffered,
    );
    assert!(disk.contents(&sealed).is_none(), "sealed and un-named: removed");
    assert_eq!((opened.stats.files_removed, opened.stats.files_sealed), (1, 0));
    assert!(opened.replay.sealed().is_empty(), "the catalog holds what the unit names");
    assert_eq!(opened.table.space().life_origin(), LogicalAddr::ZERO, "the named files' end");
}

/// ADR-0202 D5: a listing fault point fired at the boot's listing of a
/// tiered namespace's `cold/` — at its open, or at a batch — refuses the
/// boot typed, naming the point; the next boot, the fault cleared, recovers
/// the unit: its named file sealed, its un-named one removed.
#[test]
fn a_listing_fault_refuses_the_boot_typed_and_the_next_boot_recovers() {
    let recover = |fs: &MemFs, manifest: &TierNsManifest| {
        inf_store::recover_tiered_ns(
            fs.clone(),
            manifest,
            1,
            TierFlushConfig {
                shard_dir: Path::new("shard-0").to_path_buf(),
                cell: 0,
                ns: NS,
                mode: TierIoMode::Buffered,
                file_capacity: 1 << 20,
                slice_bytes: PAGE,
                record_len_max: 16 << 20,
            },
            AddressSpaceConfig {
                reserve_bytes: DemotionConfig::for_budget(4 << 20, PAGE)
                    .ring_reserve_bytes()
                    .expect("valid budget"),
                page_bytes: PAGE as usize,
                life_origin: LogicalAddr::ZERO,
            },
            DemotionConfig::for_budget(4 << 20, PAGE),
            128,
            KeyHasher::default(),
            &inf_foundation::bounded::CapCensus::new(inf_foundation::CellId(0)).0,
            &mut inf_store::InstanceIssuer::new(),
        )
    };
    for point in [inf_log::fault::DIR_LISTING_OPEN_FAIL, inf_log::fault::DIR_LISTING_NEXT_FAIL] {
        let fs = MemFs::new();
        let mut file = writer(&fs, 0);
        file.append(LogicalAddr::ZERO, &[0x5A; 900]).expect("append");
        file.sync().expect("sync");
        file.seal(SealReason::Capacity).expect("seal");
        let dead = Path::new("shard-0").join("cold").join("tier-000001.itier");
        fs.create_meta(&dead).expect("a dead life's file");
        let manifest = TierNsManifest {
            ns: NS.0,
            flushed: 900,
            files: vec![TierFileRange { id: 0, base: 0, durable_len: 900 }],
        };
        fault::arm(point, FaultSpec::Nth(1));
        let err = recover(&fs, &manifest).map(|_| ()).expect_err("the listing fault refuses");
        assert!(err.to_string().contains(point), "typed and named: {err}");
        assert!(fault::fired(point) >= 1, "the row is not vacuous");
        assert!(fs.open_read(&dead).is_ok(), "the refused boot removed nothing past the fault");
        fault::disarm_all();
        let recovered = recover(&fs, &manifest).expect("the next boot recovers");
        assert_eq!(recovered.stats.files_removed, 1, "the dead life's file is removed");
        assert_eq!(recovered.stats.files_sealed, 1, "the manifested file recovers");
        assert!(fs.open_read(&dead).is_err(), "no dead-life file left");
        receipt::verified(point, "boot-refuses-typed-then-recovers");
    }
}
