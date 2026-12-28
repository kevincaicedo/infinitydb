//! `TierOpen`, `TierCreate` and `DirSync` through the simulated driver
//! (ADR-0255 D7): when each takes effect on a device that takes its time, what
//! a barrier sent before covers, and whose each descriptor is. A test states
//! what it holds in its first sentence.

#[path = "support/cold.rs"]
mod cold;

use std::path::Path;

use inf_foundation::{FileOffset, TierIoMode};
use inf_log::fs::sim::StallConfig;
use inf_log::fs::{SegmentFile, SegmentFs};
use inf_runtime::{
    BackendDriver, Completion, CompletionResult, CompletionToken, IoClass, IoOp, StableBytes,
    StableBytesMut, StableName, TokenClass, WriteBarrier,
};
use inf_server::SimDisk;
use inf_sim::net::{HeldBarriers, Plant};

use cold::{CREATE_NS, Cold, EVERY_CUT, SYNC_NS, device, opened, refused};

const BLOB: &std::ffi::CStr = c"blob-000001.iblob";
const BLOB_NAME: &str = "blob-000001.iblob";

/// The class, the slot and the result of one completion.
fn only(mut done: Vec<Completion>) -> (TokenClass, u32, CompletionResult) {
    assert_eq!(done.len(), 1, "{done:?}");
    let done = done.remove(0);
    (done.token.class(), done.token.slot(), done.result)
}

/// A create makes its file at its own end, not at its submit: until then there
/// is no name and no completion. A sync sent while it was out covers nothing of
/// it, though it ends after it; one sent after its end does.
#[test]
fn a_create_lands_at_its_end_and_a_sync_sent_before_covers_nothing_of_it() {
    let mut cold = Cold::new(Some(device()), Plant::None);
    cold.push_create(BLOB, 3);
    cold.push_sync(5);
    assert!(cold.reap().is_empty(), "both wait for the device");
    assert!(cold.after(CREATE_NS - 1).is_empty());
    assert!(!cold.stands(BLOB_NAME), "no name before its end");
    let (class, slot, result) = only(cold.after(1));
    assert_eq!((class, slot), (TokenClass::TierCreate, 3));
    let fd = opened(result);
    assert!(cold.stands(BLOB_NAME));
    let (class, slot, result) = only(cold.after(SYNC_NS));
    assert_eq!((class, slot), (TokenClass::DirSync, 5));
    assert!(matches!(result, CompletionResult::Synced), "{result:?}");
    assert!(matches!(cold.write(fd), CompletionResult::LogWritten));
    let kept = cold.cuts_that_keep(BLOB_NAME);
    assert!(kept < EVERY_CUT, "the sync was sent before the name was made: {kept}");
    assert!(matches!(cold.sync(), CompletionResult::Synced));
    assert_eq!(cold.cuts_that_keep(BLOB_NAME), EVERY_CUT);
}

/// An extent's close is out for a turn at least: its descriptor is the disk's
/// until the entry after its push, where any other close ends in its own.
#[test]
fn an_extents_close_ends_an_entry_after_its_push() {
    let mut cold = Cold::new(Some(device()), Plant::None);
    let fd = cold.create(BLOB);
    let sealed = cold.open(BLOB);
    cold.push_close(fd, TokenClass::ExtentClose, 4);
    cold.push_close(sealed, TokenClass::TierClose, 4);
    let ended = cold.reap();
    let extents = ended.iter().filter(|done| done.token.class() == TokenClass::ExtentClose);
    assert_eq!(extents.count(), 0, "an extent's close ended in its own entry");
    let (class, _, result) = only(ended);
    assert_eq!(class, TokenClass::TierClose);
    assert!(matches!(result, CompletionResult::Closed), "{result:?}");
    assert_eq!(cold.disk.driver_descriptors(), 1, "the extent's descriptor is out");
    let (class, slot, result) = only(cold.reap());
    assert_eq!((class, slot), (TokenClass::ExtentClose, 4));
    assert!(matches!(result, CompletionResult::Closed), "{result:?}");
    assert_eq!(cold.disk.driver_descriptors(), 0);
    assert!(cold.reap().is_empty(), "it ends once");
}

