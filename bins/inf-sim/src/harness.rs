//! The deterministic harness: scenario config, seeded scheduler, simulated
//! clients, the single-store oracle, and the event-trace recorder.
//!
//! ## Oracles (M0 base + M1-S15 additions)
//! - **Per-key linearizability** (M0): every apply point (the
//!   `PlaneObserver` seam) replays the same argv against ONE model
//!   `Keyspace` — in apply order, which on a single thread is a true total
//!   order — and the model's reply must equal the observed reply
//!   byte-for-byte. TTL semantics ride the same replay (same injected
//!   `now`), so an early or ghost expiry diverges a later read.
//! - **Pub/sub delivery** (M1-S15): pub/sub commands bypass the apply seam
//!   (they are plane programs, not store ops), so they get their own oracle:
//!   subscribers confirm before any publisher starts (the harness enforces
//!   the happens-before the plane pins: confirmed ⇒ reachable), every
//!   PUBLISH reply must equal the planned receiver count, every delivered
//!   frame must carry a per-(channel, publisher) sequence exactly one past
//!   the last (per-publisher FIFO, no loss, no dup, no reorder), and at
//!   quiescence every subscriber must have received exactly the published
//!   count for its channels. A lost message stalls phase C and fails the
//!   run with a replayable seed.
//! - **Accounting reconciliation** (M1-S15): at quiescence both engines
//!   drain expired-but-unreaped wheel entries at the same instant (active
//!   vs lazy expiry equalized), then the per-cell live-record sum must equal
//!   the model's, every pub/sub registry must be empty (bytes = 0), and no
//!   server-side connection may remain.
//! - **Content reconciliation** (review of 2026-08-30, F-L19-06): at
//!   quiescence — and at every quiescent audit of a surface scenario — the
//!   node's live entries `(scope, key) → (value, expiry deadline)`, folded
//!   over every cell's numbered dbs and memory namespaces through the same
//!   walker the model uses, must equal the model's exactly. A count oracle
//!   is blind to *count right, contents wrong*; a key-set oracle is blind to
//!   a corrupted value or a dropped deadline; this one is blind to neither.
//!   `Canary` plants each of those defects in the model so the tests prove
//!   the comparator sees them.
//! - **Scoped replay + surface audit** (F-L19-05): the apply seam names the
//!   store each command addressed (`ExecScope`), so namespace-bound and
//!   `SELECT`ed clients replay against the model's matching store. Scatter
//!   commands (`DBSIZE`/`KEYS`/`SCAN`/`RANDOMKEY`/`FLUSH*`) decompose into
//!   per-cell legs whose replies are partial by construction, so they are
//!   not replayed; the quiescent audit checks them end to end over the
//!   wire (served set == model set per scope) and applies flushes to the
//!   model at the audit point. Concurrent `SCAN` walks carry the weak
//!   oracle: scope isolation (no foreign-alphabet key), bounded termination,
//!   glob conformance.
//!
//! ## Trace
//! The trace is the byte log of `(cell, origin, argv, reply)` events plus
//! client completions. Same seed ⇒ byte-identical trace (the determinism
//! AC); the comparator just memcmps two runs.

use crate::driver::{Clause, Violations};
use core::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::os::fd::RawFd;
use std::path::Path;
use std::rc::Rc;

use inf_alloc::BufferPool;
use inf_fabric::{Mesh, MeshConfig};
use inf_foundation::rng::{Entropy, SplitMix64};
use inf_foundation::time::{Clock, Nanos, VirtualClock};
use inf_foundation::{CellId, hash64};
use inf_runtime::limits::HARVEST_COMPLETIONS_MAX;
use inf_runtime::{CellLoop, LoopConfig};
use inf_server::{
    ConnCx, ConnNamespace, ExecOrigin, ExecScope, NodeInfo, PlaneObserver, RetainedStep,
    ServerPlane, StreamEvent, execute_slices, fold_live_entries, glob_match,
};
use inf_store::{
    ExpireCond, ExpiryBudget, FIRST_NAMED_NS_ID, KeyHasher, Keyspace, KeyspaceSeed, NsId, NsMode,
    NsSpec, RetainedEffect, RetainedRead, SetOptions, StoreConfig, WheelNodesMax,
};
use inf_wire::{CommandId, Protocol, lookup};

use crate::net::{CellNet, Plant, SimDriver, listener_fd};
use crate::resp::{Reply, SubFrame, parse_reply, parse_sub_frame, reply_len};

pub mod accept_retry;
mod audit;
pub mod capacity;
pub(crate) mod create_clause;
pub(crate) mod drop_clause;
mod idle;
pub(crate) mod owners;
mod pub_cross;
pub(crate) mod retained;
pub(crate) mod retire_window;
pub(crate) mod retry_pace;
pub mod shadow;
mod streamed;

use audit::{
    AuditState, fold_model_entries, fold_node_entries, plant_canary, reconcile_entries, run_audit,
};
use idle::{IdlePhase, REFUSAL_FRAME, drive_idle_phase};
pub use pub_cross::PubTarget;

// ---- shared data definitions (behaviour lives in the child modules) ----------

/// One scope's audit connection.
pub(super) struct Auditor {
    scope: ClientScope,
    cell: usize,
    fd: RawFd,
    rx: Vec<u8>,
    bound: bool,
    closed: bool,
    /// It has read a reply: it holds a slot by its own reading.
    framed: bool,
}

/// O1 in the general harness (ADR-0177 D2): the judge, and the runner's
/// last reading of its clients that hold a slot (each that has read a frame
/// other than the `maxclients` refusal) as their cells and fds. A client's
/// admission is monotone, so the audit and teardown iterations reuse the
/// last reading; each client's close is read live from the net.
pub(super) struct OwnersWatch {
    judge: owners::OwnersJudge,
    admitted: Vec<(usize, RawFd)>,
}

impl OwnersWatch {
    fn new(cells: usize) -> OwnersWatch {
        OwnersWatch { judge: owners::OwnersJudge::new(cells), admitted: Vec::new() }
    }

    /// Reads which of the runner's clients hold a slot.
    fn read_clients(
        &mut self,
        clients: &[SimClient],
        subs: &[SimSubscriber],
        auditors: &[Auditor],
        idle: &IdlePhase,
    ) {
        self.admitted.clear();
        let framed_clients = clients.iter().filter(|c| c.replied > 0).map(|c| (c.cell, c.fd));
        self.admitted.extend(framed_clients);
        self.admitted.extend(subs.iter().filter(|s| s.framed()).map(|s| (s.cell, s.fd)));
        self.admitted.extend(auditors.iter().filter(|a| a.framed).map(|a| (a.cell, a.fd)));
        idle.admitted(&mut self.admitted);
    }

    /// O1's per-step clauses on every cell, `owners` in cell order.
    pub(super) fn judge(
        &mut self,
        owners: impl Iterator<Item = inf_server::ConnOwners>,
        nets: &[Rc<RefCell<CellNet>>],
        at: &dyn std::fmt::Display,
    ) {
        let mut held = vec![0usize; nets.len()];
        for &(cell, fd) in &self.admitted {
            if !nets[cell].borrow().closed(fd) {
                held[cell] += 1;
            }
        }
        for (cell, owners) in owners.enumerate() {
            self.judge.step(cell, owners, Some(held[cell]), at);
        }
    }
}

/// Scenario config (the DSL v0: a struct, not a language).
#[derive(Clone, Debug)]
pub struct Scenario {
    pub seed: u64,
    pub cells: u16,
    pub connections: usize,
    /// Total commands across all clients.
    pub commands: u64,
    pub key_space: u64,
    /// Every Nth client pipelines `pipeline_window`-deep instead of
    /// awaiting each reply.
    pub pipelined_every: usize,
    /// Window of a pipelined client (4 in every frozen scenario; the
    /// fairness scenario runs deep windows so one peer saturates a cell's
    /// FABRIC-IN budget — F-L12-02).
    pub pipeline_window: u64,
    /// Whether an owner runs a drain's applies as the binary does by default:
    /// copied to a stage, their keys hashed there, then run as one batch. Off,
    /// each runs from its frame.
    pub apply_batch: bool,
    /// Mesh sizing. The frozen scenarios keep 1024 / 256 (a peer can never
    /// fill the 1024-frame drain budget alone, so the drain order was
    /// unobservable); the fairness scenario runs the binary's 4096 / 1024.
    pub fabric: MeshConfig,
    pub plant: Plant,
    /// Pub/sub plane (M1-S15): dedicated subscriber connections. 0 keeps the
    /// M0 shape (and the M0 RNG stream) exactly.
    pub subscribers: usize,
    /// Channel namespace size (`chan:0..channels`).
    pub channels: u64,
    /// PUBLISH share of the regular-client mix, percent. 0 = M0 mix.
    pub publish_percent: u64,
    /// The seeded part of a scheduler step's advance, exclusive: a step
    /// advances `STEP_NS_FLOOR` plus a draw in `0..step_ns_max`
    /// ([`Scenario::step_ns_bound`]). The m1 scenario uses bigger steps so
    /// its PEXPIRE deadlines genuinely fire mid-run (wheel slices under load).
    pub step_ns_max: u64,
    /// Adversarial-length share of the mix, percent (review of
    /// 2026-08-30, §5.5 Group 0 item 3: the frozen mixes are 9-byte keys
    /// and 6-byte values, so the `MAX_KEY_LEN` edge, big values, and the
    /// partial-application multi-key shapes were unreachable by any
    /// seed). 0 keeps every existing scenario's RNG stream exactly.
    pub adversarial_percent: u64,
    /// Named memory namespaces seeded into every cell and the model before
    /// traffic (review of 2026-08-30, F-L19-05 surface half): clients bind
    /// with `INF.NS USE` or `SELECT 1`, so the `ApplyNs` route, the
    /// namespace-aware scatter programs and scope isolation run under the
    /// standing oracles. 0 keeps every existing scenario's RNG stream.
    pub namespaces: u16,
    /// Iteration-surface share of the mix, percent: concurrent `SCAN`
    /// walks, `KEYS`, `DBSIZE`, `RANDOMKEY`, `TYPE`, `STRLEN` under the weak
    /// concurrent oracle (scope isolation, bounded walk termination, glob
    /// conformance). 0 = the m0 shape.
    pub surface_percent: u64,
    /// Quiescent audits every N completed commands (0 = none): every client
    /// drains, then per scope the served surface (`DBSIZE`, a full `SCAN`
    /// walk, `KEYS`, `RANDOMKEY` over the wire) and the stored content
    /// (values + deadlines) must equal the model exactly; a seeded
    /// `FLUSHDB`/`FLUSHALL` sometimes precedes a second pass.
    pub audit_every: u64,
    /// A defect planted in the model right before the quiescence content
    /// reconciliation — the oracle's teeth, testable. `Canary::None` in
    /// every shipping scenario.
    pub canary: Canary,
    /// `maxclients` seeded into every cell's config before it serves
    /// (ADR-0123 D1; 0 = the default 10000). Clients past a cell's share
    /// must see exactly Redis's refusal frame and a close, no cell may
    /// exceed its share, and the folded `rejected_connections` must equal
    /// the refused count.
    pub maxclients: u32,
    /// `timeout` seconds seeded into every cell's config (ADR-0193 D3;
    /// 0 = off): the idle phase's deadline.
    pub timeout_secs: u32,
    /// Idle phase (runs once every regular client is done and every
    /// server-side connection unwound): this many plain clients send one
    /// `PING` and go silent, and as many subscribers `SUBSCRIBE` and go
    /// silent. Under `timeout_secs` every plain one must be closed by the
    /// server at its deadline and every subscriber must survive it. Beside
    /// them four clients ask for a document past what their socket holds:
    /// the three that read nothing must be closed, the one that reads slowly
    /// kept (ADR-0229 D10).
    pub idle_clients: usize,
    /// Wheel nodes each store may hold (`--wheel-nodes-max`; `None` = the
    /// width bound). A small budget refuses placements, so records are
    /// swept instead of scheduled (ADR-0008 A1): the run must see both a
    /// refusal and a sweep reap, or it is `VACUOUS`.
    pub wheel_nodes_max: Option<WheelNodesMax>,
    /// `m1-pub-cross`'s publish target (`--pub-target`); `None` on every
    /// other scenario, which keeps its placement and RNG stream exactly.
    pub pub_target: Option<PubTarget>,
}

