#![allow(
    clippy::disallowed_methods,
    reason = "test-only: the test owns the names it takes back (ADR-0144 D5)"
)]
//! The simulated disk's side of `TierOpen`, `TierCreate` and `DirSync`
//! (ADR-0255 D7, D8): what each leaves at a power cut, what a refusal
//! answers, and whose each descriptor is. Every test states its goal and
//! method in its first sentence.

use std::os::fd::RawFd;
use std::path::{Path, PathBuf};

use inf_foundation::fault::{self, FaultSpec};
use inf_foundation::{DirFd, FileOffset};
use inf_log::fault::{TIER_CREATE_FAIL, TIER_CREATE_POST_FAIL, TIER_DIR_SYNC_FAIL, TIER_OPEN_FAIL};
use inf_log::fs::sim::{CallResult, DiskCall, SimDisk, SimFile};
use inf_log::fs::{SegmentDir, SegmentFile, SegmentFs, TierIoMode};

/// A disk with one `cold/` directory, open as its namespace holds it.
struct Cold {
    disk: SimDisk,
    dir: PathBuf,
    handle: SegmentDir<SimFile>,
}

impl Cold {
    fn new() -> Cold {
        fault::disarm_all();
        let disk = SimDisk::new();
        let dir = Path::new("shard-0/ns-1/cold").to_path_buf();
        disk.create_dir_all(&dir).expect("cold");
        let handle = disk.open_dir(&dir).expect("its descriptor");
        Cold { disk, dir, handle }
    }

    fn fd(&self) -> DirFd {
        self.handle.dir_fd().expect("sim fd")
    }

    fn create(&self, name: &str) -> std::io::Result<RawFd> {
        self.disk.driver_create_tier(self.fd(), name.as_bytes(), TierIoMode::Direct)
    }

    fn open(&self, name: &str) -> std::io::Result<RawFd> {
        self.disk.driver_open_tier(self.fd(), name.as_bytes(), TierIoMode::Direct)
    }

    fn sync(&self) -> std::io::Result<()> {
        self.disk.driver_sync_directory(self.fd())
    }

    /// The names of `cold/` that every one of 32 cuts keeps, and those that
    /// at least one keeps.
    fn after_cuts(&self, names: &[&str]) -> (Vec<String>, Vec<String>) {
        let kept: Vec<Vec<bool>> = (0..32)
            .map(|seed| {
                let copy = self.disk.cut_copy(seed);
                names.iter().map(|name| copy.contents(&self.dir.join(name)).is_some()).collect()
            })
            .collect();
        let of = |all: bool| {
            let holds = |i: usize| {
                if all { kept.iter().all(|cut| cut[i]) } else { kept.iter().any(|cut| cut[i]) }
            };
            (0..names.len()).filter(|&i| holds(i)).map(|i| names[i].to_owned()).collect()
        };
        (of(true), of(false))
    }
}

fn errno<T: std::fmt::Debug>(result: std::io::Result<T>) -> Option<i32> {
    result.expect_err("refused").raw_os_error()
}

const BLOCK: [u8; 4096] = [7; 4096];

fn start() -> FileOffset {
    FileOffset::from_u32_bytes(0)
}

/// A create's name is durable by a sync sent after it and by no other: the
/// file is made, and its bytes synced, on both sides of a sync's sending.
#[test]
fn a_created_name_waits_for_a_sync_sent_after_it() {
    let cold = Cold::new();
    let early = cold.create("blob-000001.iblob").expect("early");
    let sent = cold.disk.sync_mark();
    let late = cold.create("blob-000002.iblob").expect("late");
    for fd in [early, late] {
        cold.disk.driver_write_at(fd, start(), &BLOCK).expect("bytes");
        cold.disk.driver_fdatasync(fd).expect("their barrier");
    }
    let names = ["blob-000001.iblob", "blob-000002.iblob"];
    assert_eq!(cold.after_cuts(&names).0, Vec::<String>::new(), "no name was synced");
    cold.disk.driver_sync_directory_sent(cold.fd(), sent).expect("the sync ends");
    let (always, sometimes) = cold.after_cuts(&names);
    assert_eq!(always, ["blob-000001.iblob"], "what stood at the sync's sending");
    assert_eq!(sometimes, names, "the late name is a cut's to keep or lose");
    cold.sync().expect("a second");
    assert_eq!(cold.after_cuts(&names).0, names);
    let whole = cold.disk.cut_copy(1).contents(&cold.dir.join(names[1])).expect("kept");
    assert_eq!(whole, BLOCK, "and its bytes, by their own barrier");
}

