#![allow(
    clippy::disallowed_methods,
    clippy::disallowed_types,
    reason = "test-only: filesystem fixtures outside cell code (ADR-0144 D5)"
)]
//! File-op conformance (M2-S05, ADR-0013 D1): `LogWrite` + linked/standalone
//! fdatasync against real files, on every real backend — io_uring exercises
//! `IOSQE_IO_LINK` + cancellation, kqueue exercises the synchronous fallback
//! ordering. Same observable contract, asserted by the same suite (the
//! scripted-driver flavor lives in `inf-log/tests/group_commit_loop.rs`).

#![cfg(any(target_os = "macos", all(target_os = "linux", feature = "uring")))]

use std::ffi::CStr;
use std::fs::{File, OpenOptions};
use std::os::fd::{AsRawFd, IntoRawFd, RawFd};
use std::path::PathBuf;

use inf_alloc::BufferPool;
use inf_foundation::{DirFd, FileOffset, TierIoMode};
use inf_runtime::{
    BackendDriver, Completion, CompletionResult, CompletionToken, IoOp, StableBytes,
    StableBytesMut, StableName, TokenClass, Wait, WriteBarrier,
};

#[cfg(target_os = "macos")]
fn make_driver() -> impl BackendDriver {
    inf_runtime::KqueueDriver::new().expect("kqueue")
}

#[cfg(all(target_os = "linux", feature = "uring"))]
#[path = "support/uring_env.rs"]
mod uring_env;

#[cfg(all(target_os = "linux", feature = "uring"))]
fn make_driver() -> inf_runtime::UringDriver {
    let driver =
        inf_runtime::UringDriver::new(inf_runtime::RingEntries::of::<64>(), uring_env::config())
            .expect("io_uring");
    uring_env::assert_engaged(&driver.capabilities());
    driver
}

fn temp_file(tag: &str) -> PathBuf {
    std::env::temp_dir().join(format!("inf-runtime-fileops-{tag}-{}", std::process::id()))
}

fn wtoken(seq: u32) -> CompletionToken {
    CompletionToken::new(TokenClass::LogWrite, seq, 0)
}

fn ftoken(seq: u32) -> CompletionToken {
    CompletionToken::new(TokenClass::Fsync, seq, 0)
}

/// Reap until `want` completions arrived (bounded).
fn reap(driver: &mut impl BackendDriver, pool: &mut BufferPool, want: usize) -> Vec<Completion> {
    let mut out = Vec::new();
    for _ in 0..1000 {
        driver
            .submit_and_reap(
                pool,
                Wait::Park { timeout: Some(std::time::Duration::from_millis(5)) },
                &mut out,
            )
            .expect("submit");
        if out.len() >= want {
            return out;
        }
    }
    panic!("expected {want} completions, got {}: {out:?}", out.len());
}

#[test]
fn log_write_with_linked_fsync_orders_write_before_sync() {
    let path = temp_file("linked");
    let file =
        OpenOptions::new().read(true).write(true).create(true).truncate(true).open(&path).unwrap();
    file.set_len(64 << 10).unwrap();
    let fd = file.into_raw_fd();

    let mut driver = make_driver();
    let mut pool = BufferPool::new(4, 1024);
    let frame = b"IFR1-test-frame-bytes-0123456789".to_vec();
    // SAFETY: `frame` outlives the reap loop below; the op is terminal
    // before this function returns.
    let data = unsafe { StableBytes::new(&frame) };
    driver.push(IoOp::LogWrite {
        fd,
        offset: FileOffset::from_u32_bytes(4096),
        data,
        token: wtoken(1),
        barrier: WriteBarrier::LinkedFsync { fsync_token: ftoken(1) },
    });

    let out = reap(&mut driver, &mut pool, 2);
    assert!(matches!(
        (&out[0].result, out[0].token.class()),
        (CompletionResult::LogWritten, TokenClass::LogWrite)
    ));
    assert!(
        matches!(
            (&out[1].result, out[1].token.class()),
            (CompletionResult::Synced, TokenClass::Fsync)
        ),
        "the linked fdatasync completes after — never before — its write: {out:?}"
    );

    let written = std::fs::read(&path).unwrap();
    assert_eq!(&written[4096..4096 + frame.len()], &frame[..]);
    drop(frame);
    // SAFETY: fd came from into_raw_fd above; closing it exactly once.
    unsafe { libc::close(fd) };
    std::fs::remove_file(&path).ok();
}

