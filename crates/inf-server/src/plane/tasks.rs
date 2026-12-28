//! The plane's task table (ADR-0177 D2): a task lives as long as the owner it serves. One class
//! per future the plane runs: `conn` (a connection's pump, made at its admission), the three
//! peer pumps (made at plane start, before the cell serves, never ending) and the two MAINTAIN
//! reads (made under a permit, ending with their read). Each class is registered and reserved
//! here from the same function item, so a `Foreign` answer is this module's pairing gone wrong.

use inf_foundation::bounded::{AssemblyFull, Cap, CapError};
use inf_runtime::{CellExecutor, ExecutorLayout, TaskAdmission, TaskClass, TaskId, TaskPermit};

use super::*;
use crate::limits::{GATE_UNITS_PER_CONN_TASK, PeerTaskCaps, PlaneTaskCaps};

/// The eight classes' handles and their caps, one field of `Shared`.
pub(super) struct PlaneTasks {
    conn: (TaskClass, Cap),
    peers: Option<PeerTasks>,
    compact: (TaskClass, Cap),
    shadow: (TaskClass, Cap),
    #[cfg_attr(
        not(feature = "doc"),
        allow(dead_code, reason = "a build without documents registers the class, spawns none")
    )]
    idx_rebuild: (TaskClass, Cap),
}

/// The three peer pumps' classes and the lanes', at a cell with peers.
struct PeerTasks {
    ns_apply: (TaskClass, Cap),
    owner_pub: (TaskClass, Cap),
    gated: (TaskClass, Cap),
    blob_lane: (TaskClass, Cap),
}

/// The long-lived peer pumps' ids, which their owners wake by (ADR-0177 D2): the
/// `ns-apply` pump of each peer in peer order, the `owner-pub` and the `gated` pump.
pub(super) struct PeerPumps {
    ns_apply: Vec<TaskId>,
    pub(super) owner_pub: TaskId,
    pub(super) gated: TaskId,
}

impl PeerPumps {
    /// The `ns-apply` pump that serves `origin`, a peer of `cell`.
    pub(super) fn ns_apply(&self, cell: CellId, origin: CellId) -> TaskId {
        self.ns_apply[peer_index(cell, origin)]
    }
}

/// `origin`'s place among `cell`'s peers: the cells in order, `cell` left out.
pub(super) fn peer_index(cell: CellId, origin: CellId) -> usize {
    debug_assert_ne!(cell, origin, "a cell is not its own peer");
    let origin = usize::from(origin.0);
    if origin > usize::from(cell.0) { origin - 1 } else { origin }
}

/// The peer of `cell` at `index`: [`peer_index`]'s inverse.
pub(super) fn peer_at(cell: CellId, index: usize) -> CellId {
    let id = u16::try_from(index).unwrap_or(u16::MAX);
    if id >= cell.0 { CellId(id + 1) } else { CellId(id) }
}

impl PlaneTasks {
    /// Registers the eight classes on `layout`, each from the function item it runs. Every
    /// class's cap is named, so a class the caps gain is a compile error here until it is
    /// registered.
    pub(super) fn register<O: PlaneObserver + 'static, F: SegmentFs + Clone + 'static>(
        layout: &mut ExecutorLayout,
        caps: &PlaneTaskCaps,
    ) -> Result<PlaneTasks, CapError> {
        let PlaneTaskCaps { conn: conn_cap, peers, compact, shadow, idx_rebuild } = caps;
        #[cfg(not(inf_canary_conn_slots_doubled))]
        let conn = layout.class(&pump::<O, F>, *conn_cap)?;
        // Canary: the class is built over `(1 + k) C` slots, `k` from its own stride.
        #[cfg(inf_canary_conn_slots_doubled)]
        let conn = layout.class(
            &pump::<O, F>,
            crate::limits::conn_slots_doubled(
                *conn_cap,
                ExecutorLayout::slot_shape(&pump::<O, F>).0,
            )?,
        )?;
        let peers = match peers {
            None => None,
            Some(PeerTaskCaps { ns_apply, owner_pub, gated, blob_lane }) => Some(PeerTasks {
                ns_apply: (layout.class(&ns_apply_pump::<O, F>, *ns_apply)?, *ns_apply),
                owner_pub: (layout.class(&owner_pub_pump::<O, F>, *owner_pub)?, *owner_pub),
                gated: (layout.class(&gated_pump::<O, F>, *gated)?, *gated),
                blob_lane: (layout.class(&lane_task::<O, F>, *blob_lane)?, *blob_lane),
            }),
        };
        let compact = (layout.class(&compact_pump::<O, F>, *compact)?, *compact);
        let shadow = (layout.class(&shadow_pump::<O, F>, *shadow)?, *shadow);
        let idx_rebuild =
            (layout.class(&idx_ddl::cell_rebuild::<O, F>, *idx_rebuild)?, *idx_rebuild);
        Ok(PlaneTasks { conn: (conn, *conn_cap), peers, compact, shadow, idx_rebuild })
    }

