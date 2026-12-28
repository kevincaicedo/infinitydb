//! A scripted node for plane tests that drive real cells through their
//! loops on one thread. Each cell's driver completes what the test hands it
//! and nothing else: an accept, a receive's bytes, the peer's end of stream
//! or a reset arrive when the test delivers them; every `Send` completes at
//! the next reap with its bytes kept per descriptor; every `Close` completes
//! at the next reap. A cell the test freezes runs no iteration, so the
//! fabric operations sent to it stay unanswered until it is thawed.

use std::cell::RefCell;

use super::*;
use inf_alloc::BufferPool;
use inf_fabric::{Mesh, MeshConfig};
use inf_foundation::time::VirtualClock;
use inf_runtime::{BackendDriver, Capabilities, CellLoop, LoopConfig, SubmitStats, Wait};
use inf_store::StoreConfig;

/// Linux's `ECONNRESET`: the receive error of a peer that reset its socket.
const ECONNRESET: i32 = 104;

/// The buffers of a cell's pool and their size.
const POOL_BUFFERS: usize = 256;
const BUFFER_BYTES: usize = 4096;

/// A completion the cell's next reap delivers.
enum Delivery {
    Accepted(RawFd),
    /// Bytes on the descriptor's armed receive, at most one buffer.
    Data(RawFd, Vec<u8>),
    /// A zero-length receive: the peer's end of stream.
    Eof(RawFd),
    /// A receive error: the peer reset the connection.
    Reset(RawFd),
    /// The `Closed` of `fd`'s held close, after the completions delivered
    /// before it in the same reap.
    Closed(RawFd),
}

#[derive(Default)]
struct Script {
    deliver: Vec<Delivery>,
    /// The receive arm the plane pushed for each descriptor, latest last.
    armed: Vec<(RawFd, CompletionToken)>,
    /// Sends pushed since the last reap.
    sends: Vec<(RawFd, BufferId, u32, CompletionToken)>,
    /// Every byte the plane sent, per descriptor.
    written: Vec<(RawFd, Vec<u8>)>,
    /// Closes pushed since the last reap.
    closes: Vec<(RawFd, CompletionToken)>,
    /// Barriers pushed since the last reap: the rig's disk is one of memory, and
    /// a barrier that never ends would hold the ledger behind it.
    syncs: Vec<CompletionToken>,
    /// Every descriptor whose `Closed` was delivered, in order.
    closed: Vec<RawFd>,
    /// Descriptors whose sends stay in flight, uncompleted, until released.
    held_sends: std::collections::BTreeSet<RawFd>,
    /// Descriptors whose sends fail with `ECONNRESET`, their bytes unwritten:
    /// the peer is gone while the receive is armed.
    failed_sends: Vec<RawFd>,
    /// Descriptors whose closes stay in flight until a `Closed` delivery.
    held_closes: Vec<RawFd>,
    /// The closes held, with their tokens.
    closes_held: Vec<(RawFd, CompletionToken)>,
}

impl Script {
    fn recv_token(&self, fd: RawFd) -> CompletionToken {
        let armed = self.armed.iter().rev().find(|(armed, _)| *armed == fd);
        armed.map(|(_, token)| *token).expect("the fixture delivers only to an armed receive")
    }

    fn written_mut(&mut self, fd: RawFd) -> &mut Vec<u8> {
        let at = match self.written.iter().position(|(written, _)| *written == fd) {
            Some(at) => at,
            None => {
                self.written.push((fd, Vec::new()));
                self.written.len() - 1
            }
        };
        &mut self.written[at].1
    }
}

#[derive(Default)]
pub(super) struct ScriptDriver {
    script: RefCell<Script>,
}

