//! One cell's driver over a disk with one `cold/` directory: the harness of
//! the tests of `TierOpen`, `TierCreate` and `DirSync` through the simulated
//! driver (ADR-0255 D7), and of their crash rows.

use std::ffi::CStr;
use std::os::fd::RawFd;
use std::path::{Path, PathBuf};
use std::rc::Rc;

use inf_alloc::BufferPool;
use inf_foundation::time::{Nanos, VirtualClock};
use inf_foundation::{DirFd, FileOffset, TierIoMode};
use inf_log::fs::sim::{SimDiskConfig, SimFile, StallConfig};
use inf_log::fs::{SegmentDir, SegmentFs};
use inf_runtime::{
    BackendDriver, Completion, CompletionResult, CompletionToken, IoOp, StableBytes, StableName,
    TokenClass, Wait, WriteBarrier,
};
use inf_server::SimDisk;
use inf_sim::net::{CellNet, Plant, SimDriver};

/// The device's service times: a create's, and a sync's.
pub const CREATE_NS: u64 = 8_000;
pub const SYNC_NS: u64 = 100_000;

/// A device on which each operation waits for its own time.
pub const fn device() -> StallConfig {
    StallConfig {
        base_ns: SYNC_NS,
        write_base_ns: CREATE_NS,
        read_bytes_per_s: 1 << 30,
        ..StallConfig::instant()
    }
}

/// One frame of a file's bytes, aligned as `Direct` wants its length.
static FRAME: [u8; 4096] = [0xA5; 4096];

pub struct Cold {
    pub disk: SimDisk,
    /// The namespace's own handle; its descriptor's number outlives it.
    directory: Option<SegmentDir<SimFile>>,
    pub dir: DirFd,
    pub path: PathBuf,
    clock: Rc<VirtualClock>,
    pub driver: SimDriver,
    pool: BufferPool,
}

impl Cold {
    /// Over a device with those service times, or over one with none.
    pub fn new(stall: Option<StallConfig>, plant: Plant) -> Cold {
        let disk = match stall {
            Some(stall) => SimDisk::with_stall(SimDiskConfig::default(), stall, 7),
            None => SimDisk::new(),
        };
        let path = Path::new("shard-0/ns-1/cold").to_path_buf();
        disk.create_dir_all(&path).expect("cold");
        let directory = disk.open_dir(&path).expect("its descriptor");
        let dir = directory.dir_fd().expect("sim fd");
        let clock = Rc::new(VirtualClock::new(Nanos(1)));
        let net = CellNet::new(0, 1, plant);
        let driver = SimDriver::with_disk_stall(net, disk.clone(), Rc::clone(&clock));
        let pool = BufferPool::new(4, 1024);
        Cold { disk, directory: Some(directory), dir, path, clock, driver, pool }
    }

    /// The path of `name` in the directory.
    pub fn at(&self, name: &str) -> PathBuf {
        self.path.join(name)
    }

    /// A disk that keeps every directory's sync in its queue until it is told
    /// otherwise.
    pub fn hold_syncs(&self, held: bool) {
        self.disk.hold_directory_syncs(held.then_some(|path| path.ends_with("cold")));
    }

    /// Closes the directory, as a namespace's end does.
    pub fn close_directory(&mut self) {
        drop(self.directory.take().expect("open until now"));
    }

    pub fn push_create(&mut self, name: &'static CStr, slot: u32) {
        let token = CompletionToken::new(TokenClass::TierCreate, slot, 1);
        // SAFETY: the name is static.
        let name = unsafe { StableName::new(name) };
        let (dir, mode) = (self.dir, TierIoMode::Direct);
        self.driver.push(IoOp::TierCreate { dir, name, mode, token });
    }

    pub fn push_open(&mut self, name: &'static CStr, slot: u32) {
        let token = CompletionToken::new(TokenClass::TierOpen, slot, 1);
        // SAFETY: the name is static.
        let name = unsafe { StableName::new(name) };
        let (dir, mode) = (self.dir, TierIoMode::Direct);
        self.driver.push(IoOp::TierOpen { dir, name, mode, token });
    }