/// A failed directory sync takes every name not yet durable, one made after
/// its sending included, and no later sync proves any: the sync that follows
/// answers `Ok`, and every cut loses both, while a name synced before the
/// failure and one made after it stand.
#[test]
fn a_failed_directory_sync_loses_names_no_later_one_proves() {
    let cold = Cold::new();
    cold.create("blob-000001.iblob").expect("durable first");
    cold.sync().expect("its sync");
    cold.create("blob-000002.iblob").expect("before the sending");
    let sent = cold.disk.sync_mark();
    cold.create("blob-000003.iblob").expect("after the sending");
    fault::arm(inf_log::fault::TIER_DIR_SYNC_FAIL, FaultSpec::Nth(1));
    assert_eq!(
        errno(cold.disk.driver_sync_directory_sent(cold.fd(), sent)),
        Some(libc::EIO),
        "the failure is the sync's answer"
    );
    assert_eq!(fault::fired(TIER_DIR_SYNC_FAIL), 1);
    cold.create("blob-000004.iblob").expect("after the failure");
    cold.sync().expect("the later sync says it is well");
    let names =
        ["blob-000001.iblob", "blob-000002.iblob", "blob-000003.iblob", "blob-000004.iblob"];
    for name in names {
        assert!(cold.disk.contents(&cold.dir.join(name)).is_some(), "{name} reads live");
    }
    let (always, sometimes) = cold.after_cuts(&names);
    assert_eq!(always, ["blob-000001.iblob", "blob-000004.iblob"]);
    assert_eq!(sometimes, always, "the two dirty names are in no image");
}

/// A failed directory sync frees the file it alone still kept, one unlinked and
/// closed whose create a cut could have made, and no file a name holds.
#[test]
fn a_failed_directory_sync_frees_an_unlinked_file_and_keeps_a_named_one() {
    let cold = Cold::new();
    for name in ["blob-000001.iblob", "blob-000002.iblob"] {
        let fd = cold.create(name).expect("made");
        cold.disk.driver_write_at(fd, start(), &BLOCK).expect("bytes");
        cold.disk.driver_close(fd).expect("closed");
    }
    cold.disk.remove_file(&cold.dir.join("blob-000001.iblob")).expect("unlinked");
    assert_eq!(cold.disk.inode_count(), 2, "a cut could still make the first");
    fault::arm(TIER_DIR_SYNC_FAIL, FaultSpec::Nth(1));
    assert_eq!(errno(cold.sync()), Some(libc::EIO));
    assert_eq!(cold.disk.inode_count(), 1, "and now none could");
    let named = cold.disk.contents(&cold.dir.join("blob-000002.iblob"));
    assert_eq!(named.expect("its name stands"), BLOCK);
}

/// A directory made in one whose sync failed is lost at the next cut with every
/// file it holds, whatever the later syncs of both answered (ADR-0255 D8); one
/// a sync had covered, and one made since, stand.
#[test]
fn a_failed_sync_loses_the_directory_made_under_it() {
    let cold = Cold::new();
    let ns = cold.dir.parent().expect("the namespace's").to_path_buf();
    let handle = cold.disk.open_dir(&ns).expect("its descriptor");
    let fd = handle.dir_fd().expect("sim fd");
    let file_in = |dir: &str| {
        let path = ns.join(dir).join("a");
        cold.disk.create_dir_all(&ns.join(dir)).expect("made");
        let mut file = cold.disk.create_meta(&path).expect("a file");
        file.write_at(0, &BLOCK).expect("its bytes");
        file.sync_data().expect("their barrier");
        cold.disk.sync_dir(&ns.join(dir)).expect("its name");
        path
    };
    let before = file_in("before");
    cold.disk.driver_sync_directory(fd).expect("covered");
    let under = file_in("under");
    fault::arm(TIER_DIR_SYNC_FAIL, FaultSpec::Nth(1));
    assert_eq!(errno(cold.disk.driver_sync_directory(fd)), Some(libc::EIO));
    let since = file_in("since");
    cold.disk.driver_sync_directory(fd).expect("it answers `Ok`");
    assert!(cold.disk.contents(&under).is_some(), "the page cache serves it");
    let cut = cold.disk.cut_copy(1);
    let stands = |path: &PathBuf| cut.contents(path).is_some();
    assert_eq!([stands(&before), stands(&under), stands(&since)], [true, false, true]);
}