#[test]
fn failed_write_cancels_the_linked_fsync() {
    let path = temp_file("failw");
    std::fs::write(&path, b"ro").unwrap();
    // Read-only fd: the write must fail, and the linked fsync with it.
    let fd = OpenOptions::new().read(true).open(&path).unwrap().into_raw_fd();

    let mut driver = make_driver();
    let mut pool = BufferPool::new(4, 1024);
    let frame = b"never lands".to_vec();
    // SAFETY: `frame` outlives the reap loop; the op is terminal before return.
    let data = unsafe { StableBytes::new(&frame) };
    driver.push(IoOp::LogWrite {
        fd,
        offset: FileOffset::from_u32_bytes(0),
        data,
        token: wtoken(2),
        barrier: WriteBarrier::LinkedFsync { fsync_token: ftoken(2) },
    });

    let out = reap(&mut driver, &mut pool, 2);
    match (&out[0].result, out[0].token.class()) {
        (CompletionResult::Error { errno, .. }, TokenClass::LogWrite) => {
            assert_eq!(*errno, libc::EBADF, "write on a read-only fd");
        }
        other => panic!("expected the write error first, got {other:?}"),
    }
    match (&out[1].result, out[1].token.class()) {
        (CompletionResult::Error { errno, .. }, TokenClass::Fsync) => {
            assert_eq!(*errno, libc::ECANCELED, "no sync-past-failed-write (ADR-0013 D1)");
        }
        other => panic!("expected the cancelled fsync second, got {other:?}"),
    }

    // SAFETY: fd came from into_raw_fd above; closing it exactly once.
    unsafe { libc::close(fd) };
    std::fs::remove_file(&path).ok();
}

#[test]
fn standalone_fdatasync_and_sequential_offsets() {
    let path = temp_file("seq");
    let file =
        OpenOptions::new().read(true).write(true).create(true).truncate(true).open(&path).unwrap();
    file.set_len(64 << 10).unwrap();
    let fd = file.into_raw_fd();

    let mut driver = make_driver();
    let mut pool = BufferPool::new(4, 1024);
    // One frame in flight at a time (the staging-lease discipline), offsets
    // append-ordered — the LOG step's exact shape.
    let frames: Vec<Vec<u8>> = (0..4u8).map(|i| vec![b'a' + i; 100]).collect();
    let mut offset = 0u64;
    for (i, frame) in frames.iter().enumerate() {
        // SAFETY: `frame` outlives its op's terminal completion (reaped
        // before the next push).
        let data = unsafe { StableBytes::new(frame) };
        driver.push(IoOp::LogWrite {
            fd,
            offset: FileOffset::new(offset).expect("test positions are addressable"),
            data,
            token: wtoken(10 + i as u32),
            barrier: WriteBarrier::None,
        });
        let out = reap(&mut driver, &mut pool, 1);
        assert!(matches!(out[0].result, CompletionResult::LogWritten));
        offset += frame.len() as u64;
    }
    driver.push(IoOp::Fdatasync { fd, token: ftoken(99) });
    let out = reap(&mut driver, &mut pool, 1);
    assert!(matches!(out[0].result, CompletionResult::Synced));

    let written = std::fs::read(&path).unwrap();
    for (i, frame) in frames.iter().enumerate() {
        let at = i * 100;
        assert_eq!(&written[at..at + 100], &frame[..], "frame {i} at its reserved offset");
    }
    // SAFETY: fd came from into_raw_fd above; closing it exactly once.
    unsafe { libc::close(fd) };
    std::fs::remove_file(&path).ok();
}