    pub fn push_sync(&mut self, slot: u32) {
        let token = CompletionToken::new(TokenClass::DirSync, slot, 1);
        self.driver.push(IoOp::DirSync { fd: self.dir, token });
    }

    /// The completions of one turn.
    pub fn reap(&mut self) -> Vec<Completion> {
        let mut out = Vec::new();
        self.driver.submit_and_reap(&mut self.pool, Wait::Poll, &mut out).expect("submit");
        out
    }

    /// The completions of a turn `ns` later.
    pub fn after(&mut self, ns: u64) -> Vec<Completion> {
        self.clock.advance(Nanos(ns));
        self.reap()
    }

    /// The one completion of what is pushed, whenever the device ends it.
    pub fn end(&mut self) -> CompletionResult {
        let mut done = self.reap();
        done.extend(self.after(4 * SYNC_NS));
        assert_eq!(done.len(), 1, "one completion an op: {done:?}");
        done.remove(0).result
    }

    /// The descriptor of a create that ends well.
    pub fn create(&mut self, name: &'static CStr) -> RawFd {
        self.push_create(name, 1);
        opened(self.end())
    }

    /// The descriptor of an open that ends well.
    pub fn open(&mut self, name: &'static CStr) -> RawFd {
        self.push_open(name, 1);
        opened(self.end())
    }

    pub fn sync(&mut self) -> CompletionResult {
        self.push_sync(1);
        self.end()
    }

    /// Pushes the close of `fd` under `class`.
    pub fn push_close(&mut self, fd: RawFd, class: TokenClass, slot: u32) {
        self.driver.push(IoOp::Close { fd, token: CompletionToken::new(class, slot, 1) });
    }

    pub fn close(&mut self, fd: RawFd) -> CompletionResult {
        let token = CompletionToken::new(TokenClass::TierClose, 1, 1);
        self.driver.push(IoOp::Close { fd, token });
        self.end()
    }

    /// The first frame of `fd`'s file, written through: durable where its
    /// name is.
    pub fn write(&mut self, fd: RawFd) -> CompletionResult {
        // SAFETY: the bytes are static.
        let data = unsafe { StableBytes::new(&FRAME) };
        let token = CompletionToken::new(TokenClass::TierFlushWrite, 1, 1);
        let offset = FileOffset::from_u32_bytes(0);
        let barrier = WriteBarrier::WriteThrough;
        self.driver.push(IoOp::LogWrite { fd, offset, data, token, barrier });
        self.end()
    }

    /// Whether `name` stands in the running node's view.
    pub fn stands(&self, name: &str) -> bool {
        self.disk.contents(&self.at(name)).is_some()
    }

    /// Takes `name` out of the directory, as its owner's reclaim does.
    #[allow(clippy::disallowed_methods, reason = "test-only: the test owns the name")]
    pub fn unlink(&self, name: &str) {
        self.disk.remove_file(&self.at(name)).expect("unlinked");
    }

    /// How many of 32 power cuts now leave `name`, its frame whole where the
    /// file has one.
    pub fn cuts_that_keep(&self, name: &str) -> usize {
        let path = self.at(name);
        let kept = (0..CUTS).filter_map(|seed| self.disk.cut_copy(seed).contents(&path));
        kept.inspect(|bytes| assert!(bytes.is_empty() || bytes[..] == FRAME)).count()
    }
}

/// Every cut of [`Cold::cuts_that_keep`].
pub const CUTS: u64 = 32;
pub const EVERY_CUT: usize = CUTS as usize;

pub fn opened(result: CompletionResult) -> RawFd {
    let CompletionResult::TierOpened { fd } = result else { panic!("no descriptor: {result:?}") };
    fd
}

pub fn refused(result: CompletionResult) -> i32 {
    let CompletionResult::Error { errno, buf: None } = result else {
        panic!("a refusal holds no buffer: {result:?}")
    };
    errno
}