/// A sync covers no directory made after it was sent (ADR-0253 D1), so a failed
/// one after it takes that directory, and in every draw of the cut each name in
/// it, whether or not the directory's own sync was asked.
#[test]
fn a_sync_covers_no_directory_made_since_it_was_sent() {
    let cold = Cold::new();
    let ns = cold.dir.parent().expect("the namespace's").to_path_buf();
    let handle = cold.disk.open_dir(&ns).expect("its descriptor");
    let fd = handle.dir_fd().expect("sim fd");
    let late = ns.join("late");
    let sent = cold.disk.sync_mark();
    cold.disk.create_dir_all(&late).expect("made since");
    cold.disk.driver_sync_directory_sent(fd, sent).expect("the sync's end");
    let names = [late.join("asked"), late.join("unasked")];
    for (name, asked) in names.iter().zip([true, false]) {
        drop(cold.disk.create_meta(name).expect("a file"));
        if asked {
            cold.disk.sync_dir(&late).expect("its name");
        }
    }
    fault::arm(TIER_DIR_SYNC_FAIL, FaultSpec::Nth(1));
    assert_eq!(errno(cold.disk.driver_sync_directory(fd)), Some(libc::EIO));
    for seed in 0..16 {
        let cut = cold.disk.cut_copy(seed);
        let left = names.each_ref().map(|name| cut.contents(name).is_some());
        assert_eq!(left, [false; 2], "seed {seed}");
    }
}

/// A file's data sync at a directory's number answers `Ok` and promises none
/// of its names: the page promises an entry for a full sync of its directory
/// alone (ADR-0261 D1), and the disk keeps to the page where every kernel does
/// more.
#[test]
fn a_data_sync_makes_no_name_durable() {
    let cold = Cold::new();
    let made = cold.create("blob-000001.iblob").expect("made");
    cold.disk.driver_write_at(made, start(), &BLOCK).expect("bytes");
    cold.disk.driver_fdatasync(made).expect("its bytes' barrier");
    cold.disk.driver_fdatasync(cold.fd().raw()).expect("no kernel refuses it");
    let name = ["blob-000001.iblob"];
    assert!(!cold.disk.name_durable(&cold.dir.join(name[0])));
    let (every, some) = cold.after_cuts(&name);
    assert_eq!((every.len(), some.len()), (0, 1), "a cut draws the name");
    cold.sync().expect("the directory's own");
    assert_eq!(cold.after_cuts(&name).0, name, "and now none takes it");
}

/// The second victim (ADR-0255 D8): a tier file shares `cold/` with the
/// extents, so a directory sync an extent asked for and the disk failed takes
/// the tier file's dirty name too, and the flush round's own sync of the
/// directory, which answers `Ok`, does not bring it back.
#[test]
fn a_tier_file_shares_the_fate_of_the_extents_directory_sync() {
    let cold = Cold::new();
    let tier = cold.dir.join("tier-000001.itier");
    let mut file = cold.disk.create_tier(&tier, TierIoMode::Direct).expect("the flush's create");
    file.write_at(0, &BLOCK).expect("its bytes");
    file.sync_data().expect("their barrier");
    cold.create("blob-000001.iblob").expect("an extent beside it");
    fault::arm(inf_log::fault::TIER_DIR_SYNC_FAIL, FaultSpec::Nth(1));
    assert_eq!(errno(cold.sync()), Some(libc::EIO));
    cold.disk.driver_sync_directory(cold.fd()).expect("the flush round's sync of the directory");
    let names = ["tier-000001.itier", "blob-000001.iblob"];
    assert_eq!(cold.after_cuts(&names).1, Vec::<String>::new(), "neither name is in any image");
    assert!(!cold.disk.name_durable(&tier));
}

/// A refusal answers the number it was given and changes nothing it should
/// not: an open leaves the file, a create refused before it leaves no name,
/// one refused after it leaves the name, and none leaves a descriptor.
#[test]
fn a_refusal_answers_its_number_and_leaves_no_descriptor() {
    let cold = Cold::new();
    let stands = cold.create("blob-000001.iblob").expect("made");
    cold.disk.driver_close(stands).expect("closed");
    for number in [libc::EMFILE, libc::ENOENT, libc::ENOSPC, libc::EIO] {
        cold.disk.answer_opens_with(number);
        for point in [TIER_OPEN_FAIL, TIER_CREATE_FAIL, TIER_CREATE_POST_FAIL] {
            fault::arm(point, FaultSpec::Nth(1));
        }
        assert_eq!(errno(cold.open("blob-000001.iblob")), Some(number));
        assert_eq!(errno(cold.create("blob-000002.iblob")), Some(number));
        assert!(cold.disk.contents(&cold.dir.join("blob-000002.iblob")).is_none());
        assert_eq!(errno(cold.create("blob-000003.iblob")), Some(number));
        let left = cold.dir.join("blob-000003.iblob");
        assert!(cold.disk.contents(&left).is_some(), "an error says nothing of the name");
        cold.disk.remove_file(&left).expect("its owner takes it back");
        for point in [TIER_OPEN_FAIL, TIER_CREATE_FAIL, TIER_CREATE_POST_FAIL] {
            assert_eq!(fault::fired(point), 1, "{point}");
        }
    }
    assert_eq!(cold.disk.driver_descriptors(), 0);
    let served = cold.open("blob-000001.iblob").expect("the refused file opens next");
    cold.disk.driver_close(served).expect("closed");
}

