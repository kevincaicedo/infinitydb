//! M2-S13 recovery determinism and crash-consistency oracles (L7,
//! ADR-0018), on the injected `MemFs` seam:
//!
//! - **Determinism (the CI assert):** recovering the same files twice —
//!   the same image rebuilt byte-identically, and the same directory
//!   re-recovered after boot GC — yields byte-identical `StateDigest`s
//!   and identical post-recovery LSNs.
//! - **Crash sweep:** seeded workloads (sets, deletes, expiries,
//!   checkpoint publications) crash at random flush boundaries, some with
//!   a torn final write; the manifest-aware recovery (ick + tail from
//!   begin, pre-begin skip, torn-tail truncation) must digest-match a
//!   **reference replay** of the full retained log — the equivalence that
//!   proves the checkpoint/manifest path loses and invents nothing.
//!
//! The DST power-cut leg (lose/tear/reorder of un-fsynced writes across
//! 10k seeds) binds at M2-S18/S19 with the sim disk, as recorded in the
//! milestone plan.
#![allow(
    clippy::disallowed_methods,
    reason = "test target: its fixtures' own MANIFEST (ADR-0221 D5)"
)]

use std::collections::BTreeMap;
use std::path::Path;

use inf_foundation::KeyHasher;
use inf_log::ckpt::{SyncIckWriter, ick_file_name};
use inf_log::fs::mem::MemFs;
use inf_log::fs::{SegmentFile, SegmentFs};
use inf_log::{
    FRAME_HEADER_LEN, Lsn, MutationEffect, NsId, RecordView, RecoveredUnit, SegmentConfig,
    SegmentId, SegmentReader, SegmentRotor, StagingRing, UnitFixture, create_cell_dirs,
    scan_log_dir, segment_file_name, write_unit,
};
use inf_server::{DurableConfig, open_cell_log};
use inf_store::StateDigest;

mod support;
use support::*;

/// 8 KiB segments: many rotations per run.
fn cfg() -> DurableConfig {
    cfg_with(SegmentConfig { segment_bytes: 8 << 10, ..Default::default() })
}

/// Deterministic xorshift64* (L7: no ambient randomness).
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x >> 12;
        x ^= x << 25;
        x ^= x >> 27;
        self.0 = x;
        x.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }

    fn below(&mut self, bound: u64) -> u64 {
        self.next() % bound
    }
}

/// The model entry a checkpoint publishes: latest value + optional
/// expiry deadline (unix ms).
type Model = BTreeMap<Vec<u8>, (Vec<u8>, Option<u64>)>;