/// A simulator mesh, checked by the plane's one mesh check when the
/// simulator is built: every scenario's mesh is a `const` through it, so a
/// refused pair fails the build (ADR-0192 D5).
pub(crate) const fn scenario_mesh(ring_capacity: usize, data_credits: u32) -> MeshConfig {
    progress_mesh(ring_capacity, data_credits, inf_fabric::limits::PROGRESS_CREDITS_PER_RING)
}

/// A simulator mesh with its progress credits named: the binary's mirror
/// takes the shipped count, every other scenario the ring's least.
const fn progress_mesh(
    ring_capacity: usize,
    data_credits: u32,
    progress_credits: u32,
) -> MeshConfig {
    match inf_server::checked_mesh_config(ring_capacity, data_credits, progress_credits) {
        Ok(mesh) => mesh,
        Err(_) => panic!("a simulator mesh fails the plane's mesh check"),
    }
}

/// The frozen scenarios' mesh and the durable runner's: 1,024 ring slots,
/// 256 credits (a peer can never fill the 1,024-frame drain budget alone).
pub(crate) const FROZEN_MESH: MeshConfig = scenario_mesh(1024, 256);

/// The shipped binary's mesh, from the rows the binary reads.
pub(crate) const BINARY_MESH: MeshConfig = progress_mesh(
    inf_server::limits::FABRIC_RING_SLOTS_PER_PEER,
    inf_server::limits::FABRIC_CREDITS_PER_PEER,
    inf_server::limits::FABRIC_PROGRESS_CREDITS_PER_PEER,
);

/// `m1-pub-cross`'s mesh: eight credits per directed pair, a window its
/// publishers fill within their first iterations.
const PUB_CROSS_MESH: MeshConfig = scenario_mesh(1024, 8);

/// Model-side plants for the content oracle's canary tests (F-L19-06's
/// "planted-bug canary" ask): each must be caught by the quiescence
/// reconciliation naming the affected key.
#[derive(Copy, Clone, PartialEq, Eq, Debug, Default)]
pub enum Canary {
    #[default]
    None,
    /// One live key deleted from the model (a key the node has and the
    /// model lacks — the C1 shape mirrored).
    DropKey,
    /// One live value overwritten in the model (count and key set intact).
    CorruptValue,
    /// One expiry deadline removed in the model (count, key set, value
    /// intact).
    DropDeadline,
}

impl Scenario {
    /// The M0-S20 AC scenario: 3 cells, 100 connections, 10⁵ mixed commands
    /// including cross-cell.
    pub fn m0_smoke(seed: u64) -> Scenario {
        Scenario {
            seed,
            cells: 3,
            connections: 100,
            commands: 100_000,
            key_space: 2_000,
            pipelined_every: 5,
            pipeline_window: 4,
            apply_batch: false,
            fabric: FROZEN_MESH,
            plant: Plant::None,
            subscribers: 0,
            channels: 0,
            publish_percent: 0,
            step_ns_max: 15_000,
            adversarial_percent: 0,
            namespaces: 0,
            surface_percent: 0,
            audit_every: 0,
            canary: Canary::None,
            maxclients: 0,
            timeout_secs: 0,
            idle_clients: 0,
            wheel_nodes_max: None,
            pub_target: None,
        }
    }

    /// Group 0 item 3 (review of 2026-08-30, §5.5): the m0 shape with a
    /// 35% adversarial-length slice — `MAX_KEY_LEN`-edge keys (254, 255,
    /// 256, 300 bytes), values to 64 KiB (past the 16,368 B cold-window
    /// class), and the partial-application multi-key shapes (`MSET`/
    /// `MSETNX` with an over-bound pair, ADR-0098's atomicity contract).
    /// Every reply byte-diffs against the model, and the key-set content
    /// oracle binds at quiescence — the two lanes no prior seed could
    /// reach. The owners batch their applies, so each of these lengths is
    /// also copied to the stage. Runs at `--cells 4` in sim-smoke.
    pub fn m0_adversarial(seed: u64) -> Scenario {
        Scenario {
            seed,
            cells: 3,
            connections: 50,
            commands: 40_000,
            key_space: 500,
            pipelined_every: 5,
            pipeline_window: 4,
            apply_batch: true,
            fabric: FROZEN_MESH,
            plant: Plant::None,
            subscribers: 0,
            channels: 0,
            publish_percent: 0,
            step_ns_max: 15_000,
            adversarial_percent: 35,
            namespaces: 0,
            surface_percent: 0,
            audit_every: 0,
            canary: Canary::None,
            maxclients: 0,
            timeout_secs: 0,
            idle_clients: 0,
            wheel_nodes_max: None,
            pub_target: None,
        }
    }

    /// The surface mix (review of 2026-08-30, F-L19-05 surface half +
    /// F-L19-06 value half): four scopes — db 0, db 1 (`SELECT`) and two
    /// memory namespaces (`INF.NS USE`), each with its own key alphabet —
    /// the m0 shape plus a 20% iteration slice (concurrent `SCAN` walks,
    /// `KEYS`, `DBSIZE`, `RANDOMKEY`, `TYPE`, `STRLEN`), and a quiescent
    /// audit every 5,000 commands comparing the served surface and the
    /// stored content (values, deadlines) with the model, with seeded
    /// flushes. Runs at `--cells 4` in sim-smoke and PR CI.
    pub fn m0_surface(seed: u64) -> Scenario {
        Scenario {
            seed,
            cells: 3,
            connections: 60,
            commands: 40_000,
            key_space: 400,
            pipelined_every: 5,
            pipeline_window: 4,
            apply_batch: false,
            fabric: FROZEN_MESH,
            plant: Plant::None,
            subscribers: 0,
            channels: 0,
            publish_percent: 0,
            step_ns_max: 15_000,
            adversarial_percent: 0,
            namespaces: 2,
            surface_percent: 20,
            audit_every: 5_000,
            canary: Canary::None,
            maxclients: 0,
            timeout_secs: 0,
            idle_clients: 0,
            wheel_nodes_max: None,
            pub_target: None,
        }
    }

    /// The M1-S15 scenario: the m0 mix plus TTL traffic, cross-cell pub/sub
    /// fan-out (channel + pattern subscribers), and the delivery/accounting
    /// oracles armed.
    /// F-L12-02 (review of 2026-08-30): the binary's mesh sizing (4096 /
    /// 1024), one hot key so every cross-cell frame targets one owner, and
    /// 64-deep pipelines on every client so each source cell keeps the
    /// owner's 1024-frame FABRIC-IN budget saturated. The fixed-order drain
    /// starved the higher-numbered source for hundreds of consecutive
    /// drains; the rotating cursor bounds the skip streak at `cells − 2`.
    pub fn m0_fabric_fairness(seed: u64) -> Scenario {
        Scenario {
            seed,
            cells: 3,
            connections: 192,
            commands: 400_000,
            key_space: 1,
            pipelined_every: 1,
            pipeline_window: 256,
            apply_batch: false,
            fabric: BINARY_MESH,
            plant: Plant::None,
            subscribers: 0,
            channels: 0,
            publish_percent: 0,
            step_ns_max: 15_000,
            adversarial_percent: 0,
            namespaces: 0,
            surface_percent: 0,
            audit_every: 0,
            canary: Canary::None,
            maxclients: 0,
            timeout_secs: 0,
            idle_clients: 0,
            wheel_nodes_max: None,
            pub_target: None,
        }
    }

    /// Whether each cell has as many clients as a turn takes completions
    /// (ADR-0007 A1.1): such a run must meet a turn that wide.
    fn owes_a_wide_turn(&self) -> bool {
        self.connections / usize::from(self.cells) >= HARVEST_COMPLETIONS_MAX
    }

    /// Buffers of a cell's pool: 128, which many of a run's turns empty; and
    /// `infinityd`'s default where a wide turn is owed, which 128 would cut.
    fn pool_buffers(&self) -> usize {
        if self.owes_a_wide_turn() { 4_096 } else { 128 }
    }

    /// The widest turn a cell takes (ADR-0007 A1.1): 600 clients on one cell,
    /// so that one driver entry hands the loop 512 receives and more, where
    /// every other scenario has 64 connections a cell at most. The run is
    /// `VACUOUS` unless a turn was that wide.
    pub fn m0_wide_turn(seed: u64) -> Scenario {
        Scenario {
            seed,
            cells: 1,
            connections: 600,
            commands: 60_000,
            key_space: 500,
            pipelined_every: 5,
            pipeline_window: 4,
            apply_batch: false,
            fabric: FROZEN_MESH,
            plant: Plant::None,
            subscribers: 0,
            channels: 0,
            publish_percent: 0,
            step_ns_max: 15_000,
            adversarial_percent: 0,
            namespaces: 0,
            surface_percent: 0,
            audit_every: 0,
            canary: Canary::None,
            maxclients: 0,
            timeout_secs: 0,
            idle_clients: 0,
            wheel_nodes_max: None,
            pub_target: None,
        }
    }

    /// The admission bound (ADR-0123 D1) and the idle reaper (ADR-0193): 60
    /// clients on 3 cells under `maxclients 45` (15 per cell) — the
    /// seeded spread puts ~20 on a cell, so every cell refuses some; then
    /// an idle phase under `timeout 1` with 4 plain + 4 subscribed idle
    /// clients. Coarser virtual steps so one virtual second is a few
    /// thousand steps, under the stall bound.
    pub fn m0_admission(seed: u64) -> Scenario {
        Scenario {
            seed,
            cells: 3,
            connections: 60,
            commands: 6_000,
            key_space: 500,
            pipelined_every: 5,
            pipeline_window: 4,
            apply_batch: false,
            fabric: FROZEN_MESH,
            plant: Plant::None,
            subscribers: 0,
            channels: 0,
            publish_percent: 0,
            step_ns_max: 1_000_000,
            adversarial_percent: 0,
            namespaces: 0,
            surface_percent: 0,
            audit_every: 0,
            canary: Canary::None,
            maxclients: 45,
            timeout_secs: 1,
            idle_clients: 4,
            wheel_nodes_max: None,
            pub_target: None,
        }
    }

    pub fn m1_cache(seed: u64) -> Scenario {
        Scenario {
            seed,
            cells: 3,
            connections: 80,
            commands: 60_000,
            key_space: 2_000,
            pipelined_every: 5,
            pipeline_window: 4,
            apply_batch: false,
            fabric: FROZEN_MESH,
            plant: Plant::None,
            subscribers: 8,
            channels: 8,
            publish_percent: 10,
            step_ns_max: 250_000,
            adversarial_percent: 0,
            namespaces: 0,
            surface_percent: 0,
            audit_every: 0,
            canary: Canary::None,
            maxclients: 0,
            timeout_secs: 0,
            idle_clients: 0,
            wheel_nodes_max: None,
            pub_target: None,
        }
    }

    /// Cross-cell publishes that fill the owners' credits: one pinned
    /// `PSUBSCRIBE chan:*` per cell; 16 publishers pinned round-robin to the
    /// cells, each pipelined 16 deep, each `PUBLISH` to a channel its target
    /// cell owns (`target`: the next cell, any other, or its own) and every
    /// fourth command a `SET` or `GET` on a key that cell owns. Eight
    /// credits per directed pair, so both directions' unanswered `INF.PUB`s
    /// can hold every credit while each owner's pump fans its legs back:
    /// only a credit no deferred op can hold keeps the fan moving. Every
    /// reply must be the cell count.
    pub fn m1_pub_cross(seed: u64, target: PubTarget) -> Scenario {
        Scenario {
            seed,
            cells: 2,
            connections: 16,
            commands: 8_192,
            key_space: 1_024,
            pipelined_every: 1,
            pipeline_window: 16,
            apply_batch: false,
            fabric: PUB_CROSS_MESH,
            plant: Plant::None,
            subscribers: 2,
            channels: 256,
            publish_percent: 0,
            step_ns_max: 15_000,
            adversarial_percent: 0,
            namespaces: 0,
            surface_percent: 0,
            audit_every: 0,
            canary: Canary::None,
            maxclients: 0,
            timeout_secs: 0,
            idle_clients: 0,
            wheel_nodes_max: None,
            pub_target: Some(target),
        }
    }