impl BackendDriver for ScriptDriver {
    fn push(&mut self, op: IoOp) {
        let script = self.script.get_mut();
        match op {
            IoOp::RecvArm { fd, token } => script.armed.push((fd, token)),
            IoOp::Send { fd, buf, len, token } => script.sends.push((fd, buf, len, token)),
            IoOp::Close { fd, token } => script.closes.push((fd, token)),
            // The script completes what the plane's connections push alone.
            IoOp::AcceptArm { .. } | IoOp::RecvDisarm { .. } => {}
            IoOp::Fdatasync { token, .. } | IoOp::DirSync { token, .. } => script.syncs.push(token),
            IoOp::LogWrite { .. }
            | IoOp::TierRead { .. }
            | IoOp::TierOpen { .. }
            | IoOp::TierCreate { .. } => panic!("no script ends it: {op:?}"),
        }
    }

    fn submit_and_reap(
        &mut self,
        pool: &mut BufferPool,
        _: Wait,
        out: &mut Vec<Completion>,
    ) -> std::io::Result<usize> {
        let script = self.script.get_mut();
        for (fd, buf, len, token) in core::mem::take(&mut script.sends) {
            if script.held_sends.contains(&fd) {
                script.sends.push((fd, buf, len, token));
                continue;
            }
            if script.failed_sends.contains(&fd) {
                let result = CompletionResult::Error { errno: ECONNRESET, buf: Some(buf) };
                out.push(Completion { token, result });
                continue;
            }
            let bytes = pool.bytes(buf)[..len as usize].to_vec();
            script.written_mut(fd).extend_from_slice(&bytes);
            out.push(Completion { token, result: CompletionResult::Sent { buf } });
        }
        for (fd, token) in core::mem::take(&mut script.closes) {
            if script.held_closes.contains(&fd) {
                script.closes_held.push((fd, token));
                continue;
            }
            script.closed.push(fd);
            out.push(Completion { token, result: CompletionResult::Closed });
        }
        for token in core::mem::take(&mut script.syncs) {
            out.push(Completion { token, result: CompletionResult::Synced });
        }
        for delivery in core::mem::take(&mut script.deliver) {
            out.push(match delivery {
                Delivery::Accepted(fd) => Completion {
                    token: CompletionToken::new(TokenClass::Accept, 0, 0),
                    result: CompletionResult::Accepted { fd },
                },
                Delivery::Data(fd, bytes) => {
                    let buf = pool.try_lease(LeaseKind::Recv).expect("the fixture pool has room");
                    pool.bytes_mut(buf)[..bytes.len()].copy_from_slice(&bytes);
                    let len = u32::try_from(bytes.len()).expect("one buffer");
                    Completion {
                        token: script.recv_token(fd),
                        result: CompletionResult::Recv { buf, len },
                    }
                }
                Delivery::Eof(fd) => Completion {
                    token: script.recv_token(fd),
                    result: CompletionResult::Recv {
                        buf: pool.try_lease(LeaseKind::Recv).expect("the fixture pool has room"),
                        len: 0,
                    },
                },
                Delivery::Reset(fd) => Completion {
                    token: script.recv_token(fd),
                    result: CompletionResult::Error { errno: ECONNRESET, buf: None },
                },
                Delivery::Closed(fd) => {
                    let at = script.closes_held.iter().position(|(held, _)| *held == fd);
                    let (_, token) = script.closes_held.remove(at.expect("a held close of fd"));
                    script.closed.push(fd);
                    Completion { token, result: CompletionResult::Closed }
                }
            });
        }
        Ok(out.len())
    }

    fn register_pool(&mut self, _: &mut BufferPool) -> std::io::Result<()> {
        Ok(())
    }

    fn capabilities(&self) -> Capabilities {
        Capabilities {
            backend: "script",
            multishot_accept: true,
            multishot_recv: false,
            provided_buffers: false,
            fixed_buffers: false,
            single_issuer: true,
            defer_taskrun: false,
            performance_tier: false,
        }
    }

    fn submit_stats(&self) -> SubmitStats {
        SubmitStats::default()
    }
}