/// Build one seeded crashed-cell image on `fs`: random mutations flushed
/// at random frame boundaries, `ckpts` checkpoint publications, and an
/// optional torn final write. Returns whether a tear was injected.
fn build_crashed_image(fs: &MemFs, seed: u64, ops: usize, ckpts: u32, tear: bool) -> bool {
    let config = cfg();
    let dirs = create_cell_dirs(fs, Path::new("data/shard-0")).expect("dirs");
    let mut rotor =
        SegmentRotor::create_fresh(fs.clone(), dirs.log.clone(), config.geometry).expect("rotor");
    let mut ring = StagingRing::new(config.geometry);
    let mut rng = Rng(seed | 1);
    let mut model: Model = BTreeMap::new();
    let mut pending: Vec<inf_log::StagedAt> = Vec::new();
    let mut last_frame_base: Option<Lsn> = None;
    let mut latest_begin: Option<Lsn> = None;
    let mut published = 0u32;
    // Flush the pending records as one frame, returning (frame base,
    // first-record LSN).
    let flush = |ring: &mut StagingRing,
                 rotor: &mut SegmentRotor<MemFs>,
                 pending: &mut Vec<inf_log::StagedAt>|
     -> Option<(Lsn, Lsn)> {
        rotor.maintain(0).expect("maintain");
        let lease = ring.flush_into(rotor, 0).expect("flush")?;
        let first = lease.lsn_of(*pending.first().expect("flushed frames have records"));
        pending.clear();
        ring.release(lease);
        Some((Lsn::new(first.segment, first.offset - FRAME_HEADER_LEN as u32), first))
    };

    for op in 0..ops {
        let key = format!("k:{:02}", rng.below(48));
        match rng.below(10) {
            0..=6 => {
                let val_len = rng.below(96) as usize;
                let value: Vec<u8> = (0..val_len).map(|_| (rng.next() & 0xFF) as u8).collect();
                let at = ring
                    .stage(&MutationEffect::StringSet {
                        ns: NS,
                        key: key.as_bytes(),
                        value: &value,
                    })
                    .expect("stage");
                pending.push(at);
                model.insert(key.into_bytes(), (value, None));
            }
            7 => {
                let at = ring
                    .stage(&MutationEffect::Delete { ns: NS, key: key.as_bytes() })
                    .expect("stage");
                pending.push(at);
                model.remove(key.as_bytes());
            }
            _ => {
                // Mostly-future deadlines, occasionally already past.
                let at_unix_ms = if rng.below(4) == 0 {
                    UNIX_BASE.saturating_sub(1_000)
                } else {
                    UNIX_BASE + 100_000 + rng.below(100_000)
                };
                let at = ring
                    .stage(&MutationEffect::ExpireAt { ns: NS, at_unix_ms, key: key.as_bytes() })
                    .expect("stage");
                pending.push(at);
                if let Some(entry) = model.get_mut(key.as_bytes()) {
                    entry.1 = Some(at_unix_ms);
                }
            }
        }
        let boundary = pending.len() > rng.below(8) as usize;
        if (boundary || op + 1 == ops)
            && let Some((base, _)) = flush(&mut ring, &mut rotor, &mut pending)
        {
            last_frame_base = Some(base);
        }
        // Occasionally publish a checkpoint: begin marker in its own
        // frame, ick = model snapshot at the marker, manifest swap.
        if published < ckpts && boundary && rng.below(6) == 0 {
            published += 1;
            let at = ring
                .stage(&MutationEffect::CkptBegin { ckpt_id: u64::from(published) })
                .expect("stage marker");
            pending.push(at);
            let (base, begin) = flush(&mut ring, &mut rotor, &mut pending).expect("marker frame");
            last_frame_base = Some(base);
            latest_begin = Some(begin);
            let mut w = SyncIckWriter::create(
                fs.clone(),
                &dirs.ckpt,
                &config.ckpt,
                CELL,
                u64::from(published),
                begin,
                &[NS.0],
            )
            .expect("ick create");
            for (key, (value, expire)) in &model {
                w.append(&RecordView::StringPostImage { ns: NS, key, value }).expect("ick set");
                if let Some(at_unix_ms) = expire {
                    w.append(&RecordView::ExpireAt { ns: NS, at_unix_ms: *at_unix_ms, key })
                        .expect("ick expire");
                }
            }
            w.finish().expect("ick publish");
            write_unit(
                fs,
                Path::new("data/shard-0"),
                &UnitFixture {
                    last_segment: rotor.active_segment(),
                    ..UnitFixture::new(u64::from(published), begin, KeyHasher::default().identity())
                },
            )
            .expect("manifest swap");
        }
    }

    // Crash. Optionally tear the final frame — but never the frame that
    // carries the newest begin marker (a tear below begin is the
    // fail-stop guard's territory, tested separately).
    let tear_target = last_frame_base.filter(|base| {
        tear && latest_begin.is_none_or(|begin| {
            begin.offset > base.offset + FRAME_HEADER_LEN as u32 || begin.segment != base.segment
        })
    });
    if let Some(base) = tear_target {
        let path = Path::new("data/shard-0/log").join(segment_file_name(base.segment));
        let mut file = fs.open_write(&path).expect("open");
        file.write_at(u64::from(base.offset + FRAME_HEADER_LEN as u32), &[0x5C, 0x5C])
            .expect("tear");
        return true;
    }
    false
}

/// Reference oracle: replay the full retained log in order — no manifest,
/// no checkpoint, no pre-begin skip — stopping at the first frame failure
/// (the same bytes recovery classifies as the torn tail).
fn reference_replay(fs: &MemFs) -> StateDigest {
    let mut ks = fresh_keyspace();
    let log_dir = Path::new("data/shard-0/log");
    let scan = scan_log_dir(fs, log_dir).expect("scan");
    'segments: for &segment in scan.segments() {
        let mut reader =
            SegmentReader::open(fs, log_dir, segment, inf_log::ReaderConfig::default())
                .expect("open");
        let outcome = reader.apply_frames(|frame| {
            for record in frame.records() {
                let (_, record) = record.expect("valid record in valid frame");
                inf_store::drive_record(
                    &mut ks,
                    &record,
                    now(),
                    anchor(),
                    &mut inf_store::NoSpill,
                    u64::MAX,
                )
                .expect("apply");
            }
            Ok::<(), std::convert::Infallible>(())
        });
        if outcome.is_err() {
            break 'segments;
        }
    }
    ks.state_digest(now())
}