    /// The `conn` tasks held (alive and Retired), the Retired among them, and
    /// the class's slots, the cell's share `C`: O1's first owner and its bound.
    pub(super) fn conn_tasks(&self, executor: &CellExecutor) -> (u32, u32, u32) {
        let (class, cap) = self.conn;
        (executor.class_tasks(class), executor.class_retired(class), cap.entries_max())
    }

    /// Compaction chains MAINTAIN may still start this pass.
    pub(super) fn compact_room(&self, executor: &CellExecutor) -> u32 {
        room(executor, self.compact)
    }

    /// Shadow reads MAINTAIN may still start this pass.
    pub(super) fn shadow_room(&self, executor: &CellExecutor) -> u32 {
        room(executor, self.shadow)
    }
}

/// The slots of `class` no task holds.
fn room(executor: &CellExecutor, (class, cap): (TaskClass, Cap)) -> u32 {
    // Canary: the room reads short at every pass, none free, so MAINTAIN paces
    // every namespace with work.
    if cfg!(inf_canary_maint_room_short) {
        return 0;
    }
    cap.entries_max().saturating_sub(executor.class_tasks(class))
}

/// A class's permit, or `None` at `Full`, the crossing its host answers.
fn granted<Fut>(admission: TaskAdmission<'_, Fut>) -> Option<TaskPermit<'_, Fut>> {
    match admission {
        TaskAdmission::Granted(permit) => Some(permit),
        TaskAdmission::Full => None,
        // This module registers and reserves each class from one function item, so another
        // future type or another layout's class here is an assembly defect.
        TaskAdmission::Foreign => panic!("a plane task class reserved for another future"),
        // A slot retires after 2^64 - 1 uses: the cell's fail-stop (ADR-0177 D7).
        TaskAdmission::Exhausted => panic!("a plane task class retired every slot"),
    }
}

/// Admits a connection and makes its pump in one step (ADR-0123 A1, ADR-0177 D2): the `conn`
/// permit first, so a full class refuses the accept before anything is installed; then the
/// task's gate units (ADR-0177 D4), which leave and return with it; then the slot, whose key
/// the pump serves; the pump's first poll finds no command and parks. `None` when the class,
/// the gate's units or the slab is full, or the allocator refuses the connection's queue:
/// nothing was installed or made.
pub(super) fn admit_conn<O: PlaneObserver + 'static, F: SegmentFs + Clone + 'static>(
    executor: &mut CellExecutor,
    shared: &Rc<Shared<O, F>>,
    conn: impl FnOnce(TaskId, ConnQueue) -> Conn,
) -> Option<ConnKey> {
    let permit = granted(executor.reserve(shared.tasks.conn.0))?;
    let units = shared.gate.borrow().units(GATE_UNITS_PER_CONN_TASK)?;
    let Ok(queue) = ConnQueue::build(&shared.census) else {
        shared.node.conn_queue_refused.set(shared.node.conn_queue_refused.get() + 1);
        return None;
    };
    shared.conns.borrow_mut().insert_with(|key| {
        let pump_shared = Rc::clone(shared);
        let units = units.of_connection(key.slot);
        conn(permit.spawn_local(move || pump(pump_shared, key, units)), queue)
    })
}

/// Plane start's witness: only a successful [`start_peer_pumps`] returns one, and plane start
/// takes the plane's `Shared`, which holds every owner of the cell, so a boot arrival that
/// completes with it completes after them (ADR-0149 D1). Its private field keeps every other
/// module from making one.
#[derive(Debug)]
pub(crate) struct PlaneStarted(());

/// Plane start (ADR-0177 D2): the peer pumps, made in the cell's setup before its loop's first
/// iteration, so each `Assembly` class is full at the serve mark. Their first polls find their
/// queues empty and park. A cell with no peers makes none. Returns the pumps' ids and the
/// plane's start witness.
pub(super) fn start_peer_pumps<O: PlaneObserver + 'static, F: SegmentFs + Clone + 'static>(
    executor: &mut CellExecutor,
    shared: &Rc<Shared<O, F>>,
) -> Result<(Option<PeerPumps>, PlaneStarted), AssemblyFull> {
    let Some(peers) = &shared.tasks.peers else {
        return Ok((None, PlaneStarted(())));
    };
    let (ns_class, ns_cap) = peers.ns_apply;
    let mut ns_apply = Vec::with_capacity(usize::from(shared.cells) - 1);
    for origin in (0..shared.cells).filter(|&origin| origin != shared.cell.0) {
        let permit = granted(executor.reserve(ns_class)).ok_or(AssemblyFull::new(ns_cap))?;
        let pump_shared = Rc::clone(shared);
        ns_apply.push(permit.spawn_local(move || ns_apply_pump(pump_shared, origin)));
    }
    // Canary: plane start makes one `ns-apply` pump more than the class's `N - 1` slots.
    #[cfg(inf_canary_ns_apply_pump_extra)]
    {
        let permit = granted(executor.reserve(ns_class)).ok_or(AssemblyFull::new(ns_cap))?;
        let (pump_shared, own) = (Rc::clone(shared), shared.cell.0);
        ns_apply.push(permit.spawn_local(move || ns_apply_pump(pump_shared, own)));
    }
    // The owner pump's units: one leg toward each peer (ADR-0177 D2).
    let owner_units = || {
        let units = shared.gate.borrow().units(u32::from(shared.cells) - 1);
        units.ok_or(AssemblyFull::new(peers.owner_pub.1))
    };
    let units = owner_units()?;
    let owner_pub =
        start_one(executor, peers.owner_pub, || owner_pub_pump(Rc::clone(shared), units))?;
    // Canary: plane start makes a second `owner-pub` pump.
    #[cfg(inf_canary_owner_pub_pump_extra)]
    {
        let units = owner_units()?;
        start_one(executor, peers.owner_pub, || owner_pub_pump(Rc::clone(shared), units))?;
    }
    let gated = start_one(executor, peers.gated, || gated_pump(Rc::clone(shared)))?;
    // Canary: plane start makes a second `gated` pump.
    #[cfg(inf_canary_gated_pump_extra)]
    start_one(executor, peers.gated, || gated_pump(Rc::clone(shared)))?;
    Ok((Some(PeerPumps { ns_apply, owner_pub, gated }), PlaneStarted(())))
}

/// One plane-start pump of `class`, or the assembly's refusal naming its row.
fn start_one<Fut: Future<Output = ()> + 'static>(
    executor: &mut CellExecutor,
    (class, cap): (TaskClass, Cap),
    make: impl FnOnce() -> Fut,
) -> Result<TaskId, AssemblyFull> {
    let permit = granted(executor.reserve::<Fut>(class)).ok_or(AssemblyFull::new(cap))?;
    Ok(permit.spawn_local(make))
}