pub(super) struct RigCell<O: PlaneObserver + 'static = RigObserver> {
    pub(super) reactor: CellLoop<ScriptDriver, Rc<VirtualClock>>,
    pub(super) plane: ServerPlane<O>,
    frozen: bool,
}

/// The rig's observer: a whole reply observed by no one, as in production,
/// and a streamed reply's events (ADR-0229 D2) recorded, so a test reads
/// what a replay oracle would hear. A bench's rig runs [`NoopObserver`], the
/// shipped one.
#[derive(Debug, Default)]
pub(super) struct RigObserver {
    /// Streams begun, and their frames' measured bytes, summed.
    pub(super) begun: u64,
    pub(super) length_bytes: u64,
    /// Every chunk's bytes, in the order they were served.
    pub(super) chunks: Vec<u8>,
    pub(super) ended: u64,
    pub(super) aborted: u64,
    /// The `Next`s read that marked their stream `Asked`, where the store's
    /// effect log is armed.
    #[cfg(feature = "test-support")]
    pub(super) asked: u64,
}

impl PlaneObserver for RigObserver {
    const READS_RETAINED: bool = true;

    fn on_execute(
        &mut self,
        _: CellId,
        _: ExecOrigin,
        _: ExecScope,
        _: &[&[u8]],
        _: &[u8],
        _: Nanos,
    ) {
    }

    fn on_stream(&mut self, _: CellId, event: StreamEvent<'_>) {
        match event {
            StreamEvent::Begin { length_bytes, .. } => {
                self.begun += 1;
                self.length_bytes += length_bytes;
            }
            StreamEvent::Chunk { bytes, .. } => self.chunks.extend_from_slice(bytes),
            StreamEvent::End { .. } => self.ended += 1,
            StreamEvent::Abort { .. } => self.aborted += 1,
        }
    }

    #[cfg(feature = "test-support")]
    fn on_retained(
        &mut self,
        _: CellId,
        step: RetainedStep,
        batch: &[inf_store::RetainedEffect],
        _: &inf_store::RetainedRead,
    ) {
        let asked = |effect: &_| matches!(effect, inf_store::RetainedEffect::Asked { .. });
        self.asked += u64::from(matches!(step, RetainedStep::Ask) && batch.iter().any(asked));
    }
}

/// A node of `cells` cells on one fabric and one virtual clock.
pub(super) struct Rig<O: PlaneObserver + 'static = RigObserver> {
    pub(super) cells: Vec<RigCell<O>>,
    pub(super) clock: Rc<VirtualClock>,
    /// The node's detached control plane, when one is wired: its catalog
    /// writer answers on an in-memory file system after every round.
    control: Option<RigControl>,
}

struct RigControl {
    inbox: crate::control::ControlInbox,
    fs: inf_log::fs::mem::MemFs,
    /// The tier-file transport the boot built, held unstepped: no rig
    /// namespace is tiered.
    _tier: Box<dyn std::any::Any>,
}

/// Which cell serves a key or a channel: its owner, or the cell that was asked.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Route {
    Natural,
    #[cfg_attr(not(test), allow(dead_code, reason = "a test's rig alone routes locally"))]
    LocalOnly,
}

/// Where the rig's catalog writer keeps `META`, in its in-memory file system.
const CATALOG_DIR: &str = "/rig-catalog";

impl Rig {
    /// Every cell built and run until its listener is armed.
    pub(super) fn new(cells: u16) -> Rig {
        Rig::with_namespaces(cells, &[])
    }

    /// The same, every cell's keyspace also holding `namespaces`, created
    /// uncataloged at boot.
    pub(super) fn with_namespaces(cells: u16, namespaces: &[inf_store::NsSpec]) -> Rig {
        Rig::with_config(cells, namespaces, LoopConfig::default(), None, Route::Natural)
    }