/// Two extents closed in one entry each end in the next, in their order.
#[test]
fn two_extents_closed_in_one_entry_both_end_in_the_next() {
    let mut cold = Cold::new(Some(device()), Plant::None);
    let fds = [cold.create(BLOB), cold.open(BLOB)];
    for (fd, slot) in fds.into_iter().zip(4..) {
        cold.push_close(fd, TokenClass::ExtentClose, slot);
    }
    assert!(cold.reap().is_empty());
    assert_eq!(cold.disk.driver_descriptors(), 2, "both are out");
    let ended = cold.reap();
    assert!(ended.iter().all(|done| matches!(done.result, CompletionResult::Closed)));
    let slots: Vec<_> = ended.iter().map(|done| done.token.slot()).collect();
    assert_eq!(slots, [4, 5]);
    assert_eq!(cold.disk.driver_descriptors(), 0);
}

/// A directory's sync answers when its device has ended it, and no name is
/// proved an instant before.
#[test]
fn a_directory_sync_answers_and_covers_at_its_device_and_not_before() {
    let mut cold = Cold::new(Some(device()), Plant::None);
    let fd = cold.create(BLOB);
    assert!(matches!(cold.write(fd), CompletionResult::LogWritten));
    cold.push_sync(5);
    assert!(cold.reap().is_empty());
    assert!(cold.after(SYNC_NS - 1).is_empty(), "answered before its device");
    assert!(cold.cuts_that_keep(BLOB_NAME) < EVERY_CUT, "covered before its device");
    let (class, slot, result) = only(cold.after(1));
    assert_eq!((class, slot), (TokenClass::DirSync, 5));
    assert!(matches!(result, CompletionResult::Synced), "{result:?}");
    assert_eq!(cold.cuts_that_keep(BLOB_NAME), EVERY_CUT);
}

/// A sync answers at its own end though a create sent before it is still at the
/// device, and covers nothing of that create.
#[test]
fn a_sync_ends_before_a_slower_create_sent_ahead_of_it() {
    let slow = StallConfig { write_base_ns: 3 * SYNC_NS, ..device() };
    let mut cold = Cold::new(Some(slow), Plant::None);
    cold.push_create(BLOB, 3);
    cold.push_sync(5);
    assert!(cold.reap().is_empty());
    assert_eq!(only(cold.after(SYNC_NS)).0, TokenClass::DirSync);
    assert!(!cold.stands(BLOB_NAME));
    assert_eq!(only(cold.after(2 * SYNC_NS)).0, TokenClass::TierCreate);
    assert!(cold.cuts_that_keep(BLOB_NAME) < EVERY_CUT, "no sync was sent after it");
}

/// A directory's sync covers no create whose completion was not reaped before
/// it was pushed: not one sent beside it on a disk with no device model, and not
/// one that ends in the very turn that submits it. One pushed after covers it.
#[test]
fn a_sync_pushed_before_the_creates_reap_covers_nothing_of_it() {
    for stall in [None, Some(device())] {
        let timed = stall.is_some();
        let mut cold = Cold::new(stall, Plant::None);
        cold.push_create(BLOB, 3);
        if timed {
            assert!(cold.reap().is_empty(), "the create is at the device");
        }
        cold.push_sync(5);
        let mut done = cold.after(CREATE_NS);
        assert_eq!(done[0].token.class(), TokenClass::TierCreate, "{done:?}");
        done.extend(cold.after(SYNC_NS));
        assert_eq!(done.len(), 2, "each answers once: {done:?}");
        assert!(matches!(done[1].result, CompletionResult::Synced), "{done:?}");
        assert!(!cold.disk.name_durable(&cold.at(BLOB_NAME)), "the create was not reaped");
        assert!(matches!(cold.sync(), CompletionResult::Synced));
        assert!(cold.disk.name_durable(&cold.at(BLOB_NAME)));
    }
}

/// An open waits its turn behind the device and takes the name that stands at
/// its end: one unlinked under it answers the kernel's `ENOENT`.
#[test]
fn an_open_takes_the_name_that_stands_at_its_end() {
    let mut cold = Cold::new(Some(device()), Plant::None);
    let made = cold.create(BLOB);
    assert!(matches!(cold.close(made), CompletionResult::Closed));
    cold.push_open(BLOB, 9);
    assert!(cold.reap().is_empty(), "it waits for the device");
    let (class, slot, result) = only(cold.after(1));
    assert_eq!((class, slot), (TokenClass::TierOpen, 9));
    let read = opened(result);
    assert_eq!(refused(cold.write(read)), libc::EBADF, "an open serves reads alone");
    assert!(matches!(cold.close(read), CompletionResult::Closed));
    cold.push_open(BLOB, 9);
    assert!(cold.reap().is_empty());
    cold.unlink(BLOB_NAME);
    assert_eq!(refused(only(cold.after(1)).2), libc::ENOENT);
    assert_eq!(cold.disk.driver_descriptors(), 0);
}

