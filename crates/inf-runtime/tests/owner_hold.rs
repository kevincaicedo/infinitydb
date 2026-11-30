#![allow(
    clippy::disallowed_types,
    reason = "test-only: filesystem fixtures outside cell code (ADR-0144 D5)"
)]
#![allow(clippy::disallowed_methods, reason = "test target: harness deadlines, not cell code")]
//! A ring keeps the data directory's lock until the kernel has freed it
//! (ADR-0222 D1, D3), at the driver: the hold's own descriptor gone, the
//! lock stays with the ring's registered file; a refused registration is no
//! driver.
#![cfg(all(target_os = "linux", feature = "uring"))]

use std::fs::{File, TryLockError};
use std::os::fd::{AsRawFd, BorrowedFd};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, Instant};

use inf_runtime::{NamedDirectory, OwnerHold, UringConfig, UringDriver, open_directory};

fn config() -> UringConfig {
    UringConfig::from_lookup(std::env::var_os)
}

fn fresh_dir(tag: &str) -> PathBuf {
    static NEXT: AtomicU32 = AtomicU32::new(0);
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!(
        "owner-hold-{tag}-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    std::fs::create_dir_all(&dir).expect("scratch");
    dir
}

/// The hold a boot takes, minted here by the test's own word.
fn hold(dir: &Path) -> OwnerHold {
    let held = open_directory(dir).expect("open");
    held.try_lock().expect("a fresh directory is free");
    let named = NamedDirectory::of(dir, &held).expect("fstat");
    OwnerHold::raw(Some((held, named)))
}

fn is_free(dir: &Path) -> bool {
    match File::open(dir).expect("open").try_lock() {
        Ok(()) => true,
        Err(TryLockError::WouldBlock) => false,
        Err(TryLockError::Error(err)) => panic!("flock: {err}"),
    }
}

fn pinned(hold: OwnerHold) -> UringDriver {
    UringDriver::pinned(8, config(), hold).expect("a ring over the hold")
}

#[test]
fn the_lock_outlives_the_holds_descriptor_in_the_ring_and_ends_with_it() {
    let dir = fresh_dir("outlives");
    let mine = hold(&dir);
    let driver = pinned(mine.clone());
    drop(mine);
    assert!(!is_free(&dir), "the ring alone holds the directory");
    drop(driver);
    let deadline = Instant::now() + Duration::from_secs(60);
    while !is_free(&dir) {
        assert!(Instant::now() < deadline, "the ring never gave the directory back");
        std::thread::sleep(Duration::from_millis(2));
    }
}

#[test]
fn a_ring_the_kernel_refuses_the_hold_of_is_no_driver() {
    let dir = fresh_dir("refused");
    let named = NamedDirectory::of(&dir, &File::open(&dir).expect("open")).expect("fstat");
    // The kernel registers no ring in a ring's table. The hold owns its own
    // duplicate of the other ring's descriptor, and drops it once.
    let other = io_uring::IoUring::new(8).expect("a second ring");
    // SAFETY: `other` keeps the descriptor open past this borrow.
    let ring = unsafe { BorrowedFd::borrow_raw(other.as_raw_fd()) };
    let ring = File::from(ring.try_clone_to_owned().expect("a duplicate"));
    let refused = UringDriver::pinned(8, config(), OwnerHold::raw(Some((ring, named))));
    assert_eq!(refused.err().and_then(|err| err.raw_os_error()), Some(libc::EBADF));
}

#[test]
fn a_ring_is_pinned_over_a_directory_or_not_at_all() {
    let refused = UringDriver::pinned(8, config(), OwnerHold::raw(None));
    assert_eq!(refused.err().map(|err| err.kind()), Some(std::io::ErrorKind::InvalidInput));
}
