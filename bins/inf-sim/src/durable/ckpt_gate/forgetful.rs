//! A checkpoint directory that refuses, and one that forgets; and a shard
//! directory that forgets a MANIFEST's rename, or its staged bytes.
//!
//! A failed directory barrier is not asked again: the device may mark what it
//! failed to write clean, so the next answer proves nothing about it. Before
//! the `.ick`'s name is durable such a failure abandons the attempt, which
//! hands back what began it; a directory that cannot be opened asked no
//! barrier, so the image stays (ADR-0221 D4). The fault is a file system of
//! this leg's own over [`SimDisk`]: armed, it refuses the checkpoint
//! directory's open, its barrier or an `.ick`'s rename, and the names a failed
//! barrier owed leave the image after the cut, unless a later rename made them
//! again. Behind the gate the same holds of `MANIFEST.new`'s bytes and of its
//! rename: a failed barrier is followed by a new staging, a new rename and a
//! new barrier, and what it owed leaves the image after the cut. [`SimDisk`]
//! itself forgets nothing.

use std::cell::RefCell;
use std::io;
use std::os::fd::RawFd;
use std::sync::Arc;

use inf_alloc::BufferPool;
use inf_foundation::CellId;
use inf_log::fs::sim::SimFile;
use inf_log::fs::{OpenedDir, SegmentFile, SegmentFs, TierIoMode};
use inf_runtime::{CellLoop, LoopConfig};
use inf_server::{FinalClose, ServerPlane};
use inf_store::{KeyspaceSeed, StoreConfig};

use crate::durable::{
    SimDriver, SimLoop, durable_config, encode, node_hasher, node_info, reply_len,
};
use crate::net::{CellNet, listener_fd};

use super::*;

/// What the next operations on the checkpoint directory meet.
#[derive(Default)]
pub(super) struct Faults {
    refuse_opens: u32,
    fail_barriers: u32,
    refuse_renames: u32,
    /// The shard directory's barriers over a renamed MANIFEST.
    fail_shard_barriers: u32,
    /// `MANIFEST.new`'s own barriers.
    fail_stage_syncs: u32,
    /// Every creation of a log segment answers this errno.
    refuse_segments: Option<i32>,
    /// This directory's barriers are kept in the device's queue: each is
    /// asked of a file of [`HELD`] instead, whose syncs the leg's hold names,
    /// so the directory's names stay its own to lose.
    pub(super) hold_dir: Option<&'static str>,
    held: u32,
    /// `.ick` names no barrier of the directory has been asked over.
    owed: BTreeSet<PathBuf>,
    /// Those a failed barrier was asked over: the cut takes them.
    forgotten: BTreeSet<PathBuf>,
    /// The MANIFEST in place before a rename no barrier has been asked over.
    replaced: Option<Vec<u8>>,
    /// The same of a rename a failed barrier was asked over, and none since:
    /// the cut brings it back.
    forgotten_manifest: Option<Vec<u8>>,
    /// Every staged MANIFEST whose own barrier failed, held open: the cut takes
    /// the bytes of the file, under whatever name its rename left it or lost it.
    unsynced: Vec<SimFile>,
}

#[derive(Clone)]
pub(super) struct ForgetfulDirFs {
    pub(super) disk: SimDisk,
    faults: Rc<RefCell<Faults>>,
}

fn is_ckpt_dir(path: &Path) -> bool {
    path.file_name().is_some_and(|name| name == "ckpt")
}

fn is_ick(path: &Path) -> bool {
    path.extension().is_some_and(|ext| ext == "ick")
}

/// The shard's directory, whose barrier makes a MANIFEST's rename durable.
const SHARD: &str = "node/shard-0";

fn is_staged_manifest(path: &Path) -> bool {
    path.file_name().is_some_and(|name| name == inf_log::manifest::MANIFEST_STAGING_FILE)
}

/// The directory, beside the node's, of the files held barriers are asked of.
const HELD: &str = "held";

pub(super) fn is_held_dir(path: &Path) -> bool {
    path.starts_with(HELD)
}

/// A refused draw on one of [`Faults`]'s counts.
fn taken(count: &mut u32) -> bool {
    let armed = *count > 0;
    *count = count.saturating_sub(1);
    armed
}

impl ForgetfulDirFs {
    fn new(disk: SimDisk) -> ForgetfulDirFs {
        ForgetfulDirFs { disk, faults: Rc::default() }
    }

    pub(super) fn arm(&self, set: impl FnOnce(&mut Faults)) {
        set(&mut self.faults.borrow_mut());
    }

    /// What is armed and has not fired.
    fn armed(&self) -> u32 {
        let faults = self.faults.borrow();
        let ahead = faults.refuse_opens + faults.fail_barriers + faults.refuse_renames;
        ahead + faults.fail_shard_barriers + faults.fail_stage_syncs
    }

    /// Nothing armed is left to fire.
    fn spent(&self) -> bool {
        self.armed() == 0
    }

    /// A log segment's creation, refused where it is armed to be.
    fn segment(&self) -> io::Result<()> {
        let refused = self.faults.borrow().refuse_segments;
        refused.map_or(Ok(()), |errno| Err(io::Error::from_raw_os_error(errno)))
    }