/// An operation whose directory closed under it answers `EBADF` at its end and
/// makes nothing.
#[test]
fn an_operation_outlived_by_its_directory_answers_ebadf() {
    let mut cold = Cold::new(Some(device()), Plant::None);
    cold.push_create(BLOB, 3);
    cold.push_open(BLOB, 4);
    cold.push_sync(5);
    assert!(cold.reap().is_empty());
    cold.close_directory();
    let done = cold.after(4 * SYNC_NS);
    assert_eq!(done.len(), 3, "each answers: {done:?}");
    for done in done {
        assert_eq!(refused(done.result), libc::EBADF);
    }
    assert!(!cold.stands(BLOB_NAME));
    assert_eq!(cold.disk.driver_descriptors(), 0);
}

/// The results of two ops sent in one turn, whose slots are 0 and 1, by slot.
fn both(cold: &mut Cold, ops: [IoOp; 2]) -> [CompletionResult; 2] {
    ops.into_iter().for_each(|op| cold.driver.push(op));
    let mut done = cold.reap();
    done.extend(cold.after(4 * SYNC_NS));
    done.sort_by_key(|done| done.token.slot());
    let [first, second] = <[Completion; 2]>::try_from(done).expect("each answers once");
    assert_eq!((first.token.slot(), second.token.slot()), (0, 1));
    [first.result, second.result]
}

/// Operations of one kind sent in one turn are each carried out on what each
/// names, with a device model and with none: two directories take a file of one
/// name apiece, two opens and two syncs find their own, and two closes, the
/// first a socket's, end the one file's descriptor.
#[test]
fn two_of_a_kind_in_one_turn_keep_their_own_directory() {
    for stall in [Some(device()), None] {
        let mut cold = Cold::new(stall, Plant::None);
        let beside = Path::new("shard-0/ns-2/cold");
        cold.disk.create_dir_all(beside).expect("a second cold/");
        let other = cold.disk.open_dir(beside).expect("its descriptor");
        let dirs = [cold.dir, other.dir_fd().expect("sim fd")];
        let paths = [cold.at(BLOB_NAME), beside.join(BLOB_NAME)];
        let of = |class, slot| CompletionToken::new(class, slot, 1);
        // SAFETY: the name is static.
        let name = unsafe { StableName::new(BLOB) };
        let mode = TierIoMode::Direct;
        let create = [0_u32, 1].map(|slot| {
            let token = of(TokenClass::TierCreate, slot);
            IoOp::TierCreate { dir: dirs[slot as usize], name, mode, token }
        });
        let made = both(&mut cold, create).map(opened);
        let open = [0_u32, 1].map(|slot| {
            let token = of(TokenClass::TierOpen, slot);
            IoOp::TierOpen { dir: dirs[slot as usize], name, mode, token }
        });
        let read = both(&mut cold, open).map(opened);
        for fds in [made, read] {
            for (fd, path) in fds.into_iter().zip(&paths) {
                assert_eq!(cold.disk.file_fd_names(fd), std::slice::from_ref(path));
            }
        }
        assert!(paths.iter().all(|path| !cold.disk.name_durable(path)));
        let sync = [0_u32, 1].map(|slot| {
            let token = of(TokenClass::DirSync, slot);
            IoOp::DirSync { fd: dirs[slot as usize], token }
        });
        let synced = both(&mut cold, sync);
        assert!(synced.iter().all(|done| matches!(done, CompletionResult::Synced)), "{synced:?}");
        assert!(paths.iter().all(|path| cold.disk.name_durable(path)));
        let mut left = 4;
        for fds in [[11, made[0]], [made[1], read[0]]] {
            let close = [0_u32, 1].map(|slot| {
                let token = of(TokenClass::TierClose, slot);
                IoOp::Close { fd: fds[slot as usize], token }
            });
            let closed = both(&mut cold, close);
            assert!(closed.iter().all(|done| matches!(done, CompletionResult::Closed)));
            left -= fds.iter().filter(|&&fd| fd != 11).count();
            assert_eq!(cold.disk.driver_descriptors(), left, "a socket is none of the disk's");
        }
    }
}