/// A write-through `LogWrite` (M4.5-S34, ADR-0086 D1): `RWF_DSYNC` on an
/// `O_DIRECT` fd from a 4 KiB-aligned source completes `LogWritten` alone
/// — no `Synced` follows — and the bytes are on the file. kqueue executes
/// the same contract as write + fsync. Skips where the filesystem refuses
/// `O_DIRECT` (typed, never a silent fallback).
#[test]
fn write_through_completes_alone_and_lands() {
    let path = std::env::var_os("CARGO_TARGET_TMPDIR")
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir)
        .join(format!("inf-runtime-fileops-through-{}", std::process::id()));
    let mut options = OpenOptions::new();
    options.read(true).write(true).create(true).truncate(true);
    #[cfg(target_os = "linux")]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_DIRECT);
    }
    let file = match options.open(&path) {
        Ok(file) => file,
        Err(err) => {
            eprintln!("skipping: O_DIRECT open refused: {err}");
            return;
        }
    };
    // Pre-written extents (ADR-0086 D4): zero two blocks first so the
    // write-through write is an overwrite of allocated, written storage.
    let mut window = inf_alloc::AlignedBox::new(8192);
    {
        use std::os::unix::fs::FileExt;
        file.write_all_at(window.bytes(), 0).expect("pre-zero");
        file.sync_data().expect("commit the mapping");
    }
    window.bytes_mut()[..32].copy_from_slice(b"IFR3-write-through-frame-bytes!!");
    let fd = file.into_raw_fd();

    let mut driver = make_driver();
    let mut pool = BufferPool::new(4, 1024);
    // SAFETY: `window` outlives the reap loop below; the op is terminal
    // before this function returns.
    let data = unsafe { StableBytes::new(&window.bytes()[..4096]) };
    driver.push(IoOp::LogWrite {
        fd,
        offset: FileOffset::from_u32_bytes(4096),
        data,
        token: wtoken(7),
        barrier: WriteBarrier::WriteThrough,
    });
    let out = reap(&mut driver, &mut pool, 1);
    assert_eq!(out.len(), 1, "write-through is one completion: {out:?}");
    assert!(
        matches!(
            (&out[0].result, out[0].token.class()),
            (CompletionResult::LogWritten, TokenClass::LogWrite)
        ),
        "{out:?}"
    );
    // Nothing else arrives: no Synced rides a write-through frame.
    let mut extra = Vec::new();
    driver
        .submit_and_reap(
            &mut pool,
            Wait::Park { timeout: Some(std::time::Duration::from_millis(20)) },
            &mut extra,
        )
        .expect("submit");
    assert!(extra.is_empty(), "unexpected completions: {extra:?}");

    let written = std::fs::read(&path).unwrap();
    assert_eq!(&written[4096..4096 + 32], b"IFR3-write-through-frame-bytes!!");
    assert!(written[4096 + 32..8192].iter().all(|&b| b == 0));
    drop(window);
    // SAFETY: fd came from into_raw_fd above; closing it exactly once.
    unsafe { libc::close(fd) };
    std::fs::remove_file(&path).ok();
}

/// A directory of the test's own, open as a namespace holds its `cold/`, and
/// the driver that works in it.
struct Cold<D: BackendDriver> {
    path: PathBuf,
    dir: File,
    driver: D,
    pool: BufferPool,
}

fn cold(tag: &str) -> Cold<impl BackendDriver> {
    let path = temp_file(tag);
    std::fs::remove_dir_all(&path).ok();
    std::fs::create_dir(&path).expect("cold/");
    let dir = File::open(&path).expect("its descriptor");
    Cold { path, dir, driver: make_driver(), pool: BufferPool::new(4, 1024) }
}

