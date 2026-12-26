//! The `everysec` mark on the node's board (ADR-0263 D3): it is there by the
//! end of the iteration that staged the record, a held frame's record with
//! the rest, because the cell may park at that end and run no other until a
//! timer. The node's wire test reads the age over a flush; here one iteration
//! runs and the board is read before the next.

use inf_alloc::BufferPool;
use inf_fabric::{Mesh, MeshConfig};
use inf_foundation::time::VirtualClock;
use inf_log::fs::sim::SimDisk;
use inf_log::{LogGeometry, SegmentConfig, SegmentRotor, StagingConfig};
use inf_runtime::{CellLoop, LoopConfig};

use super::wire_rig::ScriptDriver;
use super::*;
use crate::control::{EverysecAges, MemoryBoard};

/// One durable cell whose device takes every write and ends none.
struct Rig {
    plane: ServerPlane<NoopObserver, SimDisk>,
    reactor: CellLoop<ScriptDriver, Rc<VirtualClock>>,
    clock: Rc<VirtualClock>,
    board: Arc<MemoryBoard>,
}

impl Rig {
    fn new() -> Rig {
        let fabric = Mesh::new(1, MeshConfig::default()).into_iter().next().expect("one cell");
        let seed = KeyspaceSeed::Uncataloged { cfg: Default::default(), specs: Vec::new() };
        let (node, admission) = NodeInfo::try_default().expect("fixture cache allocation");
        let board = Arc::new(MemoryBoard::new(1));
        *node.memory_board.borrow_mut() = Some(Arc::clone(&board));
        let (cell, node) = (CellId(0), Rc::new(node));
        let (mut plane, serve_mark, timer_set, executor) =
            ServerPlane::new(cell, 1, -1, seed, fabric, node, admission, NoopObserver, false)
                .expect("the plane");
        let disk = SimDisk::new();
        disk.create_dir_all("/data/shard-0/log".as_ref()).expect("the log directory");
        disk.create_dir_all("/data/shard-0/ckpt".as_ref()).expect("the checkpoint directory");
        let segment = SegmentConfig { segment_bytes: 16 << 10, ..Default::default() };
        let geometry = LogGeometry::new(StagingConfig::with_capacity(4 << 10), segment)
            .expect("a legal geometry");
        let cfg = crate::DurableConfig {
            data_dir: "/data".into(),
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
        let rotor = SegmentRotor::create_fresh(disk.clone(), "/data/shard-0/log".into(), geometry)
            .expect("a segment");
        plane.enable_durable(disk, &cfg, 0, rotor, None).expect("the durable cell");
        let clock = Rc::new(VirtualClock::default());
        let reactor = CellLoop::new(
            ScriptDriver::default(),
            Rc::clone(&clock),
            BufferPool::new(4, 4096),
            LoopConfig::default(),
            serve_mark,
            timer_set,
            executor,
        );
        Rig { plane, reactor, clock, board }
    }

    /// Ten milliseconds on, a record of `class` is staged and one iteration
    /// runs; answers the frames queued so far.
    fn stage(&mut self, class: FsyncClass) -> u64 {
        self.clock.advance(Nanos::from_millis(10));
        let effect = MutationEffect::Delete { ns: NsId(1), key: b"key" };
        let mut durable = self.plane.shared.durable.borrow_mut();
        durable.as_mut().expect("a durable cell").stage(&effect, class);
        drop(durable);
        self.reactor.run_iteration(&mut self.plane).expect("the scripted driver never fails");
        self.plane.durable_stats().expect("a durable cell").frames_queued
    }
}

/// An `always` frame is in flight and never lands, so the `everysec` record
/// behind it has no frame; its age counts from its own iteration all the
/// same, and a later record leaves it.
#[test]
fn a_held_records_mark_is_on_the_board_by_the_end_of_its_iteration() {
    let mut rig = Rig::new();
    let at = |rig: &Rig, unix_ms| rig.board.everysec_ages(unix_ms);
    assert_eq!(rig.stage(FsyncClass::Always), 1, "VACUOUS: no frame is in flight");
    assert_eq!(at(&rig, 1_000), EverysecAges::default(), "an `always` record sets no mark");
    for _ in 0..2 {
        assert_eq!(rig.stage(FsyncClass::Everysec), 1, "VACUOUS: the second frame is not held");
        let ages = EverysecAges { oldest_ms: 80, max_ms: 80 };
        assert_eq!(at(&rig, 100), ages, "mark-unsaid: the oldest was staged at 20 ms");
    }
}
