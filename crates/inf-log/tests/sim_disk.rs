#![allow(
    clippy::disallowed_methods,
    reason = "test-only: filesystem fixtures outside cell code (ADR-0144 D5)"
)]
//! M2-S18 sim-disk model tests (ADR-0020 D6): barrier semantics, tear
//! granularity, rename/dir-fsync ordering, metadata prefix ordering,
//! driver-op execution, the dead switch — each verified against the
//! documented model — plus the determinism CI assert (same seed ⇒
//! byte-identical surviving disk image, two independent runs).

use std::path::{Path, PathBuf};

use inf_foundation::FileOffset;
use inf_foundation::rng::{Entropy, SplitMix64};
use inf_log::fs::sim::{SimDisk, SimDiskConfig};
use inf_log::fs::{SegmentFile, SegmentFs};

const DIR: &str = "shard-0/log";

fn disk() -> SimDisk {
    let disk = SimDisk::new();
    disk.create_dir_all(Path::new(DIR)).expect("dirs");
    disk
}

fn path(name: &str) -> PathBuf {
    Path::new(DIR).join(name)
}

/// fsync is the only data barrier: synced bytes survive EVERY cut;
/// un-synced bytes vanish on at least one seed and survive on another.
#[test]
fn fsync_is_the_only_data_barrier() {
    let mut lost = 0u32;
    let mut kept = 0u32;
    for seed in 0..32u64 {
        let disk = disk();
        let mut file = disk.create_segment(&path("seg-000000.ilog"), 4096).expect("create");
        disk.sync_dir(Path::new(DIR)).expect("dir barrier");
        file.write_at(0, b"durable-bytes").expect("write");
        file.sync_data().expect("fsync");
        file.write_at(1024, b"volatile-bytes").expect("write");
        disk.power_cut(seed);

        let bytes = disk.contents(&path("seg-000000.ilog")).expect("named + synced ⇒ survives");
        assert_eq!(&bytes[..13], b"durable-bytes", "seed {seed}: fsync-covered bytes are law");
        if bytes[1024..1024 + 14] == *b"volatile-bytes" {
            kept += 1;
        } else {
            assert!(
                bytes[1024..1024 + 14].iter().all(|&b| b == 0),
                "seed {seed}: a lost write leaves the prior (zero) bytes"
            );
            lost += 1;
        }
    }
    assert!(lost > 0, "no seed lost the un-synced write — the model is not conservative");
    assert!(kept > 0, "no seed kept the un-synced write — the model is not physical");
}

/// Tears are sector-granular: a multi-sector un-synced write can survive
/// partially, and every surviving piece is sector-aligned within the
/// write; a torn middle reads as the prior bytes (zeros).
#[test]
fn tears_have_sector_granularity() {
    let sector = 512usize;
    let mut partial = 0u32;
    for seed in 0..64u64 {
        let disk = SimDisk::with_config(SimDiskConfig {
            sector_bytes: sector as u32,
            ..SimDiskConfig::default()
        });
        disk.create_dir_all(Path::new(DIR)).expect("dirs");
        let mut file = disk.create_segment(&path("seg-000000.ilog"), 4096).expect("create");
        disk.sync_dir(Path::new(DIR)).expect("dir barrier");
        let payload = vec![0xAB; 4 * sector];
        file.write_at(0, &payload).expect("write");
        disk.power_cut(seed);

        let bytes = disk.contents(&path("seg-000000.ilog")).expect("survives");
        let mut survived_sectors = 0;
        for s in 0..4 {
            let piece = &bytes[s * sector..(s + 1) * sector];
            if piece.iter().all(|&b| b == 0xAB) {
                survived_sectors += 1;
            } else {
                assert!(
                    piece.iter().all(|&b| b == 0),
                    "seed {seed}: sector {s} is neither fully applied nor fully absent — \
                     tear granularity violated"
                );
            }
        }
        if survived_sectors > 0 && survived_sectors < 4 {
            partial += 1;
        }
    }
    assert!(partial > 0, "no seed produced a partial-sector tear across the sweep");
}