impl<D: BackendDriver> Cold<D> {
    fn dir(&self) -> DirFd {
        DirFd::new(self.dir.as_raw_fd())
    }

    /// Pushes one op and reaps its one completion, whose token must be its own.
    fn one(&mut self, token: CompletionToken, op: IoOp) -> CompletionResult {
        self.driver.push(op);
        let mut out = reap(&mut self.driver, &mut self.pool, 1);
        assert_eq!(out.len(), 1, "one completion an op: {out:?}");
        let done = out.remove(0);
        assert_eq!(done.token, token);
        done.result
    }

    fn create(&mut self, name: &'static CStr, mode: TierIoMode) -> CompletionResult {
        let token = CompletionToken::new(TokenClass::TierCreate, 3, 7);
        // SAFETY: the name is static.
        let name = unsafe { StableName::new(name) };
        self.one(token, IoOp::TierCreate { dir: self.dir(), name, mode, token })
    }

    fn open(&mut self, name: &'static CStr, mode: TierIoMode) -> CompletionResult {
        let token = CompletionToken::new(TokenClass::TierOpen, 4, 9);
        // SAFETY: the name is static.
        let name = unsafe { StableName::new(name) };
        self.one(token, IoOp::TierOpen { dir: self.dir(), name, mode, token })
    }

    fn sync(&mut self, fd: DirFd) -> CompletionResult {
        let token = CompletionToken::new(TokenClass::DirSync, 5, 11);
        self.one(token, IoOp::DirSync { fd, token })
    }

    fn write(&mut self, fd: RawFd, bytes: &[u8]) -> CompletionResult {
        // SAFETY: `one` reaps the op's completion while `bytes` is borrowed.
        let data = unsafe { StableBytes::new(bytes) };
        let (offset, token) = (FileOffset::from_u32_bytes(0), wtoken(1));
        let barrier = WriteBarrier::None;
        self.one(token, IoOp::LogWrite { fd, offset, data, token, barrier })
    }

    fn close(&mut self, fd: RawFd) {
        let token = CompletionToken::new(TokenClass::TierClose, 6, 13);
        let closed = self.one(token, IoOp::Close { fd, token });
        assert!(matches!(closed, CompletionResult::Closed), "{closed:?}");
    }
}

fn descriptor(result: CompletionResult) -> RawFd {
    let CompletionResult::TierOpened { fd } = result else { panic!("no descriptor: {result:?}") };
    fd
}

fn refusal(result: CompletionResult) -> i32 {
    let CompletionResult::Error { errno, buf: None } = result else {
        panic!("a refusal holds no buffer: {result:?}")
    };
    errno
}

/// The status flags and the close-on-exec mark of a descriptor the test owns.
fn flags_of(fd: RawFd) -> (i32, bool) {
    // SAFETY: plain queries of a live descriptor.
    let (status, own) = unsafe { (libc::fcntl(fd, libc::F_GETFL), libc::fcntl(fd, libc::F_GETFD)) };
    assert!(status >= 0 && own >= 0, "a live descriptor");
    (status, own & libc::FD_CLOEXEC != 0)
}