    /// The cut's own part: the names a failed barrier owed, gone.
    fn forget(&self) {
        let forgotten = std::mem::take(&mut self.faults.borrow_mut().forgotten);
        for name in forgotten {
            if self.disk.contents(&name).is_some() {
                self.disk.remove_file(&name).expect("the forgotten name");
                self.disk.sync_dir(name.parent().expect("a directory")).expect("the image");
            }
        }
        let (manifest, unsynced) = {
            let mut faults = self.faults.borrow_mut();
            (faults.forgotten_manifest.take(), std::mem::take(&mut faults.unsynced))
        };
        let named = Path::new(SHARD).join(inf_log::manifest::MANIFEST_FILE);
        if let Some(bytes) = manifest {
            self.disk.remove_file(&named).expect("the forgotten rename");
            let mut file = self.disk.create_meta(&named).expect("the MANIFEST it replaced");
            file.write_at(0, &bytes).expect("its bytes");
            file.sync_data().expect("the image");
            self.disk.sync_dir(Path::new(SHARD)).expect("the image");
        }
        for held in unsynced {
            for name in self.disk.file_fd_names(held.raw_fd().expect("a file's")) {
                let mut file = self.disk.open_write(&name).expect("the unsynced file");
                file.truncate(0).expect("its bytes");
                file.sync_data().expect("the image");
            }
        }
    }

    /// A descriptor that is closed: a sync of it errs.
    fn closed_fd(&self) -> io::Result<RawFd> {
        let dir = self.disk.open_dir(Path::new(SHARD))?;
        Ok(dir.raw_fd().expect("the directory's"))
    }

    /// `MANIFEST` is renamed over: what a failed barrier leaves in its place.
    fn renamed_manifest(&self, to: &Path) {
        let before = self.disk.contents(to);
        let mut faults = self.faults.borrow_mut();
        let forgotten = faults.forgotten_manifest.take();
        faults.replaced = faults.replaced.take().or(forgotten).or(before);
    }
}

/// A file of the disk's; a directory whose barrier fails, its descriptor
/// closed so that the driver's sync of it errs; a file that takes its writes
/// and whose barrier fails the same way.
pub(super) enum ForgetfulFile {
    Disk(SimFile),
    Closed(RawFd),
    Unsynced(SimFile, RawFd),
}

impl ForgetfulFile {
    fn disk(&self) -> io::Result<&SimFile> {
        match self {
            ForgetfulFile::Disk(file) | ForgetfulFile::Unsynced(file, _) => Ok(file),
            ForgetfulFile::Closed(_) => Err(io::Error::from_raw_os_error(9)),
        }
    }

    fn disk_mut(&mut self) -> io::Result<&mut SimFile> {
        match self {
            ForgetfulFile::Disk(file) | ForgetfulFile::Unsynced(file, _) => Ok(file),
            ForgetfulFile::Closed(_) => Err(io::Error::from_raw_os_error(9)),
        }
    }
}

impl SegmentFile for ForgetfulFile {
    fn write_at(&mut self, offset: u64, data: &[u8]) -> io::Result<()> {
        self.disk_mut()?.write_at(offset, data)
    }

    fn read_at(&self, offset: u64, buf: &mut [u8]) -> io::Result<usize> {
        self.disk()?.read_at(offset, buf)
    }

    fn file_size(&self) -> io::Result<u64> {
        self.disk()?.file_size()
    }

    fn truncate(&mut self, len: u64) -> io::Result<()> {
        self.disk_mut()?.truncate(len)
    }

    fn sync_data(&mut self) -> io::Result<()> {
        self.disk_mut()?.sync_data()
    }

    fn raw_fd(&self) -> Option<RawFd> {
        match self {
            ForgetfulFile::Disk(file) => file.raw_fd(),
            ForgetfulFile::Closed(fd) | ForgetfulFile::Unsynced(_, fd) => Some(*fd),
        }
    }

    fn fully_allocated(&self) -> io::Result<bool> {
        self.disk()?.fully_allocated()
    }
}

impl FinalClose for ForgetfulFile {
    fn final_close(self) -> io::Result<()> {
        match self {
            ForgetfulFile::Disk(file) | ForgetfulFile::Unsynced(file, _) => file.final_close(),
            ForgetfulFile::Closed(_) => Ok(()),
        }
    }
}

impl SegmentFs for ForgetfulDirFs {
    type File = ForgetfulFile;
    type DirStream = <SimDisk as SegmentFs>::DirStream;

    fn create_dir_all(&self, dir: &Path) -> io::Result<()> {
        self.disk.create_dir_all(dir)
    }

    fn sync_dir(&self, dir: &Path) -> io::Result<()> {
        self.disk.sync_dir(dir)
    }

    fn open_listing(&self, dir: &Path) -> io::Result<OpenedDir<Self::DirStream>> {
        self.disk.open_listing(dir)
    }

    fn create_segment(&self, path: &Path, prealloc_bytes: u64) -> io::Result<ForgetfulFile> {
        self.disk.create_segment(path, prealloc_bytes).map(ForgetfulFile::Disk)
    }

    fn create_tier(&self, path: &Path, mode: TierIoMode) -> io::Result<ForgetfulFile> {
        self.disk.create_tier(path, mode).map(ForgetfulFile::Disk)
    }

    fn open_tier(&self, path: &Path, mode: TierIoMode) -> io::Result<ForgetfulFile> {
        self.disk.open_tier(path, mode).map(ForgetfulFile::Disk)
    }