/// Reorder: writeback may persist an OLDER version of a range while the
/// newer overwrite is lost. Across seeds the surviving byte must take
/// all three values: old, new, and neither.
#[test]
fn un_synced_overwrites_reorder() {
    let mut saw = [false; 3]; // [neither, old, new]
    for seed in 0..96u64 {
        let disk = disk();
        let mut file = disk.create_segment(&path("seg-000000.ilog"), 512).expect("create");
        disk.sync_dir(Path::new(DIR)).expect("dir barrier");
        file.write_at(0, &[0x11; 64]).expect("older version");
        file.write_at(0, &[0x22; 64]).expect("newer version");
        disk.power_cut(seed);
        let bytes = disk.contents(&path("seg-000000.ilog")).expect("survives");
        match bytes[0] {
            0x00 => saw[0] = true,
            0x11 => saw[1] = true,
            0x22 => saw[2] = true,
            other => panic!("seed {seed}: impossible surviving byte {other:#x}"),
        }
        // The OS view before the cut always read the newest version; only
        // the surviving image reorders.
    }
    assert!(saw[0], "no seed lost both versions");
    assert!(saw[1], "no seed persisted the OLD version over the new (reorder never observed)");
    assert!(saw[2], "no seed kept the newest version");
}

/// Rename is a metadata op ordered only by dir-fsync: before the
/// barrier, a cut may keep the old name or the new (never both, never
/// neither); after the barrier, the rename is law. fdatasync on the
/// FILE does not commit the name.
#[test]
fn rename_is_ordered_only_by_dir_fsync() {
    let mut old_name = 0u32;
    let mut new_name = 0u32;
    for seed in 0..32u64 {
        let disk = disk();
        let mut file = disk.create_meta(&path("META.new")).expect("staging");
        file.write_at(0, b"catalog-v2").expect("write");
        file.sync_data().expect("data barrier");
        disk.sync_dir(Path::new(DIR)).expect("create committed");
        disk.rename(&path("META.new"), &path("META")).expect("swap");
        disk.power_cut(seed);

        let old = disk.contents(&path("META.new"));
        let new = disk.contents(&path("META"));
        match (old, new) {
            (Some(_), None) => old_name += 1,
            (None, Some(bytes)) => {
                assert_eq!(bytes, b"catalog-v2", "seed {seed}: renamed file keeps synced data");
                new_name += 1;
            }
            (Some(_), Some(_)) => panic!("seed {seed}: rename duplicated the file"),
            (None, None) => panic!("seed {seed}: rename lost the file entirely"),
        }
    }
    assert!(old_name > 0, "no seed kept the old name — un-barriered rename must be volatile");
    assert!(new_name > 0, "no seed kept the new name");

    // After the dir barrier the rename survives every cut.
    for seed in 0..16u64 {
        let disk = disk();
        let mut file = disk.create_meta(&path("META.new")).expect("staging");
        file.write_at(0, b"catalog-v2").expect("write");
        file.sync_data().expect("data barrier");
        disk.sync_dir(Path::new(DIR)).expect("create committed");
        disk.rename(&path("META.new"), &path("META")).expect("swap");
        disk.sync_dir(Path::new(DIR)).expect("rename committed");
        disk.power_cut(seed);
        assert!(disk.contents(&path("META")).is_some(), "seed {seed}: committed rename is law");
        assert!(disk.contents(&path("META.new")).is_none(), "seed {seed}: old name gone");
    }
}

/// The fsync-the-directory lesson: a created file whose parent was never
/// dir-fsynced may vanish wholesale — even with its data fdatasync'd.
#[test]
fn create_without_dir_fsync_may_vanish_despite_fdatasync() {
    let mut vanished = 0u32;
    let mut survived = 0u32;
    for seed in 0..32u64 {
        let disk = disk();
        let mut file = disk.create_segment(&path("seg-000000.ilog"), 512).expect("create");
        file.write_at(0, b"synced-but-orphaned").expect("write");
        file.sync_data().expect("fdatasync");
        // NO sync_dir: the name is volatile.
        disk.power_cut(seed);
        match disk.contents(&path("seg-000000.ilog")) {
            None => vanished += 1,
            Some(bytes) => {
                assert_eq!(&bytes[..19], b"synced-but-orphaned", "surviving name ⇒ synced data");
                survived += 1;
            }
        }
    }
    assert!(vanished > 0, "no seed dropped the un-barriered create");
    assert!(survived > 0, "no seed kept the un-barriered create");
}