/// Lane tasks for the lanes that wait (ADR-0255 D3), as many as there are and
/// the class has slots. Each is made at need under its permit and ends when no
/// lane waits, so a task that finds the line empty costs one poll.
pub(super) fn spawn_lanes<O: PlaneObserver + 'static, F: SegmentFs + Clone + 'static>(
    executor: &mut CellExecutor,
    shared: &Rc<Shared<O, F>>,
) {
    let Some(peers) = &shared.tasks.peers else { return };
    for _ in 0..shared.ns_applies.borrow().lanes_waiting() {
        let Some(permit) = granted(executor.reserve(peers.blob_lane.0)) else { return };
        let shared = Rc::clone(shared);
        let _ = permit.spawn_local(move || lane_task(shared));
    }
}

/// A compaction read chain under its permit, polled once in place; `false` at `Full`, its read
/// not made (MAINTAIN reads the room before it takes one, so derived never).
pub(super) fn spawn_compact<O: PlaneObserver + 'static, F: SegmentFs + Clone + 'static>(
    executor: &mut CellExecutor,
    shared: &Rc<Shared<O, F>>,
    read: crate::tier_cell::CompactRead,
) -> bool {
    let Some(permit) = granted(executor.reserve(shared.tasks.compact.0)) else {
        return false;
    };
    let shared = Rc::clone(shared);
    let _ = permit.poll_immediate(move || compact_pump(shared, read));
    true
}

/// A shadow read under its permit, polled once in place; `false` at `Full`, as
/// [`spawn_compact`].
pub(super) fn spawn_shadow<O: PlaneObserver + 'static, F: SegmentFs + Clone + 'static>(
    executor: &mut CellExecutor,
    shared: &Rc<Shared<O, F>>,
    ns: NsId,
    read: inf_store::ShadowRead,
) -> bool {
    let Some(permit) = granted(executor.reserve(shared.tasks.shadow.0)) else {
        return false;
    };
    let shared = Rc::clone(shared);
    let _ = permit.poll_immediate(move || shadow_pump(shared, ns, read));
    true
}