    /// [`with_namespaces`](Self::with_namespaces) with a detached control
    /// plane wired to every cell, as `infinityd` wires its thread's: the
    /// node serves namespace DDL, its writer's inbox drained after each
    /// round. The cells stay memory-only.
    pub(super) fn with_control(cells: u16, namespaces: &[inf_store::NsSpec]) -> Rig {
        let mut rig = Rig::with_namespaces(cells, namespaces);
        let count = inf_foundation::CellCount::new(cells).expect("a cell count");
        let (control, inbox, issuers, tier) =
            crate::control::ControlHandle::detached::<StdSegmentFs>(count, 0)
                .expect("an empty catalog boots");
        for (cell, issuer) in rig.cells.iter_mut().zip(issuers.cells) {
            cell.plane.set_control(Arc::clone(&control), issuer).expect("the cell's own issuer");
        }
        let fs = inf_log::fs::mem::MemFs::new();
        fs.create_dir_all(std::path::Path::new(CATALOG_DIR)).expect("the catalog's directory");
        rig.control = Some(RigControl { inbox, fs, _tier: Box::new(tier) });
        rig.rounds(2);
        rig
    }

    /// `cells` cells on the binary's pool of 4,096 buffers, a buffer a client: a
    /// stopped reader's stash may keep what the binary's may.
    #[cfg(test)]
    pub(super) fn with_binary_pool(cells: u16) -> Rig {
        Rig::with_maxclients(cells, 4_096)
    }

    /// [`new`](Self::new) with the node's boot capacity `maxclients`, as `infinityd
    /// --maxclients` sets it (ADR-0123 A1): each cell's share and `conn` class are `C`.
    pub(super) fn with_maxclients(cells: u16, maxclients: u32) -> Rig {
        Rig::with_config(cells, &[], LoopConfig::default(), Some(maxclients), Route::Natural)
    }

    /// [`new`](Self::new) with every cell its own island, as `infinityd --route-local-only`.
    #[cfg(test)]
    pub(super) fn local_only(cells: u16) -> Rig {
        Rig::with_config(cells, &[], LoopConfig::default(), None, Route::LocalOnly)
    }

    /// [`new`](Self::new) over a mesh of `progress_credits` a pair, which its default has one of.
    #[cfg(test)]
    pub(super) fn with_progress_credits(cells: u16, progress_credits: u32) -> Rig {
        let mesh = MeshConfig { data_credits: 64, progress_credits, ..MeshConfig::default() };
        assert!(mesh.has_reply_headroom(), "the ring holds {progress_credits} progress credits");
        Rig::over_mesh(cells, mesh, &[], LoopConfig::default(), None, Route::Natural)
    }

    /// [`new`](Self::new) with the loop's remote-first ordering on: futures
    /// woken in an iteration's completions run before its PARSE.
    pub(super) fn remote_first(cells: u16) -> Rig {
        Rig::with_config(
            cells,
            &[],
            LoopConfig { remote_first_execute: true, ..LoopConfig::default() },
            None,
            Route::Natural,
        )
    }
}

