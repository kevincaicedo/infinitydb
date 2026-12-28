//! The `everysec` mark on the node's board (ADR-0263 D3): it is there by the
//! end of the iteration that staged the record, a held frame's record with
//! the rest, because the cell may park at that end and run no other until a
//! timer. The node's wire test reads the age over a flush; here one iteration
//! runs and the board is read before the next, beside a disk that says for
//! itself what a power cut would take.

use inf_alloc::BufferPool;
use inf_fabric::{Mesh, MeshConfig};
use inf_foundation::rng::{Entropy, SplitMix64};
use inf_foundation::time::{Clock, VirtualClock};
use inf_log::fs::SegmentIoMode;
use inf_log::fs::sim::SimDisk;
use inf_log::{LogGeometry, SegmentConfig, SegmentRotor, StagingConfig};
use inf_runtime::{
    BackendDriver, Capabilities, CellLoop, LoopConfig, SubmitStats, Wait, WriteBarrier,
};

use super::*;
use crate::control::{EverysecAges, MemoryBoard};

const NS: NsId = NsId(inf_store::FIRST_NAMED_NS_ID);

/// One write of a log frame, and the oldest `everysec` record it carries.
struct FrameWrite {
    fd: RawFd,
    since: Option<Nanos>,
    landed: bool,
    durable: bool,
}

enum Work {
    /// The write of `Disk::frames[at]`.
    Frame { at: usize, barrier: WriteBarrier },
    /// A write of the next segment's zeros.
    Fill,
    /// A flush, over the frames that had landed in its file when it was sent.
    Flush { covers: Vec<usize> },
}

/// A disk that ends an operation when the run says, in any order, and knows
/// what it has flushed. It reads the operations alone: which bytes a barrier
/// covers is said here a second time, from what a flush of a file does.
struct Disk {
    out: Vec<(CompletionToken, Work)>,
    frames: Vec<FrameWrite>,
    /// Oldest of the records staged by the end of the last LOG step that no
    /// frame has carried.
    unframed: Option<Nanos>,
    draws: SplitMix64,
    /// Of 100, the writes and the flushes a turn ends.
    writes_ended: u64,
    flushes_ended: u64,
}

impl Disk {
    fn landed_in(&self, fd: RawFd) -> Vec<usize> {
        let landed = |frame: &FrameWrite| frame.fd == fd && frame.landed;
        (0..self.frames.len()).filter(|&at| landed(&self.frames[at])).collect()
    }

    /// The oldest `everysec` record a cut takes now: the log is a prefix, so
    /// all from the first frame that is not durable.
    fn exposed(&self) -> Option<Nanos> {
        let lost = self.frames.iter().skip_while(|frame| frame.durable);
        lost.filter_map(|frame| frame.since).chain(self.unframed).min()
    }

    fn end(&mut self, token: CompletionToken, work: Work) -> Completion {
        let result = match work {
            Work::Fill => CompletionResult::LogWritten,
            Work::Frame { at, barrier } => {
                self.frames[at].landed = true;
                match barrier {
                    WriteBarrier::None => {}
                    WriteBarrier::WriteThrough => self.frames[at].durable = true,
                    WriteBarrier::LinkedFsync { fsync_token } => {
                        // It speaks for its own frame and those before it: a
                        // later one that landed ahead is safe and unsaid.
                        let mut covers = self.landed_in(self.frames[at].fd);
                        covers.retain(|&covered| covered <= at);
                        self.out.push((fsync_token, Work::Flush { covers }));
                    }
                }
                CompletionResult::LogWritten
            }
            Work::Flush { covers } => {
                covers.into_iter().for_each(|at| self.frames[at].durable = true);
                CompletionResult::Synced
            }
        };
        Completion { token, result }
    }
}

#[derive(Clone)]
struct Device(Rc<RefCell<Disk>>);

impl BackendDriver for Device {
    fn push(&mut self, op: IoOp) {
        let disk = &mut *self.0.borrow_mut();
        match op {
            IoOp::LogWrite { fd, token, barrier, .. } if token.class() == TokenClass::LogWrite => {
                let since = disk.unframed.take();
                disk.out.push((token, Work::Frame { at: disk.frames.len(), barrier }));
                disk.frames.push(FrameWrite { fd, since, landed: false, durable: false });
            }
            IoOp::LogWrite { token, .. } => disk.out.push((token, Work::Fill)),
            IoOp::Fdatasync { fd, token } => {
                let covers = disk.landed_in(fd);
                disk.out.push((token, Work::Flush { covers }));
            }
            // A name's: it covers no frame, and the ledger holds behind it.
            IoOp::DirSync { token, .. } => {
                disk.out.push((token, Work::Flush { covers: Vec::new() }));
            }
            IoOp::AcceptArm { .. }
            | IoOp::RecvArm { .. }
            | IoOp::RecvDisarm { .. }
            | IoOp::Send { .. }
            | IoOp::Close { .. }
            | IoOp::TierRead { .. }
            | IoOp::TierOpen { .. }
            | IoOp::TierCreate { .. } => {}
        }
    }