/// The disk's own refusals are the kernel's numbers: a name that stands, a
/// name that does not, a closed directory, a name of two components, a
/// file's descriptor where a directory's belongs.
#[test]
fn the_disk_refuses_with_the_kernels_numbers() {
    let cold = Cold::new();
    let file = cold.create("blob-000001.iblob").expect("made");
    assert_eq!(errno(cold.create("blob-000001.iblob")), Some(libc::EEXIST));
    assert_eq!(errno(cold.open("blob-000002.iblob")), Some(libc::ENOENT));
    assert_eq!(errno(cold.create("a/b")), Some(libc::EINVAL));
    assert_eq!(errno(cold.create("")), Some(libc::EINVAL));
    assert_eq!(errno(cold.disk.driver_sync_directory(DirFd::new(file))), Some(libc::EINVAL));
    let Cold { disk, handle, .. } = cold;
    let fd = handle.dir_fd().expect("sim fd");
    drop(handle);
    assert_eq!(errno(disk.driver_sync_directory(fd)), Some(libc::EBADF));
    let create = disk.driver_create_tier(fd, b"blob-000009.iblob", TierIoMode::Buffered);
    assert_eq!(errno(create), Some(libc::EBADF));
    let open = disk.driver_open_tier(fd, b"blob-000001.iblob", TierIoMode::Buffered);
    assert_eq!(errno(open), Some(libc::EBADF));
}

/// Each descriptor is closed once and by its owner: an open and a create of
/// one file are two, a second close is `EBADF` and counted, a handle's own is
/// not the driver's to close, and a removed file lives until its last one.
#[test]
fn a_descriptor_ends_once_and_by_its_owner() {
    let cold = Cold::new();
    let name = "blob-000001.iblob";
    let path = cold.dir.join(name);
    let written = cold.create(name).expect("made");
    cold.disk.driver_write_at(written, start(), &BLOCK).expect("bytes");
    let read = cold.open(name).expect("opened");
    assert_ne!(written, read, "one descriptor an open");
    assert_eq!(cold.disk.driver_descriptors(), 2);
    cold.disk.driver_close(written).expect("the writer's");
    assert_eq!(errno(cold.disk.driver_close(written)), Some(libc::EBADF));
    assert_eq!(cold.disk.closed_fd_ops(), 1, "the second close is counted");
    cold.disk.remove_file(&path).expect("unlinked");
    cold.sync().expect("its name is gone for good");
    let mut back = [0u8; 4096];
    assert_eq!(cold.disk.driver_read_at(read, start(), &mut back).expect("still open"), 4096);
    assert_eq!(back, BLOCK);
    cold.disk.driver_close(read).expect("the reader's");
    assert_eq!(cold.disk.inode_count(), 0, "the last descriptor held the file");
    assert_eq!(cold.disk.driver_descriptors(), 0);
    let handle = cold.disk.create_tier(&path, TierIoMode::Direct).expect("a handle's");
    let owned = handle.raw_fd().expect("sim fd");
    assert_eq!(errno(cold.disk.driver_close(owned)), Some(libc::EBADF));
    assert_eq!(cold.disk.closed_fd_ops(), 2);
    assert!(handle.file_size().is_ok(), "its owner's still");
    assert_eq!(cold.disk.driver_descriptors(), 0, "a handle's is none of the driver's");
}