impl<O: PlaneObserver + Default + 'static> Rig<O> {
    pub(super) fn with_config(
        cells: u16,
        namespaces: &[inf_store::NsSpec],
        config: LoopConfig,
        maxclients: Option<u32>,
        route: Route,
    ) -> Rig<O> {
        Rig::over_mesh(cells, MeshConfig::default(), namespaces, config, maxclients, route)
    }

    fn over_mesh(
        cells: u16,
        mesh: MeshConfig,
        namespaces: &[inf_store::NsSpec],
        config: LoopConfig,
        maxclients: Option<u32>,
        route: Route,
    ) -> Rig<O> {
        let clock = Rc::new(VirtualClock::default());
        // Every connection's end of stream can be one reap's, a buffer each.
        let buffers = maxclients.map_or(POOL_BUFFERS, |max| POOL_BUFFERS.max(max as usize));
        let fabrics = Mesh::new(cells, mesh);
        let built = fabrics.into_iter().enumerate().map(|(cell, fabric)| {
            let (node, admission) = match maxclients {
                None => NodeInfo::try_default(),
                Some(maxclients) => {
                    let count = inf_foundation::CellCount::new(cells).expect("a cell count");
                    let boot = crate::config::BootCapacity::new(maxclients, count)
                        .expect("a fixture's boot capacity");
                    NodeInfo::try_new(
                        crate::config::ConfigStore::default().with_boot_capacity(boot),
                        inf_foundation::KeyHasher::default(),
                    )
                }
            }
            .expect("fixture cache allocation");
            let node = Rc::new(node);
            let (plane, serve_mark, timer_set, executor) = ServerPlane::new(
                CellId(u16::try_from(cell).expect("a u16 cell")),
                cells,
                -1,
                KeyspaceSeed::Uncataloged {
                    cfg: StoreConfig::default(),
                    specs: namespaces.to_vec(),
                },
                fabric,
                node,
                admission,
                O::default(),
                route == Route::LocalOnly,
            )
            .expect("the server's timer owners fit their cap");
            let reactor = CellLoop::new(
                ScriptDriver::default(),
                Rc::clone(&clock),
                BufferPool::new(buffers, BUFFER_BYTES),
                config,
                serve_mark,
                timer_set,
                executor,
            );
            RigCell { reactor, plane, frozen: false }
        });
        let mut rig = Rig { cells: built.collect(), clock, control: None };
        rig.rounds(2);
        rig
    }

    /// One iteration of every cell that is not frozen, `rounds` times.
    pub(super) fn rounds(&mut self, rounds: usize) {
        for _ in 0..rounds {
            for cell in self.cells.iter_mut().filter(|cell| !cell.frozen) {
                cell.reactor.run_iteration(&mut cell.plane).expect("the script never fails");
            }
            if let Some(control) = &mut self.control {
                let dir = std::path::Path::new(CATALOG_DIR);
                control.inbox.drain(&control.fs, dir).expect("the catalog writer's swap");
            }
        }
    }

    /// A frozen cell runs no iteration until it is thawed.
    pub(super) fn freeze(&mut self, cell: usize, frozen: bool) {
        self.cells[cell].frozen = frozen;
    }

    /// While reversed, `cell` answers each fabric drain's operations newest
    /// first: its peers read their replies out of send order.
    #[cfg(test)]
    pub(super) fn reverse_replies(&mut self, cell: usize, reversed: bool) {
        self.cells[cell].plane.reverse_replies = reversed;
    }

    /// The most replies one of `cell`'s drains answered newest first since
    /// the last read.
    #[cfg(test)]
    pub(super) fn take_reversed_batch_max(&mut self, cell: usize) -> usize {
        core::mem::take(&mut self.cells[cell].plane.reversed_batch_max)
    }

    fn deliver(&self, cell: usize, delivery: Delivery) {
        self.cells[cell].reactor.driver().script.borrow_mut().deliver.push(delivery);
    }

    /// Delivers an accept of `fd` to `cell` and runs the node until its
    /// receive is armed.
    pub(super) fn accept(&mut self, cell: usize, fd: RawFd) {
        self.offer(cell, fd);
        let armed = self.cells[cell].reactor.driver().script.borrow().armed.clone();
        assert!(armed.iter().any(|(armed, _)| *armed == fd), "the accept arms a receive");
    }

    /// Delivers an accept of `fd` to `cell` and runs the node two rounds:
    /// admitted, its receive is armed; refused, the `maxclients` frame is
    /// sent on it and it is closed.
    pub(super) fn offer(&mut self, cell: usize, fd: RawFd) {
        self.deliver(cell, Delivery::Accepted(fd));
        self.rounds(2);
    }

    /// Queues `bytes` on `fd`'s receive, one buffer a completion, for the
    /// cell's next reap; nothing runs.
    pub(super) fn send(&self, cell: usize, fd: RawFd, bytes: &[u8]) {
        for chunk in bytes.chunks(BUFFER_BYTES) {
            self.deliver(cell, Delivery::Data(fd, chunk.to_vec()));
        }
    }

    /// Queues the peer's end of stream on `fd` for the cell's next reap.
    pub(super) fn eof(&self, cell: usize, fd: RawFd) {
        self.deliver(cell, Delivery::Eof(fd));
    }

    /// Queues a receive error on `fd` for the cell's next reap: the peer is
    /// gone.
    pub(super) fn reset(&self, cell: usize, fd: RawFd) {
        self.deliver(cell, Delivery::Reset(fd));
    }

    /// While held, `fd`'s sends stay in flight on `cell`, so its slot
    /// keeps a send outstanding; released, they complete at the next reap.
    pub(super) fn hold_sends(&self, cell: usize, fd: RawFd, held: bool) {
        let mut script = self.cells[cell].reactor.driver().script.borrow_mut();
        script.held_sends.remove(&fd);
        if held {
            script.held_sends.insert(fd);
        }
    }

    /// From now on `fd`'s sends on `cell` fail: the peer is gone.
    pub(super) fn fail_sends(&self, cell: usize, fd: RawFd) {
        self.cells[cell].reactor.driver().script.borrow_mut().failed_sends.push(fd);
    }

    /// From now on `fd`'s closes on `cell` stay in flight until
    /// [`deliver_closed`](Self::deliver_closed) delivers each.
    pub(super) fn hold_closes(&self, cell: usize, fd: RawFd) {
        self.cells[cell].reactor.driver().script.borrow_mut().held_closes.push(fd);
    }

    /// Queues the `Closed` of `fd`'s held close for the cell's next reap,
    /// after what was queued before it.
    pub(super) fn deliver_closed(&self, cell: usize, fd: RawFd) {
        self.deliver(cell, Delivery::Closed(fd));
    }

    /// The receive arms the plane pushed for `fd` on `cell`.
    pub(super) fn recv_arms(&self, cell: usize, fd: RawFd) -> usize {
        let script = self.cells[cell].reactor.driver().script.borrow();
        script.armed.iter().filter(|(armed, _)| *armed == fd).count()
    }

    /// Every byte the plane sent on `fd`.
    pub(super) fn written(&self, cell: usize, fd: RawFd) -> Vec<u8> {
        let script = self.cells[cell].reactor.driver().script.borrow();
        let written = script.written.iter().find(|(written, _)| *written == fd);
        written.map(|(_, bytes)| bytes.clone()).unwrap_or_default()
    }

    /// The `Close` ops the plane pushed for `fd` on `cell`, completed or not.
    #[cfg(test)]
    pub(super) fn close_ops(&self, cell: usize, fd: RawFd) -> usize {
        let script = self.cells[cell].reactor.driver().script.borrow();
        let out = script.closes.iter().chain(&script.closes_held).filter(|(at, _)| *at == fd);
        out.count() + script.closed.iter().filter(|&&at| at == fd).count()
    }

    /// Every descriptor of `cell` whose `Closed` was delivered.
    pub(super) fn closed(&self, cell: usize) -> Vec<RawFd> {
        self.cells[cell].reactor.driver().script.borrow().closed.clone()
    }

    /// A key that `owner` owns, named after `stem`.
    pub(super) fn key_on(&self, owner: u16, stem: &str) -> Vec<u8> {
        let router = &self.cells[0].plane.shared.router;
        (0..10_000)
            .map(|n| format!("{stem}:{n}").into_bytes())
            .find(|key| router.cell_of(SlotRouter::slot_of(key)) == CellId(owner))
            .expect("every owner is reachable")
    }

    /// `count` distinct keys that `owner` owns, named after `stem`.
    pub(super) fn keys_on(&self, owner: u16, stem: &str, count: usize) -> Vec<Vec<u8>> {
        let router = &self.cells[0].plane.shared.router;
        let keys = (0..1_000_000)
            .map(|n| format!("{stem}:{n}").into_bytes())
            .filter(|key| router.cell_of(SlotRouter::slot_of(key)) == CellId(owner));
        keys.take(count).collect()
    }
}