    fn submit_and_reap(
        &mut self,
        _: &mut BufferPool,
        _: Wait,
        out: &mut Vec<Completion>,
    ) -> std::io::Result<usize> {
        let disk = &mut *self.0.borrow_mut();
        let mut at = 0;
        while at < disk.out.len() {
            let flush = matches!(disk.out[at].1, Work::Flush { .. });
            let ended = if flush { disk.flushes_ended } else { disk.writes_ended };
            if disk.draws.next_below(100) < ended {
                let (token, work) = disk.out.remove(at);
                let done = disk.end(token, work);
                out.push(done);
            } else {
                at += 1;
            }
        }
        Ok(out.len())
    }

    fn register_pool(&mut self, _: &mut BufferPool) -> std::io::Result<()> {
        Ok(())
    }

    fn capabilities(&self) -> Capabilities {
        super::wire_rig::ScriptDriver::default().capabilities()
    }

    fn submit_stats(&self) -> SubmitStats {
        SubmitStats::default()
    }
}

/// What a run draws its cell from.
struct Shape {
    /// A namespace of that class is there, so segments are write-through.
    always: bool,
    flush_bound: u8,
    frames_in_flight: u8,
    seed: u64,
}

/// One durable cell over a [`Disk`].
struct Rig {
    plane: ServerPlane<NoopObserver, SimDisk>,
    reactor: CellLoop<Device, Rc<VirtualClock>>,
    clock: Rc<VirtualClock>,
    board: Arc<MemoryBoard>,
    files: SimDisk,
    disk: Rc<RefCell<Disk>>,
    /// When the `everysec` tick is next: a node's recovery arms its timer.
    tick: Nanos,
    /// The oldest `everysec` record staged since the last iteration.
    staged: Option<Nanos>,
    /// The greatest age at which one stood exposed.
    age_ms_max: u64,
}

impl Rig {
    /// A cell of small segments whose disk ends nothing yet.
    fn new(shape: Shape) -> Rig {
        let Shape { always, flush_bound, frames_in_flight, seed } = shape;
        let fabric = Mesh::new(1, MeshConfig::default()).into_iter().next().expect("one cell");
        let fsync = if always { FsyncClass::Always } else { FsyncClass::Everysec };
        let namespace = inf_store::NsSpec {
            id: NS,
            name: b"log".to_vec(),
            mode: NsMode::Durable,
            fsync: Some(fsync),
            policy: None,
            maxmemory: None,
            tier: None,
            path_entries_max: None,
        };
        let keys = KeyspaceSeed::Uncataloged { cfg: Default::default(), specs: vec![namespace] };
        let (node, admission) = NodeInfo::try_default().expect("fixture cache allocation");
        let board = Arc::new(MemoryBoard::new(1));
        *node.memory_board.borrow_mut() = Some(Arc::clone(&board));
        let (cell, node) = (CellId(0), Rc::new(node));
        let (mut plane, serve_mark, timer_set, executor) =
            ServerPlane::new(cell, 1, -1, keys, fabric, node, admission, NoopObserver, false)
                .expect("the plane");
        let files = SimDisk::new();
        files.create_dir_all("/data/shard-0/log".as_ref()).expect("the log directory");
        files.create_dir_all("/data/shard-0/ckpt".as_ref()).expect("the checkpoint directory");
        let io_mode = if always { SegmentIoMode::Direct } else { SegmentIoMode::Buffered };
        let segment = SegmentConfig { segment_bytes: 64 << 10, io_mode, ..Default::default() };
        let staging = StagingConfig { capacity_bytes: 16 << 10, frames_in_flight };
        let geometry = LogGeometry::new(staging, segment).expect("a legal geometry");
        let cfg = crate::DurableConfig {
            data_dir: "/data".into(),
            geometry,
            ckpt: inf_log::CkptConfig { interval_bytes: u64::MAX, ..Default::default() },
            recover: Default::default(),
            flush_bound,
            fua_p50_us_probed: 0,
            device: Default::default(),
            fill: Default::default(),
            group: Default::default(),
            ack_wakes_per_turn: crate::limits::ACK_WAKES_PER_TURN,
        };
        let rotor = SegmentRotor::create_fresh(files.clone(), "/data/shard-0/log".into(), geometry)
            .expect("a segment");
        plane.enable_durable(files.clone(), &cfg, 0, rotor, None).expect("the durable cell");
        let disk = Rc::new(RefCell::new(Disk {
            out: Vec::new(),
            frames: Vec::new(),
            unframed: None,
            draws: SplitMix64::new(seed),
            writes_ended: 0,
            flushes_ended: 0,
        }));
        let clock = Rc::new(VirtualClock::default());
        let reactor = CellLoop::new(
            Device(Rc::clone(&disk)),
            Rc::clone(&clock),
            BufferPool::new(4, 4096),
            LoopConfig::default(),
            serve_mark,
            timer_set,
            executor,
        );
        Rig {
            plane,
            reactor,
            clock,
            board,
            files,
            disk,
            tick: Nanos::from_secs(1),
            staged: None,
            age_ms_max: 0,
        }
    }