/// A remove without dir-fsync may resurrect (ADR-0221 D16: boot GC
/// re-collects); after the barrier it is permanent.
#[test]
fn remove_without_dir_fsync_may_resurrect() {
    let mut resurrected = 0u32;
    for seed in 0..32u64 {
        let disk = disk();
        let mut file = disk.create_segment(&path("seg-000000.ilog"), 512).expect("create");
        file.write_at(0, b"stale").expect("write");
        file.sync_data().expect("fsync");
        disk.sync_dir(Path::new(DIR)).expect("committed");
        disk.remove_file(&path("seg-000000.ilog")).expect("remove");
        assert!(disk.contents(&path("seg-000000.ilog")).is_none(), "OS view: gone");
        disk.power_cut(seed);
        if disk.contents(&path("seg-000000.ilog")).is_some() {
            resurrected += 1;
        }
    }
    assert!(resurrected > 0, "no seed resurrected the un-barriered remove");

    let disk = disk();
    let mut file = disk.create_segment(&path("seg-000000.ilog"), 512).expect("create");
    file.sync_data().expect("fsync");
    disk.sync_dir(Path::new(DIR)).expect("committed");
    disk.remove_file(&path("seg-000000.ilog")).expect("remove");
    disk.sync_dir(Path::new(DIR)).expect("remove committed");
    disk.power_cut(7);
    assert!(disk.contents(&path("seg-000000.ilog")).is_none(), "committed remove is law");
}

/// Metadata ops survive as a per-directory PREFIX of issue order
/// (journal-commit truncation): a later op never survives a lost earlier
/// one — no rename-without-create, no create-B-without-create-A.
#[test]
fn metadata_survival_is_a_prefix_of_issue_order() {
    for seed in 0..64u64 {
        let disk = disk();
        drop(disk.create_meta(&path("a")).expect("create a"));
        drop(disk.create_meta(&path("b")).expect("create b"));
        disk.rename(&path("b"), &path("c")).expect("rename b->c");
        disk.power_cut(seed);
        let a = disk.contents(&path("a")).is_some();
        let b = disk.contents(&path("b")).is_some();
        let c = disk.contents(&path("c")).is_some();
        // Legal prefixes: {} / {a} / {a,b} / {a,c}.
        assert!(
            matches!(
                (a, b, c),
                (false, false, false)
                    | (true, false, false)
                    | (true, true, false)
                    | (true, false, true)
            ),
            "seed {seed}: survived state (a={a}, b={b}, c={c}) is not a prefix of issue order"
        );
    }
}

/// The determinism CI assert (L7): the same seed over the same op
/// sequence — two INDEPENDENT runs — yields a byte-identical surviving
/// image and digest.
#[test]
fn same_seed_yields_byte_identical_surviving_image() {
    let build = |seed: u64| {
        let disk = disk();
        let mut seg = disk.create_segment(&path("seg-000000.ilog"), 8192).expect("create");
        disk.sync_dir(Path::new(DIR)).expect("barrier");
        let mut payload = Vec::new();
        for i in 0..2048u64 {
            payload.push((i.wrapping_mul(31) & 0xFF) as u8);
        }
        seg.write_at(0, &payload).expect("write");
        seg.sync_data().expect("fsync");
        seg.write_at(2048, &payload).expect("volatile 1");
        seg.write_at(2048 + 512, &[0x77; 1024]).expect("volatile 2, overlapping");
        let mut meta = disk.create_meta(&path("META.new")).expect("staging");
        meta.write_at(0, b"unit-2").expect("meta write");
        disk.rename(&path("META.new"), &path("META")).expect("swap, un-barriered");
        disk.power_cut(seed);
        (disk.image(), disk.image_digest())
    };
    for seed in [0u64, 1, 0xC0FFEE, 0xD15C_0BAD] {
        let (image_a, digest_a) = build(seed);
        let (image_b, digest_b) = build(seed);
        assert_eq!(image_a, image_b, "seed {seed:#x}: surviving images diverged (L7)");
        assert_eq!(digest_a, digest_b, "seed {seed:#x}: digests diverged");
    }
    // And different seeds must be able to diverge (the draws are real).
    let (_, d0) = build(0);
    let (_, d1) = build(1);
    let (_, d2) = build(2);
    assert!(d0 != d1 || d1 != d2, "three seeds, one image — the model is not drawing");
}

/// The dead switch: after `cut_after_ops(n)`, op n+1 fails with the
/// named error and the disk stays dead until `power_cut` revives it.
#[test]
fn cut_after_ops_kills_then_power_cut_revives() {
    let disk = disk();
    let mut file = disk.create_segment(&path("seg-000000.ilog"), 512).expect("create");
    disk.sync_dir(Path::new(DIR)).expect("barrier");
    file.sync_data().expect("fsync");
    disk.cut_after_ops(1);
    file.write_at(0, b"last-op").expect("op within budget");
    let err = file.write_at(64, b"beyond").expect_err("dead disk");
    assert!(err.to_string().contains("power lost"), "{err}");
    let err = disk.sync_dir(Path::new(DIR)).expect_err("everything fails dead");
    assert!(err.to_string().contains("power lost"), "{err}");
    disk.power_cut(3);
    // Revived: the surviving image serves again.
    let mut file = disk.open_write(&path("seg-000000.ilog")).expect("reopen");
    file.write_at(0, b"reborn").expect("post-reboot write");
}