/// Step (2)'s spawn (ADR-0233 D2, D4): the `idx-rebuild` permit and its one
/// unit, then, under the store's borrow, the next asked request moves
/// `InFlight`; the program is made and polled once in place after that
/// borrow ends, since its first step borrows the store. Nothing is made
/// when the slot is held (the request stays asked, counted waiting) or no
/// request is asked: the permit and the unit drop with nothing made.
#[cfg(feature = "doc")]
pub(super) fn spawn_idx_rebuild<O: PlaneObserver + 'static, F: SegmentFs + Clone + 'static>(
    executor: &mut CellExecutor,
    shared: &Rc<Shared<O, F>>,
    control: std::sync::Arc<crate::control::ControlHandle>,
) {
    let Some(permit) = granted(executor.reserve(shared.tasks.idx_rebuild.0)) else { return };
    // `gate_units` counts the class's unit at every cell count, one cell too.
    let Some(units) = shared.gate.borrow().units(crate::limits::GATE_UNITS_PER_IDX_REBUILD_TASK)
    else {
        debug_assert!(false, "a granted idx-rebuild permit finds its unit");
        return;
    };
    let begun = shared.store.borrow_mut().idx_rebuild_begin(shared.idx_rebuild_after.get());
    let Some(start) = begun else { return };
    shared.idx_rebuild_after.set(Some(start.id));
    let shared = Rc::clone(shared);
    let _ = permit.poll_immediate(move || idx_ddl::cell_rebuild(shared, units, (start, control)));
}

#[cfg(test)]
mod tests {
    //! The shipped classes' layout (ADR-0194 A1): each class slab at its chunk.

    use inf_foundation::bounded::CapCensus;
    use inf_log::fs::StdSegmentFs;

    use super::*;
    use crate::config::ConfigStore;
    use crate::limits::BLOB_LANE_FUTURE_BYTES_MAX;

    type O = NoopObserver;
    type F = StdSegmentFs;

    /// The node's layout at 4 and 16 cells and at one cell of `C` = 10,000: every class
    /// registers, each at the chunk its slot's bytes take, `c(s)`. Each stride and chunk is
    /// printed for the ticket.
    #[test]
    fn every_class_registers_at_its_chunk() {
        let shapes = [
            ("conn", ExecutorLayout::slot_shape(&pump::<O, F>)),
            ("ns-apply", ExecutorLayout::slot_shape(&ns_apply_pump::<O, F>)),
            ("owner-pub", ExecutorLayout::slot_shape(&owner_pub_pump::<O, F>)),
            ("gated", ExecutorLayout::slot_shape(&gated_pump::<O, F>)),
            ("blob-lane", ExecutorLayout::slot_shape(&lane_task::<O, F>)),
            ("compact", ExecutorLayout::slot_shape(&compact_pump::<O, F>)),
            ("shadow", ExecutorLayout::slot_shape(&shadow_pump::<O, F>)),
            ("idx-rebuild", ExecutorLayout::slot_shape(&idx_ddl::cell_rebuild::<O, F>)),
        ];
        for (class, (stride, chunk)) in shapes {
            println!("every_class_registers_at_its_chunk: {class}: {stride} B, c {chunk}");
        }
        let (lane, _) = ExecutorLayout::slot_shape(&lane_task::<O, F>);
        assert!(lane <= BLOB_LANE_FUTURE_BYTES_MAX, "a lane's task slot takes {lane} B");
        let config = ConfigStore::default();
        for cells in [4u16, 16, 1] {
            let caps = crate::limits::plane_task_caps(config.boot_share(cells), cells)
                .expect("the default caps");
            let (census, _mark) = CapCensus::new(CellId(0));
            let mut layout = ExecutorLayout::new(&census);
            let tasks = PlaneTasks::register::<O, F>(&mut layout, &caps)
                .unwrap_or_else(|error| panic!("{cells} cells: class-refused: {error}"));
            let executor = layout
                .build()
                .unwrap_or_else(|error| panic!("{cells} cells: class-refused: {error}"));
            assert_eq!(executor.class_tasks(tasks.conn.0), 0, "{cells} cells");
            println!(
                "every_class_registers_at_its_chunk: {cells} cells: conn {}, header array {} B",
                caps.conn.entries_max(),
                executor.header_array_bytes()
            );
            let holders = crate::limits::gate_holders(&caps, cells, 1_024)
                .expect("the default gate")
                .map_or(0, |holders| holders.entries_max());
            println!(
                "every_class_registers_at_its_chunk: {cells} cells: H {holders}, holder {} B",
                FabricGate::<OwnedOutcome>::HOLDER_SLOT_BYTES
            );
        }
    }