/// A node on the scripted driver for a plane-level bench, whose connections
/// are its first cell's: the cells' own loops, no socket and no kernel, each
/// run in turn. Each receive the bench queues is
/// one buffer of the driver's pool; every send completes at the next reap
/// with its bytes kept until [`take_written`](Self::take_written) takes them.
/// Its observer is the shipped one, so a count reads no test-only drain.
#[cfg(all(feature = "doc", feature = "test-support"))]
pub struct BenchRig {
    rig: Rig<NoopObserver>,
}

#[cfg(all(feature = "doc", feature = "test-support"))]
impl BenchRig {
    /// The bytes one receive holds at most: a buffer of the driver's pool.
    pub const BUFFER_BYTES: usize = BUFFER_BYTES;

    /// One cell, run until its listener is armed.
    #[must_use]
    pub fn new() -> BenchRig {
        BenchRig::with_cells(1)
    }

    /// `cells` cells, each run until its listener is armed.
    #[must_use]
    pub fn with_cells(cells: u16) -> BenchRig {
        BenchRig { rig: Rig::with_config(cells, &[], LoopConfig::default(), None, Route::Natural) }
    }

    /// A key that `owner` owns, named after `stem`.
    #[must_use]
    pub fn key_on(&self, owner: u16, stem: &str) -> Vec<u8> {
        self.rig.key_on(owner, stem)
    }