/// Driver-op execution (ADR-0020 D7): `driver_write_at` is page-cache
/// (volatile until `driver_fdatasync`); a dir fd routes the barrier.
#[test]
fn driver_ops_execute_against_the_same_layers() {
    let mut lost = 0u32;
    for seed in 0..24u64 {
        let disk = disk();
        let seg = disk.create_segment(&path("seg-000000.ilog"), 4096).expect("create");
        let dir = disk.open_dir(Path::new(DIR)).expect("dir handle");
        let seg_fd = seg.raw_fd().expect("sim fds exist");
        let dir_fd = dir.dir_fd().expect("dir fd");
        // Commit the create through the DRIVER dir barrier.
        disk.driver_sync_directory(dir_fd).expect("dir barrier via driver");
        disk.driver_write_at(seg_fd, FileOffset::from_u32_bytes(0), b"frame-one")
            .expect("LogWrite");
        disk.driver_fdatasync(seg_fd).expect("linked fsync");
        disk.driver_write_at(seg_fd, FileOffset::from_u32_bytes(512), b"frame-two-unsynced")
            .expect("LogWrite");
        disk.power_cut(seed);
        let bytes = disk.contents(&path("seg-000000.ilog")).expect("committed name survives");
        assert_eq!(&bytes[..9], b"frame-one", "seed {seed}: synced driver write survives");
        if bytes.len() < 512 + 18 || bytes[512..512 + 18] != *b"frame-two-unsynced" {
            lost += 1;
        }
    }
    assert!(lost > 0, "no seed lost the un-synced driver write");

    let disk = disk();
    let err =
        disk.driver_write_at(42, FileOffset::from_u32_bytes(0), b"x").expect_err("unknown fd");
    assert!(err.to_string().contains("not a sim file fd"), "{err}");
}

/// Cross-directory renames are rejected loudly (the documented model
/// constraint), and an open handle follows its inode across a rename
/// (POSIX fd semantics) — syncing through it syncs the renamed file.
#[test]
fn handles_follow_inodes_and_cross_dir_renames_refuse() {
    let disk = disk();
    disk.create_dir_all(Path::new("shard-0/ckpt")).expect("other dir");
    let mut file = disk.create_meta(&path("META.new")).expect("staging");
    let err = disk
        .rename(&path("META.new"), Path::new("shard-0/ckpt/META"))
        .expect_err("cross-dir rename");
    assert!(err.to_string().contains("same-directory"), "{err}");

    disk.rename(&path("META.new"), &path("META")).expect("same-dir swap");
    file.write_at(0, b"through-old-handle").expect("write via pre-rename handle");
    file.sync_data().expect("sync via pre-rename handle");
    disk.sync_dir(Path::new(DIR)).expect("commit");
    disk.power_cut(11);
    let bytes = disk.contents(&path("META")).expect("renamed + committed");
    assert_eq!(&bytes[..18], b"through-old-handle", "handle followed the inode");
}

/// Review 2026-08-30, F-L04-05 (ADR-0119 A2): an unsynced prealloc's
/// length is journal metadata a cut can lose — the file reboots at 0, or
/// at the end of whichever pending piece survived, never at the prealloc
/// length; a barrier on the fd makes the length durable on every seed.
#[test]
fn unsynced_prealloc_length_is_pending_until_a_barrier() {
    let mut zero = 0u32;
    let mut extended = 0u32;
    for seed in 0..32u64 {
        let disk = disk();
        let mut file =
            disk.create_segment_unsynced(&path("seg-000001.ilog"), 4096).expect("create");
        assert_eq!(file.file_size().expect("size"), 4096, "the OS sees the set_len length");
        disk.sync_dir(Path::new(DIR)).expect("dir barrier");
        file.write_at(1024, &[0xAB; 512]).expect("one pending sector");
        disk.power_cut(seed);
        let bytes = disk.contents(&path("seg-000001.ilog")).expect("named ⇒ survives");
        match bytes.len() {
            0 => zero += 1,
            1536 => {
                extended += 1;
                assert_eq!(&bytes[1024..], &[0xAB; 512][..], "the surviving piece is intact");
            }
            len => panic!("seed {seed}: length {len} — the prealloc length is not durable"),
        }
    }
    assert!(zero > 0 && extended > 0, "both outcomes reachable: zero={zero} extended={extended}");
    for seed in 0..8u64 {
        let disk = disk();
        let mut file =
            disk.create_segment_unsynced(&path("seg-000001.ilog"), 4096).expect("create");
        disk.sync_dir(Path::new(DIR)).expect("dir barrier");
        file.sync_data().expect("the caller's barrier");
        disk.power_cut(seed);
        let bytes = disk.contents(&path("seg-000001.ilog")).expect("named ⇒ survives");
        assert_eq!(bytes.len(), 4096, "seed {seed}: a synced length is law");
    }
}