    /// The chunks and directories a slab of `cap` slots in chunks of `chunk` builds: ⌈cap ÷ c⌉
    /// chunks and, per directory level above them, ⌈chunks ÷ 256^k⌉ directories, none for one
    /// chunk (ADR-0194 A1).
    #[cfg(feature = "doc")]
    fn chunks_and_directories(cap: u32, chunk: usize) -> (u64, u64) {
        let chunks = u64::from(cap).div_ceil(chunk as u64);
        let (mut directories, mut level) = (0, chunks);
        while level > 1 {
            level = level.div_ceil(inf_foundation::limits::MAP_DIRECTORY_CHILDREN_MAX as u64);
            directories += level;
        }
        (chunks, directories)
    }

    /// One slab's resident bill at the build: every slot of each chunk and each 2 KiB
    /// directory written (ADR-0177 D8 with A1.1).
    #[cfg(feature = "doc")]
    fn slab_bill(cap: u32, stride: usize, chunk: usize) -> u64 {
        let (chunks, directories) = chunks_and_directories(cap, chunk);
        chunks * chunk as u64 * stride as u64 + directories * 2_048
    }

    /// One fixed array's resident bill at its build, as `inf_runtime::heap` lays it out: its
    /// elements exact, in chunks of as many as one backing allocation holds; past one chunk, a
    /// directory of 16 B chunk pointers, one a chunk; past one directory's chunks, as many as
    /// one backing allocation of pointers holds, a top directory of 24 B directory headers, one
    /// a directory (ADR-0177 D5).
    #[cfg(feature = "doc")]
    fn array_bill(capacity: u32, element: usize) -> u64 {
        let backing = inf_foundation::limits::MAP_BACKING_ALLOCATION_BYTES_MAX;
        let pointer = size_of::<Box<[u8]>>();
        let header = size_of::<Vec<Box<[u8]>>>();
        let chunks = u64::from(capacity).div_ceil((backing / element) as u64);
        let chunks_directory = (backing / pointer) as u64;
        let pointers = if chunks > 1 { chunks * pointer as u64 } else { 0 };
        let headers = if chunks > chunks_directory { chunks.div_ceil(chunks_directory) } else { 0 };
        u64::from(capacity) * element as u64 + pointers + headers * header as u64
    }

    /// The `--plant-bytes-cell` value of `cfg`'s row in the canary table.
    #[cfg(feature = "doc")]
    fn plant_bytes(table: &str, cfg: &str) -> u64 {
        let row = table
            .lines()
            .find(|line| line.trim_start().starts_with(&format!("\"{cfg} ")))
            .unwrap_or_else(|| panic!("no canary row for {cfg}"));
        let mut words = row.split_whitespace();
        words.find(|word| *word == "--plant-bytes-cell");
        words.next().and_then(|bytes| bytes.parse().ok()).expect("a plant's bytes")
    }

    /// Whose a task class is in the idle bill.
    #[cfg(feature = "doc")]
    enum ClassOf {
        /// Every node's.
        Node,
        /// A tiered namespace's: idle on a node without one.
        Tiering,
    }

    /// The most of its idle bill a node that makes no tiered namespace holds for tiering, per
    /// cent (ADR-0271 D3).
    #[cfg(feature = "doc")]
    const TIERING_SHARE_PCT_MAX: f64 = 1.0;

