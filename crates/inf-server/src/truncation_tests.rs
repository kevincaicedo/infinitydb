//! A segment below the durable floor leaves the live log in one slice and
//! its file is owed to the worker from then on: no later slice finds it by
//! the rotor. Each test boots one cell over sealed segments that a recovered
//! checkpoint covers, runs the loop's own MAINTAIN, and reads the directory.

use inf_alloc::BufferPool;
use inf_fabric::{Mesh, MeshConfig};
use inf_foundation::CellCount;
use inf_foundation::time::VirtualClock;
use inf_log::fs::DueUnlink;
use inf_log::fs::sim::{DiskCall, DiskFile, SimDisk, SimFile};
use inf_log::{
    FrameBuilder, FrameLayout, FrameStamp, LogGeometry, Lsn, RecordView, SegmentConfig, SegmentId,
    SegmentRotor, StagingConfig,
};
use inf_runtime::{CellLoop, LoopConfig};

use super::wire_rig::ScriptDriver;
use super::*;
use crate::control::ControlInbox;
use crate::tier_retire::DetachedTier;

const DATA: &str = "/data";
const LOG: &str = "/data/shard-0/log";
/// The sealed segments, all below the floor.
const SEALED: usize = 8;
/// What the first slice takes of them: half the backlog, over the two a slice
/// of the retry queue takes.
const FIRST_SLICE: usize = 4;

pub(super) struct Rig {
    pub(super) plane: ServerPlane<NoopObserver, SimDisk>,
    reactor: CellLoop<ScriptDriver, VirtualClock>,
    disk: SimDisk,
    control: Option<Worker>,
}

/// The control thread's side, drained when the test says.
struct Worker {
    handle: Arc<ControlHandle>,
    inbox: ControlInbox,
    _tier: DetachedTier<SimFile>,
}

/// A rotor whose segments `0..SEALED` are sealed and whose next is active.
fn rotated(disk: &SimDisk, geometry: LogGeometry) -> SegmentRotor<SimDisk> {
    let mut rotor =
        SegmentRotor::create_fresh(disk.clone(), LOG.into(), geometry).expect("a segment");
    let mut seq = 0;
    while rotor.active_segment() != SegmentId(SEALED as u32) {
        rotor.maintain(0).expect("the next segment");
        let mut frame = FrameBuilder::new();
        let value = [0x5A; 1_000];
        frame.append(&RecordView::StringPostImage { ns: NsId(1), key: b"key", value: &value });
        let slot = rotor.begin_frame(frame.frame_len(), 0).expect("a slot");
        seq += 1;
        let stamp = FrameStamp { epoch: 1, seq, covered_lsn: 0 };
        let bytes = frame.finalize(slot.first_record_lsn(), stamp, FrameLayout::Packed);
        rotor.commit_frame(slot, bytes).expect("the frame");
    }
    rotor
}