    fn create_segment_unsynced(&self, path: &Path, bytes: u64) -> io::Result<ForgetfulFile> {
        self.segment()?;
        self.disk.create_segment_unsynced(path, bytes).map(ForgetfulFile::Disk)
    }

    fn create_segment_direct(&self, path: &Path, bytes: u64) -> io::Result<ForgetfulFile> {
        self.segment()?;
        self.disk.create_segment_direct(path, bytes).map(ForgetfulFile::Disk)
    }

    fn open_segment_append(&self, path: &Path, mode: SegmentIoMode) -> io::Result<ForgetfulFile> {
        self.disk.open_segment_append(path, mode).map(ForgetfulFile::Disk)
    }

    fn create_meta(&self, path: &Path) -> io::Result<ForgetfulFile> {
        let file = self.disk.create_meta(path)?;
        if is_staged_manifest(path) {
            let mut faults = self.faults.borrow_mut();
            if taken(&mut faults.fail_stage_syncs) {
                faults.unsynced.push(self.disk.open_read(path)?);
                return Ok(ForgetfulFile::Unsynced(file, self.closed_fd()?));
            }
        }
        Ok(ForgetfulFile::Disk(file))
    }

    fn create_meta_direct(&self, path: &Path) -> io::Result<ForgetfulFile> {
        self.disk.create_meta_direct(path).map(ForgetfulFile::Disk)
    }

    fn open_dir(&self, dir: &Path) -> io::Result<ForgetfulFile> {
        let mut faults = self.faults.borrow_mut();
        if faults.hold_dir.is_some_and(|held| dir.ends_with(held)) {
            let held = Path::new(HELD).join(faults.held.to_string());
            faults.held += 1;
            self.disk.create_dir_all(Path::new(HELD))?;
            return self.disk.create_meta(&held).map(ForgetfulFile::Disk);
        }
        if dir == Path::new(SHARD) {
            let replaced = faults.replaced.take();
            if replaced.is_some() && taken(&mut faults.fail_shard_barriers) {
                faults.forgotten_manifest = replaced;
                return self.closed_fd().map(ForgetfulFile::Closed);
            }
        }
        if !is_ckpt_dir(dir) {
            return self.disk.open_dir(dir).map(ForgetfulFile::Disk);
        }
        if taken(&mut faults.refuse_opens) {
            return Err(io::Error::from_raw_os_error(24)); // EMFILE
        }
        let file = self.disk.open_dir(dir)?;
        let owed = std::mem::take(&mut faults.owed);
        if taken(&mut faults.fail_barriers) {
            faults.forgotten.extend(owed);
            return Ok(ForgetfulFile::Closed(file.raw_fd().expect("the directory's")));
        }
        Ok(ForgetfulFile::Disk(file))
    }

    fn open_write(&self, path: &Path) -> io::Result<ForgetfulFile> {
        self.disk.open_write(path).map(ForgetfulFile::Disk)
    }

    fn open_read(&self, path: &Path) -> io::Result<ForgetfulFile> {
        self.disk.open_read(path).map(ForgetfulFile::Disk)
    }

    fn rename(&self, from: &Path, to: &Path) -> io::Result<()> {
        if is_ick(to) {
            let mut faults = self.faults.borrow_mut();
            if taken(&mut faults.refuse_renames) {
                return Err(io::Error::from_raw_os_error(28)); // ENOSPC
            }
            faults.forgotten.remove(to);
            faults.owed.insert(to.to_path_buf());
        }
        if is_staged_manifest(from) {
            self.renamed_manifest(to);
        }
        self.disk.rename(from, to)
    }

    fn remove_file(&self, path: &Path) -> io::Result<()> {
        self.disk.remove_file(path)
    }

    fn unlink_tier(&self, path: &Path) -> io::Result<()> {
        self.disk.unlink_tier(path)
    }
}

type ForgetfulPlane = ServerPlane<TraceObserver, ForgetfulDirFs>;

/// One client connection.
pub(super) struct Client {
    fd: RawFd,
    rx: Vec<u8>,
}

/// One cell's life over the forgetful file system.
pub(super) struct Rig {
    cell: (SimLoop, ForgetfulPlane),
    net: Rc<RefCell<CellNet>>,
    control: Arc<inf_server::ControlHandle>,
    inbox: inf_server::ControlInbox,
    _ckpt_host: inf_server::CkptQuota,
    tier: inf_server::DetachedTier<ForgetfulFile>,
    observer: TraceObserver,
    pub(super) clock: Rc<VirtualClock>,
    rng: SplitMix64,
    pub(super) fs: ForgetfulDirFs,
    scenario: DurableScenario,
}

impl Drop for Rig {
    /// A process exit for the tier transport, as the node's.
    fn drop(&mut self) {
        if !std::thread::panicking() {
            self.cell.1.cut_tier_part(self.tier.worker());
        }
    }
}

/// `everysec` checkpoints by command, and by interval where `interval` is not
/// 0.
pub(super) fn scenario(seed: u64, interval: u64) -> DurableScenario {
    DurableScenario { ckpt_interval_bytes: interval, ..Shape::everysec(seed).scenario() }
}

impl Rig {
    fn first(scenario: DurableScenario) -> Rig {
        let clock = Rc::new(VirtualClock::new(Nanos(1)));
        let fs = ForgetfulDirFs::new(build_disk(scenario.seed, scenario.stall.as_ref()));
        let rng = SplitMix64::new(scenario.seed ^ 0x9A7E_0011);
        let mut rig = Rig::boot(scenario, fs, clock, rng).expect("the first boot");
        rig.until("recovery", |rig| rig.control.recovery_board().all_ready()).expect("booted");
        rig
    }