/// The driver's reading of a file's writes and syncs in flight counts no read,
/// no open, no create and no directory's sync, and counts a write.
#[test]
fn no_open_and_no_directory_sync_is_a_files_write_in_flight() {
    let mut cold = Cold::new(Some(device()), Plant::None);
    let made = cold.create(BLOB);
    assert!(matches!(cold.write(made), CompletionResult::LogWritten));
    let mut back = vec![0_u8; 4096];
    // SAFETY: `back` outlives the driver's last turn below.
    let buf = unsafe { StableBytesMut::new(&mut back) };
    let (offset, token) =
        (FileOffset::from_u32_bytes(0), CompletionToken::new(TokenClass::TierRead, 1, 1));
    cold.driver.push(IoOp::TierRead { fd: made, offset, buf, token });
    cold.push_create(c"blob-000002.iblob", 2);
    cold.push_open(BLOB, 3);
    cold.push_sync(4);
    assert!(cold.reap().is_empty(), "all four wait for the device");
    assert!(!cold.driver.io_in_flight_named(|_| true));
    // SAFETY: the bytes are static.
    let data = unsafe { StableBytes::new(&[0x5A; 4096]) };
    let (token, barrier) =
        (CompletionToken::new(TokenClass::TierFlushWrite, 5, 1), WriteBarrier::None);
    cold.driver.push(IoOp::LogWrite { fd: made, offset, data, token, barrier });
    assert!(cold.reap().is_empty());
    assert!(cold.driver.io_in_flight_named(|path| path.ends_with(BLOB_NAME)));
    assert_eq!(cold.after(4 * SYNC_NS).len(), 5);
    assert!(!cold.driver.io_in_flight_named(|_| true));
}

/// A directory's sync is a flush on the disk's one line: a file's flush sent
/// with it is timed from its end, and each counts as out until its own. An
/// open and a create are no flush and no write.
#[test]
fn a_directory_sync_is_timed_and_counted_as_a_flush() {
    let mut cold = Cold::new(Some(device()), Plant::None);
    let made = cold.create(BLOB);
    assert!(matches!(cold.write(made), CompletionResult::LogWritten));
    cold.driver.restart_times();
    cold.push_open(BLOB, 2);
    cold.push_create(c"blob-000002.iblob", 3);
    assert!(cold.reap().is_empty(), "both wait for the device");
    assert_eq!(cold.driver.barriers_out(), 0);
    assert_eq!(cold.after(SYNC_NS).len(), 2);
    let times = cold.driver.device_times();
    assert_eq!((times.flush_ns_max, times.write_ns_max), (0, 0));

    cold.push_sync(4);
    let token = CompletionToken::new(TokenClass::TierFlushSync, 5, 1);
    cold.driver.push(IoOp::Fdatasync { fd: made, token });
    assert!(cold.reap().is_empty());
    for out in [2, 1, 0] {
        assert_eq!(cold.driver.barriers_out(), out);
        assert_eq!(cold.after(SYNC_NS).len(), out.min(1));
    }
    let times = cold.driver.device_times();
    assert_eq!((times.flush_ns_max, times.write_ns_max), (SYNC_NS, 0), "not both together");
}

/// A directory's sync is one operation and no byte of the class of who asked
/// it (ADR-0261 D1, D3), and one a flush round asked is among its entry's tier
/// operations: what the budget's count is judged against (ADR-0088 D8).
#[test]
fn a_directory_sync_is_observed_in_its_askers_class() {
    for stall in [Some(device()), None] {
        let mut cold = Cold::new(stall, Plant::None);
        let asked = [
            (TokenClass::DirSync, IoClass::BlobWrite),
            (TokenClass::Fsync, IoClass::LogFrame),
            (TokenClass::ManifestSync, IoClass::Checkpoint),
            (TokenClass::TierFlushSync, IoClass::TierFlush),
        ];
        for (asker, class) in asked {
            assert_eq!(IoClass::of(asker), Some(class));
            let before = cold.driver.observed_io();
            let token = CompletionToken::new(asker, 1, 1);
            cold.driver.push(IoOp::DirSync { fd: cold.dir, token });
            assert!(matches!(cold.end(), CompletionResult::Synced));
            let after = cold.driver.observed_io();
            let mut ops = before.ops;
            ops[class.index()] += 1;
            assert_eq!((after.ops, after.bytes), (ops, before.bytes), "{asker:?}");
        }
        assert_eq!(cold.driver.observed_io().tier_pass_ops_max, 1, "the round's alone");
    }
}

