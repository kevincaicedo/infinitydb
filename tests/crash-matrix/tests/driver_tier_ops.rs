//! The crash rows of `TierCreate`, `TierOpen` and `DirSync` through the
//! simulated driver (ADR-0255 D7, D8): each fault fires at the end of its
//! operation, the asker reads its number, and a power cut then shows what the
//! directory holds.

#[path = "../../../bins/inf-sim/tests/support/cold.rs"]
#[allow(dead_code, reason = "test support: inf-sim's own tests use the rest")]
mod cold;
#[path = "../receipt.rs"]
mod receipt;

use inf_foundation::fault::{self, FaultSpec};
use inf_log::blob::list_extent_ids;
use inf_log::fault::{TIER_CREATE_FAIL, TIER_CREATE_POST_FAIL, TIER_DIR_SYNC_FAIL, TIER_OPEN_FAIL};
use inf_runtime::CompletionResult;
use inf_sim::net::Plant;

use cold::{CREATE_NS, CUTS, Cold, EVERY_CUT, SYNC_NS, device, opened, refused};

const BLOB: &std::ffi::CStr = c"blob-000001.iblob";
const NEXT: &std::ffi::CStr = c"blob-000002.iblob";

/// A cell over a device that takes its time, with no point armed.
fn cell() -> Cold {
    fault::disarm_all();
    Cold::new(Some(device()), Plant::None)
}

/// A create refused before its file exists: its number is told, no cut has the
/// name, and the next id's create is whole through a sync and a cut.
#[test]
fn a_create_refused_by_the_device_leaves_no_file() {
    let mut cold = cell();
    fault::arm(inf_log::fault::TIER_CREATE_FAIL, FaultSpec::Nth(1));
    cold.disk.answer_opens_with(libc::ENOSPC);
    cold.push_create(BLOB, 1);
    assert_eq!(refused(cold.end()), libc::ENOSPC);
    assert_eq!(fault::fired(TIER_CREATE_FAIL), 1);
    assert_eq!(cold.disk.driver_descriptors(), 0);
    let next = cold.create(NEXT);
    assert!(matches!(cold.write(next), CompletionResult::LogWritten));
    assert!(matches!(cold.sync(), CompletionResult::Synced));
    assert_eq!(cold.cuts_that_keep("blob-000001.iblob"), 0);
    assert_eq!(cold.cuts_that_keep("blob-000002.iblob"), EVERY_CUT);
    receipt::verified(TIER_CREATE_FAIL, "op-refused-no-file");
}

/// A create refused after it made its file: the asker has a number and no
/// descriptor, the name stands, and the directory's next sync makes it durable:
/// every cut's boot lists an id no record names, unless its asker unlinked it.
#[test]
#[allow(clippy::disallowed_methods, reason = "test-only: a listing of one name at most")]
fn a_create_refused_after_its_file_leaves_the_name_to_its_asker() {
    let mut cold = cell();
    fault::arm(inf_log::fault::TIER_CREATE_POST_FAIL, FaultSpec::Nth(1));
    cold.disk.answer_opens_with(libc::EINVAL);
    cold.push_create(BLOB, 1);
    assert_eq!(refused(cold.end()), libc::EINVAL);
    assert_eq!(fault::fired(TIER_CREATE_POST_FAIL), 1);
    assert_eq!(cold.disk.driver_descriptors(), 0, "no descriptor is lost with it");
    assert!(matches!(cold.sync(), CompletionResult::Synced));
    let cold_dir = cold.at("");
    let namespace = cold_dir.parent().expect("a namespace holds cold/");
    let listed = |cold: &Cold| {
        let boots = (0..CUTS).map(|seed| cold.disk.cut_copy(seed));
        let ids = boots.map(|disk| list_extent_ids(&disk, namespace).expect("listed").len());
        ids.sum::<usize>()
    };
    assert_eq!(listed(&cold), EVERY_CUT, "each boot has it to sweep");
    cold.unlink("blob-000001.iblob");
    assert!(matches!(cold.sync(), CompletionResult::Synced));
    assert_eq!(listed(&cold), 0, "its asker took it back");
    receipt::verified(TIER_CREATE_POST_FAIL, "op-refused-name-left-to-its-asker");
}

/// An open refused for want of descriptors changes nothing: the file's bytes are
/// whole in every cut, and the next open serves.
#[test]
fn an_open_refused_leaves_its_file_whole_and_the_next_serves() {
    let mut cold = cell();
    fault::arm(inf_log::fault::TIER_OPEN_FAIL, FaultSpec::Nth(1));
    cold.disk.answer_opens_with(libc::EMFILE);
    let made = cold.create(BLOB);
    assert!(matches!(cold.write(made), CompletionResult::LogWritten));
    assert!(matches!(cold.sync(), CompletionResult::Synced));
    assert!(matches!(cold.close(made), CompletionResult::Closed));
    cold.push_open(BLOB, 1);
    assert_eq!(refused(cold.end()), libc::EMFILE);
    assert_eq!(fault::fired(TIER_OPEN_FAIL), 1);
    assert_eq!(cold.disk.driver_descriptors(), 0, "no descriptor is lost with it");
    assert_eq!(cold.cuts_that_keep("blob-000001.iblob"), EVERY_CUT);
    let read = cold.open(BLOB);
    assert!(matches!(cold.close(read), CompletionResult::Closed));
    receipt::verified(TIER_OPEN_FAIL, "op-refused-file-whole");
}

/// A failed directory sync ends every name that was not durable: the extent it
/// was sent for, the tier file that shares `cold/`, and the extent made while it
/// was out. The next sync answers `Synced` and proves none of them, only a name
/// made since; one durable before is untouched.
#[test]
fn a_failed_directory_sync_ends_the_tier_file_beside_the_extent() {
    let mut cold = cell();
    let made = cold.create(c"tier-000001.itier");
    assert!(matches!(cold.write(made), CompletionResult::LogWritten));
    assert!(matches!(cold.sync(), CompletionResult::Synced));
    fault::arm(inf_log::fault::TIER_DIR_SYNC_FAIL, FaultSpec::Nth(1));
    for name in [BLOB, c"tier-000002.itier"] {
        let made = cold.create(name);
        assert!(matches!(cold.write(made), CompletionResult::LogWritten));
    }
    cold.push_sync(1);
    assert!(cold.reap().is_empty(), "the sync is out");
    cold.push_create(NEXT, 2);
    assert!(cold.reap().is_empty());
    let mut done = cold.after(CREATE_NS);
    assert_eq!(done.len(), 1, "made while the sync was out: {done:?}");
    opened(done.remove(0).result);
    let mut done = cold.after(SYNC_NS);
    assert_eq!(done.len(), 1, "{done:?}");
    assert_eq!(refused(done.remove(0).result), libc::EIO);
    assert_eq!(fault::fired(TIER_DIR_SYNC_FAIL), 1);

    cold.create(c"blob-000003.iblob");
    assert!(matches!(cold.sync(), CompletionResult::Synced), "the kernel reports it once");
    for lost in ["blob-000001.iblob", "tier-000002.itier", "blob-000002.iblob"] {
        assert!(cold.stands(lost), "{lost} stands in the running node");
        assert_eq!(cold.cuts_that_keep(lost), 0, "{lost} was proved by a later sync");
    }
    for kept in ["tier-000001.itier", "blob-000003.iblob"] {
        assert_eq!(cold.cuts_that_keep(kept), EVERY_CUT, "{kept}");
    }
    receipt::verified(TIER_DIR_SYNC_FAIL, "dirty-names-proved-by-no-later-sync");
}
