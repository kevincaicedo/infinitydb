#![allow(
    clippy::disallowed_types,
    reason = "test-only: filesystem fixtures outside cell code (ADR-0144 D5)"
)]
#![allow(clippy::disallowed_methods, reason = "test target: harness deadlines, not cell code")]
//! A ring keeps the data directory's lock until the kernel has freed it
//! (ADR-0222 D1, D3, D4), at the driver: the hold's own descriptor gone, the
//! lock stays with the ring's registered file; a refused registration is no
//! driver; a released loop gives the lock back, over no file write alone.
#![cfg(all(target_os = "linux", feature = "uring"))]

use std::fs::{File, TryLockError};
use std::io::Write;
use std::os::fd::{AsRawFd, BorrowedFd, OwnedFd};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, Instant};

use inf_alloc::BufferPool;
use inf_foundation::bounded::{Cap, CapCensus, CapFill};
use inf_foundation::time::StdClock;
use inf_foundation::{CellId, FileOffset};
use inf_runtime::{
    BackendDriver, CellLoop, CompletionToken, ExecutorLayout, IoOp, LoopConfig, NamedDirectory,
    OwnerHold, StableBytes, TimerSet, TokenClass, UringDriver, Wait, WriteBarrier, open_directory,
};

#[path = "support/uring_env.rs"]
mod uring_env;
use uring_env::config;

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

/// The one ring constructor of this file: each ring it builds is engaged.
fn try_pinned(hold: OwnerHold) -> std::io::Result<UringDriver> {
    let driver = UringDriver::pinned(8, config(), hold)?;
    uring_env::assert_engaged(&driver.capabilities());
    Ok(driver)
}

fn pinned(hold: OwnerHold) -> UringDriver {
    try_pinned(hold).expect("a ring over the hold")
}

fn freed_in_time(dir: &Path) -> bool {
    let deadline = Instant::now() + Duration::from_secs(60);
    while !is_free(dir) {
        if Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(2));
    }
    true
}

#[test]
fn the_lock_outlives_the_holds_descriptor_in_the_ring_and_ends_with_it() {
    let dir = fresh_dir("outlives");
    let mine = hold(&dir);
    let driver = pinned(mine.clone());
    drop(mine);
    assert!(!is_free(&dir), "the ring alone holds the directory");
    drop(driver);
    assert!(freed_in_time(&dir), "the ring never gave the directory back");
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
    let refused = try_pinned(OwnerHold::raw(Some((ring, named))));
    let errno = refused.err().and_then(|err| err.raw_os_error());
    assert_eq!(errno, Some(libc::EBADF), "a refused registration is no driver");
}

#[test]
fn a_ring_is_pinned_over_a_directory_or_not_at_all() {
    let refused = try_pinned(OwnerHold::raw(None));
    assert_eq!(refused.err().map(|err| err.kind()), Some(std::io::ErrorKind::InvalidInput));
}

/// A second descriptor of the one ring that has `dir` registered, found by
/// the entry its `fdinfo` prints: it keeps the ring past its driver.
fn ring_over(dir: &Path) -> OwnedFd {
    let name = dir.file_name().expect("a name").to_str().expect("utf-8");
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        for entry in std::fs::read_dir("/proc/self/fdinfo").expect("fdinfo") {
            let Ok(entry) = entry else { continue };
            // A descriptor another test closed meanwhile has no text.
            let info = std::fs::read_to_string(entry.path()).unwrap_or_default();
            let is_it = info.lines().any(|line| line.ends_with(name) && line.contains(": "));
            if is_it && info.contains("UserFiles:") {
                let fd = entry.file_name().to_str().and_then(|fd| fd.parse().ok()).expect("a fd");
                // SAFETY: the driver this thread holds keeps it open past the
                // borrow.
                return unsafe { BorrowedFd::borrow_raw(fd) }.try_clone_to_owned().expect("dup");
            }
        }
        assert!(Instant::now() < deadline, "no ring over {name}");
        std::thread::sleep(Duration::from_millis(2));
    }
}

/// The loop a cell runs over `driver`, released as at a clean stop.
fn release(driver: UringDriver) {
    const OWNERS: Cap = Cap::entries::<1>("owner-hold-owners", CapFill::Serving);
    let (census, serve_mark) = CapCensus::new(CellId(0));
    let timers = TimerSet::build(OWNERS, &census).expect("the timer set");
    let executor = ExecutorLayout::new(&census).build().expect("no class");
    let (pool, config) = (BufferPool::new(4, 4096), LoopConfig::default());
    CellLoop::new(driver, StdClock::new(), pool, config, serve_mark, timers, executor).release();
}

#[test]
fn a_released_loop_gives_the_directory_back_at_once() {
    let dir = fresh_dir("released");
    let driver = pinned(hold(&dir));
    let ring = ring_over(&dir);
    assert_eq!(driver.file_ops_in_flight(), 0);
    assert!(!is_free(&dir), "the ring holds the directory until its loop's release");
    release(driver);
    assert!(is_free(&dir), "a loop released over no file write gives the directory back");
    drop(ring);
}

/// A write to a full pipe is in the ring until a reader drains it, so the
/// release is over a file write the kernel still has.
#[test]
fn a_loop_released_over_a_file_write_keeps_the_directory_until_its_ring_ends() {
    let dir = fresh_dir("kept");
    let mut driver = pinned(hold(&dir));
    let (_reader, mut writer) = std::io::pipe().expect("pipe");
    // SAFETY: a plain query of a live descriptor.
    let capacity = unsafe { libc::fcntl(writer.as_raw_fd(), libc::F_GETPIPE_SZ) };
    let capacity = usize::try_from(capacity).expect("a pipe's capacity");
    writer.write_all(&vec![7; capacity]).expect("fills the pipe");
    let bytes: &'static [u8] = Box::leak(vec![9_u8; 4096].into_boxed_slice());
    driver.push(IoOp::LogWrite {
        fd: writer.as_raw_fd(),
        offset: FileOffset::new(0).expect("the first byte"),
        // SAFETY: the bytes are leaked: they outlive the ring.
        data: unsafe { StableBytes::new(bytes) },
        token: CompletionToken::new(TokenClass::LogWrite, 1, 0),
        barrier: WriteBarrier::None,
    });
    let mut reaped = Vec::new();
    let mut pool = BufferPool::new(4, 4096);
    driver.submit_and_reap(&mut pool, Wait::Poll, &mut reaped).expect("submit");
    assert!(reaped.is_empty(), "the write is in flight: {reaped:?}");
    assert_eq!(driver.file_ops_in_flight(), 1);
    let ring = ring_over(&dir);
    release(driver);
    assert!(!is_free(&dir), "the kernel still has a write of this ring");
    drop(ring);
    assert!(freed_in_time(&dir), "the ring never gave the directory back");
}