    fn boot(
        scenario: DurableScenario,
        fs: ForgetfulDirFs,
        clock: Rc<VirtualClock>,
        rng: SplitMix64,
    ) -> io::Result<Rig> {
        let other = io::Error::other::<String>;
        let data_dir = PathBuf::from("node");
        let cells = inf_foundation::CellCount::new(1).expect("one cell");
        fs.create_dir_all(&data_dir)?;
        let catalog = inf_store::DurableCatalog::open(&fs, &data_dir)?;
        let observer = TraceObserver::default();
        let (control, inbox, issuers, mut tier) =
            inf_server::ControlHandle::detached_with_catalog::<ForgetfulDirFs>(
                &catalog,
                cells,
                clock.now().as_millis(),
            )
            .map_err(|refused| other(refused.to_string()))?;
        let inf_server::CkptIssuers { host, cells: issuers } = issuers;
        let fabric = inf_fabric::Mesh::new(1, crate::harness::FROZEN_MESH).pop();
        let net = CellNet::new(0, scenario.seed, scenario.plant);
        let driver =
            SimDriver::with_disk_stall(Rc::clone(&net), fs.disk.clone(), Rc::clone(&clock));
        let (info, admission) = node_info(scenario.seed, inf_server::ConfigStore::default());
        info.rng_state.set(scenario.seed ^ 0xA11D_0000);
        let seed = KeyspaceSeed::Cataloged {
            cfg: StoreConfig { hasher: node_hasher(scenario.seed), ..Default::default() },
            catalog,
        };
        let (mut plane, serve_mark, timers, executor) = ForgetfulPlane::new(
            CellId(0),
            1,
            listener_fd(0),
            seed,
            fabric.expect("one cell's fabric"),
            Rc::new(info),
            admission,
            observer.clone(),
            false,
        )
        .map_err(io::Error::other)?;
        crate::dispatch_path::arm(&mut plane, scenario.seed, clock.now(), 0);
        plane.hold_tier_part(tier.take_part(0).expect("one cell's transport part"));
        let cell_loop = CellLoop::new(
            driver,
            Rc::clone(&clock),
            BufferPool::new(128, 1024),
            LoopConfig { spin_iters: scenario.spin_iters, ..Default::default() },
            serve_mark,
            timers,
            executor,
        );
        let issuer = issuers.into_iter().next().expect("one cell's issuer");
        plane.set_control(Arc::clone(&control), issuer).expect("the cell's own issuer");
        let cfg = durable_config(&scenario, &data_dir);
        let pinned = cell_loop.pinned().expect("the simulator's driver is pinned");
        plane.begin_recovery(fs.clone(), &cfg, 0, clock.now(), pinned);
        Ok(Rig {
            cell: (cell_loop, plane),
            net,
            control,
            inbox,
            _ckpt_host: host,
            tier,
            observer,
            clock,
            rng,
            fs,
            scenario,
        })
    }

    pub(super) fn step(&mut self) -> io::Result<()> {
        // As the node's step does: the disk's call log keeps unread entries only.
        self.fs.disk.release_calls();
        self.fs.disk.mark(inf_log::fs::sim::DiskPhase::Cell(CellId(0)), self.clock.now());
        let (cell_loop, plane) = &mut self.cell;
        cell_loop.run_iteration(plane).expect("sim iteration");
        if let Some(err) = plane.take_boot_error() {
            return Err(err);
        }
        self.fs.disk.mark(inf_log::fs::sim::DiskPhase::Control, self.clock.now());
        self.inbox.drain(&self.fs, Path::new("node"))?;
        self.fs.disk.mark(inf_log::fs::sim::DiskPhase::Worker, self.clock.now());
        self.tier.iterate(&self.fs);
        self.clock.advance(Nanos(50_000 + self.rng.next_below(self.scenario.step_ns_max)));
        Ok(())
    }

    pub(super) fn until(&mut self, what: &str, done: impl Fn(&Rig) -> bool) -> io::Result<()> {
        for _ in 0..STEPS_MAX {
            if done(self) {
                return Ok(());
            }
            self.step()?;
        }
        panic!("stalled: {what}");
    }

    /// The same, within `within` of virtual time.
    pub(super) fn ends_in(&mut self, within: Nanos, done: impl Fn(&Rig) -> bool) -> bool {
        let by = self.clock.now().saturating_add(within);
        self.until("the clock", |rig| done(rig) || rig.clock.now() >= by).expect("a served step");
        done(self)
    }

    pub(super) fn connect(&mut self) -> Client {
        let fd = self.net.borrow_mut().connect();
        Client { fd, rx: Vec::new() }
    }

    pub(super) fn send(&mut self, client: &Client, argv: &[&[u8]]) {
        self.net.borrow_mut().client_send(client.fd, &encode(argv));
    }

    pub(super) fn recv(&mut self, client: &mut Client) -> Option<Vec<u8>> {
        client.rx.extend_from_slice(&self.net.borrow_mut().client_recv(client.fd));
        reply_len(&client.rx).map(|n| client.rx.drain(..n).collect())
    }

