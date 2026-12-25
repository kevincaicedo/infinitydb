//! `TierOpen`, `TierCreate` and `DirSync` through the simulated driver
//! (ADR-0255 D7): when each takes effect on a device that takes its time, what
//! a barrier sent before covers, and whose each descriptor is. A test states
//! what it holds in its first sentence.

#[path = "support/cold.rs"]
mod cold;

use inf_log::fs::{SegmentFile, SegmentFs};
use inf_runtime::{Completion, CompletionResult, TokenClass};
use inf_sim::net::Plant;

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