    /// Stages a record of `class`, where the staging buffer has room.
    fn stage(&mut self, class: FsyncClass, value: &[u8]) {
        let effect = MutationEffect::StringSet { ns: NS, key: b"key", value };
        let mut durable = self.plane.shared.durable.borrow_mut();
        let cell = durable.as_mut().expect("a durable cell");
        if !matches!(cell.admit(value.len() + 64), crate::durable::LogAdmission::Fits) {
            return;
        }
        cell.stage(&effect, class);
        if class == FsyncClass::Everysec {
            self.staged = self.staged.or(Some(self.clock.now()));
        }
    }

    /// A blob writer's extent: its flush covers no frame and holds the next.
    fn open_extent(&mut self) {
        let mut durable = self.plane.shared.durable.borrow_mut();
        let ledger = &mut durable.as_mut().expect("a durable cell").commit;
        // A full window makes no extent, as the writer that finds it so.
        let _ = ledger.register_extent(self.clock.now(), || {
            let extent = "/data/extent".as_ref();
            let made = self.files.create_meta(extent).or_else(|_| self.files.open_write(extent));
            made.map(|extent| (extent, ()))
        });
        // The tiered walk sends these, and this cell has no tiered namespace.
        ledger.issue_extent_syncs(|sync| {
            let flush = Work::Flush { covers: Vec::new() };
            self.disk.borrow_mut().out.push((crate::durable::fsync_token(sync.ticket), flush));
        });
    }

    /// One iteration, the tick ahead of it where a second has passed.
    fn run(&mut self) {
        if self.clock.now() >= self.tick {
            let mut durable = self.plane.shared.durable.borrow_mut();
            durable.as_mut().expect("a durable cell").on_everysec_tick();
            self.tick = self.clock.now() + Nanos::from_secs(1);
        }
        self.reactor.run_iteration(&mut self.plane).expect("the disk never fails");
        // The LOG step had these: the frame it sent, if any, is pushed next.
        let staged = self.staged.take();
        let mut disk = self.disk.borrow_mut();
        disk.unframed = disk.unframed.or(staged);
    }

    /// The instant on the board, by a reading one millisecond ahead, where a
    /// record of this very step has an age too.
    fn shown_ms(&self) -> Option<u64> {
        let read_ms = self.clock.now().as_millis() + 1;
        let age_ms = self.board.everysec_ages(read_ms).oldest_ms;
        (age_ms > 0).then(|| read_ms - age_ms)
    }

    /// The board against the disk: never a younger record than the oldest a
    /// cut takes, and never a maximum under an age one had.
    fn check(&mut self, at: &str) {
        let exposed_ms = self.disk.borrow().exposed().map(Nanos::as_millis);
        let shown_ms = self.shown_ms();
        assert!(
            exposed_ms.is_none_or(|exposed| shown_ms.is_some_and(|shown| shown <= exposed)),
            "everysec-age-young: {at}: a cut takes one of {exposed_ms:?} ms, INFO says {shown_ms:?}"
        );
        let now_ms = self.clock.now().as_millis();
        self.age_ms_max = self.age_ms_max.max(exposed_ms.map_or(0, |exposed| now_ms - exposed));
        let max_ms = self.board.everysec_ages(now_ms).max_ms;
        assert!(max_ms >= self.age_ms_max, "everysec-max-low: {at}: {max_ms}, {}", self.age_ms_max);
    }

    /// The disk ends all it has, the clock standing: then the board says
    /// what the disk says, to the millisecond.
    fn drain(&mut self, at: &str) {
        let ended = {
            let mut disk = self.disk.borrow_mut();
            let ended = (disk.writes_ended, disk.flushes_ended);
            (disk.writes_ended, disk.flushes_ended) = (100, 100);
            ended
        };
        let (mut quiet, mut turns) = (0, 0);
        while quiet < 3 {
            self.run();
            self.check(at);
            quiet = if self.disk.borrow().out.is_empty() { quiet + 1 } else { 0 };
            turns += 1;
            assert!(turns < 1_000, "the cell sends without end: {at}");
        }
        let mut disk = self.disk.borrow_mut();
        (disk.writes_ended, disk.flushes_ended) = ended;
        let exposed_ms = disk.exposed().map(Nanos::as_millis);
        drop(disk);
        assert_eq!(self.shown_ms(), exposed_ms, "everysec-age-stale: {at}: nothing is in flight");
    }
}