    fn call(&mut self, client: &mut Client, argv: &[&[u8]]) -> Vec<u8> {
        self.send(client, argv);
        for _ in 0..STEPS_MAX {
            self.step().expect("a served step");
            if let Some(reply) = self.recv(client) {
                return reply;
            }
        }
        panic!("stalled: {argv:?}");
    }

    pub(super) fn ok(&mut self, client: &mut Client, argv: &[&[u8]]) {
        assert_eq!(self.call(client, argv), b"+OK\r\n", "{argv:?}");
    }

    pub(super) fn stats(&self) -> inf_server::DurableStats {
        self.cell.1.durable_stats().expect("the cell's durable plane")
    }

    pub(super) fn published(&self) -> u64 {
        self.stats().manifests_published
    }

    fn ckpts(&self) -> inf_server::CkptStats {
        self.cell.1.ckpt_stats().expect("the cell's durable plane")
    }

    /// Attempts that ended before their name was durable.
    fn ended(&self) -> u64 {
        self.ckpts().aborted + self.stats().manifest_abandoned
    }

    /// The namespace `gate`, `keys` of it settled, and a base checkpoint
    /// published where the cell takes none of its own.
    pub(super) fn loaded(scenario: DurableScenario) -> (Rig, Client, State) {
        let interval = scenario.ckpt_interval_bytes;
        let mut rig = Rig::first(scenario);
        let mut client = rig.connect();
        let create: &[&[u8]] =
            &[b"INF.NS", b"CREATE", b"gate", b"MODE", b"durable", b"FSYNC", b"everysec"];
        rig.ok(&mut client, create);
        rig.ok(&mut client, &[b"INF.NS", b"USE", b"gate"]);
        let mut model = State::new();
        rig.write(&mut client, &mut model, 100);
        assert!(!rig.ends_in(SETTLED, |_| false));
        if interval == 0 {
            rig.ok(&mut client, &[b"INF.CKPT"]);
            rig.until("the base checkpoint", |rig| rig.published() == 1).expect("a served step");
        }
        (rig, client, model)
    }

    fn write(&mut self, client: &mut Client, model: &mut State, keys: usize) {
        for _ in 0..keys {
            let n = model.len();
            let (key, value) = (format!("k:{n}").into_bytes(), padded("v", n, VALUE_BYTES));
            self.ok(client, &[b"SET", &key, &value]);
            model.insert(key, value);
        }
    }

    /// The power cut, the forgotten names gone with it, and the boot over what
    /// is left: its error where it refuses.
    pub(super) fn cut_and_reboot(self) -> io::Result<Rig> {
        self.observer.power_cut(&self.fs.disk, self.clock.now(), self.scenario.seed ^ 0x9A7E_0012);
        let (scenario, fs) = (self.scenario.clone(), self.fs.clone());
        let (clock, rng) = (Rc::clone(&self.clock), self.rng.clone());
        drop(self);
        fs.forget();
        let mut rig = Rig::boot(scenario, fs, clock, rng)?;
        rig.until("recovery", |rig| rig.control.recovery_board().all_ready())?;
        Ok(rig)
    }

    /// Every value of `model`, read over the wire.
    pub(super) fn holds(&mut self, model: &State) {
        let mut client = self.connect();
        self.ok(&mut client, &[b"INF.NS", b"USE", b"gate"]);
        for (key, value) in model {
            let want = [format!("${}\r\n", value.len()).as_bytes(), value, b"\r\n"].concat();
            assert_eq!(self.call(&mut client, &[b"GET", key]), want, "{}", label(key));
        }
    }
}

/// What a swap, a request or an attempt's successor may take.
pub(super) const ENDS_IN: Nanos = Nanos(10_000_000_000);
/// The base checkpoint's successor published.
pub(super) const COMMITTED: u64 = 2;

/// A checkpoint directory that cannot be opened asked no barrier: the image
/// stays, with no second walk, and commits once it opens. The control refuses
/// none.
#[test]
fn a_refused_open_keeps_its_image() {
    /// The swap's back-off, in slices: one an iteration.
    const BACKOFF_SLICES: u32 = 64;
    for refused in [0, 1, 16] {
        let (mut rig, mut client, model) = Rig::loaded(scenario(u64::from(refused), 0));
        rig.fs.arm(|faults| faults.refuse_opens = refused);
        rig.ok(&mut client, &[b"INF.CKPT"]);
        let (mut slices, mut opens) = (0u32, Vec::new());
        let by = rig.clock.now().saturating_add(ENDS_IN);
        while rig.published() < COMMITTED {
            assert!(rig.clock.now() < by, "{refused}: no commit");
            let counted = rig.stats().manifests_aborted;
            rig.step().expect("a served step");
            slices += 1;
            if rig.stats().manifests_aborted > counted {
                opens.push(slices);
            }
        }
        assert!(rig.fs.spent(), "VACUOUS refused-open: {refused} armed, some left");
        assert_eq!(opens.len(), refused as usize, "{refused}: a slice opens once");
        for pair in opens.windows(2) {
            let apart = pair[1] - pair[0];
            assert_eq!(apart, BACKOFF_SLICES + 1, "{refused}: slices between refused opens");
        }
        let stats = rig.stats();
        let walks = rig.ckpts().completed;
        assert_eq!(walks, COMMITTED, "{refused} refused: a second walk");
        assert_eq!((stats.manifest_abandoned, stats.ckpt_marker_reuses), (0, 0), "{refused}");
        assert_eq!(stats.manifests_aborted, u64::from(refused), "each is counted");
        // A counted refusal is no abandoned image, in INFO as in the cell.
        let info = rig.call(&mut client, &[b"INFO", b"persistence"]);
        assert_told(&info, &stats, &rig.stats(), &[]);
        rig.cut_and_reboot().expect("booted").holds(&model);
    }
}