/// A create makes the file it names in its directory and answers a descriptor
/// that writes and reads; a second create of the name is refused and leaves
/// what the first wrote; the open's descriptor reads it and writes nothing.
/// Each ends by one `Close`.
#[test]
fn a_created_file_is_written_refused_twice_and_read_by_its_open() {
    let mut cold = cold("create-open");
    let written = descriptor(cold.create(c"blob-000001.iblob", TierIoMode::Buffered));
    assert!(cold.path.join("blob-000001.iblob").is_file(), "the name is in its directory");
    let (status, cloexec) = flags_of(written);
    assert_eq!(status & libc::O_ACCMODE, libc::O_RDWR);
    assert!(cloexec, "no child of the node inherits it");
    let bytes = [0x5A_u8; 512];
    assert!(matches!(cold.write(written, &bytes), CompletionResult::LogWritten));
    let again = cold.create(c"blob-000001.iblob", TierIoMode::Buffered);
    assert_eq!(refusal(again), libc::EEXIST);

    let read = descriptor(cold.open(c"blob-000001.iblob", TierIoMode::Buffered));
    assert_ne!(read, written, "a descriptor an open");
    let (status, cloexec) = flags_of(read);
    assert_eq!(status & libc::O_ACCMODE, libc::O_RDONLY);
    assert!(cloexec);
    let mut back = [0_u8; 512];
    let token = CompletionToken::new(TokenClass::TierRead, 1, 0);
    // SAFETY: `one` reaps the op's completion before `back` is read.
    let buf = unsafe { StableBytesMut::new(&mut back) };
    let offset = FileOffset::from_u32_bytes(0);
    let filled = cold.one(token, IoOp::TierRead { fd: read, offset, buf, token });
    assert!(matches!(filled, CompletionResult::TierRead), "{filled:?}");
    assert_eq!(back, bytes, "the refused create changed nothing");
    assert_eq!(refusal(cold.write(read, &bytes)), libc::EBADF, "an open serves reads alone");
    cold.close(read);
    cold.close(written);
    std::fs::remove_dir_all(&cold.path).ok();
}

/// An open answers the kernel's number for a name that is not there and for a
/// directory that is none, and makes no file; a create in no directory makes
/// none either.
#[test]
fn an_open_of_nothing_answers_its_number_and_makes_no_file() {
    let mut cold = cold("absent");
    let absent = cold.open(c"tier-0000000000000001.itier", TierIoMode::Buffered);
    assert_eq!(refusal(absent), libc::ENOENT);
    let file = File::create(cold.path.join("a-file")).expect("file");
    let directory = std::mem::replace(&mut cold.dir, file);
    let under_a_file = cold.create(c"blob-000001.iblob", TierIoMode::Buffered);
    assert_eq!(refusal(under_a_file), libc::ENOTDIR);
    drop(directory);
    let names: Vec<_> = std::fs::read_dir(&cold.path).expect("listing").collect();
    assert_eq!(names.len(), 1, "the test's own file alone: {names:?}");
    std::fs::remove_dir_all(&cold.path).ok();
}

/// A directory's sync answers `Synced` on its own token, after a create in it,
/// and the kernel's number where the descriptor takes none.
#[test]
fn a_directory_sync_answers_on_its_own_token() {
    let mut cold = cold("dir-sync");
    let made = descriptor(cold.create(c"blob-000001.iblob", TierIoMode::Buffered));
    let dir = cold.dir();
    let synced = cold.sync(dir);
    assert!(matches!(synced, CompletionResult::Synced), "{synced:?}");
    // SAFETY: a pipe's two ends, closed below.
    let ends = unsafe {
        let mut ends = [0; 2];
        assert_eq!(libc::pipe(ends.as_mut_ptr()), 0);
        ends
    };
    // Linux finds no sync on a pipe; `F_FULLFSYNC` takes a file's descriptor alone.
    let number = if cfg!(target_os = "macos") { libc::EBADF } else { libc::EINVAL };
    assert_eq!(refusal(cold.sync(DirFd::new(ends[0]))), number, "a pipe has no sync");
    for end in ends {
        // SAFETY: the test's own descriptor, closed once.
        unsafe { libc::close(end) };
    }
    cold.close(made);
    std::fs::remove_dir_all(&cold.path).ok();
}