    /// The exclusive bound of one scheduler step's advance, in ns: every
    /// step advances at least `STEP_NS_FLOOR` and less than this. An oracle
    /// that bounds a delivery in steps reads it here, never a copy.
    #[must_use]
    pub fn step_ns_bound(&self) -> u64 {
        STEP_NS_FLOOR.saturating_add(self.step_ns_max)
    }
}

/// The floor of every scheduler step's advance: 1 µs of virtual time, added
/// to the seeded draw below the step bound (`Scenario::step_ns_max` here,
/// `DurableScenario::step_ns_max` in the durable runner's `Node::step`), so
/// injected time moves on every step.
pub(crate) const STEP_NS_FLOOR: u64 = 1_000;

/// What a run produces. `trace` is the determinism artifact.
#[derive(Debug)]
pub struct SimReport {
    pub trace: Vec<u8>,
    pub trace_hash: u64,
    pub state_hash: u64,
    pub events: u64,
    pub commands_done: u64,
    pub oracle_violations: Violations,
    /// Cap census rows read at the end of the run, summed over the cells
    /// (node sum): the census oracle's liveness.
    pub cap_rows_checked: u64,
    /// Census rows the crossing rule judged (their `crossings > 0`), summed
    /// the same way: the rule's engagement.
    pub cap_rows_crossed: u64,
    pub stalled: bool,
    pub scheduler_steps: u64,
    /// Virtual time the run covered (nightly-fleet budget accounting).
    pub sim_seconds: f64,
    /// Pub/sub oracle counters (0 when the scenario has no subscribers).
    pub published: u64,
    pub delivered: u64,
    /// Surface-oracle coverage (0 outside surface scenarios): quiescent
    /// audits run, flushes issued inside them, concurrent `SCAN` walks that
    /// reached cursor 0, and apply events the replay oracle handed to the
    /// audit oracle (scatter legs). Disclosed so a seed that never audited
    /// or never completed a walk cannot pass as coverage.
    pub audits: u64,
    pub flushes: u64,
    pub scan_walks: u64,
    pub replays_skipped: u64,
    /// The independent model's coverage (F-L19-04): apply events it
    /// answered, and the events outside its vocabulary by command —
    /// disclosed so a mix it never checked cannot pass as checked.
    pub shadow_checked: u64,
    pub shadow_unmodeled: BTreeMap<String, u64>,
    /// The `--plant` canary reached its arming point (engagement check —
    /// a plant that never fired proves nothing).
    pub plant_fired: bool,
    /// Parked accept arms resumed, by the plane's retry timer or by a
    /// `Close`. `--plant accept-error` needs ≥ 1 or the queued clients
    /// were never let in (and the run stalls).
    pub accept_resumes: u64,
    /// The accept-retry oracle's reading, on its leg alone (`--plant
    /// accept-broken`): each broken-parked accept arm and the plane's retry
    /// that resumed it.
    pub accept_retry: Option<accept_retry::RetryReport>,
    /// Longest run of budget-exhausted drains that skipped a peer with
    /// frames waiting, over every cell (F-L12-02; bound `cells − 2`).
    /// Disclosed so a fairness run that never exhausted a budget cannot
    /// pass as coverage.
    pub fabric_skip_streak_max: u32,
    /// Admission oracle coverage (ADR-0123 D1, ADR-0193 D1): clients
    /// refused at accept, idle clients the server closed at their
    /// `timeout` deadline, idle subscribers that outlived it. Disclosed so
    /// a run that never refused or never reaped cannot pass as coverage.
    pub refused_clients: u64,
    pub idle_closed: u64,
    pub idle_survived: u64,
    /// Clients the server closed at their deadline while a send waited on
    /// their read, and the ones that read slowly and were kept to their
    /// reply's end (ADR-0229 D10).
    pub unread_closed: u64,
    pub unread_sipped: u64,
}

impl SimReport {
    pub fn ok(&self) -> bool {
        !self.stalled && self.oracle_violations.is_empty()
    }
}

// ---- oracle observer -----------------------------------------------------------

struct Oracle {
    model: Keyspace,
    /// The independent model (F-L19-04): shares no code with the node.
    shadow: shadow::Shadow,
    trace: Vec<u8>,
    state: crate::state::StateHash,
    events: u64,
    violations: Violations,
    /// Scatter legs the replay oracle left to the audit oracle.
    replays_skipped: u64,
    /// Replies answered as streams, reassembled until their end.
    streams: streamed::Streams,
    /// The retained account's port (ADR-0229 A2), fed only
    /// where a scenario armed the cells' effect logs.
    retained: retained::adapter::Port,
}

/// The named memory namespaces a surface scenario seeds into every cell's
/// keyspace and into the model before traffic — the boot-time catalog seed
/// a durable node performs, minus the catalog (memory nodes have no
/// control plane, so `INF.NS CREATE` is not available to the sim; the DDL
/// program has its own DST, `m2-ns-create-window`). Ids start at
/// `FIRST_NAMED_NS_ID`, names are `ns0`, `ns1`, …
pub(crate) fn namespace_specs(namespaces: u16) -> Vec<NsSpec> {
    (0..namespaces)
        .map(|i| NsSpec {
            id: NsId(FIRST_NAMED_NS_ID + u32::from(i)),
            name: format!("ns{i}").into_bytes(),
            mode: NsMode::Memory,
            fsync: None,
            policy: None,
            maxmemory: None,
            tier: None,
            path_entries_max: None,
        })
        .collect()
}

/// Appends the apply scope to a trace record (shared by every observer so
/// the durable and memory traces agree on the format).
pub(crate) fn trace_scope(trace: &mut Vec<u8>, scope: ExecScope) {
    match scope {
        ExecScope::Db(db) => {
            trace.push(0);
            trace.extend_from_slice(&db.to_le_bytes());
            trace.extend_from_slice(&[0, 0]);
        }
        ExecScope::Ns(ns) => {
            trace.push(1);
            trace.extend_from_slice(&ns.0.to_le_bytes());
        }
        ExecScope::Unavailable => trace.extend_from_slice(&[2, 0, 0, 0, 0]),
    }
}

/// The model connection for one apply scope: the same store the node used.
fn model_cx(scope: ExecScope) -> ConnCx {
    let mut cx = ConnCx {
        proto: Protocol::Resp2,
        id: 0,
        ..ConnCx::try_default().expect("simulation cache allocation")
    };
    match scope {
        ExecScope::Db(db) => cx.db = db,
        ExecScope::Ns(ns) => cx.ns = ConnNamespace::Named(ns),
        ExecScope::Unavailable => cx.ns = ConnNamespace::RequiredUnavailable,
    }
    cx
}

/// Commands the plane scatters across cells. The seam reports each leg
/// separately and a leg's reply is partial by construction (one cell's
/// `DBSIZE`, one cell's `KEYS` page, one hop of a `SCAN`, one cell's
/// `FLUSHALL`), so no single-store replay can equal it: the audit oracle
/// owns these end to end.
fn is_scatter_class(id: CommandId) -> bool {
    matches!(
        id,
        CommandId::Dbsize
            | CommandId::Keys
            | CommandId::Scan
            | CommandId::Randomkey
            | CommandId::Flushdb
            | CommandId::Flushall
    )
}

/// The node's key hasher for a scenario (ADR-0232 D2, injected — L7):
/// every cell of the simulated node, and every model keyspace that
/// replays the node's checkpoints, derives the same secret from the
/// scenario seed, so placement is reproducible and never a constant.
pub(crate) fn node_hasher(seed: u64) -> KeyHasher {
    KeyHasher::from_seed(seed ^ 0x4B45_5948_4153_4845)
}

/// A cell's node for a scenario, under the scenario's secret: its path
/// cache keys under the same secret as the cell's keyspace, so the plane's
/// pair check passes (ADR-0239 D2.2, D2.3). Every plane build calls this.
pub(crate) fn node_info(
    seed: u64,
    config: inf_server::ConfigStore,
) -> (NodeInfo, inf_server::ClientAdmission) {
    NodeInfo::try_new(config, node_hasher(seed)).expect("fixture cache allocation")
}

impl Oracle {
    fn new(keys: usize, namespaces: u16) -> Oracle {
        let cfg = StoreConfig { initial_keys: keys, ..Default::default() };
        // The model's keyspace is no plane's: its host builds its census.
        let census = inf_foundation::bounded::CapCensus::new(inf_foundation::CellId(0)).0;
        let seed = KeyspaceSeed::Uncataloged { cfg, specs: namespace_specs(namespaces) };
        // A model of the store: no server hosts it, so no remote stream exists.
        let model = seed.build(&census, None).expect("seeded namespace names are valid and unique");
        Oracle {
            model,
            shadow: shadow::Shadow::default(),
            trace: Vec::new(),
            state: crate::state::StateHash::default(),
            events: 0,
            violations: Violations::new(),
            replays_skipped: 0,
            streams: streamed::Streams::default(),
            retained: retained::adapter::Port::default(),
        }
    }
}

#[derive(Clone)]
struct SharedOracle(Rc<RefCell<Oracle>>);

impl PlaneObserver for SharedOracle {
    const READS_RETAINED: bool = true;

    fn on_execute(
        &mut self,
        cell: CellId,
        origin: ExecOrigin,
        scope: ExecScope,
        argv: &[&[u8]],
        reply: &[u8],
        now: Nanos,
    ) {
        let mut oracle = self.0.borrow_mut();
        oracle.events += 1;
        oracle.state.number(b"apply-time", now.0);
        trace_head(&mut oracle.trace, cell, origin, scope, argv);
        trace_reply(&mut oracle.trace, reply);
        // Scatter legs belong to the audit oracle (see `is_scatter_class`),
        // and `CONFIG` to the hot-raise probe: its replies read the node's
        // configuration, which a replay on a fresh model connection does
        // not hold.
        if lookup(argv[0])
            .is_some_and(|meta| is_scatter_class(meta.id) || meta.id == CommandId::Config)
        {
            oracle.replays_skipped += 1;
            return;
        }
        let expected = oracle.replay(scope, argv, now);
        oracle.judge(cell, scope, argv, reply, &expected);
    }

    fn on_retained(
        &mut self,
        cell: CellId,
        step: RetainedStep,
        batch: &[RetainedEffect],
        read: &RetainedRead,
    ) {
        let mut oracle = self.0.borrow_mut();
        let Oracle { retained, violations, .. } = &mut *oracle;
        retained.on_retained(cell, step, batch, read);
        for (letter, text) in retained.violations.drain(..) {
            violations.push(Clause::named(letter.name()), text);
        }
    }

    fn on_stream(&mut self, cell: CellId, event: StreamEvent<'_>) {
        let mut oracle = self.0.borrow_mut();
        match event {
            StreamEvent::Begin { stream, origin, scope, argv, length_bytes, now } => {
                oracle.events += 1;
                oracle.state.number(b"apply-time", now.0);
                trace_head(&mut oracle.trace, cell, origin, scope, argv);
                // A streamed reply is a stream-producing row's, a document
                // read: never a scatter leg or `CONFIG`, so it is replayed.
                let expected = oracle.replay(scope, argv, now);
                let begun = streamed::Begun { scope, argv, length_bytes, expected };
                let Oracle { streams, violations, .. } = &mut *oracle;
                streams.begin(cell, stream, begun, violations);
            }
            StreamEvent::Chunk { stream, bytes } => {
                let Oracle { streams, violations, .. } = &mut *oracle;
                streams.chunk(cell, stream, bytes, violations);
            }
            StreamEvent::End { stream } => {
                let Oracle { streams, violations, .. } = &mut *oracle;
                let Some(whole) = streams.end(cell, stream, violations) else { return };
                trace_reply(&mut oracle.trace, &whole.reply);
                let argv: Vec<&[u8]> = whole.argv.iter().map(Vec::as_slice).collect();
                oracle.judge(cell, whole.scope, &argv, &whole.reply, &whole.expected);
            }
            StreamEvent::Abort { stream } => {
                let Oracle { streams, violations, .. } = &mut *oracle;
                streams.abort(cell, stream, violations);
            }
        }
    }
}