    /// The first cell's plane: its knobs and counters.
    pub fn plane(&mut self) -> &mut ServerPlane<NoopObserver> {
        &mut self.rig.cells[0].plane
    }

    /// The cell's keyspace, borrowed between iterations.
    pub fn keyspace_mut(&self) -> core::cell::RefMut<'_, Keyspace> {
        self.rig.cells[0].plane.shared.store.borrow_mut()
    }

    /// Delivers an accept of `fd` and runs the cell until its receive is
    /// armed.
    pub fn accept(&mut self, fd: RawFd) {
        self.rig.accept(0, fd);
    }

    /// Queues `bytes` on `fd`'s receive, one buffer a completion, for the
    /// cell's next reap; nothing runs.
    pub fn send(&self, fd: RawFd, bytes: &[u8]) {
        self.rig.send(0, fd, bytes);
    }

    /// One iteration of every cell, `rounds` times.
    pub fn rounds(&mut self, rounds: usize) {
        self.rig.rounds(rounds);
    }

    /// The bytes the plane sent on `fd` since the last take.
    pub fn written_len(&self, fd: RawFd) -> usize {
        let script = self.rig.cells[0].reactor.driver().script.borrow();
        let written = script.written.iter().find(|(written, _)| *written == fd);
        written.map_or(0, |(_, bytes)| bytes.len())
    }

    /// Commands the planted zero-index tax ran on the cell (its build alone).
    #[cfg(inf_canary_zero_index_tax)]
    pub fn zero_index_tax(&mut self) -> u64 {
        self.plane().zero_index_tax()
    }

    /// Takes every byte the plane sent on `fd` since the last take.
    pub fn take_written(&mut self, fd: RawFd) -> Vec<u8> {
        let mut script = self.rig.cells[0].reactor.driver().script.borrow_mut();
        let written = script.written.iter_mut().find(|(written, _)| *written == fd);
        written.map(|(_, bytes)| core::mem::take(bytes)).unwrap_or_default()
    }
}

#[cfg(all(feature = "doc", feature = "test-support"))]
impl Default for BenchRig {
    fn default() -> BenchRig {
        BenchRig::new()
    }
}

/// `argv` as one RESP multibulk frame.
pub(super) fn frame(argv: &[&[u8]]) -> Vec<u8> {
    let mut out = format!("*{}\r\n", argv.len()).into_bytes();
    for arg in argv {
        out.extend_from_slice(format!("${}\r\n", arg.len()).as_bytes());
        out.extend_from_slice(arg);
        out.extend_from_slice(b"\r\n");
    }
    out
}