/// F-L04-04: a removed file's inode is freed once nothing reaches it —
/// 1000 create/remove/barrier cycles of a 1 MiB segment leave a bounded
/// model, not a gigabyte of dead images.
#[test]
fn removed_files_free_their_inodes_after_the_barrier() {
    let disk = disk();
    for i in 0..1000u32 {
        let name = format!("seg-{i:06}.ilog");
        let file = disk.create_segment(&path(&name), 1 << 20).expect("create");
        disk.sync_dir(Path::new(DIR)).expect("commit the name");
        drop(file);
        disk.remove_file(&path(&name)).expect("remove");
        disk.sync_dir(Path::new(DIR)).expect("commit the remove");
    }
    assert!(
        disk.inode_count() <= 1,
        "{} inodes resident after 1000 committed removes",
        disk.inode_count()
    );
}

/// F-L04-04: a rename-clobbered destination is unreachable from every
/// name once the dir barrier commits the rename — its inode goes too.
#[test]
fn rename_clobbered_inodes_are_freed_at_the_barrier() {
    let disk = disk();
    disk.create_segment(&path("MANIFEST"), 4096).expect("create");
    disk.sync_dir(Path::new(DIR)).expect("commit");
    for i in 0..500u32 {
        drop(disk.create_meta(&path("MANIFEST.new")).expect("stage"));
        disk.rename(&path("MANIFEST.new"), &path("MANIFEST")).expect("swap");
        disk.sync_dir(Path::new(DIR)).expect("commit the swap");
        assert!(disk.inode_count() <= 2, "swap {i}: {} inodes resident", disk.inode_count());
    }
}

/// The retention ADR-0020 D6 requires stays: a remove whose create is
/// still un-barriered keeps its inode, because the cut may resurrect the
/// name — and the resurrected file carries its bytes.
#[test]
fn removed_but_resurrectable_inodes_are_retained_until_the_cut() {
    let mut resurrected = 0u32;
    for seed in 0..32u64 {
        let disk = disk();
        let mut file = disk.create_segment(&path("seg-000000.ilog"), 512).expect("create");
        file.write_at(0, b"stale").expect("write");
        file.sync_data().expect("fsync");
        drop(file);
        // No dir barrier: the create is pending, so is the remove.
        disk.remove_file(&path("seg-000000.ilog")).expect("remove");
        assert_eq!(disk.inode_count(), 1, "seed {seed}: a resurrectable inode is retained");
        disk.power_cut(seed);
        if let Some(bytes) = disk.contents(&path("seg-000000.ilog")) {
            assert_eq!(&bytes[..5], b"stale", "seed {seed}: resurrected with its bytes");
            resurrected += 1;
        } else {
            assert_eq!(disk.inode_count(), 0, "seed {seed}: nothing reaches the inode");
        }
    }
    assert!(resurrected > 0, "no seed resurrected the un-barriered remove");
}

/// F-L04-04 (dir half, closed by batch 53's per-open fd table): a
/// dropped directory handle leaves the fd table.
#[test]
fn dropped_dir_handles_leave_the_table() {
    let disk = disk();
    for _ in 0..1000 {
        let dir = disk.open_dir(Path::new(DIR)).expect("open dir");
        assert_eq!(disk.open_dir_count(), 1);
        drop(dir);
    }
    assert_eq!(disk.open_dir_count(), 0);
}

/// L04 style row: the M2.5-S01 boot-storm counter counts blocking dir
/// barriers the disk *served* — one the dead switch refused is not one.
#[test]
fn refused_sync_dir_is_not_counted() {
    let disk = disk();
    disk.cut_after_ops(0);
    assert!(disk.sync_dir(Path::new(DIR)).is_err(), "the dead disk refuses");
    assert_eq!(disk.sync_dir_calls(), 0, "a refused sync_dir was counted");
    disk.power_cut(1);
    disk.sync_dir(Path::new(DIR)).expect("served");
    assert_eq!(disk.sync_dir_calls(), 1);
}