/// A trace record's head: cell, origin tag, scope and argv, length-prefixed.
pub(crate) fn trace_head(
    trace: &mut Vec<u8>,
    cell: CellId,
    origin: ExecOrigin,
    scope: ExecScope,
    argv: &[&[u8]],
) {
    trace.extend_from_slice(&cell.0.to_le_bytes());
    match origin {
        ExecOrigin::Conn(slot, generation) => {
            trace.push(0);
            trace.extend_from_slice(&slot.to_le_bytes());
            trace.extend_from_slice(&generation.to_le_bytes());
        }
        ExecOrigin::Fabric(from) => {
            trace.push(1);
            trace.extend_from_slice(&from.0.to_le_bytes());
            trace.extend_from_slice(&[0, 0]);
        }
    }
    trace_scope(trace, scope);
    trace.push(argv.len() as u8);
    for arg in argv {
        trace.extend_from_slice(&(arg.len() as u32).to_le_bytes());
        trace.extend_from_slice(arg);
    }
}

/// A trace record's reply, length-prefixed.
pub(crate) fn trace_reply(trace: &mut Vec<u8>, reply: &[u8]) {
    trace.extend_from_slice(&(reply.len() as u32).to_le_bytes());
    trace.extend_from_slice(reply);
}

impl Oracle {
    /// The model's and the shadow's replies to `argv` at `now`, applied to
    /// both in the cell's execution order.
    fn replay(&mut self, scope: ExecScope, argv: &[&[u8]], now: Nanos) -> streamed::Expected {
        // Model replay: same argv, same store, same injected time, RESP2
        // (the scenario mixes never switch protocols).
        let mut model = inf_wire::OpenReply::new(Vec::new());
        let mut cx = model_cx(scope);
        execute_slices(argv, &mut self.model, &mut cx, now, model.reply());
        let model = model.finish().into_bytes();
        // The independent model (F-L19-04): the same argv at the same
        // instant, computed from Redis's documented semantics, never from
        // the product. A command it does not know is counted, not passed.
        let shadow = self.shadow.apply(scope, argv, now);
        streamed::Expected { model, shadow }
    }

    /// The node's reply against the model's and the shadow's.
    fn judge(
        &mut self,
        cell: CellId,
        scope: ExecScope,
        argv: &[&[u8]],
        reply: &[u8],
        expected: &streamed::Expected,
    ) {
        let argv_text = || -> Vec<String> {
            argv.iter().map(|a| String::from_utf8_lossy(a).into_owned()).collect()
        };
        if expected.model != reply {
            self.violations.push(
                Clause::here(),
                format!(
                    "apply divergence on cell {cell} scope {scope:?} {:?}: node {:?} vs model {:?}",
                    argv_text(),
                    String::from_utf8_lossy(reply),
                    String::from_utf8_lossy(&expected.model),
                ),
            );
        }
        if let Some(shadow_reply) = &expected.shadow
            && shadow_reply != reply
        {
            self.violations.push(Clause::here(), format!(
                "shadow divergence on cell {cell} scope {scope:?} {:?}: node {:?} vs shadow {:?}",
                argv_text(),
                String::from_utf8_lossy(reply),
                String::from_utf8_lossy(shadow_reply),
            ));
        }
    }
}

// ---- simulated clients -----------------------------------------------------------

struct SimClient {
    id: usize,
    cell: usize,
    fd: RawFd,
    quota: u64,
    sent: u64,
    replied: u64,
    /// Commands in flight (1 = sequential; >1 = pipelined).
    window: u64,
    rx: Vec<u8>,
    rng: SplitMix64,
    closed: bool,
    /// Refused at accept (`maxclients`, ADR-0123 D1): saw exactly the
    /// refusal frame, never a reply; its commands never ran.
    refused: bool,
    /// Per-channel PUBLISH sequence counters (m1 mixes only).
    pub_seq: Vec<u64>,
    /// The client-side check per in-flight command, parallel to the
    /// in-flight window (`Check::None` = the apply oracle owns the reply).
    checks: VecDeque<Check>,
    /// The store this client's commands address (surface scenarios; `Db0`
    /// otherwise).
    scope: ClientScope,
    /// A concurrent `SCAN` walk in progress: `(cursor to continue from,
    /// pages so far)`. `None` = no walk open.
    scan: Option<(u64, u32)>,
    /// A `SCAN` page is in flight — the generator issues something else
    /// rather than fork the walk.
    scan_inflight: bool,
}

/// What the client itself verifies about one reply. Everything the apply
/// oracle cannot see or cannot replay lands here.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Check {
    /// The apply oracle owns the reply.
    None,
    /// `PUBLISH`: the reply must equal the planned receiver count.
    Publish(i64),
    /// A scope binding (`SELECT 1` / `INF.NS USE`): must be `+OK`.
    Bind,
    /// One `SCAN` page of this client's walk: scope isolation + progress.
    ScanPage,
    /// `KEYS <glob>`: every key in scope and matching the glob.
    Keys(Vec<u8>),
    /// `RANDOMKEY`: nil or a key in scope.
    RandomKey,
    /// `DBSIZE`: a non-negative integer.
    Dbsize,
}

/// Pages one concurrent `SCAN` walk may take before the harness calls it
/// non-terminating (the N1 class: a cursor that never reaches 0). A cell's
/// walk is bounded by its home-group count and the cursor hops once per
/// cell, so a legal walk over a few hundred keys on ≤ 8 cells takes far
/// fewer pages even at `COUNT 1`.
const SCAN_WALK_PAGES_MAX: u32 = 4_096;

/// Distinct key alphabets per scope, so a key served under the wrong scope
/// is visible by its prefix (the C1 class: a scatter serving another store).
#[derive(Copy, Clone, PartialEq, Eq, Debug)]
pub(crate) enum ClientScope {
    Db0,
    Db1,
    /// Named memory namespace `ns<i>` (index into the seeded set).
    Ns(u16),
}

impl ClientScope {
    /// Round-robin over `{db0, db1, ns0..}` by client id; every client is
    /// `Db0` when the scenario seeds no namespaces (the m0/m1 shapes).
    fn for_client(id: usize, namespaces: u16) -> ClientScope {
        if namespaces == 0 {
            return ClientScope::Db0;
        }
        match id % (usize::from(namespaces) + 2) {
            0 => ClientScope::Db0,
            1 => ClientScope::Db1,
            k => ClientScope::Ns((k - 2) as u16),
        }
    }

    /// Every scope enumerated once (the auditor set).
    fn all(namespaces: u16) -> Vec<ClientScope> {
        let mut scopes = vec![ClientScope::Db0, ClientScope::Db1];
        scopes.extend((0..namespaces).map(ClientScope::Ns));
        scopes
    }

    fn prefix(self) -> Vec<u8> {
        match self {
            ClientScope::Db0 => b"key:".to_vec(),
            ClientScope::Db1 => b"d1:".to_vec(),
            ClientScope::Ns(i) => format!("n{i}:").into_bytes(),
        }
    }

    fn key(self, n: u64) -> Vec<u8> {
        let mut key = self.prefix();
        key.extend_from_slice(n.to_string().as_bytes());
        key
    }

    fn counter(self, n: u64) -> Vec<u8> {
        let mut key = self.prefix();
        key.extend_from_slice(format!("c{n}").as_bytes());
        key
    }

    /// `<prefix><digit>*` — a glob that selects a slice of the alphabet.
    fn glob(self, digit: u64) -> Vec<u8> {
        let mut glob = self.prefix();
        glob.extend_from_slice(format!("{digit}*").as_bytes());
        glob
    }

    fn owns(self, key: &[u8]) -> bool {
        key.starts_with(&self.prefix())
    }

    /// The conn-state command that binds a fresh connection to this scope.
    fn bind_wire(self) -> Option<Vec<u8>> {
        match self {
            ClientScope::Db0 => None,
            ClientScope::Db1 => Some(encode(&[b"SELECT".to_vec(), b"1".to_vec()])),
            ClientScope::Ns(i) => {
                Some(encode(&[b"INF.NS".to_vec(), b"USE".to_vec(), format!("ns{i}").into_bytes()]))
            }
        }
    }

    fn exec_scope(self) -> ExecScope {
        match self {
            ClientScope::Db0 => ExecScope::Db(0),
            ClientScope::Db1 => ExecScope::Db(1),
            ClientScope::Ns(i) => ExecScope::Ns(NsId(FIRST_NAMED_NS_ID + u32::from(i))),
        }
    }

    fn name(self) -> String {
        match self {
            ClientScope::Db0 => "db0".to_string(),
            ClientScope::Db1 => "db1".to_string(),
            ClientScope::Ns(i) => format!("ns{i}"),
        }
    }
}

fn encode(argv: &[Vec<u8>]) -> Vec<u8> {
    let mut wire = format!("*{}\r\n", argv.len()).into_bytes();
    for arg in argv {
        wire.extend_from_slice(format!("${}\r\n", arg.len()).as_bytes());
        wire.extend_from_slice(arg);
        wire.extend_from_slice(b"\r\n");
    }
    wire
}

impl SimClient {
    /// Next command. Returns the wire bytes plus the client-side check; a
    /// `PUBLISH` carries its channel index (the harness updates the
    /// delivery ledger at send time).
    fn next_command(&mut self, scenario: &Scenario) -> (Vec<u8>, Check, Option<u64>) {
        // Surface scenarios bind the connection first (the reply must be
        // `+OK`, so a refused binding is a violation, never a silent
        // fall-through to db 0).
        if self.sent == 0
            && let Some(bind) = self.scope.bind_wire()
        {
            return (bind, Check::Bind, None);
        }
        if scenario.surface_percent > 0 || scenario.namespaces > 0 {
            let (wire, check) = self.next_command_surface(scenario);
            return (wire, check, None);
        }
        if scenario.adversarial_percent > 0 {
            return (self.next_command_adversarial(scenario), Check::None, None);
        }
        if scenario.publish_percent == 0 {
            return (self.next_command_m0(scenario.key_space), Check::None, None);
        }
        let key = format!("key:{}", self.rng.next_u64() % scenario.key_space);
        let roll = self.rng.next_u64() % 100;
        if roll < scenario.publish_percent {
            let chan = self.rng.next_u64() % scenario.channels;
            self.pub_seq[chan as usize] += 1;
            let payload = format!("m:{}:{}", self.id, self.pub_seq[chan as usize]);
            let argv = vec![
                b"PUBLISH".to_vec(),
                format!("chan:{chan}").into_bytes(),
                payload.into_bytes(),
            ];
            return (encode(&argv), Check::None, Some(chan));
        }
        // Remaining 90%: the m0 shape compressed, with a heavier TTL slice.
        let argv: Vec<Vec<u8>> = match roll {
            ..40 => vec![b"GET".to_vec(), key.into_bytes()],
            40..62 => {
                let value = format!("v{}", self.rng.next_u64() % 100_000);
                vec![b"SET".to_vec(), key.into_bytes(), value.into_bytes()]
            }
            62..70 => {
                vec![b"INCR".to_vec(), format!("ctr:{}", self.rng.next_u64() % 64).into_bytes()]
            }
            70..76 => vec![b"DEL".to_vec(), key.into_bytes()],
            76..82 => {
                let key2 = format!("key:{}", self.rng.next_u64() % scenario.key_space);
                vec![b"EXISTS".to_vec(), key.into_bytes(), key2.into_bytes()]
            }
            82..86 => vec![b"APPEND".to_vec(), key.into_bytes(), b"+tail".to_vec()],
            86..94 => {
                // Millisecond TTLs sized to the scenario's virtual-time
                // span: many genuinely fire mid-run, exercising wheel
                // slices under the linearizability oracle.
                let ms = format!("{}", 20 + self.rng.next_u64() % 500);
                vec![b"PEXPIRE".to_vec(), key.into_bytes(), ms.into_bytes()]
            }
            _ => vec![b"TTL".to_vec(), key.into_bytes()],
        };
        (encode(&argv), Check::None, None)
    }