/// Operations of one kind sent in one turn are each carried out on what each
/// names: two directories take a file of one name apiece, the two opens read
/// their own, and of two syncs the one a pipe refuses is the pipe's.
#[test]
fn two_of_a_kind_in_one_turn_keep_their_own_directory() {
    let (mut cold, other) = (cold("two-a"), cold("two-b"));
    let dirs = [cold.dir(), other.dir()];
    let of = |class, slot| CompletionToken::new(class, slot, 0);
    // SAFETY: the name is static.
    let name = unsafe { StableName::new(c"blob-000001.iblob") };
    let mode = TierIoMode::Buffered;
    let mut both = |ops: [IoOp; 2]| {
        ops.into_iter().for_each(|op| cold.driver.push(op));
        let mut out = reap(&mut cold.driver, &mut cold.pool, 2);
        out.sort_by_key(|done| done.token.slot());
        let slots: Vec<u32> = out.iter().map(|done| done.token.slot()).collect();
        assert_eq!(slots, [0, 1], "each answers once");
        out.into_iter().map(|done| done.result).collect::<Vec<_>>()
    };
    let create = |slot| {
        let token = of(TokenClass::TierCreate, slot);
        IoOp::TierCreate { dir: dirs[slot as usize], name, mode, token }
    };
    let made: Vec<RawFd> = both([create(0), create(1)]).into_iter().map(descriptor).collect();
    std::fs::write(cold.path.join("blob-000001.iblob"), b"a").expect("a's");
    std::fs::write(other.path.join("blob-000001.iblob"), b"b").expect("b's");
    let open = |slot| {
        let token = of(TokenClass::TierOpen, slot);
        IoOp::TierOpen { dir: dirs[slot as usize], name, mode, token }
    };
    let read: Vec<RawFd> = both([open(0), open(1)]).into_iter().map(descriptor).collect();
    for fds in [&made, &read] {
        for (fd, bytes) in fds.iter().zip([b"a", b"b"]) {
            let mut back = [0_u8; 1];
            // SAFETY: a read of a live descriptor into a local of its length.
            assert_eq!(unsafe { libc::pread(*fd, back.as_mut_ptr().cast(), 1, 0) }, 1);
            assert_eq!(&back, bytes, "its own directory's file");
        }
    }
    // SAFETY: a pipe's two ends, closed below.
    let ends = unsafe {
        let mut ends = [0; 2];
        assert_eq!(libc::pipe(ends.as_mut_ptr()), 0);
        ends
    };
    let full: fn(RawFd, CompletionToken) -> IoOp =
        |fd, token| IoOp::DirSync { fd: DirFd::new(fd), token };
    for sync in [full, |fd, token| IoOp::Fdatasync { fd, token }] {
        let token = |slot| of(TokenClass::DirSync, slot);
        let mut ended = both([sync(ends[0], token(0)), sync(other.dir.as_raw_fd(), token(1))]);
        assert!(matches!(ended.remove(1), CompletionResult::Synced), "the directory's");
        refusal(ended.remove(0));
    }
    for fd in made.into_iter().chain(read).chain(ends) {
        // SAFETY: the test's own descriptor, closed once.
        assert_eq!(unsafe { libc::close(fd) }, 0);
    }
    for path in [&cold.path, &other.path] {
        std::fs::remove_dir_all(path).ok();
    }
}