/// A directory's sync that the device keeps in its queue covers the names made
/// before it was pushed and none made while it was held (ADR-0253 D1): not one
/// whose create the entry that pushed it ended, and not one made after. It is
/// observed when it is let through.
#[test]
fn a_held_directory_sync_covers_no_name_made_while_it_was_held() {
    const BEFORE: &std::ffi::CStr = BLOB;
    const BESIDE: &std::ffi::CStr = c"blob-000002.iblob";
    const AFTER: &std::ffi::CStr = c"blob-000003.iblob";
    for stall in [None, Some(device())] {
        let mut cold = Cold::new(stall, Plant::None);
        cold.create(BEFORE);
        cold.push_create(BESIDE, 3);
        let beside = cold.reap();
        cold.hold_syncs(true);
        cold.push_sync(5);
        let ended = cold.after(CREATE_NS);
        assert_eq!(beside.len() + ended.len(), 1, "the create alone: {beside:?} {ended:?}");
        assert_eq!(cold.driver.held_barriers().directories, 1);
        cold.create(AFTER);
        assert_eq!(cold.driver.observed_io().ops[IoClass::BlobWrite.index()], 0);
        cold.hold_syncs(false);
        assert!(matches!(cold.end(), CompletionResult::Synced));
        assert_eq!((cold.driver.held_syncs(), cold.driver.barriers_out()), (0, 0));
        assert_eq!(cold.driver.observed_io().ops[IoClass::BlobWrite.index()], 1);
        let durable =
            |name: &std::ffi::CStr| cold.disk.name_durable(&cold.at(name.to_str().expect("ascii")));
        assert!(durable(BEFORE), "made before the push");
        // With no device model the create ended a turn before the push.
        assert_eq!(durable(BESIDE), !beside.is_empty(), "ended in the entry of the push");
        assert!(!durable(AFTER), "made while the sync was held");
        assert!(cold.cuts_that_keep("blob-000003.iblob") < EVERY_CUT);
    }
}

/// A hold of a directory's syncs and a hold of a file's barriers are two: each
/// lets the other's pass, and a directory's names its own directories alone. A
/// sync whose directory closes while it is held answers `EBADF`.
#[test]
fn a_directorys_hold_is_no_files_hold() {
    let mut cold = Cold::new(None, Plant::None);
    let file = cold.create(BLOB);
    let flush = |cold: &mut Cold, fd| {
        let token = CompletionToken::new(TokenClass::TierFlushSync, 5, 1);
        cold.driver.push(IoOp::Fdatasync { fd, token });
        cold.reap()
    };
    for hold in [SimDisk::hold_syncs, SimDisk::hold_barriers] {
        hold(&cold.disk, Some(|_| true));
        assert!(flush(&mut cold, file).is_empty(), "the file's is held");
        assert!(matches!(cold.sync(), CompletionResult::Synced));
        let held = HeldBarriers { standalone: 1, ..HeldBarriers::default() };
        assert_eq!(cold.driver.held_barriers(), held);
        hold(&cold.disk, None);
        assert_eq!(cold.reap().len(), 1);
    }
    cold.disk.hold_directory_syncs(Some(|path| path.ends_with("log")));
    assert!(matches!(cold.sync(), CompletionResult::Synced), "another directory's hold");
    cold.hold_syncs(true);
    assert_eq!(flush(&mut cold, file).len(), 1, "a file's barrier passes");
    cold.push_sync(6);
    assert!(cold.reap().is_empty());
    let held = HeldBarriers { directories: 1, ..HeldBarriers::default() };
    assert_eq!((cold.driver.held_barriers(), cold.driver.held_syncs()), (held, 1));
    assert!(!cold.driver.io_in_flight_named(|_| true), "it is no file's sync");
    cold.close_directory();
    assert_eq!(refused(cold.end()), libc::EBADF);
}