/// Its barrier fails and the next one answers Ok, the failed one's name lost:
/// the MANIFEST names an `.ick` a truthful barrier covered, or the old unit
/// stands. The cut is in the first step that reads the attempt ended, and in
/// the one that reads the next commit; the control fails none.
#[test]
fn a_failed_directory_barrier_is_not_believed() {
    let (mut failures, mut abandoned) = (0, 0);
    for seed in 0..8 {
        for (failed, cut_at) in [(1, 1), (1, COMMITTED), (0, COMMITTED)] {
            let row = format!("seed {seed}, {failed} failed, cut at {cut_at} published");
            let (mut rig, mut client, model) = Rig::loaded(scenario(seed, 0));
            rig.fs.arm(|faults| faults.fail_barriers = failed);
            rig.ok(&mut client, &[b"INF.CKPT"]);
            let ended =
                |rig: &Rig| rig.fs.spent() && rig.stats().manifests_aborted == u64::from(failed);
            assert!(rig.ends_in(ENDS_IN, ended), "VACUOUS failed-barrier: {row}");
            if cut_at == COMMITTED {
                assert!(rig.ends_in(ENDS_IN, |rig| rig.published() == COMMITTED), "{row}");
            }
            assert_eq!(rig.published(), cut_at, "{row}");
            failures += u64::from(failed);
            abandoned += rig.stats().manifest_abandoned;
            match rig.cut_and_reboot() {
                Ok(mut rig) => rig.holds(&model),
                Err(refused) => panic!("{row}: the boot refused: {refused}"),
            }
        }
    }
    assert_eq!(abandoned, failures, "each failed barrier abandons its attempt");
}

/// A barrier behind the gate that fails: the staged MANIFEST's own, or the
/// shard directory's over its rename.
#[derive(Clone, Copy, Debug)]
enum Behind {
    Stage,
    ShardDir,
}

impl Rig {
    /// Every file of the log and of its checkpoints.
    fn unit(&self) -> BTreeSet<String> {
        let listed = |dir| self.fs.disk.list_dir(&Path::new(SHARD).join(dir)).expect("listed");
        ["log", "ckpt"].into_iter().flat_map(listed).collect()
    }

    /// Writes until the log is two segments past the base checkpoint's, so
    /// that the next commit frees one: the files it may free, all still there.
    fn freeable(&mut self, client: &mut Client, model: &mut State) -> BTreeSet<String> {
        let rotations = self.stats().segment_rotations;
        while self.stats().segment_rotations < rotations + 2 {
            self.write(client, model, 1);
        }
        assert!(!self.ends_in(SETTLED, |_| false));
        self.unit()
    }
}

/// A failed barrier behind the gate is followed by a new staging, a new rename
/// and a new barrier, and until that one lands the old unit stands whole: no
/// segment truncated, no `.ick` unlinked. The cut is in the first step that
/// reads the failure, where the old unit boots, and once the next commit has
/// freed what it frees; the control fails none.
#[test]
fn a_failed_manifest_barrier_is_not_believed() {
    for behind in [Behind::Stage, Behind::ShardDir] {
        for seed in 0..8 {
            for (failed, cut_at) in [(1, 1), (1, COMMITTED), (0, COMMITTED)] {
                let row = format!("{behind:?}, seed {seed}, {failed} failed, cut at {cut_at}");
                // Segments a few hundred writes fill, and a walk of milliseconds.
                let (pace, segment_bytes) = (4_000_000, 128 << 10);
                let quick = Shape { pace, segment_bytes, ..Shape::everysec(seed) };
                let quick = DurableScenario { ckpt_interval_bytes: 0, ..quick.scenario() };
                let (mut rig, mut client, mut model) = Rig::loaded(quick);
                let unit = rig.freeable(&mut client, &mut model);
                rig.fs.arm(|faults| match behind {
                    Behind::Stage => faults.fail_stage_syncs = failed,
                    Behind::ShardDir => faults.fail_shard_barriers = failed,
                });
                rig.ok(&mut client, &[b"INF.CKPT"]);
                let stands = |rig: &Rig| {
                    if rig.published() < COMMITTED {
                        let now = rig.unit();
                        assert!(unit.is_subset(&now), "{row}: the old unit lost a file");
                    }
                };
                let met = rig.ends_in(ENDS_IN, |rig| {
                    stands(rig);
                    rig.fs.spent() && rig.stats().manifests_aborted == u64::from(failed)
                });
                let aborted = rig.stats().manifests_aborted;
                let read = (rig.published(), aborted, rig.fs.armed());
                assert!(met, "VACUOUS failed-manifest-barrier: {row}: {read:?}");
                if cut_at == COMMITTED {
                    let committed = rig.ends_in(ENDS_IN, |rig| {
                        stands(rig);
                        rig.published() == COMMITTED
                    });
                    assert!(committed, "{row}: no commit");
                    assert!(!rig.ends_in(SETTLED, |_| false));
                    assert!(!unit.is_subset(&rig.unit()), "VACUOUS freed: {row}");
                }
                assert_eq!(rig.published(), cut_at, "{row}: a failed barrier published");
                match rig.cut_and_reboot() {
                    Ok(mut rig) => rig.holds(&model),
                    Err(refused) => panic!("{row}: the boot refused: {refused}"),
                }
            }
        }
    }
}