/// Recovers `fs`; the boot hands over the unit its directory names, or none
/// where it names none.
fn recover_digest(fs: &MemFs) -> (StateDigest, Lsn, inf_server::RecoverStats) {
    let named = RecoveredUnit::read(fs, Path::new("data/shard-0")).expect("the unit reads");
    let census = inf_foundation::bounded::CapCensus::new(inf_foundation::CellId(0)).0;
    let mut ks = fresh_keyspace();
    let (rotor, stats, seed) =
        open_cell_log(fs.clone(), &mut ks, CELL, &cfg(), anchor(), now(), &census)
            .expect("recover");
    assert_eq!(seed, named, "the unit handed over");
    let resume = Lsn::new(rotor.active_segment(), rotor.active_written());
    (ks.state_digest(now()), resume, stats)
}

/// The L7 CI assert: same files → byte-identical digests and identical
/// post-recovery LSNs, across independent rebuilds of the image and
/// across repeated recoveries of the same directory (boot GC included).
#[test]
fn recovering_the_same_files_twice_is_byte_identical() {
    let seed = 0xD5E_ED00;
    let fs_a = MemFs::new();
    let fs_b = MemFs::new();
    assert!(build_crashed_image(&fs_a, seed, 300, 2, true), "the seed must tear");
    assert!(build_crashed_image(&fs_b, seed, 300, 2, true), "identical rebuild");

    let (digest_a, resume_a, stats_a) = recover_digest(&fs_a);
    let (digest_b, resume_b, _) = recover_digest(&fs_b);
    assert_eq!(digest_a, digest_b, "independent identical images digest equal");
    assert_eq!(resume_a, resume_b, "identical post-recovery LSNs");
    assert!(stats_a.torn_truncated_at.is_some(), "the torn tail was exercised");
    assert!(stats_a.ckpt_records > 0, "the checkpoint path was exercised");

    // Second recovery of the SAME directory (after boot GC + torn-tail
    // truncation): state and LSN must be unchanged.
    let (digest_a2, resume_a2, stats_a2) = recover_digest(&fs_a);
    assert_eq!(digest_a, digest_a2, "re-recovery digests equal");
    assert_eq!(resume_a, resume_a2, "re-recovery LSN equal");
    assert_eq!(stats_a2.stale_files_removed, 0, "boot GC is idempotent");
}

/// The crash sweep: recovery (manifest → ick → tail-from-begin, torn-tail
/// truncation) must be digest-equivalent to a reference replay of the
/// whole retained log, at random crash points, with and without tears.
#[test]
fn crash_at_random_points_recovery_matches_reference_replay() {
    let mut torn_runs = 0u32;
    let mut ckpt_runs = 0u32;
    for seed in 0..24u64 {
        let fs = MemFs::new();
        let ops = 120 + (seed as usize * 37) % 400;
        let ckpts = (seed % 3) as u32;
        let tear = seed % 2 == 0;
        let torn = build_crashed_image(&fs, 0x0BAD_5EED ^ (seed << 8), ops, ckpts, tear);

        // Reference first: recovery's boot GC deletes below-floor
        // segments the reference still needs.
        let reference = reference_replay(&fs);
        let (recovered, _resume, stats) = recover_digest(&fs);
        assert_eq!(
            recovered, reference,
            "seed {seed}: recovery (ckpt={}, torn={}) diverged from the reference replay",
            stats.ckpt_records, torn
        );
        torn_runs += u32::from(torn);
        ckpt_runs += u32::from(stats.ckpt_records > 0);
    }
    assert!(torn_runs >= 6, "the sweep must exercise torn tails ({torn_runs})");
    assert!(ckpt_runs >= 6, "the sweep must exercise the manifest path ({ckpt_runs})");
}