/// A failed barrier that marks its writes clean: read as written, passed over
/// by the next barrier, gone at every cut, and durable once written again.
/// Beside it the fault that keeps them pending, which the next barrier covers.
#[test]
fn a_barrier_that_marks_its_writes_clean_is_not_mended_by_the_next() {
    use inf_log::fs::sim::DeviceFault;
    for (fault, survives) in [(DeviceFault::SyncEioClean, false), (DeviceFault::SyncEio, true)] {
        let disk = SimDisk::new();
        disk.create_dir_all(Path::new(DIR)).expect("dirs");
        let name = path("clean");
        let mut file = disk.create_meta(&name).expect("create");
        disk.sync_dir(name.parent().expect("a parent")).expect("its name");
        file.write_at(0, b"kept").expect("write");
        file.sync_data().expect("a good barrier");
        file.write_at(4, b"lost").expect("write");
        disk.inject(&name, fault, 1).expect("armed");
        assert_eq!(file.sync_data().expect_err("the fault").raw_os_error(), Some(5));
        file.sync_data().expect("the next barrier says nothing of it");
        assert_eq!(disk.contents(&name).as_deref(), Some(&b"keptlost"[..]), "a reader is served");
        for draw in 0..8 {
            let cut = disk.cut_copy(draw).contents(&name).expect("its name");
            assert_eq!(cut.get(..4), Some(&b"kept"[..]));
            assert_eq!(cut.get(4..) == Some(&b"lost"[..]), survives, "{fault:?} draw {draw}");
        }
        file.write_at(4, b"lost").expect("written again");
        file.sync_data().expect("a barrier over it");
        assert_eq!(disk.cut_copy(1).contents(&name).as_deref(), Some(&b"keptlost"[..]));
    }
}

/// A scenario disarms after its oracle: every fault it armed is counted, and
/// none is left for a later phase.
#[test]
fn clearing_the_faults_counts_and_disarms_each_kind() {
    use inf_log::fs::sim::DeviceFault::{ReadEio, SyncEio, SyncEioClean, WriteEio};
    let disk = disk();
    let name = path("armed");
    let mut file = disk.create_segment(&name, 0).expect("create");
    for (count, fault) in (1..).zip([ReadEio, WriteEio, SyncEio, SyncEioClean]) {
        disk.inject(&name, fault, count).expect("armed");
        assert_eq!(disk.clear_faults(), count, "{fault:?}");
    }
    file.write_at(0, b"kept").expect("no write fault is left");
    file.sync_data().expect("no sync fault is left");
    file.read_at(0, &mut [0; 4]).expect("no read fault is left");
    assert_eq!((disk.faults_fired(), disk.clear_faults()), (0, 0));
}

/// A barrier over a truncated file writes no byte a failed one marked clean:
/// the length stands and the bytes read back as zeros after a cut.
#[test]
fn a_truncated_files_barrier_writes_no_byte_marked_clean() {
    use inf_log::fs::sim::DeviceFault;
    let disk = SimDisk::new();
    disk.create_dir_all(Path::new(DIR)).expect("dirs");
    let name = path("clean");
    let mut file = disk.create_meta(&name).expect("create");
    disk.sync_dir(Path::new(DIR)).expect("its name");
    file.write_at(0, b"kept").expect("write");
    file.sync_data().expect("a good barrier");
    file.write_at(4, b"lost").expect("write");
    disk.inject(&name, DeviceFault::SyncEioClean, 1).expect("armed");
    assert!(file.sync_data().is_err(), "the fault");
    file.truncate(6).expect("truncate");
    file.sync_data().expect("a barrier over the truncated file");
    assert_eq!(disk.contents(&name).as_deref(), Some(&b"keptlo"[..]), "a reader is served");
    assert_eq!(disk.cut_copy(1).contents(&name).as_deref(), Some(&b"kept\0\0"[..]));
}

/// The bytes of `name` a cut leaves, over many draws, with no repeat.
fn cuts(disk: &SimDisk, name: &Path) -> std::collections::BTreeSet<Vec<u8>> {
    (0..256).filter_map(|draw| disk.cut_copy(draw).contents(name)).collect()
}

/// A barrier covers the writes that stood on its file when it was sent
/// (`fsync(2)`): one that lands while it is at the device is lost or kept by
/// the cut's draw until another barrier, and a write before it is in every
/// image.
#[test]
fn a_barrier_covers_no_write_made_since_it_was_sent() {
    let disk = SimDisk::new();
    disk.create_dir_all(Path::new(DIR)).expect("dirs");
    let name = path("late");
    let mut file = disk.create_meta(&name).expect("create");
    disk.sync_dir(Path::new(DIR)).expect("its name");
    file.write_at(0, b"before").expect("write");
    let sent = disk.sync_mark();
    file.write_at(6, b" after").expect("write");
    disk.driver_fdatasync_sent(file.raw_fd().expect("a sim fd"), sent).expect("the barrier's end");
    let images = [b"before".to_vec(), b"before after".to_vec()];
    assert_eq!(cuts(&disk, &name), images.clone().into());
    disk.driver_fdatasync(file.raw_fd().expect("a sim fd")).expect("another barrier");
    assert_eq!(cuts(&disk, &name), images[1..].iter().cloned().collect());
}