/// How an attempt ends before its name is durable.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Ends {
    RefusedRename,
    Abandoned,
}

impl Ends {
    fn arm(self, rig: &Rig, attempts: u32) {
        rig.fs.arm(|faults| match self {
            Ends::RefusedRename => faults.refuse_renames = attempts,
            Ends::Abandoned => faults.fail_barriers = attempts,
        });
    }

    /// A cell whose preload passes the interval once, the attempt that began
    /// ended, the faults armed for `attempts` of them. An ended attempt is
    /// counted ahead of the next one's begin, which it backs off.
    fn first_automatic(self, attempts: u32, seed: u64) -> (Rig, State) {
        let mut rig = Rig::first(scenario(seed, 8 << 10));
        let mut client = rig.connect();
        let create: &[&[u8]] =
            &[b"INF.NS", b"CREATE", b"gate", b"MODE", b"durable", b"FSYNC", b"everysec"];
        rig.ok(&mut client, create);
        rig.ok(&mut client, &[b"INF.NS", b"USE", b"gate"]);
        self.arm(&rig, attempts);
        let mut model = State::new();
        while rig.stats().ckpt_in_progress == 0 && rig.published() == 0 {
            rig.write(&mut client, &mut model, 1);
        }
        assert_eq!(rig.fs.armed(), attempts, "VACUOUS attempt-ended: {self:?} seed {seed}");
        let fired = rig.ends_in(ENDS_IN, |rig| rig.fs.armed() == attempts - 1);
        assert!(fired, "VACUOUS attempt-ended: {self:?} seed {seed}");
        let next = |rig: &Rig| rig.ended() == 1 || rig.stats().ckpt_in_progress == 1;
        assert!(rig.ends_in(ENDS_IN, next), "{self:?} seed {seed}: neither ended nor begun");
        assert_eq!(rig.ended(), 1, "{self:?} seed {seed}: the ended attempt was not counted");
        (rig, model)
    }
}

/// An abandoned attempt published nothing: the gauges of the last checkpoint
/// stay the published one's, and its age climbs until the next is named.
#[test]
fn an_abandoned_attempt_is_not_the_last_checkpoint() {
    const ABANDONED: u32 = 3;
    let (mut rig, mut client, model) = Rig::loaded(scenario(0, 0));
    let last = |rig: &Rig| {
        let stats = rig.ckpts();
        (stats.last_id, stats.last_unix_ms, stats.last_begin_lsn)
    };
    let age = |rig: &mut Rig, client: &mut Client| {
        let info = rig.call(client, &[b"INFO", b"persistence"]);
        let info = String::from_utf8_lossy(&info).into_owned();
        let told = info.lines().find_map(|line| line.strip_prefix("ckpt_age_s:"));
        told.expect("the age").trim().parse::<u64>().expect("seconds")
    };
    let published = last(&rig);
    assert!(!rig.ends_in(SETTLED, |_| false));
    rig.fs.arm(|faults| faults.fail_barriers = ABANDONED);
    rig.ok(&mut client, &[b"INF.CKPT"]);
    for n in 1..=u64::from(ABANDONED) {
        let abandoned = rig.ends_in(ENDS_IN, |rig| rig.stats().manifest_abandoned == n);
        assert!(abandoned, "VACUOUS abandoned: {n}");
        assert_eq!(last(&rig), published, "{n} abandoned: the last checkpoint's gauges moved");
        assert_eq!(rig.ckpts().completed, 1 + n, "each was renamed");
        let aged = age(&mut rig, &mut client);
        assert!(aged >= SETTLED.0 / 1_000_000_000, "{n} abandoned: the age reads {aged} s");
    }
    assert!(rig.ends_in(ENDS_IN, |rig| rig.published() == COMMITTED));
    let (id, unix_ms, begin) = last(&rig);
    assert!(id > published.0 && unix_ms > published.1 && begin >= published.2);
    assert_eq!(age(&mut rig, &mut client), 0);
    rig.cut_and_reboot().expect("booted").holds(&model);
}