impl Rig {
    pub(super) fn new(control: bool) -> Rig {
        let fabric = Mesh::new(1, MeshConfig::default()).into_iter().next().expect("one cell");
        let seed = KeyspaceSeed::Uncataloged { cfg: Default::default(), specs: Vec::new() };
        let (node, admission) = NodeInfo::try_default().expect("fixture cache allocation");
        let (mut plane, serve_mark, timer_set, executor) = ServerPlane::new(
            CellId(0),
            1,
            -1,
            seed,
            fabric,
            Rc::new(node),
            admission,
            NoopObserver,
            false,
        )
        .expect("the plane");
        let control = control.then(|| {
            let cells = CellCount::new(1).expect("one cell");
            let (handle, inbox, issuers, tier) =
                ControlHandle::detached::<SimDisk>(cells, 0).expect("an empty catalog boots");
            let issuer = issuers.cells.into_iter().next().expect("the cell's issuer");
            plane.set_control(Arc::clone(&handle), issuer).expect("the cell's own issuer");
            Worker { handle, inbox, _tier: tier }
        });
        let disk = SimDisk::new();
        disk.create_dir_all(LOG.as_ref()).expect("the log directory");
        disk.create_dir_all("/data/shard-0/ckpt".as_ref()).expect("the checkpoint directory");
        let segment = SegmentConfig { segment_bytes: 16 << 10, ..Default::default() };
        let geometry = LogGeometry::new(StagingConfig::with_capacity(4 << 10), segment);
        let geometry = geometry.expect("a legal geometry");
        let cfg = crate::DurableConfig {
            data_dir: DATA.into(),
            geometry,
            ckpt: inf_log::CkptConfig::default(),
            recover: Default::default(),
            flush_bound: 1,
            fua_p50_us_probed: 0,
            device: Default::default(),
            fill: Default::default(),
            group: Default::default(),
            ack_wakes_per_turn: crate::limits::ACK_WAKES_PER_TURN,
        };
        let rotor = rotated(&disk, geometry);
        let floor = Lsn::new(SegmentId(SEALED as u32), 0);
        let shard = std::path::Path::new("/data/shard-0");
        let unit = inf_log::UnitFixture::new(1, floor, inf_store::KeyHasher::default().identity());
        #[allow(
            clippy::disallowed_methods,
            reason = "manifest: test-only: the fixture's unit (ADR-0221 D5)"
        )]
        inf_log::write_unit(&disk, shard, &unit).expect("the unit");
        let recovered = inf_log::RecoveredUnit::read(&disk, shard).expect("the unit reads");
        assert!(recovered.is_some(), "VACUOUS: no unit was recovered");
        plane.enable_durable(disk.clone(), &cfg, 0, rotor, recovered).expect("the durable cell");
        let reactor = CellLoop::new(
            ScriptDriver::default(),
            VirtualClock::default(),
            BufferPool::new(4, 4096),
            LoopConfig::default(),
            serve_mark,
            timer_set,
            executor,
        );
        let rig = Rig { plane, reactor, disk, control };
        assert_eq!(rig.covered(), SEALED, "VACUOUS: the floor covers every sealed segment");
        rig
    }

    pub(super) fn turn(&mut self) {
        self.reactor.run_iteration(&mut self.plane).expect("the scripted driver never fails");
    }

    /// The worker takes everything queued.
    fn work(&mut self) {
        let worker = self.control.as_mut().expect("a rig with a worker");
        worker.inbox.drain(&self.disk, DATA.as_ref()).expect("no catalog request is queued");
    }

    /// The files of the covered segments that stand.
    fn covered(&self) -> usize {
        #[allow(clippy::disallowed_methods, reason = "listing: test-only, the disk's own names")]
        let names = self.disk.list_dir(LOG.as_ref()).expect("the log directory");
        let ids = names.iter().filter_map(|name| inf_log::parse_segment_file_name(name));
        ids.filter(|id| *id < SegmentId(SEALED as u32)).count()
    }

    fn forgotten(&self) -> u64 {
        self.plane.durable_stats().expect("a durable cell").segments_truncated
    }

    /// Every covered segment's file is gone, by one unlink the disk was asked.
    fn assert_removed_once(&self) {
        assert_eq!(self.covered(), 0, "a covered segment's file is left");
        let file = DiskFile::Segment;
        let unlinks = self.disk.call_cursor_oldest().take();
        let unlinks = unlinks.iter().filter(|entry| entry.call == DiskCall::Remove { file });
        assert_eq!(unlinks.count(), SEALED, "a file was unlinked twice");
    }
}

/// With room in the worker's queue each file is handed over in the slice that
/// forgets its segment, however many that slice takes.
#[test]
fn a_forgotten_segments_file_goes_with_its_slice() {
    let mut rig = Rig::new(true);
    rig.turn();
    assert_eq!((rig.forgotten(), rig.covered()), (FIRST_SLICE as u64, SEALED));
    rig.work();
    assert_eq!(rig.covered(), SEALED - FIRST_SLICE);
    for _ in 0..SEALED {
        rig.turn();
        rig.work();
    }
    rig.assert_removed_once();
}

/// A full queue refuses every file while the segments are forgotten all the
/// same. Each refused file is kept, and goes once the queue has room.
#[test]
fn a_file_the_full_queue_refused_goes_when_there_is_room() {
    let mut rig = Rig::new(true);
    let handle = Arc::clone(&rig.control.as_ref().expect("a worker").handle);
    #[allow(clippy::disallowed_methods, reason = "unlink: test-only, a name of no file")]
    let filler = || DueUnlink::of("/data/no-file".into());
    while handle.request_unlink(filler()) {}
    for _ in 0..SEALED {
        rig.turn();
    }
    assert_eq!(rig.forgotten(), SEALED as u64, "VACUOUS: a segment is still the rotor's");
    assert!(!handle.request_unlink(filler()), "VACUOUS: the queue had room");
    rig.work();
    assert_eq!(rig.covered(), SEALED, "VACUOUS: a file was in the full queue");
    for _ in 0..SEALED {
        rig.turn();
        rig.work();
    }
    rig.assert_removed_once();
}

/// A cell with no worker unlinks in the slice itself.
#[test]
fn a_cell_with_no_worker_unlinks_in_its_slice() {
    let mut rig = Rig::new(false);
    rig.turn();
    let left = SEALED - FIRST_SLICE;
    assert_eq!((rig.forgotten(), rig.covered()), (FIRST_SLICE as u64, left));
    for _ in 0..SEALED {
        rig.turn();
    }
    rig.assert_removed_once();
}