/// Boots `cell` over a crashed image whose unit `edit` rewrote; the boot's
/// refusal, with the unit as it stood.
fn refusal(cell: u16, edit: impl FnOnce(&MemFs, &mut UnitFixture)) -> (String, RecoveredUnit) {
    let fs = MemFs::new();
    build_crashed_image(&fs, 7, 400, 2, false);
    let shard = Path::new("data/shard-0");
    let unit = RecoveredUnit::read(&fs, shard).expect("the unit reads").expect("published");
    let mut fixture = UnitFixture {
        last_segment: unit.last_segment().expect("a tail"),
        ..UnitFixture::new(unit.image().expect("an image"), unit.start(), unit.key_hash())
    };
    edit(&fs, &mut fixture);
    write_unit(&fs, shard, &fixture).expect("the unit, rewritten");
    let census = inf_foundation::bounded::CapCensus::new(inf_foundation::CellId(0)).0;
    let mut ks = fresh_keyspace();
    if cell != CELL {
        for dir in ["log", "ckpt", ""] {
            let (from, to) = (shard.join(dir), Path::new("data/shard-1").join(dir));
            fs.create_dir_all(&to).expect("the other cell's directory");
            for name in fs.list_dir(&from).expect("a listing") {
                let Ok(file) = fs.open_read(&from.join(&name)) else { continue };
                let mut bytes = vec![0; file.file_size().expect("a size") as usize];
                assert_eq!(file.read_at(0, &mut bytes).expect("a read"), bytes.len());
                fs.create_meta(&to.join(&name))
                    .expect("a copy")
                    .write_at(0, &bytes)
                    .expect("whole");
            }
        }
    }
    match open_cell_log(fs, &mut ks, cell, &cfg(), anchor(), now(), &census) {
        Ok(_) => panic!("a boot over a unit its directory contradicts was served"),
        Err(refused) => (refused.to_string(), unit),
    }
}

/// A unit the log, the image, the catalog or the node's secret contradicts is
/// refused before a record is applied, each in its own words.
#[test]
fn a_unit_its_directory_contradicts_is_refused_in_its_own_words() {
    let other = KeyHasher::from_keys(1, 2).identity();
    let (said, unit) = refusal(CELL, |_, fixture| fixture.key_hash = other);
    let ours = unit.key_hash();
    assert_eq!(
        said,
        format!(
            "cell 0: MANIFEST names key-hash id {other} but the node's secret is {ours}: the \
             secret was replaced after that checkpoint was placed (ADR-0232 D6) — every cold ref \
             would be silently unreachable; restore the directory's original key-hash.toml \
             (fail-stop)"
        )
    );

    let far = SegmentId(9_999);
    let (said, unit) = refusal(CELL, |_, fixture| {
        (fixture.start, fixture.last_segment) = (Lsn::new(far, fixture.start.offset), far);
    });
    let image = unit.image().expect("an image");
    assert_eq!(
        said,
        format!(
            "MANIFEST names ckpt {image} with floor {far} but the floor segment is missing \
             (present: [])"
        )
    );

    let mut tail = None;
    let (said, _) = refusal(CELL, |fs, fixture| {
        tail = scan_log_dir(fs, Path::new("data/shard-0/log")).expect("the log").tail();
        fixture.last_segment = far;
    });
    let tail = tail.expect("a log with a segment");
    assert_eq!(said, format!("MANIFEST lists segment {far} but the log ends at {tail}"));

    let (said, _) =
        refusal(CELL, |_, fixture| fixture.tiers = vec![UnitFixture::tier(NsId(77), &[1])]);
    assert_eq!(
        said,
        "MANIFEST carries a tier section for ns 77 the catalog does not know and no drop \
         tombstone explains (corruption or a foreign META)"
    );

    // The image's own header against each fact the unit states of it.
    let header = |unit: &RecoveredUnit, image: u64, start: Lsn, cell: u16| {
        let (is, begin) = (unit.image().expect("an image"), unit.start());
        format!(
            "checkpoint header disagrees with MANIFEST: ick {{id {is}, begin {begin}, cell 0}} \
             vs manifest {{id {image}, begin {start}, cell {cell}}}"
        )
    };
    let (said, unit) = refusal(CELL, |fs, fixture| {
        let ckpt = Path::new("data/shard-0/ckpt");
        let named = ckpt.join(ick_file_name(fixture.image));
        fixture.image += 1;
        fs.rename(&named, &ckpt.join(ick_file_name(fixture.image))).expect("another name");
    });
    assert_eq!(said, header(&unit, image + 1, unit.start(), 0));
    let (said, unit) = refusal(CELL, |_, fixture| fixture.start.offset += 1);
    let past = Lsn::new(unit.start().segment, unit.start().offset + 1);
    assert_eq!(said, header(&unit, image, past, 0));
    let (said, unit) = refusal(1, |_, _| ());
    assert_eq!(said, header(&unit, image, unit.start(), 1));
}
