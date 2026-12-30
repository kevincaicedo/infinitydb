#![allow(
    clippy::disallowed_types,
    reason = "test-only: filesystem fixtures outside cell code (ADR-0144 D5)"
)]
#![allow(clippy::disallowed_methods, reason = "test target: harness deadlines, not cell code")]
//! A ring keeps the data directory's lock until the kernel has freed it
//! (ADR-0222 D1, D3, D4), at the driver: the hold's own descriptor gone, the
//! lock stays with the ring's registered file; a refused registration is no
//! driver; a released loop gives the lock back, over no file write alone, and
//! frees its cell's memory over no file operation alone.
#![cfg(all(target_os = "linux", feature = "uring"))]

#[path = "../../../bins/infinityd/tests/support/hang.rs"]
mod hang;

use std::ffi::CString;
use std::fs::{File, TryLockError};
use std::io::Write;
use std::os::fd::{AsRawFd, BorrowedFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::ffi::OsStringExt;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError};
use std::time::Duration;

use inf_alloc::BufferPool;
use inf_foundation::bounded::{Cap, CapCensus, CapFill};
use inf_foundation::time::{Clock, Nanos, StdClock};
use inf_foundation::{CellId, DirFd, FileOffset, TierIoMode};
use inf_runtime::{
    BackendDriver, CellLoop, CellPlane, Completion, CompletionResult, CompletionToken, EndsOnPanic,
    ExecutorLayout, FileSystem, IoOp, LoopConfig, LoopCx, NamedDirectory, OwnerHold, RingEntries,
    StableBytes, StableBytesMut, StableName, TimerSet, TokenClass, UringDriver, Wait, WriteBarrier,
    file_system_of, open_directory,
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

/// This file's two ring constructors: each ring they build is engaged.
fn try_pinned(hold: OwnerHold) -> std::io::Result<UringDriver> {
    let driver = UringDriver::pinned(RingEntries::of::<64>(), config(), hold)?;
    uring_env::assert_engaged(&driver.capabilities());
    Ok(driver)
}

fn unpinned() -> UringDriver {
    let driver = UringDriver::new(RingEntries::of::<64>(), config()).expect("a ring");
    uring_env::assert_engaged(&driver.capabilities());
    driver
}

fn pinned(hold: OwnerHold) -> UringDriver {
    try_pinned(hold).expect("a ring over the hold")
}

/// Held where this file starts a child, and by a test that reads "free at once":
/// a child has a copy of each descriptor, so of each lock, until it execs.
fn no_child_starts() -> MutexGuard<'static, ()> {
    // nextest-in-process: a spawn race between the threads of one test process
    static STARTS: Mutex<()> = Mutex::new(());
    STARTS.lock().unwrap_or_else(PoisonError::into_inner)
}