/// A cut ends the driver's descriptors with its process: the next life counts
/// none, and the direct mode of an open is checked on that open alone.
#[test]
fn a_cut_takes_the_drivers_descriptors() {
    let cold = Cold::new();
    let fd = cold.create("blob-000001.iblob").expect("made");
    cold.sync().expect("named");
    let kept = cold.disk.create_tier(&cold.dir.join("tier-000001.itier"), TierIoMode::Direct);
    cold.sync().expect("and its name");
    cold.disk.power_cut(3);
    assert_eq!(cold.disk.driver_descriptors(), 0);
    let tier = |path: &Path| path.extension().is_some_and(|ext| ext == "itier");
    assert_eq!(cold.disk.open_files_named(tier), 1, "a handle's ends with its handle");
    drop(kept);
    assert_eq!(cold.disk.open_files_named(tier), 0);
    let mut none = [0u8; 1];
    let dead = cold.disk.driver_read_at(fd, start(), &mut none);
    assert_eq!(errno(dead), Some(libc::EBADF), "the dead life's number is closed");
    let handle = cold.disk.open_dir(&cold.dir).expect("the next life's directory");
    let next = handle.dir_fd().expect("sim fd");
    let packed = cold
        .disk
        .driver_open_tier(next, b"blob-000001.iblob", TierIoMode::Buffered)
        .expect("opened buffered");
    cold.disk.driver_read_at(packed, start(), &mut none).expect("no alignment asked");
    let written = cold.disk.driver_write_at(packed, start(), b"packed");
    assert_eq!(errno(written), Some(libc::EBADF), "an open serves reads alone");
    let through = cold.disk.driver_write_through(packed, start(), b"packed");
    assert_eq!(errno(through), Some(libc::EBADF));
}

/// The mode of a create reaches its descriptor: a write off the block grid is
/// the misuse the model stops on, as it does on a handle's.
#[test]
#[should_panic(expected = "is not 4096-aligned")]
fn a_direct_create_takes_aligned_writes_alone() {
    let cold = Cold::new();
    let fd = cold.create("blob-000001.iblob").expect("made");
    let _ = cold.disk.driver_write_at(fd, start(), b"packed");
}

/// A buffered create's descriptor takes a write of any length.
#[test]
fn a_buffered_create_takes_a_write_of_any_length() {
    let cold = Cold::new();
    let made = cold.disk.driver_create_tier(cold.fd(), b"blob-000001.iblob", TierIoMode::Buffered);
    cold.disk.driver_write_at(made.expect("made"), start(), b"packed").expect("no grid");
}

/// The mode of an open reaches its descriptor: so does a read off the grid.
#[test]
#[should_panic(expected = "is not 4096-aligned")]
fn a_direct_open_takes_aligned_reads_alone() {
    let cold = Cold::new();
    let made = cold.create("blob-000001.iblob").expect("made");
    cold.disk.driver_close(made).expect("closed");
    let fd = cold.open("blob-000001.iblob").expect("opened");
    let _ = cold.disk.driver_read_at(fd, start(), &mut [0; 6]);
}

/// The model's own count of a family's writers reads a create's descriptor and
/// no open's, and a directory's sync is logged once with how it ended, a
/// failure by the point that made it.
#[test]
fn a_writer_is_counted_and_each_sync_logged_as_it_ended() {
    let cold = Cold::new();
    let extent = |path: &Path| path.extension().is_some_and(|ext| ext == "iblob");
    cold.create("blob-000001.iblob").expect("made");
    cold.open("blob-000001.iblob").expect("opened");
    assert_eq!(cold.disk.open_files_named(extent), 2);
    assert_eq!(cold.disk.open_creators_named(extent), 1, "the create's alone");
    let mut calls = cold.disk.call_cursor();
    cold.sync().expect("well");
    fault::arm(inf_log::fault::TIER_DIR_SYNC_FAIL, FaultSpec::Nth(1));
    assert_eq!(errno(cold.sync()), Some(libc::EIO));
    let logged: Vec<_> = calls.take().into_iter().map(|c| (c.call, c.path, c.result)).collect();
    let ended = |result| (DiskCall::DirectorySync, cold.dir.clone(), result);
    assert_eq!(logged, [ended(CallResult::Ok), ended(CallResult::Injected(TIER_DIR_SYNC_FAIL))]);
}

/// A dead disk answers `EIO` to each, whatever number refusals were given.
#[test]
fn a_dead_disk_answers_eio() {
    let cold = Cold::new();
    let fd = cold.create("blob-000001.iblob").expect("made");
    cold.disk.driver_close(fd).expect("closed");
    cold.disk.answer_opens_with(libc::EMFILE);
    cold.disk.cut_after_ops(0);
    assert_eq!(errno(cold.open("blob-000001.iblob")), Some(libc::EIO));
    assert_eq!(errno(cold.create("blob-000002.iblob")), Some(libc::EIO));
    assert_eq!(errno(cold.sync()), Some(libc::EIO));
}