/// `Direct` reaches the descriptor of a create and of an open, or the create is
/// refused; it is never served buffered. The file system under the test decides
/// which, and one that refuses has made the name first, which the op's text
/// leaves to whoever chose it.
#[test]
fn a_direct_mode_is_the_descriptors_or_a_refusal() {
    let mut cold = cold("direct");
    let made = cold.create(c"blob-000001.iblob", TierIoMode::Direct);
    #[cfg(target_os = "linux")]
    match made {
        CompletionResult::TierOpened { fd } => {
            assert_ne!(flags_of(fd).0 & libc::O_DIRECT, 0, "the writer's");
            let read = descriptor(cold.open(c"blob-000001.iblob", TierIoMode::Direct));
            assert_ne!(flags_of(read).0 & libc::O_DIRECT, 0, "the reader's");
            let plain = descriptor(cold.open(c"blob-000001.iblob", TierIoMode::Buffered));
            assert_eq!(flags_of(plain).0 & libc::O_DIRECT, 0, "and no other's");
            for fd in [fd, read, plain] {
                cold.close(fd);
            }
        }
        refused => {
            assert_eq!(refusal(refused), libc::EINVAL);
            assert!(cold.path.join("blob-000001.iblob").is_file(), "its name was made");
        }
    }
    #[cfg(target_os = "macos")]
    {
        assert_eq!(refusal(made), libc::ENOTSUP);
        assert!(!cold.path.join("blob-000001.iblob").exists(), "refused before any call");
        let open = cold.open(c"blob-000001.iblob", TierIoMode::Direct);
        assert_eq!(refusal(open), libc::ENOTSUP);
    }
    std::fs::remove_dir_all(&cold.path).ok();
}

/// More of them in one turn than the submission queue holds, and than the
/// completion queue does: each answers once, on its own token, every create has
/// a descriptor of its own, and none waits on the kernel's overflow list
/// (ADR-0179 A1.1).
#[cfg(all(target_os = "linux", feature = "uring"))]
#[test]
fn a_turn_past_the_queues_loses_no_descriptor() {
    const EACH: u32 = 200;
    let path = temp_file("past-the-queues");
    std::fs::remove_dir_all(&path).ok();
    std::fs::create_dir(&path).expect("cold/");
    let dir = File::open(&path).expect("its descriptor");
    let names: Vec<std::ffi::CString> = (0..EACH)
        .map(|id| std::ffi::CString::new(format!("blob-{id:06}.iblob")).expect("a name"))
        .collect();
    let mut driver = make_driver();
    let mut pool = BufferPool::new(4, 1024);
    for (id, name) in (0..EACH).zip(&names) {
        let token = CompletionToken::new(TokenClass::TierCreate, id, 0);
        // SAFETY: `names` outlives the ring's last completion below.
        let name = unsafe { StableName::new(name) };
        let mode = TierIoMode::Buffered;
        driver.push(IoOp::TierCreate { dir: DirFd::new(dir.as_raw_fd()), name, mode, token });
        let token = CompletionToken::new(TokenClass::DirSync, id, 0);
        driver.push(IoOp::DirSync { fd: DirFd::new(dir.as_raw_fd()), token });
    }
    let out = reap(&mut driver, &mut pool, 2 * EACH as usize);
    assert_eq!(out.len(), 2 * EACH as usize);
    let mut creates = std::collections::BTreeMap::new();
    let mut syncs = std::collections::BTreeSet::new();
    for done in out {
        match done.result {
            CompletionResult::TierOpened { fd } => {
                assert_eq!(done.token.class(), TokenClass::TierCreate);
                assert!(creates.insert(done.token.slot(), fd).is_none(), "answered once");
            }
            CompletionResult::Synced => {
                assert_eq!(done.token.class(), TokenClass::DirSync);
                assert!(syncs.insert(done.token.slot()), "answered once");
            }
            other => panic!("{:?} ended as {other:?}", done.token),
        }
    }
    assert_eq!((creates.len(), syncs.len()), (EACH as usize, EACH as usize));
    let descriptors: std::collections::BTreeSet<RawFd> = creates.values().copied().collect();
    assert_eq!(descriptors.len(), EACH as usize, "a descriptor a create");
    assert_eq!(driver.uring_cq_overflowed(), 0, "each enter starts with an empty queue");
    for (id, fd) in creates {
        driver.push(IoOp::Close { fd, token: CompletionToken::new(TokenClass::TierClose, id, 0) });
    }
    let closed = reap(&mut driver, &mut pool, EACH as usize);
    assert!(closed.iter().all(|done| matches!(done.result, CompletionResult::Closed)));
    std::fs::remove_dir_all(&path).ok();
}