/// A directory's barrier covers the names made before it was sent, and no
/// name made while it was at the device.
#[test]
fn a_directorys_barrier_covers_no_name_made_since_it_was_sent() {
    let disk = SimDisk::new();
    disk.create_dir_all(Path::new(DIR)).expect("dirs");
    let dir = disk.open_dir(Path::new(DIR)).expect("the directory's handle");
    let _before = disk.create_meta(&path("before")).expect("create");
    let sent = disk.sync_mark();
    let _after = disk.create_meta(&path("after")).expect("create");
    let fd = dir.dir_fd().expect("a sim fd");
    disk.driver_sync_directory_sent(fd, sent).expect("the barrier's end");
    assert!(disk.name_durable(&path("before")) && !disk.name_durable(&path("after")));
    let kept = |name: &str| {
        let name = path(name);
        (0..64).filter(|&draw| disk.cut_copy(draw).contents(&name).is_some()).count()
    };
    assert_eq!(kept("before"), 64);
    assert!((1..64).contains(&kept("after")), "the cut draws the later name");
    disk.driver_sync_directory(fd).expect("another barrier");
    assert!(disk.name_durable(&path("after")));
}

/// A truncate no barrier covers is kept by some cuts and lost by others, and
/// a write made before it lands past the new length only where it is lost.
#[test]
fn a_cut_draws_a_truncate_no_barrier_covers() {
    let disk = SimDisk::new();
    disk.create_dir_all(Path::new(DIR)).expect("dirs");
    let name = path("cut");
    let mut file = disk.create_meta(&name).expect("create");
    disk.sync_dir(Path::new(DIR)).expect("its name");
    file.write_at(0, b"kept").expect("write");
    file.sync_data().expect("a good barrier");
    file.write_at(4, b"tail").expect("write");
    file.truncate(2).expect("truncate");
    let images = [&b"ke"[..], b"kept", b"kepttail"].map(<[u8]>::to_vec);
    assert_eq!(cuts(&disk, &name), images.into());
    file.sync_data().expect("a barrier over the truncate");
    assert_eq!(cuts(&disk, &name), [b"ke".to_vec()].into());
}

/// Writes a failed barrier marked clean leave the length the last of them
/// gave the file, and none of their bytes, behind the next barrier.
#[test]
fn writes_marked_clean_leave_the_length_they_reached() {
    use inf_log::fs::sim::DeviceFault;
    let disk = disk();
    let name = path("clean");
    let mut file = disk.create_meta(&name).expect("create");
    disk.sync_dir(Path::new(DIR)).expect("its name");
    file.write_at(0, b"kept").expect("write");
    file.sync_data().expect("a good barrier");
    file.write_at(4, b"ab").expect("write");
    file.write_at(6, b"cdef").expect("write");
    disk.inject(&name, DeviceFault::SyncEioClean, 1).expect("armed");
    assert!(file.sync_data().is_err(), "the fault");
    file.sync_data().expect("the next barrier");
    assert_eq!(cuts(&disk, &name), [b"kept\0\0\0\0\0\0".to_vec()].into());
}

/// Of two truncates no barrier covers a cut keeps none, the first or both,
/// never the second alone, and neither bounds a write made after it.
#[test]
fn a_cut_keeps_a_prefix_of_the_truncates() {
    let disk = disk();
    let name = path("twice");
    let mut file = disk.create_meta(&name).expect("create");
    disk.sync_dir(Path::new(DIR)).expect("its name");
    file.write_at(0, b"abcdef").expect("write");
    file.sync_data().expect("a good barrier");
    file.truncate(4).expect("truncate");
    file.truncate(1).expect("truncate");
    let lengths = [&b"abcdef"[..], b"abcd", b"a"].map(<[u8]>::to_vec);
    assert_eq!(cuts(&disk, &name), lengths.clone().into());
    file.write_at(2, b"xy").expect("write");
    let written = [&b"abxyef"[..], b"abxy", b"a\0xy"].map(<[u8]>::to_vec);
    assert_eq!(cuts(&disk, &name), lengths.into_iter().chain(written).collect());
}