    /// `empty_idle_rss`'s bill at 4 cells and the default `maxclients`, recomputed from the
    /// strides the build reads (ADR-0177 D8 with A1): the fixed terms, each task class's
    /// slab and the fabric gate's holders. The gate row's threshold and the `binary` canaries'
    /// planted bytes (`conn` slots and gate holders doubled, the wait nodes oversized) are these
    /// strides' products, so a stride that moves turns this red until they move with it. The
    /// pool of wait nodes' resident bill, its watermark gate's entry array, the index reclaim
    /// queue and the fabric drain's rooms are computed beside the bill and sit in its per-cell
    /// remainder, so they move no threshold. The bill
    /// is the shipped node's, built with its default features: a slim build's strides are its
    /// own.
    #[test]
    #[cfg(feature = "doc")]
    fn the_idle_bill_and_its_plants_follow_the_strides() {
        const CELLS: u16 = 4;
        const MIB_BYTES: u64 = 1_048_576;
        const MIB: f64 = MIB_BYTES as f64;
        // The row's fixed terms: pinned receive pools, mesh ring slots, each cell's ring as
        // mapped, 512 submissions and 1,024 completions (ADR-0179 A1), and the per-node
        // remainder.
        const RECEIVE_POOLS_BYTES: u64 = 64 * MIB_BYTES;
        const MESH_RINGS_BYTES: u64 = 3 * MIB_BYTES;
        const RING_BYTES_CELL: u64 = 53_248;
        const REMAINDER_BYTES_NODE: u64 = 16 * MIB_BYTES;
        // The row's per-cell remainder: 4 MiB a cell, 16 MiB at 4 cells, which holds the
        // reserves its named terms do not, the wait pool among them (ADR-0177 D8).
        const REMAINDER_BYTES_CELL: u64 = 4 * MIB_BYTES;
        let config = ConfigStore::default();
        let caps = crate::limits::plane_task_caps(config.boot_share(CELLS), CELLS)
            .expect("the default caps");
        // Every class's cap is named, so a class the caps gain is a compile error here until
        // the bill counts it.
        let PlaneTaskCaps { conn, peers, compact, shadow, idx_rebuild } = &caps;
        let Some(PeerTaskCaps { ns_apply, owner_pub, gated, blob_lane }) = peers else {
            panic!("a cell with peers")
        };
        // The last column says whose the class is: one that runs for a tiered namespace alone is
        // a reserve that a node without one pays for tiering (ADR-0271 D3).
        let classes = [
            (*conn, ExecutorLayout::slot_shape(&pump::<O, F>), ClassOf::Node),
            (*ns_apply, ExecutorLayout::slot_shape(&ns_apply_pump::<O, F>), ClassOf::Node),
            (*owner_pub, ExecutorLayout::slot_shape(&owner_pub_pump::<O, F>), ClassOf::Node),
            (*gated, ExecutorLayout::slot_shape(&gated_pump::<O, F>), ClassOf::Node),
            (*blob_lane, ExecutorLayout::slot_shape(&lane_task::<O, F>), ClassOf::Tiering),
            (*compact, ExecutorLayout::slot_shape(&compact_pump::<O, F>), ClassOf::Tiering),
            (*shadow, ExecutorLayout::slot_shape(&shadow_pump::<O, F>), ClassOf::Tiering),
            (
                *idx_rebuild,
                ExecutorLayout::slot_shape(&idx_ddl::cell_rebuild::<O, F>),
                ClassOf::Node,
            ),
        ];
        for (cap, (stride, chunk), _) in &classes {
            let (name, slots) = (cap.name(), cap.entries_max());
            println!("the_idle_bill: {name} T {slots}, {stride} B, c {chunk}");
        }
        let tasks: u64 = classes
            .iter()
            .map(|(cap, (stride, chunk), _)| slab_bill(cap.entries_max(), *stride, *chunk))
            .sum();
        let holders = crate::limits::gate_holders(&caps, CELLS, 1_024)
            .expect("the default gate")
            .expect("a gate at 4 cells")
            .entries_max();
        let holder_bytes = FabricGate::<OwnedOutcome>::HOLDER_SLOT_BYTES;
        let holder_chunk =
            inf_foundation::limits::chunk_slots_for(holder_bytes).expect("a holder's chunk");
        let gate = slab_bill(holders, holder_bytes, holder_chunk);
        // The reply hold table, resident from each cell's boot at the server's stream limits:
        // its entries, its listing's leaves and branches, its hold records and its owner
        // records, every slot and directory written at the build (ADR-0229 D9; F13).
        let streams = crate::limits::reply_stream_limits(CELLS).expect("the default limits");
        let config = inf_store::StoreConfig::default();
        let holds: u64 = inf_store::reply_hold_table_slots(&config, streams)
            .expect("the default hold table")
            .iter()
            .map(|&(slots, stride)| {
                let chunk =
                    inf_foundation::limits::chunk_slots_for(stride).expect("a hold slot's chunk");
                slab_bill(slots, stride, chunk)
            })
            .sum();
        // The producer's S stream slots, one exact allocation at the cell's boot (ADR-0229 D3,
        // D9), and the consumer's step routes, (cells − 1) × the shipped progress credits
        // leaves and their branches (ADR-0229 D3, D4).
        let producer = u64::from(streams.streams_max)
            * super::super::stream_producer::PRODUCER_SLOT_BYTES as u64;
        let routes =
            crate::limits::step_routes(CELLS, crate::limits::FABRIC_PROGRESS_CREDITS_PER_PEER)
                .expect("the shipped credits")
                .expect("routes at 4 cells")
                .entries_max();
        let (leaf, branch) = super::super::credit::STEP_ROUTE_SLOT_BYTES;
        let chunk_of = |stride| inf_foundation::limits::chunk_slots_for(stride).expect("a chunk");
        let steps = slab_bill(routes, leaf, chunk_of(leaf))
            + slab_bill(routes - 1, branch, chunk_of(branch));
        let streams_bytes = producer + steps;
        let fixed = (RECEIVE_POOLS_BYTES
            + MESH_RINGS_BYTES
            + u64::from(CELLS) * RING_BYTES_CELL
            + u64::from(CELLS) * REMAINDER_BYTES_CELL
            + REMAINDER_BYTES_NODE) as f64;
        let cell = tasks + gate + holds + streams_bytes;
        let bill = (fixed + (u64::from(CELLS) * cell) as f64) / MIB;
        // To 0.001 MiB, a quarter of the page VmRSS moves by, and up: a bill of
        // whole pages rounded down would refuse the node that reads it exactly.
        let threshold = (bill * 1_000.0).ceil() / 1_000.0;
        println!(
            "the_idle_bill_and_its_plants_follow_the_strides: tasks {tasks} B, gate {gate} B, \
             hold table {holds} B, producer slots {producer} B ({} B a slot), step routes \
             {steps} B ({routes} x {leaf} + {branch} B) a cell, bill {bill:.3} MiB, \
             threshold {threshold:.3}",
            super::super::stream_producer::PRODUCER_SLOT_BYTES,
        );
        let gates = include_str!("../../../../docs/milestones/m1-gates.toml");
        let row = gates.split("[[gate]]").find(|row| row.contains("id = \"empty_idle_rss\""));
        let written: f64 = row
            .and_then(|row| row.lines().find_map(|line| line.strip_prefix("threshold = ")))
            .and_then(|value| value.trim().parse().ok())
            .expect("empty_idle_rss's threshold");
        assert!(
            (written - threshold).abs() < 1e-9,
            "empty_idle_rss's threshold {written} is not the bill's {threshold} at these strides"
        );
        // Rounding moves no verdict: VmRSS is whole pages, and none lies between the two.
        let pages = |mib: f64| (mib * MIB / 4_096.0) as u64;
        assert!(
            pages(written) == pages(bill),
            "a VmRSS reading lies between the threshold {written} and the bill {bill:.4}"
        );
        let sum = format!("Σ {bill:.3} MiB");
        assert!(gates.contains(&sum), "the bill's comment does not read `{sum}` at these strides");
        let canaries = include_str!("../../../../scripts/sim-canaries.sh");
        let conn_stride = ExecutorLayout::slot_shape(&pump::<O, F>).0 as u64;
        let conn_plant = u64::from(caps.conn.entries_max()) * conn_stride;
        assert_eq!(
            plant_bytes(canaries, "inf_canary_conn_slots_doubled"),
            conn_plant,
            "C x s_conn"
        );
        let gate_plant = u64::from(holders) * holder_bytes as u64;
        assert_eq!(plant_bytes(canaries, "inf_canary_gate_holders_doubled"), gate_plant, "H x s_h");
        // The pool's resident bill: its `T` nodes, every slot and directory written at its
        // build, inside the row's per-cell remainder, which the threshold already counts.
        let nodes = crate::limits::wait_nodes(&caps).expect("the default pool").entries_max();
        let node_bytes = inf_runtime::WaitNodes::NODE_SLOT_BYTES;
        let node_chunk =
            inf_foundation::limits::chunk_slots_for(node_bytes).expect("a wait node's chunk");
        let pool = slab_bill(nodes, node_bytes, node_chunk);
        // The watermark gate's entry array: one entry a node, built at the pool's cap in its
        // steps and resident whole from them, `T x s_entry` and its directories (ADR-0177 D5).
        let entry_bytes = inf_runtime::WatermarkGate::ENTRY_BYTES;
        let entries = array_bill(nodes, entry_bytes);
        println!(
            "the_idle_bill_and_its_plants_follow_the_strides: wait nodes T {nodes}, node \
             {node_bytes} B, c {node_chunk}, pool {pool} B a cell; entry {entry_bytes} B, \
             entries {entries} B a cell; pool and entries {} B a cell",
            pool + entries
        );
        // The index reclaim queue's slot array (ADR-0216 D9): inline in each cell's keyspace
        // from boot, in the per-cell remainder beside the pool; the bill's comment names it.
        let reclaim = inf_store::RECLAIM_QUEUE_RESIDENT_BYTES as u64;
        println!(
            "the_idle_bill_and_its_plants_follow_the_strides: reclaim queue {reclaim} B a cell"
        );
        // A figure the comment writes with one thousands separator.
        let grouped = |bytes: u64| {
            assert!((1_000..1_000_000).contains(&bytes), "the comment's figure has one group");
            format!("{},{:03}", bytes / 1_000, bytes % 1_000)
        };
        let reclaim_grouped = grouped(reclaim);
        assert!(
            gates.contains(&format!("reclaim queue's slot array, {reclaim_grouped} B a cell")),
            "the bill's comment does not name the reclaim queue's {reclaim_grouped} B a cell"
        );
        // The fabric drain's three rooms and the capped streams' room, reserved at each cell's
        // boot in the per-cell remainder (ADR-0229 D3, D9): the producer's answers and their
        // one chunk, the consumer's pump wakes and owed steps, one entry a drained frame each, and
        // the S streams a cap ends in one open; the bill's comment names their sum.
        let answers = super::super::stream_producer::ProducerOut::for_drain().bytes() as u64;
        let (pumps, owed) = super::super::stream_consumer::StreamWakes::for_drain().room();
        let owes = size_of::<(super::super::ConnKey, super::super::stream_budget::Owes)>();
        let wakes = pumps * size_of::<inf_runtime::TaskId>() + owed * owes;
        let capped = u64::from(streams.streams_max) * size_of::<inf_fabric::StreamId>() as u64;
        let rooms = answers + wakes as u64 + capped;
        println!(
            "the_idle_bill_and_its_plants_follow_the_strides: drain rooms {rooms} B a cell \
             (answers and chunk {answers} B, wakes {wakes} B, capped streams {capped} B)"
        );
        let rooms_grouped = grouped(rooms);
        assert!(
            gates.contains(&format!("; {rooms_grouped} B a cell (sizes as the")),
            "the bill's comment does not name the drain's rooms' {rooms_grouped} B a cell"
        );
        assert!(
            pool + entries + reclaim + rooms < REMAINDER_BYTES_CELL,
            "the pool's {pool} B, its entries' {entries} B, the reclaim queue's {reclaim} B and \
             the drain's rooms' {rooms} B a cell pass the per-cell remainder, \
             {REMAINDER_BYTES_CELL} B"
        );
        // What `gate-run m4` takes off a node at rest before it is compared with the baseline
        // (ADR-0271 D2): the reserves a decision names, the four terms above, the wait pool with
        // its entries and the drain's rooms. The harness cannot compute it, so it is held here.
        let named = cell + pool + entries + rooms;
        let harness = include_str!("../../../../bins/inf-bench/src/m4rows/memory.rs");
        let digits = harness
            .lines()
            .find_map(|line| line.strip_prefix("const NAMED_RESERVES_BYTES_CELL: u64 = "))
            .expect("the harness's named reserves")
            .trim_end_matches(';')
            .replace('_', "");
        assert_eq!(digits.parse(), Ok(named), "the harness's named reserves, bytes a cell");
        // Tiering's own share, on a node that makes no tiered namespace: at most 1 % of the
        // bill (ADR-0271 D3). No resident reading resolves so little, so it is counted. The
        // plant is the same reserve sized for four times the namespaces.
        let task_bytes = (node_bytes + entry_bytes) as u64;
        let tiering = |namespaces_times: u32| -> u64 {
            let own = classes.iter().filter(|(_, _, of)| matches!(of, ClassOf::Tiering));
            own.map(|(cap, (stride, chunk), _)| {
                // A lane is a cell's extent in flight, not a namespace's.
                let by_namespace = cap.name() != blob_lane.name();
                let slots = cap.entries_max() * if by_namespace { namespaces_times } else { 1 };
                slab_bill(slots, *stride, *chunk) + u64::from(slots) * task_bytes
            })
            .sum()
        };
        let share =
            |bytes_cell: u64| (u64::from(CELLS) * bytes_cell) as f64 / (threshold * MIB) * 100.0;
        let (shipped, planted) = (tiering(1), tiering(4));
        println!(
            "the_idle_bill_and_its_plants_follow_the_strides: named {named} B a cell; tiering's \
             own {shipped} B a cell, {:.2} % of the bill, {:.2} % at four times the namespaces",
            share(shipped),
            share(planted)
        );
        assert!(
            share(shipped) <= TIERING_SHARE_PCT_MAX,
            "a node that never tiers holds {shipped} B a cell for tiering, {:.2} % of its bill",
            share(shipped)
        );
        assert!(share(planted) > TIERING_SHARE_PCT_MAX, "the plant reads {:.2} %", share(planted));
        // The oversized-pool canary: the pool and its entry array over (1 + k) T, k the fewest
        // counts of T whose node and entry bytes pass ten times the idle-resident tool's
        // 256 KiB control a cell.
        let k = crate::limits::wait_nodes_oversized_k(nodes);
        let count_bytes = u64::from(nodes) * (node_bytes + entry_bytes) as u64;
        let pool_plant = u64::from(k) * count_bytes;
        let floor = crate::limits::WAIT_NODES_PLANT_FLOOR_BYTES;
        assert!(pool_plant > floor, "k x T x (s_node + s_entry) passes ten controls");
        assert!(pool_plant - count_bytes <= floor, "k is the fewest that does");
        assert_eq!(
            plant_bytes(canaries, "inf_canary_wait_nodes_oversized"),
            pool_plant,
            "k x T x (s_node + s_entry)"
        );
    }
}