/// An `always` frame is in flight and never lands, so the `everysec` record
/// behind it has no frame; its age counts from its own iteration all the
/// same, and a later record leaves it.
#[test]
fn a_held_records_mark_is_on_the_board_by_the_end_of_its_iteration() {
    let mut rig = Rig::new(Shape { always: true, flush_bound: 1, frames_in_flight: 1, seed: 0 });
    let mut stage = |class| {
        rig.clock.advance(Nanos::from_millis(10));
        rig.stage(class, b"");
        rig.run();
        let frames = rig.plane.durable_stats().expect("a durable cell").frames_queued;
        (frames, rig.board.everysec_ages(1_000), rig.board.everysec_ages(100))
    };
    let (frames, ages, _) = stage(FsyncClass::Always);
    assert_eq!(frames, 1, "VACUOUS: no frame is in flight");
    assert_eq!(ages, EverysecAges::default(), "an `always` record sets no mark");
    for _ in 0..2 {
        let (frames, _, ages) = stage(FsyncClass::Everysec);
        assert_eq!(frames, 1, "VACUOUS: the second frame is not held");
        let held = EverysecAges { oldest_ms: 80, max_ms: 80 };
        assert_eq!(ages, held, "mark-unsaid: the oldest was staged at 20 ms");
    }
}

/// Runs over a disk that ends writes and flushes in any order: at the end of
/// each iteration the board says no younger record than the oldest a cut
/// takes, with nothing in flight it says that one, and once the tick has
/// flushed an idle cell it says none.
#[test]
fn the_board_never_says_a_younger_record_than_a_cut_takes() {
    let (mut reached, mut uncovered) = ([0; 8], 0);
    for seed in 0..48 {
        let mut rng = SplitMix64::new(seed);
        let always = seed % 2 == 1;
        let mut rig = Rig::new(Shape {
            always,
            flush_bound: if seed % 4 < 2 { 1 } else { 2 },
            frames_in_flight: [1, 2, 3][seed as usize / 4 % 3],
            seed: !seed,
        });
        // No cell stages in the first millisecond of 1970, the board's `None`.
        rig.clock.advance(Nanos::from_millis(1));
        let mut value = vec![0; 6_000];
        value.iter_mut().for_each(|byte| *byte = rng.next_u64() as u8);
        for turn in 0..1_200 {
            let at = format!("seed {seed} turn {turn}");
            if turn % 100 == 0 {
                let mut disk = rig.disk.borrow_mut();
                disk.writes_ended = [100, 60, 20][rng.next_below(3) as usize];
                disk.flushes_ended = [100, 30, 4][rng.next_below(3) as usize];
            }
            rig.clock.advance(Nanos::from_micros(rng.next_below(30_000)));
            if rng.next_below(30) == 0 {
                rig.open_extent();
            }
            for _ in 0..rng.next_below(3) {
                let class = if always && rng.next_below(3) == 0 {
                    FsyncClass::Always
                } else {
                    FsyncClass::Everysec
                };
                rig.stage(class, &value[..rng.next_below(6_000) as usize]);
            }
            rig.run();
            rig.check(&at);
            uncovered += u32::from(rig.shown_ms().is_some());
            if rng.next_below(40) == 0 {
                rig.drain(&at);
            }
        }
        for _ in 0..3 {
            rig.clock.advance(Nanos::from_secs(1));
            rig.drain(&format!("seed {seed}, idle"));
        }
        assert_eq!(rig.shown_ms(), None, "everysec-mark-stays: seed {seed}: the cell is idle");
        let stats = rig.plane.durable_stats().expect("a durable cell");
        let counts = [
            stats.fsyncs_linked,
            stats.fsyncs_fua,
            stats.fsyncs_standalone,
            stats.fsyncs_completion,
            stats.fsyncs_seal,
            stats.frame_waits_barrier,
            stats.frame_waits_rotation + stats.frame_waits_ledger,
            stats.frame_waits_extent,
        ];
        reached.iter_mut().zip(counts).for_each(|(sum, count)| *sum += count);
    }
    assert!(reached.iter().all(|&count| count > 40), "VACUOUS: {reached:?}");
    assert!(uncovered > 1_000, "VACUOUS: a record stood uncovered at {uncovered} readings");
}