/// Writes no barrier covers reach media in any order: of three that overlap,
/// the middle one is seen on top, below, and between the others.
#[test]
fn a_cut_lands_overlapping_writes_in_any_order() {
    let disk = disk();
    let name = path("order");
    let mut file = disk.create_meta(&name).expect("create");
    disk.sync_dir(Path::new(DIR)).expect("its name");
    file.write_at(0, b"aa").expect("write");
    file.write_at(1, b"bbb").expect("write");
    file.write_at(3, b"cc").expect("write");
    let images = cuts(&disk, &name);
    for order in [&b"abbbc"[..], b"aabcc", b"abbcc", b"aabbc"] {
        assert!(images.contains(order), "no cut left {}", String::from_utf8_lossy(order));
    }
}

/// One effect of the history below, with the value its bytes take.
#[derive(Clone, Copy)]
enum Made {
    Plain { from: u64, to: u64, byte: u8 },
    Through { from: u64, to: u64, byte: u8 },
    Truncate { len: u64 },
}

/// What a cut may leave at `at`: each effect's value in turn, alone from the
/// last one a barrier or its own write-through made durable, beside every
/// later one. Read off the history, not off the disk's queue; 0 is also a byte
/// the file does not reach.
fn values_a_cut_may_leave(history: &[(Made, bool)], at: u64) -> Vec<u8> {
    let mut values = vec![0];
    for &(made, covered) in history {
        let (value, durable) = match made {
            Made::Plain { from, to, byte } if (from..to).contains(&at) => (byte, covered),
            Made::Through { from, to, byte } if (from..to).contains(&at) => (byte, true),
            Made::Truncate { len } if len <= at => (0, covered),
            Made::Plain { .. } | Made::Through { .. } | Made::Truncate { .. } => continue,
        };
        if durable {
            values.clear();
        }
        values.push(value);
    }
    values
}

/// A cut keeps every durable byte and invents none, over plain writes,
/// write-throughs and truncates with up to three barriers out at once, ended
/// in any order; and over the draws it leaves each value the history allows.
#[test]
fn a_cut_leaves_only_what_the_history_allows() {
    const SPAN: u64 = 4096;
    let (mut allowed, mut seen) = (0usize, 0usize);
    for seed in 0..48u64 {
        let mut rng = SplitMix64::new(seed ^ 0xC07_0000);
        let disk = disk();
        let name = path("seg-000000.ilog");
        let mut file = disk.create_segment(&name, 0).expect("create");
        disk.sync_dir(Path::new(DIR)).expect("dir barrier");
        let fd = file.raw_fd().expect("sim fd");
        let mut history: Vec<(Made, bool)> = Vec::new();
        let mut sent = Vec::new();
        for step in 0..60u32 {
            let from = 256 * rng.next_below(12);
            let to = (from + 256 * (1 + rng.next_below(4))).min(SPAN);
            let byte = 1 + (history.len() % 255) as u8;
            let data = vec![byte; (to - from) as usize];
            let offset = FileOffset::new(from).expect("in range");
            match rng.next_below(9) {
                0..=2 => {
                    disk.driver_write_at(fd, offset, &data).expect("plain");
                    history.push((Made::Plain { from, to, byte }, false));
                }
                3 => {
                    disk.driver_write_through(fd, offset, &data).expect("through");
                    history.push((Made::Through { from, to, byte }, false));
                }
                4 => {
                    file.truncate(from).expect("truncate");
                    history.push((Made::Truncate { len: from }, false));
                }
                5 | 6 if sent.len() < 3 => sent.push((disk.sync_mark(), history.len())),
                7 | 8 if !sent.is_empty() => {
                    let at = rng.next_below(sent.len() as u64) as usize;
                    let (mark, stood) = sent.swap_remove(at);
                    disk.driver_fdatasync_sent(fd, mark).expect("barrier");
                    history[..stood].iter_mut().for_each(|(_, covered)| *covered = true);
                }
                _ => {}
            }
            if step % 6 != 5 {
                continue;
            }
            let images: Vec<_> =
                (0..96).map(|draw| disk.cut_copy(draw).contents(&name).expect("named")).collect();
            for at in (0..SPAN).step_by(256) {
                let mut may = values_a_cut_may_leave(&history, at);
                may.sort_unstable();
                may.dedup();
                let mut left: Vec<u8> = images
                    .iter()
                    .map(|image| image.get(at as usize).copied().unwrap_or(0))
                    .collect();
                left.sort_unstable();
                left.dedup();
                let stray = left.iter().find(|value| !may.contains(value));
                assert_eq!(stray, None, "seed {seed} step {step} byte {at}: allowed {may:?}");
                allowed += may.len();
                seen += left.len();
            }
        }
    }
    println!("values allowed {allowed}, seen {seen}");
    assert!(seen * 10 >= allowed * 9, "the draws reach {seen} of {allowed} allowed values");
}