    /// The surface mix (review of 2026-08-30, F-L19-05): the m0 shape on
    /// this client's scope alphabet, plus a `surface_percent` slice of
    /// iteration commands. A `SCAN` walk continues from the client's own
    /// cursor (one walk open at a time); the reply checks live in
    /// `SimClient::check_reply`.
    fn next_command_surface(&mut self, scenario: &Scenario) -> (Vec<u8>, Check) {
        let scope = self.scope;
        let roll = self.rng.next_u64() % 100;
        if roll < scenario.surface_percent {
            let sub = self.rng.next_u64() % 8;
            match sub {
                0..=2 if !self.scan_inflight => {
                    let cursor = self.scan.map_or(0, |(cursor, _)| cursor);
                    let count = [1u64, 5, 20][(self.rng.next_u64() % 3) as usize];
                    self.scan_inflight = true;
                    let argv = vec![
                        b"SCAN".to_vec(),
                        cursor.to_string().into_bytes(),
                        b"COUNT".to_vec(),
                        count.to_string().into_bytes(),
                    ];
                    return (encode(&argv), Check::ScanPage);
                }
                3 => {
                    let glob = scope.glob(self.rng.next_u64() % 10);
                    return (encode(&[b"KEYS".to_vec(), glob.clone()]), Check::Keys(glob));
                }
                4 => return (encode(&[b"DBSIZE".to_vec()]), Check::Dbsize),
                5 => return (encode(&[b"RANDOMKEY".to_vec()]), Check::RandomKey),
                6 => {
                    let key = scope.key(self.rng.next_u64() % scenario.key_space);
                    return (encode(&[b"TYPE".to_vec(), key]), Check::None);
                }
                _ => {
                    let key = scope.key(self.rng.next_u64() % scenario.key_space);
                    return (encode(&[b"STRLEN".to_vec(), key]), Check::None);
                }
            }
        }
        // The m0 shape on the scope's alphabet.
        let key = scope.key(self.rng.next_u64() % scenario.key_space);
        let roll = self.rng.next_u64() % 100;
        let argv: Vec<Vec<u8>> = match roll {
            0..=44 => vec![b"GET".to_vec(), key],
            45..=69 => {
                let value = format!("v{}", self.rng.next_u64() % 100_000);
                vec![b"SET".to_vec(), key, value.into_bytes()]
            }
            70..=79 => vec![b"INCR".to_vec(), scope.counter(self.rng.next_u64() % 64)],
            80..=86 => vec![b"DEL".to_vec(), key],
            87..=92 => {
                let key2 = scope.key(self.rng.next_u64() % scenario.key_space);
                vec![b"EXISTS".to_vec(), key, key2]
            }
            93..=95 => vec![b"APPEND".to_vec(), key, b"+tail".to_vec()],
            96..=97 => {
                let secs = format!("{}", 1 + self.rng.next_u64() % 50);
                vec![b"EXPIRE".to_vec(), key, secs.into_bytes()]
            }
            _ => vec![b"TTL".to_vec(), key],
        };
        (encode(&argv), Check::None)
    }

    /// The client-side verdict on one reply (the checks the apply oracle
    /// cannot make). `scan_walks` counts walks that reached cursor 0.
    fn check_reply(
        &mut self,
        check: Check,
        raw: &[u8],
        violations: &mut Violations,
        scan_walks: &mut u64,
    ) {
        let who = format!("client {} ({})", self.id, self.scope.name());
        match check {
            Check::None => {}
            Check::Publish(want) => {
                let want_wire = format!(":{want}\r\n").into_bytes();
                if raw != want_wire {
                    violations.push(
                        Clause::here(),
                        format!(
                            "publisher {}: PUBLISH replied {:?}, planned receiver count {want}",
                            self.id,
                            String::from_utf8_lossy(raw)
                        ),
                    );
                }
            }
            Check::Bind => {
                if raw != b"+OK\r\n" {
                    violations.push(
                        Clause::here(),
                        format!("{who}: scope binding refused: {:?}", String::from_utf8_lossy(raw)),
                    );
                }
            }
            Check::ScanPage => {
                self.scan_inflight = false;
                let pages = self.scan.map_or(0, |(_, pages)| pages) + 1;
                match parse_reply(raw) {
                    Reply::Array(items) if items.len() == 2 => {
                        let cursor = match &items[0] {
                            Reply::Bulk(digits) => core::str::from_utf8(digits)
                                .ok()
                                .and_then(|text| text.parse::<u64>().ok()),
                            Reply::Simple(_)
                            | Reply::Error(_)
                            | Reply::Int(_)
                            | Reply::Nil
                            | Reply::Array(_) => None,
                        };
                        let Some(cursor) = cursor else {
                            violations.push(
                                Clause::here(),
                                format!("{who}: SCAN cursor not numeric: {items:?}"),
                            );
                            self.scan = None;
                            return;
                        };
                        let Reply::Array(keys) = &items[1] else {
                            violations.push(
                                Clause::here(),
                                format!("{who}: SCAN page not an array: {items:?}"),
                            );
                            self.scan = None;
                            return;
                        };
                        for key in keys {
                            match key {
                                Reply::Bulk(key) if self.scope.owns(key) => {}
                                other @ (Reply::Simple(_)
                                | Reply::Error(_)
                                | Reply::Int(_)
                                | Reply::Bulk(_)
                                | Reply::Nil
                                | Reply::Array(_)) => violations.push(
                                    Clause::here(),
                                    format!(
                                        "{who}: SCAN returned a key outside its scope: {other:?}"
                                    ),
                                ),
                            }
                        }
                        if cursor == 0 {
                            *scan_walks += 1;
                            self.scan = None;
                        } else if pages >= SCAN_WALK_PAGES_MAX {
                            violations.push(Clause::here(), format!(
                                "{who}: SCAN walk did not terminate within {SCAN_WALK_PAGES_MAX} \
                                     pages"
                            ));
                            self.scan = None;
                        } else {
                            self.scan = Some((cursor, pages));
                        }
                    }
                    other @ (Reply::Simple(_)
                    | Reply::Error(_)
                    | Reply::Int(_)
                    | Reply::Bulk(_)
                    | Reply::Nil
                    | Reply::Array(_)) => {
                        violations.push(Clause::here(), format!("{who}: SCAN answered {other:?}"));
                        self.scan = None;
                    }
                }
            }
            Check::Keys(glob) => {
                match parse_reply(raw) {
                    Reply::Array(keys) => {
                        for key in keys {
                            let in_scope = matches!(&key, Reply::Bulk(key)
                                if self.scope.owns(key) && glob_match(&glob, key, false));
                            if !in_scope {
                                violations.push(Clause::here(), format!(
                                "{who}: KEYS {:?} returned {key:?} (out of scope or off-glob)",
                                String::from_utf8_lossy(&glob)
                            ));
                            }
                        }
                    }
                    other @ (Reply::Simple(_)
                    | Reply::Error(_)
                    | Reply::Int(_)
                    | Reply::Bulk(_)
                    | Reply::Nil) => {
                        violations.push(Clause::here(), format!("{who}: KEYS answered {other:?}"))
                    }
                }
            }
            Check::RandomKey => match parse_reply(raw) {
                Reply::Nil => {}
                Reply::Bulk(key) if self.scope.owns(&key) => {}
                other @ (Reply::Simple(_)
                | Reply::Error(_)
                | Reply::Int(_)
                | Reply::Bulk(_)
                | Reply::Array(_)) => {
                    violations.push(Clause::here(), format!("{who}: RANDOMKEY answered {other:?}"))
                }
            },
            Check::Dbsize => match parse_reply(raw) {
                Reply::Int(n) if n >= 0 => {}
                other @ (Reply::Simple(_)
                | Reply::Error(_)
                | Reply::Int(_)
                | Reply::Bulk(_)
                | Reply::Nil
                | Reply::Array(_)) => {
                    violations.push(Clause::here(), format!("{who}: DBSIZE answered {other:?}"))
                }
            },
        }
    }

    /// The adversarial-length mix (Group 0 item 3, review 2026-08-30
    /// §5.5): a `adversarial_percent` slice of `MAX_KEY_LEN`-edge keys,
    /// big values, and the multi-key partial-application shapes; the
    /// remainder is the m0 shape. Correctness rides the standing
    /// oracles — every reply byte-diffs against the model at the apply
    /// seam, and the key-set content oracle binds at quiescence.
    fn next_command_adversarial(&mut self, scenario: &Scenario) -> Vec<u8> {
        let roll = self.rng.next_u64() % 100;
        if roll >= scenario.adversarial_percent {
            return self.next_command_m0(scenario.key_space);
        }
        // Deterministic long key: an id inside the key space, padded to a
        // boundary length (254/255 legal, 256/300 over `MAX_KEY_LEN`).
        let id = self.rng.next_u64() % scenario.key_space;
        let klen = [254usize, 255, 256, 300][(self.rng.next_u64() % 4) as usize];
        let mut key = format!("K:{id}:").into_bytes();
        key.resize(klen, b'k');
        let short = format!("key:{id}").into_bytes();
        let vlen = [0usize, 64, 4096, 16 << 10, 64 << 10][(self.rng.next_u64() % 5) as usize];
        let value: Vec<u8> = format!("A:{id}:{}:", self.sent)
            .into_bytes()
            .iter()
            .copied()
            .cycle()
            .take(vlen)
            .collect();
        let argv: Vec<Vec<u8>> = match self.rng.next_u64() % 12 {
            0 => vec![b"GET".to_vec(), key],
            1 => vec![b"SET".to_vec(), key, value],
            // C3's exact trigger: INCR on an over-bound key must refuse
            // typed on both engines, never panic the cell.
            2 => vec![b"INCR".to_vec(), key],
            3 => vec![b"DEL".to_vec(), key],
            4 => vec![b"EXISTS".to_vec(), key, short],
            5 => vec![b"APPEND".to_vec(), short, value],
            // ADR-0098 on the memory path: an over-bound pair anywhere makes the
            // whole command a typed no-op on a single cell — the model and the
            // node must agree there. A cross-cell `MSET`
            // skips the bounds pre-pass: it applies each local pair whose
            // `SET` succeeds and, when none failed, sends each remote pair to
            // its owner, so it can answer an error after applying some of the
            // pairs.
            6 => vec![b"MSET".to_vec(), short, value, key, b"v".to_vec()],
            7 => vec![b"MSETNX".to_vec(), short, value, key, b"v".to_vec()],
            8 => vec![b"GETRANGE".to_vec(), short, b"0".to_vec(), b"9223372036854775807".to_vec()],
            9 => {
                let offset = format!("{}", self.rng.next_u64() % (64 << 10));
                vec![b"SETRANGE".to_vec(), short, offset.into_bytes(), b"patch".to_vec()]
            }
            10 => vec![b"SET".to_vec(), short, value],
            _ => vec![b"STRLEN".to_vec(), key],
        };
        encode(&argv)
    }

    /// The frozen M0 mix — byte-for-byte the RNG stream the m0-smoke trace
    /// hash was pinned on. Do not touch without re-baselining the hash.
    fn next_command_m0(&mut self, key_space: u64) -> Vec<u8> {
        let key = format!("key:{}", self.rng.next_u64() % key_space);
        let roll = self.rng.next_u64() % 100;
        let argv: Vec<Vec<u8>> = match roll {
            0..=44 => vec![b"GET".to_vec(), key.into_bytes()],
            45..=69 => {
                let value = format!("v{}", self.rng.next_u64() % 100_000);
                vec![b"SET".to_vec(), key.into_bytes(), value.into_bytes()]
            }
            70..=79 => {
                vec![b"INCR".to_vec(), format!("ctr:{}", self.rng.next_u64() % 64).into_bytes()]
            }
            80..=86 => vec![b"DEL".to_vec(), key.into_bytes()],
            87..=92 => {
                let key2 = format!("key:{}", self.rng.next_u64() % key_space);
                vec![b"EXISTS".to_vec(), key.into_bytes(), key2.into_bytes()]
            }
            93..=95 => vec![b"APPEND".to_vec(), key.into_bytes(), b"+tail".to_vec()],
            96..=97 => {
                let secs = format!("{}", 1 + self.rng.next_u64() % 50);
                vec![b"EXPIRE".to_vec(), key.into_bytes(), secs.into_bytes()]
            }
            _ => vec![b"TTL".to_vec(), key.into_bytes()],
        };
        encode(&argv)
    }
}