/// A held create makes no name and no descriptor until it is let through, so no
/// sync pushed meanwhile covers it, and one of another name passes. Its
/// directory closed, it answers `EBADF`.
#[test]
fn a_held_create_makes_nothing_until_it_is_let_through() {
    const OTHER: &std::ffi::CStr = c"blob-000002.iblob";
    for stall in [None, Some(device())] {
        let mut cold = Cold::new(stall, Plant::None);
        cold.disk.hold_creates(Some(|path| path.ends_with(BLOB_NAME)));
        cold.push_create(BLOB, 3);
        assert!(cold.after(4 * SYNC_NS).is_empty(), "it is held");
        assert_eq!((cold.driver.held_creates(), cold.driver.held_syncs()), (1, 0));
        cold.create(OTHER);
        assert!(matches!(cold.sync(), CompletionResult::Synced));
        assert!(!cold.stands(BLOB_NAME));
        assert_eq!(cold.disk.driver_descriptors(), 1, "the other's");
        cold.disk.hold_creates(None);
        let made = opened(cold.end());
        assert_eq!(cold.driver.held_creates(), 0);
        assert!(cold.stands(BLOB_NAME) && !cold.disk.name_durable(&cold.at(BLOB_NAME)));
        assert!(matches!(cold.close(made), CompletionResult::Closed));
        cold.disk.hold_creates(Some(|_| true));
        cold.push_create(c"blob-000003.iblob", 4);
        assert!(cold.reap().is_empty());
        cold.close_directory();
        assert_eq!(refused(cold.end()), libc::EBADF);
    }
}

/// A descriptor ends by one `Close`: the second answers `EBADF` and is counted,
/// and so does the close of one the driver never gave.
#[test]
fn a_descriptor_ends_by_one_close() {
    let mut cold = Cold::new(Some(device()), Plant::None);
    let made = cold.create(BLOB);
    let read = cold.open(BLOB);
    assert_ne!(made, read);
    assert_eq!(cold.disk.driver_descriptors(), 2);
    assert!(matches!(cold.close(read), CompletionResult::Closed));
    assert_eq!(cold.disk.driver_descriptors(), 1, "the other is untouched");
    assert_eq!(cold.disk.closed_fd_ops(), 0);
    assert_eq!(refused(cold.close(read)), libc::EBADF);
    assert_eq!(cold.disk.closed_fd_ops(), 1);
    assert!(matches!(cold.write(made), CompletionResult::LogWritten), "still open");
    assert!(matches!(cold.close(made), CompletionResult::Closed));
    assert_eq!(cold.disk.driver_descriptors(), 0);
    let mut segment = cold.disk.create_segment(&cold.at("seg-000000.ilog"), 4096).expect("made");
    let handles = segment.raw_fd().expect("sim fd");
    assert_eq!(refused(cold.close(handles)), libc::EBADF, "its handle closes it");
    segment.write_at(0, b"open").expect("and it is open");
}

/// On a disk with no device model each ends in the turn that submits it.
#[test]
fn without_a_device_model_each_ends_in_its_own_turn() {
    let mut cold = Cold::new(None, Plant::None);
    cold.push_create(BLOB, 3);
    let made = opened(only(cold.reap()).2);
    cold.push_open(BLOB, 4);
    let read = opened(only(cold.reap()).2);
    assert!(made != read);
    assert_eq!(refused(cold.write(read)), libc::EBADF);
    assert!(matches!(cold.write(made), CompletionResult::LogWritten));
    cold.push_create(BLOB, 3);
    assert_eq!(refused(only(cold.reap()).2), libc::EEXIST);
    cold.push_sync(5);
    assert!(matches!(only(cold.reap()).2, CompletionResult::Synced));
    assert_eq!(cold.cuts_that_keep(BLOB_NAME), EVERY_CUT);
}

/// The plant of a lying barrier reaches a directory's sync, on either path: it
/// answers `Synced` and a cut loses the name.
#[test]
fn a_lying_barrier_lies_for_a_directory_too() {
    for stall in [Some(device()), None] {
        let mut cold = Cold::new(stall, Plant::FsyncLies);
        cold.create(BLOB);
        assert!(matches!(cold.sync(), CompletionResult::Synced));
        assert!(cold.cuts_that_keep(BLOB_NAME) < EVERY_CUT, "the plant covered the name");
    }
}