/// A request whose attempt ends is answered by the next attempt's commit, and
/// a second one sent meanwhile by the same.
#[test]
fn an_ended_attempts_request_is_answered_by_the_next() {
    for (ends, requests) in [
        (Ends::RefusedRename, 1),
        (Ends::RefusedRename, 2),
        (Ends::Abandoned, 1),
        (Ends::Abandoned, 2),
    ] {
        for seed in 0..4 {
            let row = format!("{ends:?}, {requests} requests, seed {seed}");
            let (mut rig, _, model) = Rig::loaded(scenario(seed, 0));
            let mut clients: Vec<Client> = (0..requests).map(|_| rig.connect()).collect();
            ends.arm(&rig, 1);
            rig.send(&clients[0], &[b"INF.CKPT", b"WAIT"]);
            let ended = |rig: &Rig| rig.fs.spent() && rig.stats().ckpt_in_progress == 0;
            assert!(rig.ends_in(ENDS_IN, ended), "VACUOUS attempt-ended: {row}");
            for second in &clients[1..] {
                rig.send(second, &[b"INF.CKPT", b"WAIT"]);
            }
            let committed = rig.ends_in(ENDS_IN, |rig| rig.published() == COMMITTED);
            assert!(committed, "the request was lost: {row}");
            assert!(!rig.ends_in(Nanos(200_000_000), |_| false));
            for client in &mut clients {
                let reply = rig.recv(client).expect("answered by the one commit");
                assert!(!reply.starts_with(b"-"), "{row}: {reply:?}");
            }
            assert_eq!((rig.published(), rig.ended()), (COMMITTED, 1), "{row}: one commit");
            let before = rig.stats();
            let info = rig.call(&mut clients[0], &[b"INFO", b"persistence"]);
            let counted: &[&str] = match ends {
                Ends::RefusedRename => &["ckpt_marker_reuses"],
                Ends::Abandoned => &["ckpt_marker_reuses", "manifest_abandoned"],
            };
            assert_told(&info, &before, &rig.stats(), counted);
            rig.cut_and_reboot().expect("booted").holds(&model);
        }
    }
}

/// An automatic attempt that ends is due still, with no new interval and no
/// request: the next commits after its back-off.
#[test]
fn an_ended_attempts_interval_is_due_still() {
    for ends in [Ends::RefusedRename, Ends::Abandoned] {
        for seed in 0..4 {
            let (mut rig, model) = ends.first_automatic(1, seed);
            let again = rig.ends_in(ENDS_IN, |rig| rig.published() == 1);
            assert!(again, "{ends:?} seed {seed}: the interval was lost");
            rig.cut_and_reboot().expect("booted").holds(&model);
        }
    }
}

/// An attempt a request and an interval both began, ended: one commit answers
/// the request and discharges the interval. It is the second to end: the
/// interval began the first, and the request is latched in its back-off.
#[test]
fn an_ended_attempts_request_and_interval_are_one_commits() {
    for ends in [Ends::RefusedRename, Ends::Abandoned] {
        for seed in 0..4 {
            let row = format!("{ends:?} by both, seed {seed}");
            let (mut rig, model) = ends.first_automatic(2, seed);
            let mut waiter = rig.connect();
            rig.send(&waiter, &[b"INF.CKPT", b"WAIT"]);
            let control = Arc::clone(&rig.control);
            let latched = rig.ends_in(ENDS_IN, |_| control.ckpt_board().requested(0) == 1);
            assert!(latched, "VACUOUS latched-in-the-back-off: {row}");
            assert_eq!(rig.stats().ckpt_in_progress, 0, "VACUOUS latched-in-the-back-off: {row}");
            let ended = rig.ends_in(ENDS_IN, |rig| rig.ended() == 2);
            assert!(ended && rig.published() == 0, "VACUOUS attempt-ended: {row}");
            assert!(rig.ends_in(ENDS_IN, |rig| rig.published() == 1), "both were lost: {row}");
            assert!(!rig.ends_in(Nanos(200_000_000), |_| false));
            let reply = rig.recv(&mut waiter).expect("answered by the one commit");
            assert!(!reply.starts_with(b"-"), "{row}: {reply:?}");
            assert_eq!((rig.published(), rig.ended()), (1, 2), "{row}: one commit");
            assert_eq!(rig.stats().ckpt_in_progress, 0, "{row}: nothing is owed");
            rig.cut_and_reboot().expect("booted").holds(&model);
        }
    }
}

/// Set in the child process of the test below, which the fail-stop ends.
const REFUSED_CHILD: &str = "INF_SIM_REFUSED_SEGMENT_CHILD";

/// The child: a cell closed for space, its next creations refused for a
/// descriptor.
fn closed_then_refused() {
    let (mut rig, mut client, _) = Rig::loaded(scenario(0, 0));
    rig.fs.arm(|faults| faults.refuse_segments = Some(28)); // ENOSPC
    let closed = (0..STEPS_MAX as usize).any(|n| {
        let reply = rig.call(&mut client, &[b"SET", b"filler", &padded("x", n, 2_000)]);
        String::from_utf8_lossy(&reply).contains("NOSPACE")
    });
    assert!(closed, "VACUOUS exhaustion: no write was refused");
    rig.fs.arm(|faults| faults.refuse_segments = Some(24)); // EMFILE
    rig.ends_in(Nanos(1_000_000_000), |_| false);
    panic!("a closed cell ran on over a creation refused EMFILE");
}

/// While space is refused a creation refused for anything else stops the
/// node, as it does with space to be had: only a refusal for space ends when
/// space returns.
#[test]
fn a_closed_cell_stops_at_an_error_space_does_not_cure() {
    if std::env::var_os(REFUSED_CHILD).is_some() {
        return closed_then_refused();
    }
    let test = "durable::ckpt_gate::forgetful::a_closed_cell_stops_at_an_error_space_does_not_cure";
    let child = std::process::Command::new(std::env::current_exe().expect("the test binary"))
        .args(["--exact", test, "--nocapture", "--test-threads=1"])
        .env(REFUSED_CHILD, "1")
        .output()
        .expect("the child");
    let told = String::from_utf8_lossy(&child.stderr);
    assert_eq!(child.status.code(), Some(inf_server::EXIT_DURABLE_FAILSTOP), "{told}");
    assert!(told.contains("durable-path segment maintain failed (fail-stop)"), "{told}");
}