// ---- simulated subscribers (M1-S15) ------------------------------------------------

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum SubPlan {
    /// Subscribed to these channel indexes via SUBSCRIBE.
    Channels(Vec<u64>),
    /// PSUBSCRIBE chan:* — receives every publish as pmessage.
    Pattern,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SubState {
    /// Waiting for N confirmation frames.
    Subscribing(usize),
    Listening,
    /// Waiting for N unsubscribe confirmations.
    Unsubscribing(usize),
    Closed,
}

pub(crate) struct SimSubscriber {
    pub(crate) index: usize,
    pub(crate) cell: usize,
    pub(crate) fd: RawFd,
    pub(crate) plan: SubPlan,
    pub(crate) state: SubState,
    pub(crate) rx: Vec<u8>,
    /// Messages received, total and per (channel, publisher) with the last
    /// sequence seen (per-publisher FIFO check).
    pub(crate) received: u64,
    pub(crate) last_seq: BTreeMap<(u64, usize), u64>,
}

impl SimSubscriber {
    /// It has read a frame (a confirmation): it holds a slot by its own
    /// reading.
    pub(crate) fn framed(&self) -> bool {
        !matches!(self.state, SubState::Subscribing(left) if left == self.subscriptions())
    }

    pub(crate) fn watches(&self, chan: u64) -> bool {
        match &self.plan {
            SubPlan::Channels(set) => set.contains(&chan),
            SubPlan::Pattern => true,
        }
    }

    pub(crate) fn subscribe_wire(&self) -> Vec<u8> {
        match &self.plan {
            SubPlan::Channels(set) => {
                let mut argv = vec![b"SUBSCRIBE".to_vec()];
                argv.extend(set.iter().map(|c| format!("chan:{c}").into_bytes()));
                encode(&argv)
            }
            SubPlan::Pattern => encode(&[b"PSUBSCRIBE".to_vec(), b"chan:*".to_vec()]),
        }
    }

    pub(crate) fn subscriptions(&self) -> usize {
        match &self.plan {
            SubPlan::Channels(set) => set.len(),
            SubPlan::Pattern => 1,
        }
    }

    pub(crate) fn unsubscribe_wire(&self) -> Vec<u8> {
        match &self.plan {
            SubPlan::Channels(_) => encode(&[b"UNSUBSCRIBE".to_vec()]),
            SubPlan::Pattern => encode(&[b"PUNSUBSCRIBE".to_vec()]),
        }
    }

    /// Feeds one delivery, checking channel membership, payload shape, and
    /// the per-(channel, publisher) sequence. Violations describe the seed's
    /// finding precisely.
    pub(crate) fn deliver(&mut self, channel: &[u8], payload: &[u8], violations: &mut Violations) {
        self.received += 1;
        let chan: u64 = match channel.strip_prefix(b"chan:") {
            Some(digits) => core::str::from_utf8(digits).ok().and_then(|s| s.parse().ok()),
            None => None,
        }
        .unwrap_or(u64::MAX);
        if !self.watches(chan) {
            violations.push(
                Clause::here(),
                format!(
                    "subscriber {} got a message for unwatched channel {:?}",
                    self.index,
                    String::from_utf8_lossy(channel)
                ),
            );
            return;
        }
        let parts: Vec<&[u8]> = payload.split(|&b| b == b':').collect();
        let parsed = (parts.len() == 3 && parts[0] == b"m")
            .then(|| {
                let publisher = core::str::from_utf8(parts[1]).ok()?.parse::<usize>().ok()?;
                let seq = core::str::from_utf8(parts[2]).ok()?.parse::<u64>().ok()?;
                Some((publisher, seq))
            })
            .flatten();
        let Some((publisher, seq)) = parsed else {
            violations.push(
                Clause::here(),
                format!(
                    "subscriber {} got a malformed payload {:?}",
                    self.index,
                    String::from_utf8_lossy(payload)
                ),
            );
            return;
        };
        let last = self.last_seq.entry((chan, publisher)).or_insert(0);
        if seq != *last + 1 {
            violations.push(
                Clause::here(),
                format!(
                    "subscriber {} chan {chan} publisher {publisher}: seq {seq} after {} \
                 (loss, dup, or reorder)",
                    self.index, *last
                ),
            );
        }
        *last = seq.max(*last);
    }
}

/// Deterministic subscription plan: every 4th subscriber watches the
/// pattern, the rest watch two adjacent channels.
pub(crate) fn subscription_plan(index: usize, channels: u64) -> SubPlan {
    if index % 4 == 3 {
        return SubPlan::Pattern;
    }
    let a = index as u64 % channels;
    let b = (index as u64 + 1) % channels;
    let mut set = vec![a];
    if b != a {
        set.push(b);
    }
    SubPlan::Channels(set)
}

// ---- the run ----------------------------------------------------------------------

/// Steps with zero progress (no apply events, no client bytes) before the
/// run is declared stalled — the lost-wakeup detector.
const STALL_STEPS: u64 = 20_000;

/// Runs one scenario to quiescence (all clients done, all connections torn
/// down) or to a stall verdict.
#[allow(
    clippy::too_many_lines,
    reason = "shape: one linear phase script; splitting would scatter the \
     invariants"
)]
pub fn run_scenario(scenario: &Scenario) -> SimReport {
    let clock = Rc::new(VirtualClock::new(Nanos(1)));
    let oracle = SharedOracle(Rc::new(RefCell::new(Oracle::new(
        scenario.key_space as usize,
        scenario.namespaces,
    ))));
    let mut rng = SplitMix64::new(scenario.seed);

    // Cells: real plane + loop over the sim driver.
    let mut nets = Vec::new();
    let mut cells = Vec::new();
    let mut nodes: Vec<Rc<NodeInfo>> = Vec::new();
    let fabrics = Mesh::new(scenario.cells, scenario.fabric);
    let memory_board = std::sync::Arc::new(inf_server::MemoryBoard::new(scenario.cells));
    for (i, fabric) in fabrics.into_iter().enumerate() {
        let net = CellNet::new(i as u16, scenario.seed, scenario.plant);
        let driver = SimDriver::new(Rc::clone(&net));
        let pool = BufferPool::new(scenario.pool_buffers(), 1024);
        // Sim wall anchor stays (0, 0): wall time == virtual time, fully
        // deterministic; the RANDOMKEY stream is seeded from the scenario.
        // ADR-0123, ADR-0193 D3: the admission and idle knobs are boot config
        // here (the plane reads them at assembly — ADR-0123 D5); `maxclients`
        // is the node's boot capacity, as `infinityd --maxclients` sets it
        // (ADR-0123 A1).
        let mut config = inf_server::ConfigStore::default();
        if scenario.maxclients != 0 {
            let cells = inf_foundation::CellCount::new(scenario.cells).expect("a scenario's cells");
            let capacity = inf_server::BootCapacity::new(scenario.maxclients, cells)
                .expect("a scenario's boot capacity");
            config = config.with_boot_capacity(capacity);
        }
        let (node, admission) = node_info(scenario.seed, config);
        let node = Rc::new(node);
        node.rng_state.set(scenario.seed ^ (0xA11D_0000 + i as u64));
        node.memory_board.replace(Some(std::sync::Arc::clone(&memory_board)));
        if scenario.timeout_secs != 0 {
            node.config
                .borrow_mut()
                .set(b"timeout", scenario.timeout_secs.to_string().as_bytes())
                .expect("timeout is hot");
        }
        nodes.push(Rc::clone(&node));
        // Memory-only scenarios never enable the durable tier; pin the
        // defaulted filesystem parameter (M2-S19).
        // Surface scenarios seed their memory namespaces into every cell
        // before it serves — the catalog seed a durable node's boot performs.
        let seed = KeyspaceSeed::Uncataloged {
            cfg: StoreConfig {
                hasher: node_hasher(scenario.seed),
                wheel_nodes_max: scenario.wheel_nodes_max.unwrap_or_default(),
                ..Default::default()
            },
            specs: namespace_specs(scenario.namespaces),
        };
        // A refused timer assembly ends the run with its text, never a
        // derived `Debug`: the text carries the refusal's token.
        let (mut plane, serve_mark, timer_set, executor) =
            ServerPlane::<_, inf_server::StdSegmentFs>::new(
                CellId(i as u16),
                scenario.cells,
                listener_fd(i as u16),
                seed,
                fabric,
                node,
                admission,
                oracle.clone(),
                false,
            )
            .unwrap_or_else(|refused| panic!("cell {i}'s assembly refused: {refused}"));
        plane.set_fabric_apply_prefetch(scenario.apply_batch);
        crate::dispatch_path::arm(&mut plane, scenario.seed, clock.now(), i as u16);
        let config = LoopConfig { spin_iters: 4, ..Default::default() };
        let cell_loop =
            CellLoop::new(driver, Rc::clone(&clock), pool, config, serve_mark, timer_set, executor);
        nets.push(net);
        cells.push((cell_loop, plane));
    }

    // Clients: seeded placement (the SO_REUSEPORT spread analog), per-client
    // command quota, every Nth pipelined.
    let mut clients = Vec::new();
    let per_client = scenario.commands / scenario.connections as u64;
    let remainder = scenario.commands % scenario.connections as u64;
    for i in 0..scenario.connections {
        let cell = pub_cross::placement(scenario, i, &mut rng);
        let fd = nets[cell].borrow_mut().connect();
        let window = if scenario.pipelined_every > 0 && i % scenario.pipelined_every == 0 {
            scenario.pipeline_window
        } else {
            1
        };
        clients.push(SimClient {
            id: i,
            cell,
            fd,
            quota: per_client + u64::from((i as u64) < remainder),
            sent: 0,
            replied: 0,
            window,
            rx: Vec::new(),
            rng: SplitMix64::new(scenario.seed ^ (0xC11E_0000 + i as u64)),
            closed: false,
            refused: false,
            pub_seq: vec![0; scenario.channels as usize],
            checks: VecDeque::new(),
            scope: ClientScope::for_client(i, scenario.namespaces),
            scan: None,
            scan_inflight: false,
        });
    }

    // Subscribers (M1-S15): connect + subscribe up front; publishers are
    // gated on every confirmation (the plane's confirmed ⇒ reachable
    // happens-before, made assertable).
    let mut subs = Vec::new();
    for s in 0..pub_cross::subscribers(scenario) {
        let cell = pub_cross::placement(scenario, s, &mut rng);
        let fd = nets[cell].borrow_mut().connect();
        let plan = pub_cross::subscription(scenario, s);
        let sub = SimSubscriber {
            index: s,
            cell,
            fd,
            plan,
            state: SubState::Subscribing(0),
            rx: Vec::new(),
            received: 0,
            last_seq: BTreeMap::new(),
        };
        nets[cell].borrow_mut().client_send(fd, &sub.subscribe_wire());
        subs.push(SimSubscriber { state: SubState::Subscribing(sub.subscriptions()), ..sub });
    }

    // Auditors (F-L19-05/06): one connection per scope, seeded onto a cell,
    // bound inside the first audit; they speak only while every other
    // client is drained. Created only for audited scenarios, so the m0/m1
    // RNG streams are untouched.
    let mut auditors: Vec<Auditor> = Vec::new();
    if scenario.audit_every > 0 {
        for scope in ClientScope::all(scenario.namespaces) {
            let cell = (rng.next_u64() % u64::from(scenario.cells)) as usize;
            let fd = nets[cell].borrow_mut().connect();
            auditors.push(Auditor {
                scope,
                cell,
                fd,
                rx: Vec::new(),
                bound: false,
                closed: false,
                framed: false,
            });
        }
    }
    let mut audit_state = AuditState::Idle;
    let mut next_audit_at = scenario.audit_every;
    let mut final_audit_done = false;
    // The canary is planted once: before the final audit when the scenario
    // audits (so the served-surface comparators are proven too), else at
    // quiescence.
    let mut canary: Option<(ExecScope, Vec<u8>)> = None;
    let mut canary_armed = scenario.canary != Canary::None;

    // Delivery ledger: per-channel receiver plan + per-(channel, publisher)
    // publish counts, filled at send time.
    let chan_count = scenario.channels.max(1) as usize;
    let mut chan_receivers = vec![0i64; chan_count];
    for sub in &subs {
        for (c, slot) in chan_receivers.iter_mut().enumerate() {
            if sub.watches(c as u64) {
                *slot += 1;
            }
        }
    }
    let mut published_per: BTreeMap<(u64, usize), u64> = BTreeMap::new();
    let mut chan_published = vec![0u64; chan_count];

    let mut report = SimReport {
        trace: Vec::new(),
        trace_hash: 0,
        state_hash: 0,
        events: 0,
        commands_done: 0,
        oracle_violations: Violations::new(),
        cap_rows_checked: 0,
        cap_rows_crossed: 0,
        stalled: false,
        scheduler_steps: 0,
        sim_seconds: 0.0,
        published: 0,
        delivered: 0,
        audits: 0,
        flushes: 0,
        scan_walks: 0,
        replays_skipped: 0,
        shadow_checked: 0,
        shadow_unmodeled: BTreeMap::new(),
        plant_fired: false,
        accept_resumes: 0,
        accept_retry: None,
        fabric_skip_streak_max: 0,
        refused_clients: 0,
        idle_closed: 0,
        idle_survived: 0,
        unread_closed: 0,
        unread_sipped: 0,
    };
    let mut violations = Violations::new();
    // `m1-pub-cross`'s plan; a cell its load cannot reach is the run's
    // violation, never a quiet pass.
    let cross = match pub_cross::CrossPlan::new(scenario) {
        Some(Ok(plan)) => Some(plan),
        Some(Err(refusal)) => {
            violations.push(Clause::here(), refusal);
            None
        }
        None => None,
    };

    let mut last_progress = (0u64, 0u64);
    let mut idle_steps = 0u64;
    let mut idle: IdlePhase = IdlePhase::new(scenario.idle_clients);
    let mut order: VecDeque<usize> = (0..cells.len()).collect();
    // The accept-retry oracle, on its leg alone: it reads the drivers and
    // changes nothing a run does.
    let mut retry_watch = scenario
        .plant
        .is_accept_retry_leg()
        .then(|| accept_retry::RetryWatch::new(cells.len(), scenario.step_ns_bound()));

    let mut watch = OwnersWatch::new(cells.len());
    loop {
        report.scheduler_steps += 1;
        oracle.0.borrow_mut().state.number(b"step", clock.now().0);

        // Seeded round-robin with perturbation: rotate, occasionally swap.
        order.rotate_left(1);
        if cells.len() > 1 && rng.next_u64().is_multiple_of(7) {
            let a = (rng.next_u64() as usize) % cells.len();
            let b = (rng.next_u64() as usize) % cells.len();
            order.swap(a, b);
        }
        for &i in &order {
            let (cell_loop, plane) = &mut cells[i];
            cell_loop.run_iteration(plane).expect("sim iteration");
        }
        // O1 on every step (ADR-0177 D2), judged here from each cell's raw
        // owners and the runner's own reading of its clients.
        watch.read_clients(&clients, &subs, &auditors, &idle);
        let owners = cells.iter().map(|(cell_loop, plane)| plane.conn_owners(cell_loop.executor()));
        watch.judge(owners, &nets, &format_args!("step {}", report.scheduler_steps));
        if let Some(watch) = &mut retry_watch {
            watch.sample(clock.now(), &nets);
        }

        // Subscriber pump: drain frames, classify, verify deliveries.
        let mut sub_bytes = 0u64;
        for sub in &mut subs {
            if sub.state == SubState::Closed {
                continue;
            }
            let rx = nets[sub.cell].borrow_mut().client_recv(sub.fd);
            sub_bytes += rx.len() as u64;
            sub.rx.extend_from_slice(&rx);
            while let Some(n) = reply_len(&sub.rx) {
                let frame: Vec<u8> = sub.rx.drain(..n).collect();
                match (parse_sub_frame(&frame), sub.state) {
                    (SubFrame::Confirm { .. }, SubState::Subscribing(left)) => {
                        sub.state = if left == 1 {
                            SubState::Listening
                        } else {
                            SubState::Subscribing(left - 1)
                        };
                    }
                    (SubFrame::Confirm { .. }, SubState::Unsubscribing(left)) => {
                        if left == 1 {
                            nets[sub.cell].borrow_mut().client_close(sub.fd);
                            sub.state = SubState::Closed;
                        } else {
                            sub.state = SubState::Unsubscribing(left - 1);
                        }
                    }
                    (
                        SubFrame::Message { channel, payload }
                        | SubFrame::PMessage { channel, payload },
                        SubState::Listening | SubState::Unsubscribing(_),
                    ) => {
                        report.delivered += 1;
                        sub.deliver(&channel, &payload, &mut violations);
                    }
                    (frame, state) => violations.push(
                        Clause::here(),
                        format!("subscriber {} got {frame:?} in state {state:?}", sub.index),
                    ),
                }
            }
        }
        let subs_ready = subs.iter().all(|s| !matches!(s.state, SubState::Subscribing(_)));

        // Client pump: drain replies, send while the window has room.
        // Publishers hold fire until every subscriber confirmed.
        let mut client_bytes = 0u64;
        for client in &mut clients {
            if client.closed {
                continue;
            }
            let mut net = nets[client.cell].borrow_mut();
            let rx = net.client_recv(client.fd);
            client_bytes += rx.len() as u64;
            client.rx.extend_from_slice(&rx);
            // Refused at accept (ADR-0123 D1): the first bytes on the wire
            // are Redis's refusal frame and nothing else ever follows.
            if client.replied == 0 && client.rx.starts_with(REFUSAL_FRAME) {
                if client.rx.len() != REFUSAL_FRAME.len() {
                    violations.push(
                        Clause::here(),
                        format!(
                            "client {}: bytes beside the refusal frame: {:?}",
                            client.id,
                            String::from_utf8_lossy(&client.rx)
                        ),
                    );
                }
                client.refused = true;
                client.closed = true;
                client.checks.clear();
                client.rx.clear();
                report.refused_clients += 1;
                net.client_abandon(client.fd);
                continue;
            }
            while let Some(n) = reply_len(&client.rx) {
                let check = client.checks.pop_front().unwrap_or(Check::None);
                let raw: Vec<u8> = client.rx.drain(..n).collect();
                client.check_reply(check, &raw, &mut violations, &mut report.scan_walks);
                client.replied += 1;
                report.commands_done += 1;
            }
            assert!(
                client.replied <= client.sent,
                "client got more replies than requests (reply reordering/duplication)"
            );
            // A draining audit holds every client's window until the node
            // is quiescent; closing a finished client is not sending.
            if subs_ready && audit_state == AuditState::Idle {
                while client.sent < client.quota && client.sent - client.replied < client.window {
                    let (wire, check, publish) = match &cross {
                        Some(plan) => plan.next_command(client),
                        None => client.next_command(scenario),
                    };
                    let check = match publish {
                        Some(chan) => {
                            report.published += 1;
                            chan_published[chan as usize] += 1;
                            *published_per.entry((chan, client.id)).or_insert(0) += 1;
                            Check::Publish(chan_receivers[chan as usize])
                        }
                        None => check,
                    };
                    client.checks.push_back(check);
                    client_bytes += wire.len() as u64;
                    net.client_send(client.fd, &wire);
                    client.sent += 1;
                }
            }
            if client.replied == client.quota {
                net.client_close(client.fd);
                client.closed = true;
            }
        }

        // Quiescent audits (F-L19-05/06): arm at the seeded command count,
        // drain, audit, resume; one final audit once every client is done,
        // then the auditors leave so the connection-leak oracle stays exact.
        if scenario.audit_every > 0 {
            let clients_done = clients.iter().all(|c| c.closed);
            let drained = clients.iter().all(|c| c.closed || c.sent == c.replied)
                && nets.iter().all(|n| n.borrow().pending_bytes() == 0)
                && cells.iter().all(|(_, plane)| plane.suspended() == 0);
            match audit_state {
                AuditState::Idle if !clients_done && report.commands_done >= next_audit_at => {
                    audit_state = AuditState::Draining;
                }
                AuditState::Draining if drained => {
                    let label = format!("audit {}", report.audits + 1);
                    run_audit(
                        &mut cells,
                        &nets,
                        &clock,
                        &mut rng,
                        &oracle,
                        &mut auditors,
                        &label,
                        &mut report,
                        &mut violations,
                        &mut watch,
                    );
                    next_audit_at += scenario.audit_every;
                    audit_state = AuditState::Idle;
                }
                AuditState::Idle | AuditState::Draining => {}
            }
            if clients_done && drained && !final_audit_done {
                if canary_armed {
                    canary = plant_canary(
                        &mut oracle.0.borrow_mut().model,
                        scenario.canary,
                        clock.now(),
                    );
                    canary_armed = false;
                }
                run_audit(
                    &mut cells,
                    &nets,
                    &clock,
                    &mut rng,
                    &oracle,
                    &mut auditors,
                    "final audit",
                    &mut report,
                    &mut violations,
                    &mut watch,
                );
                final_audit_done = true;
                for auditor in &mut auditors {
                    nets[auditor.cell].borrow_mut().client_close(auditor.fd);
                    auditor.closed = true;
                }
            }
        }

        // Phase C: publishers done ⇒ subscribers unwind once every published
        // message reached them (a loss parks this transition ⇒ stall ⇒ a
        // replayable seed).
        let publishers_done = clients.iter().all(|c| c.closed);
        if publishers_done {
            for sub in &mut subs {
                if sub.state != SubState::Listening {
                    continue;
                }
                let expected: u64 = (0..chan_count as u64)
                    .filter(|&c| sub.watches(c))
                    .map(|c| chan_published[c as usize])
                    .sum();
                if sub.received == expected {
                    nets[sub.cell].borrow_mut().client_send(sub.fd, &sub.unsubscribe_wire());
                    sub.state = SubState::Unsubscribing(sub.subscriptions());
                }
            }
        }

        // Admission bound (ADR-0123 D1): no cell ever holds more live
        // connections than its `maxclients` share.
        if scenario.maxclients != 0 {
            let share = (scenario.maxclients as usize / usize::from(scenario.cells)).max(1);
            for (i, (_, plane)) in cells.iter().enumerate() {
                if plane.connections() > share {
                    violations.push(
                        Clause::here(),
                        format!(
                            "cell {i}: {} live connections over its maxclients share {share}",
                            plane.connections()
                        ),
                    );
                }
            }
        }

        // Idle phase (ADR-0193 D1): once every regular client is done and
        // every server-side connection unwound, idle clients connect,
        // speak once, and go silent under `timeout`.
        let idle_phase_done = drive_idle_phase(
            scenario,
            &mut idle,
            &nets,
            &clock,
            &mut rng,
            clients.iter().all(|c| c.closed)
                && subs.iter().all(|s| s.state == SubState::Closed)
                && cells.iter().all(|(_, plane)| plane.connections() == 0),
            &|cell| cells[cell].1.reply_streams_for_sim().0,
            &mut report,
            &mut violations,
        );

        // Virtual time per scheduler step, seeded (m0: 1–16 µs).
        clock.advance(Nanos(STEP_NS_FLOOR + rng.next_u64() % scenario.step_ns_max));

        let all_done = clients.iter().all(|c| c.closed)
            && subs.iter().all(|s| s.state == SubState::Closed)
            && auditors.iter().all(|a| a.closed)
            && idle_phase_done
            && nets.iter().all(|n| n.borrow().pending_bytes() == 0)
            && cells.iter().all(|(_, plane)| plane.suspended() == 0);
        if all_done {
            // Run teardown iterations so server-side closes complete, O1
            // judged at each.
            for _ in 0..32 {
                for (cell_loop, plane) in &mut cells {
                    cell_loop.run_iteration(plane).expect("teardown iteration");
                }
                let owners =
                    cells.iter().map(|(cell_loop, plane)| plane.conn_owners(cell_loop.executor()));
                watch.judge(owners, &nets, &"a teardown iteration");
            }
            break;
        }

        let progress = (
            oracle.0.borrow().events,
            report.commands_done
                + client_bytes
                + sub_bytes
                + report.delivered
                + report.idle_closed
                + report.idle_survived
                + idle.progress(),
        );
        if progress == last_progress {
            idle_steps += 1;
            if idle_steps >= STALL_STEPS {
                report.stalled = true;
                break;
            }
        } else {
            idle_steps = 0;
            last_progress = progress;
        }
    }

    // Drain-fairness oracle (F-L12-02): a peer with a rung doorbell is
    // reached within `peers − 1` budget-exhausted drains — the rotating
    // cursor's bound. The frozen mesh sizing never exhausts the budget
    // (streak 0 trivially); `m0-fabric-fairness` does.
    let streak_bound = u32::from(scenario.cells.saturating_sub(2));
    for (i, (_, plane)) in cells.iter().enumerate() {
        let streak = plane.fabric_stats().drain_skip_streak_max;
        report.fabric_skip_streak_max = report.fabric_skip_streak_max.max(streak);
        if streak > streak_bound {
            violations.push(
                Clause::here(),
                format!(
                    "cell {i}: a peer went unvisited for {streak} consecutive budget-exhausted \
                 drains (bound {streak_bound}) — FABRIC-IN starved it"
                ),
            );
        }
    }

    // The publish fan's reserve (ADR-0192 D3): every cell's count of fan
    // legs that found no reserved credit reads 0, stalled or not; any other
    // reading is the reserve's arithmetic wrong.
    for (i, node) in nodes.iter().enumerate() {
        let legs = node.fabric_reserve_refused_cell.get();
        if legs != 0 {
            violations.push(Clause::here(), format!("RESERVE REFUSED: cell {i}, {legs} legs"));
        }
    }

    // The work parked for a peer (ADR-0177 D6): no op refused at a full
    // per-origin deque on any cell, derived never as an origin holds at
    // most its credits' un-replied ops.
    for (i, node) in nodes.iter().enumerate() {
        let refused = node.fabric_parked_refused.get();
        if refused != 0 {
            violations.push(Clause::here(), format!("PARKED REFUSED: cell {i}, {refused} ops"));
        }
    }
    // The waker's wiring check (ADR-0003 A1.4): every cell's `waker_foreign_ops`, the gauge
    // INFO's `# Tripwires` renders, reads 0. The simulator runs every cell's loop on one thread,
    // so a waker used from another cell's step takes the owner lane and is not counted: a
    // reading above 0 here is the compare or the counter wrong, never evidence that a waker
    // stayed on its cell (the binary at two cells is that leg).
    for (i, node) in nodes.iter().enumerate() {
        let ops = node.waker_foreign_ops.get();
        if ops != 0 {
            violations.push(Clause::here(), format!(
                "cell {i}: waker-foreign-ops {ops} on one thread, where every waker operation is \
                 the owner lane's"
            ));
        }
    }

    // Admission reconciliation (ADR-0123 D1): the cells' `rejected_
    // connections` fold equals the clients that saw the refusal frame,
    // per cell; and a scenario that seeds the bound must have reached it.
    if scenario.maxclients != 0 {
        let mut refused_on = vec![0u64; usize::from(scenario.cells)];
        for c in clients.iter().filter(|c| c.refused) {
            refused_on[c.cell] += 1;
        }
        for (cell, n) in idle.refused_per_cell() {
            refused_on[cell] += n;
        }
        for (i, node) in nodes.iter().enumerate() {
            let counted = node.rejected_connections.get();
            if counted != refused_on[i] {
                violations.push(
                    Clause::here(),
                    format!(
                        "cell {i}: rejected_connections {counted} vs {} clients refused there",
                        refused_on[i]
                    ),
                );
            }
        }
        if report.refused_clients == 0 {
            violations.push(
                Clause::here(),
                "admission: no client was refused — the bound was never reached".into(),
            );
        }
        // The hot raise past the boot capacity changed no key on any cell
        // (ADR-0123 A1): the raise's cell read it over the wire, the rest
        // here, where no client of theirs asked.
        let boot = scenario.maxclients.to_string();
        for (i, node) in nodes.iter().enumerate() {
            let config = node.config.borrow();
            let (maxclients, maxmemory) = (config.get("maxclients"), config.get("maxmemory"));
            if maxclients != Some(boot.as_str()) || maxmemory != Some("0") {
                violations.push(
                    Clause::here(),
                    format!(
                        "hot-raise: cell {i} reads maxclients {maxclients:?} and maxmemory \
                     {maxmemory:?} after a raise past its boot capacity {boot}"
                    ),
                );
            }
        }
    }
    if scenario.idle_clients != 0 && !report.stalled {
        if report.idle_closed == 0 {
            violations.push(Clause::here(), "idle phase: no plain idle client was reaped".into());
        }
        if report.idle_survived == 0 {
            violations.push(
                Clause::here(),
                "idle phase: no idle subscriber outlived the deadline".into(),
            );
        }
    }

    // Delivery oracle, final ledger check: per (channel, publisher), every
    // watching subscriber saw exactly the published count (no loss survives
    // the stall gate; no dup survives this).
    for sub in &subs {
        for (&(chan, publisher), &count) in &published_per {
            if !sub.watches(chan) {
                continue;
            }
            let got = sub.last_seq.get(&(chan, publisher)).copied().unwrap_or(0);
            if got != count {
                violations.push(
                    Clause::here(),
                    format!(
                        "subscriber {} chan {chan} publisher {publisher}: saw seq {got}, \
                     published {count}",
                        sub.index
                    ),
                );
            }
        }
    }

    report.plant_fired = nets.iter().any(|net| net.borrow().plant_fired());
    report.accept_resumes = nets.iter().map(|net| net.borrow().accept_resumes()).sum();
    if scenario.plant == Plant::AcceptError && report.plant_fired && report.accept_resumes == 0 {
        report.oracle_violations.push(
            Clause::here(),
            "accept-error plant: accept-never-resumed — the parked accept arm was never \
             resumed (the plane re-arms it from its accept-retry timer)"
                .to_string(),
        );
    }
    // The accept-retry oracle writes the report's list, as the resume check
    // does: the run's end keeps both lines by appending to it.
    report.accept_retry = retry_watch.map(|watch| watch.finish(&mut report.oracle_violations));

    // Accounting reconciliation oracle (M1-S15): equalize active-vs-lazy
    // expiry at one instant, then live records must reconcile exactly; every
    // pub/sub registry and server-side connection must have unwound.
    if !report.stalled {
        let final_now = clock.now();
        let mut node_live = 0u64;
        for (i, (_, plane)) in cells.iter().enumerate() {
            plane.drain_expiry(final_now);
            let live = plane.keyspace_report().live_records;
            node_live += live;
            audit::expired_retained(i, live, plane, final_now, &mut violations);
            let (channels, patterns, bytes) = plane.pubsub_gauges();
            if channels != 0 || patterns != 0 || bytes != 0 {
                violations.push(
                    Clause::here(),
                    format!(
                        "cell {i}: pub/sub registries not empty at quiescence \
                     ({channels} channels, {patterns} patterns, {bytes} bytes)"
                    ),
                );
            }
            if plane.connections() != 0 {
                violations.push(
                    Clause::here(),
                    format!(
                        "cell {i}: {} server-side connections leaked at quiescence",
                        plane.connections()
                    ),
                );
            }
            // O1's leak clause (ADR-0177 D2): no `conn` header stays Retired.
            let owners = plane.conn_owners(cells[i].0.executor());
            watch.judge.settled(i, owners, &"quiescence");
        }
        audit::small_cap_engagement(scenario, &cells, &mut violations);
        audit::wide_turn_engagement(scenario, &cells, &mut violations);
        {
            let mut oracle = oracle.0.borrow_mut();
            audit::drain_model_expiry(&mut oracle.model, final_now);
            let model_live = oracle.model.report().live_records;
            if node_live != model_live {
                violations.push(
                    Clause::here(),
                    format!(
                        "live-record reconciliation failed: node {node_live} vs model {model_live}"
                    ),
                );
            }
            // Content oracle (review of 2026-08-30, §5.5 Group 0 and
            // F-L19-06): the scalar comparison above is blind to *count
            // right, contents wrong* — the proven Criticals' exact signature
            // — so the entries themselves (key, value, deadline) must agree
            // at quiescence, over the numbered dbs and the memory namespaces.
            // Cells partition every store by slot, so the per-cell union is
            // the node set and a key on two cells is its own violation. The
            // canary, when armed, damages the model first — the tests prove
            // the comparator sees each damage class.
            if canary_armed {
                canary = plant_canary(&mut oracle.model, scenario.canary, final_now);
            }
            let node = fold_node_entries(&cells, final_now, &mut violations);
            let model = fold_model_entries(&mut oracle.model, final_now);
            if let Some(violation) = reconcile_entries(&node, &model, "quiescence") {
                violations.push(Clause::here(), violation);
            } else if let Some((scope, key)) = canary {
                violations.push(
                    Clause::here(),
                    format!(
                        "canary {:?} on {scope:?} {:?} went unnoticed by the content oracle",
                        scenario.canary,
                        String::from_utf8_lossy(&key)
                    ),
                );
            }
        }
    }

    // The cap census oracle (ADR-0163 D2): every cell's census after its
    // last iteration — the cap bound per row, the assembly rule and their
    // liveness — and the gates' derived counts, read from the plane, not the
    // stats flush's copies.
    let mut census = crate::census::CensusVerdict::default();
    for (index, (_, plane)) in cells.iter().enumerate() {
        let facts = crate::census::CellFacts {
            server_plane: true,
            peers: scenario.cells - 1,
            tiered_tables: plane.keyspace().tiered_tables(),
            turn_refused: plane.durable_stats().map(|stats| stats.turn_refused),
            maint_paced: nodes[index].tier_maint_task_waits.get(),
            gate_full: plane.gate_full(),
            gate_stale: plane.gate_stale(),
            cold_gate_full: plane.cold_gate_full(),
            wait_nodes_full: plane.wait_nodes_full(),
        };
        census.judge(index, plane.cap_census(), facts);
    }
    report.cap_rows_checked = census.rows_checked;
    report.cap_rows_crossed = census.rows_crossed;
    violations.extend(census.violations);

    let oracle = oracle.0.borrow();
    report.events = oracle.events;
    report.replays_skipped = oracle.replays_skipped;
    report.shadow_checked = oracle.shadow.checked;
    report.shadow_unmodeled = oracle.shadow.unmodeled.clone();
    report.trace = oracle.trace.clone();
    report.trace_hash = hash64(&report.trace, 0x51A1);
    let mut state = oracle.state;
    state.number(b"finish", clock.now().0);
    state.number(b"steps", report.scheduler_steps);
    for (index, (_, plane)) in cells.iter().enumerate() {
        state.number(b"cell", index as u64);
        state.keyspace(&plane.keyspace(), clock.now());
    }
    report.state_hash = state.value();
    crate::net::drain_violations(&nets, &mut violations);
    crate::dispatch_path::absorb(&nets, cells.iter().map(|(_, plane)| plane));
    violations.extend(watch.judge.take_violations());
    // Appended, never assigned: a check that wrote the report's list before
    // this point keeps its line.
    report.oracle_violations.extend(oracle.violations.clone());
    report.oracle_violations.extend(violations);
    report.sim_seconds = clock.now().0.saturating_sub(1) as f64 / 1e9;
    report
}

/// Writes `entries` into the durable catalog of the node at `dir`, as its
/// whole index section: the declarations its next boot seeds. No command
/// declares an index, and the live writer's book reads no export, so a
/// scenario declares between DDLs and reboots.
///
/// # Errors
/// No catalog on the disk, or the swap failed.
pub(crate) fn declare_indexes(
    disk: &inf_server::SimDisk,
    dir: &Path,
    entries: Vec<inf_store::IndexSpec>,
) -> std::io::Result<()> {
    let mut catalog = inf_server::load_catalog_from(disk, dir)?
        .ok_or_else(|| std::io::Error::from(std::io::ErrorKind::NotFound))?;
    let past = |top: Option<u64>| top.map_or(1, |value| value + 1);
    let next_id = past(entries.iter().map(|spec| u64::from(spec.id.0)).max());
    catalog.index = inf_store::IndexCatalog {
        next_id: u32::try_from(next_id).expect("a scenario declares a few indexes"),
        next_generation: past(entries.iter().map(|spec| spec.generation).max()),
        entries,
    };
    inf_log::meta::write_meta(disk, dir, &catalog.encode())
}