fn freed_in_time(dir: &Path) -> bool {
    let deadline = hang::Deadline::hang("the freed directory");
    while !is_free(dir) {
        if deadline.passed() {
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

/// The descriptors of rings that have `dir` registered, found by the entry
/// each one's `fdinfo` prints.
fn rings_over(dir: &Path) -> Vec<RawFd> {
    let name = dir.file_name().expect("a name").to_str().expect("utf-8");
    let mut rings = Vec::new();
    for entry in std::fs::read_dir("/proc/self/fdinfo").expect("fdinfo") {
        let Ok(entry) = entry else { continue };
        // A descriptor another test closed meanwhile has no text.
        let info = std::fs::read_to_string(entry.path()).unwrap_or_default();
        let is_it = info.lines().any(|line| line.ends_with(name) && line.contains(": "));
        if is_it && info.contains("UserFiles:") {
            let fd = entry.file_name().to_str().and_then(|fd| fd.parse().ok()).expect("a fd");
            rings.push(fd);
        }
    }
    rings
}

/// A second descriptor of the one ring that has `dir` registered: it keeps the
/// ring past its driver.
fn ring_over(dir: &Path) -> OwnedFd {
    let deadline = hang::Deadline::hang("a ring over the directory");
    loop {
        if let [ring] = rings_over(dir)[..] {
            // SAFETY: the driver this thread holds keeps it open past the
            // borrow.
            return unsafe { BorrowedFd::borrow_raw(ring) }.try_clone_to_owned().expect("dup");
        }
        deadline.check(|| format!("no ring over {}", dir.display()));
        std::thread::sleep(Duration::from_millis(2));
    }
}

/// A cell's plane that says when its memory is freed, and over what.
struct Plane {
    /// The directory of the loop's ring.
    dir: PathBuf,
    /// Descriptors the test keeps of rings over it.
    kept: usize,
    /// Descriptors of rings over it, as the plane's memory was freed.
    freed: Arc<OnceLock<usize>>,
}

impl Drop for Plane {
    fn drop(&mut self) {
        // A ring the kernel is busy with prints no entry: read again, until
        // the test's own are shown and two reads agree.
        let deadline = hang::Deadline::hang("the plane's own rings");
        let mut rings = rings_over(&self.dir).len();
        loop {
            let again = rings_over(&self.dir).len();
            if (again == rings && rings >= self.kept) || deadline.passed() {
                break;
            }
            rings = again;
            std::thread::sleep(Duration::from_millis(2));
        }
        self.freed.set(rings).expect("freed once");
    }
}

impl CellPlane for Plane {
    fn on_completion(&mut self, _: &mut LoopCx<'_>, _: Completion) {}
    fn parse_execute(&mut self, _: &mut LoopCx<'_>) {}
    fn respond(&mut self, _: &mut LoopCx<'_>) {}
}

/// The loop a cell runs over `driver`, by `clock`.
fn cell_loop<C: Clock>(driver: UringDriver, clock: C) -> CellLoop<UringDriver, C> {
    const OWNERS: Cap = Cap::entries::<1>("owner-hold-owners", CapFill::Serving);
    let (census, serve_mark) = CapCensus::new(CellId(0));
    let timers = TimerSet::build(OWNERS, &census).expect("the timer set");
    let executor = ExecutorLayout::new(&census).build().expect("no class");
    let (pool, config) = (BufferPool::new(4, 4096), LoopConfig::default());
    CellLoop::new(driver, clock, pool, config, serve_mark, timers, executor)
}

/// The loop over `driver`, released as at a clean stop: the descriptors of rings
/// over `dir` as its plane's memory was freed, none where it was not.
/// `kept` are those the test keeps.
fn release(driver: UringDriver, dir: &Path, kept: usize) -> Option<usize> {
    let freed = Arc::new(OnceLock::new());
    let plane = Plane { dir: dir.to_path_buf(), kept, freed: freed.clone() };
    cell_loop(driver, StdClock::new()).release(plane);
    freed.get().copied()
}

/// A write to a full pipe is in the ring until a reader drains it, so the
/// kernel still reads the bytes it is over. The pipe's two ends keep it there.
fn write_in_flight(driver: &mut UringDriver) -> (std::io::PipeReader, std::io::PipeWriter) {
    let (reader, mut writer) = std::io::pipe().expect("pipe");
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
    (reader, writer)
}

#[test]
fn a_released_loop_gives_the_directory_back_at_once() {
    let _alone = no_child_starts();
    let dir = fresh_dir("released");
    let driver = pinned(hold(&dir));
    let ring = ring_over(&dir);
    assert_eq!(driver.file_ops_in_flight(), 0);
    assert!(!is_free(&dir), "the ring holds the directory until its loop's release");
    let freed = release(driver, &dir, 0);
    assert!(is_free(&dir), "a loop released over no file write gives the directory back");
    assert!(freed.is_some(), "a plane no request is over is freed with its loop");
    drop(ring);
}

/// A read of an empty pipe is in the ring until a writer fills it; it writes
/// into the cell's memory. The pipe's two ends keep it there.
fn read_in_flight(driver: &mut UringDriver) -> (std::io::PipeReader, std::io::PipeWriter) {
    let (reader, writer) = std::io::pipe().expect("pipe");
    let bytes: &'static mut [u8] = Box::leak(vec![0_u8; 4096].into_boxed_slice());
    driver.push(IoOp::TierRead {
        fd: reader.as_raw_fd(),
        offset: FileOffset::new(0).expect("the first byte"),
        // SAFETY: the bytes are leaked: they outlive the ring.
        buf: unsafe { StableBytesMut::new(bytes) },
        token: CompletionToken::new(TokenClass::TierRead, 1, 0),
    });
    let mut reaped = Vec::new();
    let mut pool = BufferPool::new(4, 4096);
    driver.submit_and_reap(&mut pool, Wait::Poll, &mut reaped).expect("submit");
    assert!(reaped.is_empty(), "the read is in flight: {reaped:?}");
    (reader, writer)
}

/// A read changes no file, so the directory goes back.
#[test]
fn a_loop_released_over_a_file_read_gives_the_directory_back_and_keeps_its_plane() {
    let _alone = no_child_starts();
    let dir = fresh_dir("read");
    let mut driver = pinned(hold(&dir));
    let _pipe = read_in_flight(&mut driver);
    let ring = ring_over(&dir);
    let freed = release(driver, &dir, 0);
    assert!(is_free(&dir), "a read changes no byte of the directory");
    assert!(freed.is_none(), "a plane is freed under a read the kernel still has");
    drop(ring);
}

/// A memory-only node's ring holds no directory; its release answers for the
/// cell's memory as any other's does.
#[test]
fn a_loop_released_over_a_file_read_and_no_directory_keeps_its_plane() {
    let dir = fresh_dir("unpinned");
    assert_eq!(release(unpinned(), &dir, 0), Some(0));
    let mut driver = unpinned();
    let _pipe = read_in_flight(&mut driver);
    let freed = release(driver, &dir, 0);
    assert!(freed.is_none(), "a plane is freed under a read the kernel still has");
}

/// The release is over a file write the kernel still has, as a zero-fill slice
/// is.
#[test]
fn a_loop_released_over_a_file_write_keeps_the_directory_until_its_ring_ends() {
    let dir = fresh_dir("kept");
    let mut driver = pinned(hold(&dir));
    let _pipe = write_in_flight(&mut driver);
    let ring = ring_over(&dir);
    let freed = release(driver, &dir, 0);
    assert!(!is_free(&dir), "the kernel still has a write of this ring");
    assert!(freed.is_none(), "a plane is freed under a write the kernel still reads from it");
    drop(ring);
    assert!(freed_in_time(&dir), "the ring never gave the directory back");
}

/// A sync in flight is a file operation as a write is: the kernel ends each
/// in a worker of its own, so one not reaped yet is found within a few tries.
#[test]
fn a_loop_released_over_a_file_sync_keeps_the_directory_until_its_ring_ends() {
    const TRIES: u32 = 64;
    let dir = fresh_dir("kept-sync");
    let mut driver = pinned(hold(&dir));
    let file = File::create(dir.join("synced")).expect("file");
    let mut pool = BufferPool::new(4, 4096);
    let in_flight = (0..TRIES).any(|_| {
        driver.push(IoOp::Fdatasync {
            fd: file.as_raw_fd(),
            token: CompletionToken::new(TokenClass::Fsync, 1, 0),
        });
        let mut reaped = Vec::new();
        driver.submit_and_reap(&mut pool, Wait::Poll, &mut reaped).expect("submit");
        reaped.is_empty()
    });
    assert!(in_flight, "VACUOUS: no sync was in flight in {TRIES} tries");
    let (ring, counted) = (ring_over(&dir), driver.file_ops_in_flight());
    let freed = release(driver, &dir, 1);
    assert!(!is_free(&dir), "the kernel still has a sync of this ring");
    assert_eq!(counted, 1);
    // The one left is the test's: the loop's own ring was closed first.
    assert_eq!(freed, Some(1), "a sync is over no memory of the cell, freed after its ring");
    drop(ring);
    assert!(freed_in_time(&dir), "the ring never gave the directory back");
}

/// A create in flight changes the directory as a write does: the kernel makes
/// the name in a worker, so one not reaped yet is found within a few tries.
#[test]
fn a_loop_released_over_a_create_keeps_the_directory_until_its_ring_ends() {
    const TRIES: u32 = 64;
    let dir = fresh_dir("kept-create");
    let mut driver = pinned(hold(&dir));
    let cold = File::open(&dir).expect("the directory");
    let mut pool = BufferPool::new(4, 4096);
    let in_flight = (0..TRIES).any(|id| {
        let name = CString::new(format!("blob-{id:06}.iblob")).expect("a name");
        driver.push(IoOp::TierCreate {
            dir: DirFd::new(cold.as_raw_fd()),
            // SAFETY: the name is leaked: it outlives the ring.
            name: unsafe { StableName::new(Box::leak(name.into_boxed_c_str())) },
            mode: TierIoMode::Buffered,
            token: CompletionToken::new(TokenClass::TierCreate, id, 0),
        });
        let mut reaped = Vec::new();
        driver.submit_and_reap(&mut pool, Wait::Poll, &mut reaped).expect("submit");
        for done in &reaped {
            let CompletionResult::TierOpened { fd } = done.result else { panic!("{done:?}") };
            // SAFETY: the descriptor is the reaper's, taken once.
            drop(unsafe { OwnedFd::from_raw_fd(fd) });
        }
        reaped.is_empty()
    });
    assert!(in_flight, "VACUOUS: no create was in flight in {TRIES} tries");
    let (ring, counted) = (ring_over(&dir), driver.file_ops_in_flight());
    let freed = release(driver, &dir, 1);
    assert!(!is_free(&dir), "the kernel still has a create of this ring");
    assert_eq!(counted, 1);
    assert!(freed.is_none(), "a plane is freed under a name the kernel may still read from it");
    drop(ring);
    assert!(freed_in_time(&dir), "the ring never gave the directory back");
}

/// An open changes nothing, so the directory goes back; the name it was given is
/// the cell's memory. The kernel tries an open at the submit and hands it to a
/// worker where the walk would wait, as the walk through `/proc/self/root`
/// says of itself; the worker's open of a FIFO with no writer then stays.
#[test]
fn a_loop_released_over_an_open_gives_the_directory_back_and_keeps_its_plane() {
    let _alone = no_child_starts();
    let dir = fresh_dir("open");
    let fifo = CString::new(dir.join("fifo").into_os_string().into_vec()).expect("a path");
    // SAFETY: a plain call over a live NUL-terminated path.
    assert_eq!(unsafe { libc::mkfifo(fifo.as_ptr(), 0o600) }, 0);
    let walk = [b"/proc/self/root", fifo.as_bytes()].concat();
    let walk = CString::new(walk).expect("a path");
    let cold = File::open(&dir).expect("the directory");
    let mut driver = pinned(hold(&dir));
    driver.push(IoOp::TierOpen {
        dir: DirFd::new(cold.as_raw_fd()),
        // SAFETY: the name is leaked: it outlives the ring.
        name: unsafe { StableName::new(Box::leak(walk.into_boxed_c_str())) },
        mode: TierIoMode::Buffered,
        token: CompletionToken::new(TokenClass::TierOpen, 1, 0),
    });
    let mut reaped = Vec::new();
    let mut pool = BufferPool::new(4, 4096);
    driver.submit_and_reap(&mut pool, Wait::Poll, &mut reaped).expect("submit");
    assert!(reaped.is_empty(), "the open is in flight: {reaped:?}");
    assert_eq!(driver.file_ops_in_flight(), 0);
    let ring = ring_over(&dir);
    let freed = release(driver, &dir, 0);
    assert!(is_free(&dir), "an open changes no byte and no name of the directory");
    assert!(freed.is_none(), "a plane is freed under a name the kernel may still read from it");
    drop(ring);
}

const PANICKED_CELL: &str = "INF_OWNER_HOLD_PANICKED_CELL";

/// Memory of a cell's that says when it is freed.
struct Memory(&'static str);

impl Drop for Memory {
    fn drop(&mut self) {
        eprintln!("the panic freed {}", self.0);
    }
}

/// A cell's plane, whose turn panics.
struct Panics(Memory);

impl CellPlane for Panics {
    fn on_completion(&mut self, _: &mut LoopCx<'_>, _: Completion) {}
    fn parse_execute(&mut self, _: &mut LoopCx<'_>) {
        panic!("planted in the turn of {}", self.0.0);
    }
    fn respond(&mut self, _: &mut LoopCx<'_>) {}
}

/// A loop's clock, whose drop panics: the loop's own drop does.
struct PanicsAsDropped(StdClock);

impl Clock for PanicsAsDropped {
    fn now(&self) -> Nanos {
        self.0.now()
    }
}

impl Drop for PanicsAsDropped {
    fn drop(&mut self) {
        panic!("planted in the drop of the loop");
    }
}

/// The last of a cell's frame, as a node declares it.
fn ends_on_panic() -> EndsOnPanic {
    EndsOnPanic::of(CellId(3), |cell| {
        eprintln!("cell {} ended the process", cell.0);
        std::process::exit(101)
    })
}

/// A cell's frame, its turn panicking with a file write in its ring.
fn panics_in_its_turn(dir: &Path) {
    let mut driver = pinned(hold(dir));
    let _pipe = write_in_flight(&mut driver);
    let mut plane = Panics(Memory("the plane's memory"));
    let mut cell_loop = cell_loop(driver, StdClock::new());
    let _ends = ends_on_panic();
    eprintln!("the write is in flight");
    let turn = cell_loop.run_iteration(&mut plane);
    unreachable!("the turn panics: {turn:?}")
}

/// A cell's frame, its release panicking with a file write in its ring.
fn panics_in_its_release(dir: &Path) {
    let mut driver = pinned(hold(dir));
    let _pipe = write_in_flight(&mut driver);
    let plane = Panics(Memory("the plane's memory"));
    let cell_loop = cell_loop(driver, PanicsAsDropped(StdClock::new()));
    let _ends = ends_on_panic();
    eprintln!("the write is in flight");
    cell_loop.release(plane);
    unreachable!("the loop's drop panics")
}

/// Runs `cell` in a child, this process's test `name` again: it panics where
/// `planted`, with a file write in its ring, and its process ends before
/// anything frees the memory the kernel is over.
fn assert_ends_before_it_frees(name: &str, planted: &str, cell: fn(&Path)) {
    if let Some(dir) = std::env::var_os(PANICKED_CELL) {
        return cell(Path::new(&dir));
    }
    let mut test = std::process::Command::new(std::env::current_exe().expect("this test"));
    test.args(["--exact", name, "--nocapture"]).env(PANICKED_CELL, fresh_dir("panicked"));
    test.stdout(Stdio::null()).stderr(Stdio::piped());
    let child = {
        let _alone = no_child_starts();
        test.spawn().expect("a child")
    };
    let ended = child.wait_with_output().expect("the child's end");
    let said = String::from_utf8_lossy(&ended.stderr);
    assert!(said.contains("the write is in flight"), "VACUOUS: {said}");
    assert!(said.contains(planted), "VACUOUS: {said}");
    assert!(!said.contains("the panic freed"), "memory the kernel is over was freed: {said}");
    assert!(said.contains("cell 3 ended the process"), "{said}");
    assert_eq!(ended.status.code(), Some(101), "{said}");
}

/// A panic in a cell's turn ends its process before the cell's frame drops
/// anything: the write in its ring is over memory the plane still owns.
#[test]
fn a_panicked_cells_memory_is_whole_until_its_process_has_ended() {
    const NAME: &str = "a_panicked_cells_memory_is_whole_until_its_process_has_ended";
    assert_ends_before_it_frees(NAME, "planted in the turn", panics_in_its_turn);
}

/// The release takes the plane by value, a deeper frame than the guard's: a
/// panic there, in the loop's drop, frees nothing of it.
#[test]
fn a_cells_memory_is_whole_where_its_release_panics() {
    const NAME: &str = "a_cells_memory_is_whole_where_its_release_panics";
    assert_ends_before_it_frees(NAME, "planted in the drop of the loop", panics_in_its_release);
}

const FRAME_BYTES: usize = 4 << 20;
const DEAD_OWNER: &str = "INF_OWNER_HOLD_DEAD_OWNER";

/// A frame's worth of bytes, on a boundary a direct descriptor takes.
fn frame(byte: u8) -> &'static mut [u8] {
    let room: &'static mut [u8] = Box::leak(vec![byte; FRAME_BYTES + 4096].into_boxed_slice());
    let from = room.as_ptr().align_offset(4096);
    &mut room[from..from + FRAME_BYTES]
}

fn direct(dir: &Path) -> std::fs::OpenOptions {
    use std::os::unix::fs::OpenOptionsExt;
    assert!(dir.is_dir());
    let mut options = std::fs::OpenOptions::new();
    options.read(true).write(true).create(true).custom_flags(libc::O_DIRECT);
    options
}

/// A node's life, as far as its writes go: both locks, the ring over the
/// directory, `frames` writes of a sparse file, and SIGKILL of itself as their
/// submit returns. A kill from outside comes too late to leave any. Every write reads the one
/// frame, so the kernel frees 4 MiB and not `frames` times that before it is dead.
fn dead_owner(dir: &Path, frames: usize) -> ! {
    let lock = File::options().write(true).open(dir.join("LOCK")).expect("LOCK");
    lock.try_lock().expect("the last owner is dead");
    let mut driver = pinned(hold(dir));
    let file = direct(dir).open(dir.join("frames")).expect("frames");
    let bytes: &'static [u8] = frame(0x5a);
    for at in 0..frames {
        driver.push(IoOp::LogWrite {
            fd: file.as_raw_fd(),
            offset: FileOffset::new((at * FRAME_BYTES) as u64).expect("a file offset"),
            // SAFETY: the bytes are leaked: they outlive the ring.
            data: unsafe { StableBytes::new(bytes) },
            token: CompletionToken::new(TokenClass::LogWrite, at as u32, 0),
            barrier: WriteBarrier::WriteThrough,
        });
    }
    let (mut reaped, mut pool) = (Vec::new(), BufferPool::new(4, 4096));
    driver.submit_and_reap(&mut pool, Wait::Poll, &mut reaped).expect("submit");
    // SAFETY: a signal to this process, which nothing handles.
    unsafe { libc::kill(libc::getpid(), libc::SIGKILL) };
    unreachable!("SIGKILL")
}

/// What a frame of the file reads as, without the page cache.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Read {
    Absent,
    Whole,
    /// Some of it: how much, and where it first differs.
    Torn(usize, usize),
}

fn read_frames(file: &File, frames: usize, into: &mut [u8]) -> Vec<Read> {
    use std::os::unix::fs::FileExt;
    let one = |at: usize, into: &mut [u8]| {
        file.read_exact_at(into, (at * FRAME_BYTES) as u64).expect("a frame");
        let landed = into.iter().filter(|&&byte| byte == 0x5a).count();
        match landed {
            0 => Read::Absent,
            FRAME_BYTES => Read::Whole,
            some => Read::Torn(some, into.iter().position(|&byte| byte == 0x5a).unwrap_or(0)),
        }
    };
    (0..frames).map(|at| one(at, into)).collect()
}

/// Whether the first and the last block of each frame hold a byte of it. Two
/// blocks a frame are read in a fraction of a write's time; the whole frames
/// take as long as the writes, which land under the read.
fn read_ends(file: &File, frames: usize, into: &mut [u8]) -> Vec<[bool; 2]> {
    use std::os::unix::fs::FileExt;
    let block = &mut into[..4096];
    let mut landed = |at: usize| {
        file.read_exact_at(block, at as u64).expect("a block");
        block.contains(&0x5a)
    };
    let last = FRAME_BYTES - 4096;
    (0..frames).map(|at| [0, last].map(|block| landed(at * FRAME_BYTES + block))).collect()
}

/// This device showed no late write, so the row says nothing: red, but for the
/// one word that names such a host. Written past libtest's capture.
fn vacuous(why: &str) {
    let skipped = std::env::var_os("INF_LATE_WRITE_VACUOUS").is_some_and(|set| set == "skip");
    assert!(skipped, "VACUOUS: {why}");
    let line = format!("SKIP: INF_LATE_WRITE_VACUOUS=skip, the late-write row: {why}\n");
    std::io::stderr().write_all(line.as_bytes()).expect("stderr");
}

/// The directory's lock is free only once nothing a killed owner's ring held
/// can land (ADR-0222 D1.2): a real ring, a real device, a real kill. Read with
/// `LOCK` alone (A, each frame's ends), with the directory too (B, the ends and
/// then whole), and 2 s later (C); B is C in every run. A run is engaged when a
/// frame's ends are absent at A and it is whole at C: 24 runs and more, to 120,
/// until 5 are, and fewer there is `VACUOUS`.
// nextest-long: 49 s
#[test]
fn nothing_of_a_killed_owners_ring_lands_once_the_directory_is_locked() {
    const NAME: &str = "nothing_of_a_killed_owners_ring_lands_once_the_directory_is_locked";
    const RUNS: usize = 24;
    const RUNS_MOST: usize = 120;
    const ENGAGED: usize = 5;
    /// Few: a dying process waits until its workers have handed each write to the drive, and so
    /// for all but the last of many. Which few outlive it moves with the CPU's clock and the
    /// drive's state: on one of 7 GB/s each of these read from 0 or 1 of 60 to 33 or 60.
    const FRAMES: [usize; 5] = [3, 1, 2, 4, 5];
    if let Ok(owner) = std::env::var(DEAD_OWNER) {
        let (frames, dir) = owner.split_once(':').expect("frames:dir");
        dead_owner(Path::new(dir), frames.parse().expect("frames"));
    }
    let dir = fresh_dir("killed");
    let on = file_system_of(&open_directory(&dir).expect("open")).expect("its type");
    if on == FileSystem::Tmpfs {
        return vacuous("no device is under a tmpfs scratch directory");
    }
    File::create(dir.join("LOCK")).expect("LOCK");
    let (into, test) = (frame(0), std::env::current_exe().expect("this test"));
    let (mut runs, mut engaged) = (0, 0);
    while runs < RUNS || engaged < ENGAGED {
        if runs == RUNS_MOST {
            return vacuous(&format!("this device showed {engaged} late writes in {runs} runs"));
        }
        let frames = FRAMES[runs % FRAMES.len()];
        let file = direct(&dir).open(dir.join("frames")).expect("frames");
        file.set_len(0).expect("empty");
        file.set_len((frames * FRAME_BYTES) as u64).expect("sparse");
        file.sync_all().expect("sync");
        let mut owner = std::process::Command::new(&test);
        owner.args(["--exact", NAME]).env(DEAD_OWNER, format!("{frames}:{}", dir.display()));
        owner.stdout(Stdio::null()).stderr(Stdio::piped());
        let child = {
            let _alone = no_child_starts();
            owner.spawn().expect("a child")
        };
        let died = child.wait_with_output().expect("the child's end");
        let signal = std::os::unix::process::ExitStatusExt::signal(&died.status);
        assert_eq!(signal, Some(libc::SIGKILL), "{}", String::from_utf8_lossy(&died.stderr));
        let lock = File::options().write(true).open(dir.join("LOCK")).expect("LOCK");
        lock.try_lock().expect("the owner is dead");
        let a = read_ends(&file, frames, into);
        assert!(freed_in_time(&dir), "the ring never gave the directory back");
        let b = (read_ends(&file, frames, into), read_frames(&file, frames, into));
        std::thread::sleep(Duration::from_secs(2));
        let c = (read_ends(&file, frames, into), read_frames(&file, frames, into));
        assert_eq!(b, c, "run {runs}, {frames} frames: a dead owner's write landed (B, C)");
        let late = a.iter().zip(&c.1).any(|(a, c)| *a == [false; 2] && *c == Read::Whole);
        engaged += usize::from(late);
        runs += 1;
    }
    println!("{engaged} of {runs} engaged");
}
