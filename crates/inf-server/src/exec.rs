//! Command execution (M0-S15 base + M1-E1 surface): the ~55-command
//! string/key/expiry/server surface, mapping parsed argv → `inf-store` ops →
//! RESP2/RESP3 reply bytes.
//!
//! Every command enters through the `inf-wire` registry (lookup → arity →
//! key spec); no handler bypasses the metadata path (kernel rule). Reply
//! bytes aim to be byte-identical to Redis 7.x/8.x — the compat-diff
//! harness (`tests/compat`) is the oracle. The generated compatibility matrix
//! lists the deviations recorded for each command, among them the
//! `HELLO`/`INFO`/`COMMAND`/`CLIENT LIST`/`LOLWUT`/`DEBUG OBJECT` payloads,
//! values over 16 MiB − 1 and deadlines past ~34.8 y (record format v0
//! bounds), and `RANDOMKEY`'s two-level draw. The record format also bounds
//! keys at 255 B (`MAX_KEY_LEN`): a command that would store a longer key is
//! refused with an error, and the matrix does not record that bound.
//! `INCRBYFLOAT` computes in f64 (Redis: long double), and a tiered namespace
//! renders 17 decimal places with trailing zeros trimmed.
//!
//! Wall-clock commands (`EXPIREAT`/`EXAT`/`EXPIRETIME` …) convert through
//! the node's injected wall anchor ([`NodeInfo::wall_anchor`]) — internal
//! time stays the monotonic injected `Nanos` (L7); only the anchor knows the
//! Unix epoch, so DST can fabricate any wall time deterministically.

use core::cell::{Cell, RefCell};
use std::rc::Rc;

use inf_foundation::time::Nanos;
use inf_foundation::tripwire as tw;
use inf_store::{
    CopyResult, ExpireCond, HashedKey, InternalDeadline, Keyspace, MAX_KEY_LEN, MAX_VAL_LEN,
    OpError, SetCond, SetExpire, SetOptions, SetOutcome, StoreMut, Ttl, TtlUpdate,
};
use inf_wire::{ArgvRef, CmdFlags, CommandId, Protocol, ReplyBuf, RespWriter, arity_ok, lookup};

use crate::admin;
use crate::clients::{ClientAdmission, ClientRegistry};
use crate::config::{ConfigStore, DATABASES};
use crate::glob::glob_match;
#[cfg(feature = "doc")]
use crate::json;
use crate::pubsub;

#[cfg(feature = "doc")]
#[derive(Copy, Clone, Debug)]
pub(crate) struct DocLogAdmission {
    pub budget: usize,
    pub record_max: usize,
    /// The estimate was above an empty staging buffer, so it bounds nothing:
    /// an image is staged only once its own bytes pass the late check.
    pub late: bool,
    /// The bytes the late check passed, 0 while it has not run.
    pub passed: usize,
    /// The late check refused the image for what is staged already.
    pub refused: bool,
}

/// The slots of [`NodeState::tier_flush`], one gauge each, in the order
/// the tiered MAINTAIN writes them (the reactor-drive flush observables
/// of ADR-0084 D6 and the turn's counters of ADR-0178 D5).
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
#[repr(usize)]
pub enum TierFlushGauge {
    Rounds = 0,
    WriteRetries,
    StaleCompletions,
    RoundP50Us,
    RoundP99Us,
    RoundsInflight,
    FilesSealed,
    FilesActive,
    /// Groups the device budget refused.
    GroupsDeferred,
    /// The longest wait of one ready group, the pending one included, ns.
    GroupWaitNsMax,
    /// Refusal episodes of the turn.
    TurnWaits,
    /// Namespaces with work passed over by the cell's one plan, per turn.
    PlanWaits,
    /// Turns in which two or more namespaces held a ready group.
    TurnContended,
    /// Rounds the plan pass staged.
    RoundsPlanned,
    /// Plans refused because a namespace's tier file ids are spent.
    FileIdsExhausted,
}

/// The number of [`TierFlushGauge`] slots.
pub const TIER_FLUSH_GAUGES: usize = TierFlushGauge::FileIdsExhausted as usize + 1;

/// The slots of [`NodeState::cold`], one gauge each, cell scope: the cold
/// host's delivery service (ADR-0181 R1, R7) and its identity issuer
/// (R4), flushed by the tiered MAINTAIN.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
#[repr(usize)]
pub enum ColdGauge {
    /// Member visits the delivery service spent, cumulative.
    DeliveryWork = 0,
    /// The most member visits one turn spent: at most 64.
    DeliveryWorkTurnMax,
    /// Members of ready windows not yet visited.
    DeliveryPendingMembers,
    /// Windows with members left to visit.
    DeliveryPendingWindows,
    /// Receipt-to-delivery delay p99 of delivered values, injected µs.
    DeliveryDelayP99Us,
    /// Receipts that named no issued read, refused and counted.
    ReceiptsForeign,
    /// Ready-list links that named no ready window: a defect, 0.
    LinksStale,
    /// Requests refused for a spent identity space, cumulative.
    IdentityExhausted,
    /// The identity issuer's position: pairs spent or skipped.
    IdentityPairsUsed,
    /// Requests the cold gate refused for no free route or holder,
    /// cumulative: derived never while its cap is its product.
    GateFull,
}

/// The number of [`ColdGauge`] slots.
pub const COLD_GAUGES: usize = ColdGauge::GateFull as usize + 1;

/// A cell's `.SCAN` counters (ADR-0241 D6), cell scope: as a
/// coordinator, its pages and the cursors its decoder voided; as an owner,
/// the legs it walked, their restarts by cause and its pace. MAINTAIN
/// flushes them from the plane.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ScanGauges {
    /// The bytes the cell's parked scan legs hold now (an attribution domain).
    pub parked_bytes: u64,
    /// `.SCAN` pages this cell coordinated: each use of the consent form.
    pub consent_uses: u64,
    /// Scan legs that parked before they walked, and those refused at a
    /// full parked set.
    pub paced_waits: u64,
    pub parked_refusals: u64,
    /// Token intervals the pace pushed for legs past their quota.
    pub pushed_intervals: u64,
    /// Scan legs walked, and those that ended inside a home group.
    pub legs: u64,
    pub legs_in_group: u64,
    /// Restarts by cause: a token of another run or namespace id, at its
    /// coordinator; a position of another table instance, an in-group
    /// position under a moved epoch, a stride past the live mask, at its leg.
    pub restarts_cursor: u64,
    pub restarts_instance: u64,
    pub restarts_epoch: u64,
    pub restarts_stride: u64,
}

/// Why a base-form `INF.QL` call answered a line and no page: its failure's
/// variant decides it, never the line's text. Each class is a named
/// counter of `Rejections`, reached by one `match` that names every
/// class, so a new class does not build without its counter. `ALL` is the
/// order `INFO`'s `query_rejections_<class>` lines render in, a list Rust
/// cannot derive from the enum: `reject_class_all_is_every_class_once`
/// holds it to every class, once each, in that order.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RejectClass {
    /// The statement's text: its size, syntax, a production outside the
    /// subset, a word past the cursor.
    Text,
    /// No key condition an index or the primary key serves.
    NoAccessPath,
    /// The namespace or index the statement names, and how it binds.
    Resolution,
    /// A cursor not this statement's, a moved binding, a restarted scan.
    Cursor,
    /// An index or a scan pace without room: the `TRYAGAIN` and limit lines.
    Capacity,
    /// A leg's own error, relayed; its cause is counted on the leg's cell.
    Leg,
    /// A broken invariant of a leg's reply or of the page, or a send's
    /// refusal.
    Internal,
}

impl RejectClass {
    /// Every class once, in `INFO`'s order.
    pub const ALL: [RejectClass; 7] = [
        RejectClass::Text,
        RejectClass::NoAccessPath,
        RejectClass::Resolution,
        RejectClass::Cursor,
        RejectClass::Capacity,
        RejectClass::Leg,
        RejectClass::Internal,
    ];

    /// The class's name in its `INFO` line.
    pub const fn name(self) -> &'static str {
        match self {
            RejectClass::Text => "text",
            RejectClass::NoAccessPath => "no_access_path",
            RejectClass::Resolution => "resolution",
            RejectClass::Cursor => "cursor",
            RejectClass::Capacity => "capacity",
            RejectClass::Leg => "leg",
            RejectClass::Internal => "internal",
        }
    }
}

/// A cell's `INF.QL` lines by class, cell scope: one named counter a class,
/// never an index into a list, so no class can fall outside it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Rejections {
    text: u64,
    no_access_path: u64,
    resolution: u64,
    cursor: u64,
    capacity: u64,
    leg: u64,
    internal: u64,
}

impl Rejections {
    /// `class`'s counter: the one `match` from a class to its field, naming
    /// every class.
    fn counter(&mut self, class: RejectClass) -> &mut u64 {
        match class {
            RejectClass::Text => &mut self.text,
            RejectClass::NoAccessPath => &mut self.no_access_path,
            RejectClass::Resolution => &mut self.resolution,
            RejectClass::Cursor => &mut self.cursor,
            RejectClass::Capacity => &mut self.capacity,
            RejectClass::Leg => &mut self.leg,
            RejectClass::Internal => &mut self.internal,
        }
    }
}

/// A cell's `INF.QL` counters, cell scope, each moved by one an event at
/// one synchronous site of the cell and never down: as a coordinator, its
/// base-form calls with no cursor, its pages and its lines by class; its
/// statement cache's lookups, as the cache counts them; its legs whose
/// residual ran out of fuel. MAINTAIN publishes them at once.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct QueryCounters {
    /// Base-form calls with no cursor that reached the handler's exit,
    /// whatever they answered.
    pub statements: u64,
    /// Base-form calls answered with a page, first or resumed.
    pub pages: u64,
    /// Index and point legs this cell ran, for its own statements and its
    /// peers'; a `.SCAN` leg is a `scan_legs`.
    pub legs: u64,
    rejections: Rejections,
    pub cache_hits: u64,
    pub cache_misses: u64,
    pub cache_evictions: u64,
    pub cache_invalidations: u64,
    /// Legs on this cell whose residual ran out of fuel (ADR-0079 D6).
    pub fuel_exhaustions: u64,
}

impl QueryCounters {
    /// Base-form calls answered with a line of `class`, read through
    /// `Rejections::counter` on a copy, so one `match` maps a class.
    pub fn rejections(&self, class: RejectClass) -> u64 {
        let mut rejections = self.rejections;
        *rejections.counter(class)
    }

    /// One base-form call answered with a line of `class`.
    pub fn note_rejection(&mut self, class: RejectClass) {
        *self.rejections.counter(class) += 1;
    }
}

/// Default-initializable state surfaced through the command layer (M0-S19 + M1-S03):
/// the frozen tripwire snapshot, the memory-attribution domains the store
/// can't see, and the M1 cell-local registries (clients, config), the
/// injected wall-clock anchor, and the injected RNG state. The node assembly
/// (or sim harness) wires these. [`NodeInfo`] owns this state together
/// with the cache whose reservation makes node construction fallible.
#[derive(Default, Debug)]
pub struct NodeState {
    /// Frozen order: sqes_per_submit, cqes_per_reap, cmds_per_iter,
    /// fabric_msgs_per_batch (each ×1000), loop_iter_p999_us.
    pub tripwires: Cell<[u64; 5]>,
    /// M4-S26 split-service + cold-read scrape (ADR-0064 D3 + the five
    /// ADR-0055 counters), flushed by the tiered MAINTAIN. Frozen
    /// order: ram_hit_p{50,99,999}_us, cold_p{50,99,999}_us,
    /// cold_read_qd_p99, coalesce_ratio_milli, cold_reads_inflight,
    /// cold_queue_depth, cold_read_p99_us, cold_reads_issued,
    /// cold_reads_enqueued, cold_pool_dry, cold_queue_full (the last
    /// two appended by the v0.4.0-alpha instrument fix — existing slot
    /// order unchanged). Identically zero on nodes that never created a
    /// tiered namespace (the D8/S03 posture). Slots 0–2 are
    /// iteration-clock-quantized (a non-suspending command records 0):
    /// `INFO` renders them absent-with-disclosure while tiered is live,
    /// never as numbers (v0.4.0-alpha instrument fix).
    pub tiering_split: Cell<[u64; 15]>,
    /// Reactor-drive flush gauges (M4.5-S31, ADR-0084 D6; the turn's,
    /// ADR-0178 D5), flushed by MAINTAIN, in [`TierFlushGauge`]'s order.
    /// Identically zero on nodes that never created a tiered namespace.
    pub tier_flush: Cell<[u64; TIER_FLUSH_GAUGES]>,
    /// The cold host's delivery and identity gauges, in [`ColdGauge`]'s
    /// order, flushed by the tiered MAINTAIN. Identically zero on nodes
    /// that never created a tiered namespace.
    pub cold: Cell<[u64; COLD_GAUGES]>,
    /// The cell's cap census (ADR-0163 D2), attached by the plane at its
    /// construction, or on a host with no plane by its first planeless
    /// `CREATE`: INFO's `# Caps` renders it, cell scope. A bare harness that
    /// attaches none renders no `# Caps` section.
    pub cap_census: RefCell<Option<Rc<inf_foundation::bounded::CapCensus>>>,
    /// Raw lifetime counters (submits, sqes, cqes, iterations, commands,
    /// fabric_msgs) — scrapers diff two snapshots for under-load ratios.
    pub raw_counters: Cell<[u64; 6]>,
    /// Requested iteration-boundary snapshots; ordinary INFO does not copy buckets.
    pub loop_snapshot: crate::LoopSnapshot,
    /// The cell's wire buffers: its receive pool, a producer's chunk scratch
    /// and its answers' room, flushed by MAINTAIN, their one writer.
    pub wire_buffers_bytes: Cell<u64>,
    /// The bytes the cell's connections hold, each as the last lap of the
    /// slab that ended read it: a lap old
    /// ([`CONN_LAP_PERIOD`](crate::limits::CONN_LAP_PERIOD)), 0 before the
    /// first ends. A term of `used_memory`, which nothing decides on.
    pub conn_state_bytes: Cell<u64>,
    /// The cell's `INF.QL` leg frame: its bytes' capacity and its freeze
    /// stacks, reserved with the plane and flushed by MAINTAIN.
    pub query_leg_frame_bytes: Cell<u64>,
    /// The cell's `INF.QL` statement cache: its slab and buckets by
    /// capacity and each resident entry's text and compiled value, set by
    /// MAINTAIN from `StatementCache::bytes()` (ADR-0238 D5.5).
    pub query_statement_cache_bytes: Cell<u64>,
    /// Capacity of the leg replies the cell's `INF.QL` statements hold
    /// now, each its receiver until its page is written, with the merge's
    /// copies of each page's positions (keys and pks): added when a reply
    /// is held, taken back when its statement ends.
    pub query_gather_held_bytes: Cell<u64>,
    /// The most one of the cell's `INF.QL` statements has held, by
    /// capacity: the cell's high-water.
    pub query_gather_held_bytes_max: Cell<u64>,
    /// The cell's `.SCAN` counters, flushed by MAINTAIN.
    pub scan: Cell<ScanGauges>,
    /// The cell's `INF.QL` counters, flushed by MAINTAIN.
    pub query: Cell<QueryCounters>,
    /// The cell's producer streams in use (ADR-0229 D3), flushed by
    /// MAINTAIN.
    pub reply_streams_in_use: Cell<u64>,
    /// What each clause of an open's capacity test refused at this cell, for
    /// how long, and the streams it ended (ADR-0249 D9, D11), over its life,
    /// flushed by the MAINTAIN after an open: a refusal answered `-TRYAGAIN
    /// reply capacity in use`, and an end is a client that took nothing for
    /// 10 s of the stall clock.
    pub reply_counts: Cell<inf_store::ReplyCounts>,
    /// The Keeps this cell, a consumer, sent for its streams that wait
    /// (ADR-0249 D9), over its life, flushed by MAINTAIN.
    pub reply_stream_keeps: Cell<u64>,
    /// Recycle-pool residency (v0.4.0-alpha RSS-attribution gauges,
    /// flushed by MAINTAIN): running capacity sums of the per-cell
    /// reply/command pools, and the cold-read aligned pool's whole
    /// reservation. Render-only — deliberately not folded into
    /// [`memory_gauges_of`]: that sum is `used_memory`, so widening it
    /// changes what a client reads there. `maxmemory` compares neither, but
    /// the keyspace's own `pool_used_bytes`.
    pub reply_pool_bytes: Cell<u64>,
    pub cmd_pool_bytes: Cell<u64>,
    pub cold_pool_bytes: Cell<u64>,
    /// The tier flush pipelines' window pools on this cell: the capacity
    /// reserved at their builds, and the bytes of the windows written at
    /// least once — the LIFO high water of windows out (ADR-0155 D2/D3).
    /// Render-only, like the pools above.
    pub tier_window_capacity_bytes: Cell<u64>,
    pub tier_window_written_bytes: Cell<u64>,
    /// The cell's grant positions holding a tiered namespace owner, Live or
    /// Draining (ADR-0148 D3: at most 64), and the installs and drops that
    /// met a position in a state its grant rules out (zero by design).
    /// Render-only, cell scope.
    pub tier_ns_positions: Cell<u64>,
    pub tier_position_conflicts: Cell<u64>,
    /// The cell's tier-file retirement (ADR-0156 D3): its jobs out (a gauge,
    /// 0–8: at 8 its offers wait), the files whose terminal result it
    /// consumed, the `Retry` results it consumed by errno class, and the
    /// results whose owner it could not find (zero on a correct build).
    /// Render-only, cell scope.
    pub tier_retire_jobs_out: Cell<u64>,
    pub tier_files_retired: Cell<u64>,
    pub tier_retire_errors_transient: Cell<u64>,
    pub tier_retire_errors_operator: Cell<u64>,
    pub tier_retire_results_stale: Cell<u64>,
    /// The cell's retiring owners plus its dropped namespaces' catalogs (a
    /// gauge: the retirement walk's depth), and its failed creates' files
    /// still owned, held or out for their unlink (a gauge). Render-only,
    /// cell scope.
    pub tier_retire_pending: Cell<u64>,
    pub tier_create_residues: Cell<u64>,
    /// Namespaces a MAINTAIN pass left for a later one because their task
    /// class had no room (ADR-0177 D2's `compact` and `shadow` crossing,
    /// counted at the room): at the shipped caps reached only while a
    /// finished task's slot is still held. Cell scope; a statistic.
    pub tier_maint_task_waits: Cell<u64>,
    pub connections: Cell<u64>,
    pub recv_dropped: Cell<u64>,
    /// The cell executor's `waker_foreign_ops`: waker operations made off the cell's thread,
    /// which no product path makes (ADR-0003 A1.4). Cell scope, flushed by MAINTAIN.
    pub waker_foreign_ops: Cell<u64>,
    pub fabric_rtt_p50_ns: Cell<u64>,
    pub cell: Cell<u16>,
    pub cells: Cell<u16>,
    /// Wall-clock anchor `(internal_ms, unix_ms)` set by the assembly layer:
    /// `infinityd` reads the system clock once for each cell, beside the cell
    /// clock's origin, and pairs that origin, internal ms 0, with its Unix
    /// time; the simulator sets none. `(0, 0)` ⇒ wall time == internal time.
    pub wall_anchor: Cell<(u64, u64)>,
    /// Injected RNG state (SplitMix64 stream; RANDOMKEY) — seeded by the
    /// assembly layer, deterministic under DST (L7).
    pub rng_state: Cell<u64>,
    /// The node identity `INFO server:run_id` / `replication:master_replid`
    /// render (ADR-0124 D5): 40 hex digits, seeded once at assembly and
    /// never mutated — every cell of a node carries the same value.
    pub run_id: Cell<[u64; 3]>,
    /// Client ids issued by this cell (ADR-0124 D6): `cell << 48 | seq`,
    /// seq from 1 — node-unique and never reused, like Redis's.
    pub next_client_id: Cell<u64>,
    pub tcp_port: Cell<u16>,
    /// `INFO server:process_id` (Redis's field; batch 61): the OS pid,
    /// set once at assembly. A harness pairs a test with the process it
    /// spawned by it — a foreign node on the port answers `PING` too.
    pub process_id: Cell<u32>,
    /// M4.5-S40 (`infinityd --conn-default-ns NAME`): every accepted
    /// connection starts as if it had sent `INF.NS USE NAME` — the
    /// operator's opt-in for clients that cannot send a per-connection
    /// prelude (`memtier_benchmark`, drop-in Redis clients wanting a
    /// durable default). Resolved by name at accept time against the
    /// cell's catalog; a name that does not (yet) exist, or names a topic,
    /// leaves the connection fail-closed until `SELECT` or `INF.NS USE`
    /// explicitly recovers it. `None` (the default) changes nothing.
    pub conn_default_ns: RefCell<Option<Vec<u8>>>,
    pub total_connections: Cell<u64>,
    /// Accepts closed at the connection slab's admission bound (batch 12
    /// of the 2026-08-30 review): the completion token carries the slot
    /// in 24 bits, so a cell serves at most `MAX_SLOT` live connections;
    /// the next accept is closed and counted here (`INFO stats`
    /// `rejected_connections`, Redis's `maxclients` counter) instead of
    /// tripping a release assert in the slab.
    pub rejected_connections: Cell<u64>,
    /// Accept completions the kernel failed (`EMFILE`, `ENFILE`,
    /// `ECONNABORTED`; F-L11-05 of the 2026-08-30 review): counted here
    /// (`INFO stats accept_errors`), never routed to a connection.
    pub accept_errors: Cell<u64>,
    /// Pub/sub gauges + counters (M1-S10/S11), flushed by the plane's
    /// MAINTAIN: channels this cell owns with live subscribers, live
    /// patterns (node-wide — the index is replicated), estimated registry
    /// bytes, fan-out messages sent, deliveries appended, and
    /// output-buffer-cap disconnections.
    pub pubsub_channels: Cell<u64>,
    pub pubsub_patterns: Cell<u64>,
    pub pubsub_state_bytes: Cell<u64>,
    pub pubsub_fan_msgs: Cell<u64>,
    pub pubsub_delivered: Cell<u64>,
    pub cob_disconnections: Cell<u64>,
    /// Subscribe-family commands the pump's barrier held behind a reply
    /// owed before them, one count a command (ADR-0248 D1; cell scope, the
    /// node's sum is the board's).
    pub pubsub_barrier_holds_cell: Cell<u64>,
    /// Publishes delivered on this cell that met a subscription not yet
    /// confirmed, which each is ordered before (ADR-0248 D1; cell scope, the
    /// node's sum is the board's).
    pub pubsub_reserved_skips_cell: Cell<u64>,
    /// The work this cell parks for its peers (ADR-0177 D6; cell scope,
    /// `# Tripwires`): the lengths, not the capacities, of the request and
    /// reply bytes behind the entries now in the three per-origin deques
    /// (`fabric_parked_bytes`), added as an entry is filled and subtracted
    /// as it is popped; their high water since boot; and the ops answered
    /// `Refused` at a full deque, derived never (`fabric_parked_refused`).
    pub fabric_parked_bytes: Cell<u64>,
    pub fabric_parked_bytes_max: Cell<u64>,
    pub fabric_parked_refused: Cell<u64>,
    /// The lanes of blob writes and reads at this cell (ADR-0255 D3; cell
    /// scope): those opened (`blob_lanes_opened`), the turns a lane with more
    /// commands gave to one that waited (`blob_lane_turns`; a lane opened for a
    /// cold record's read gives and takes them too), and the `APPEND`s and
    /// `SETRANGE`s answered `-TRYAGAIN` past the cap an origin has of lanes
    /// they open (`blob_writes_refused`).
    pub blob_lanes_opened: Cell<u64>,
    pub blob_lane_turns: Cell<u64>,
    pub blob_writes_refused: Cell<u64>,
    /// Cold writes at this cell (ADR-0278 D9; cell scope): the lanes that a
    /// `SET` opened to read the record it displaces (`read_lanes_opened`), and
    /// those that found none free and read on their pump (`read_lanes_full`).
    pub read_lanes_opened: Cell<u64>,
    pub read_lanes_full: Cell<u64>,
    /// Extents this cell made (`blob_extents_made`) and read whole
    /// (`blob_extents_read`), for its own connections and for its peers'
    /// (cell scope).
    pub blob_extents_made: Cell<u64>,
    pub blob_extents_read: Cell<u64>,
    /// The request bytes this cell has in flight toward its peers as an
    /// origin (ADR-0212 D7; cell scope, `# Tripwires`): the sum of its pair
    /// accounts, each op's encoded frame from its stage to its first
    /// outcome's drain (`fabric_request_bytes`), and its high water since
    /// boot, published at each FABRIC-IN pass.
    pub fabric_request_bytes: Cell<u64>,
    pub fabric_request_bytes_max: Cell<u64>,
    /// The most command bytes any connection of this cell has held queued
    /// or held by its pump since boot (ADR-0212 D7; cell scope, `#
    /// Tripwires`): the highest of its connections' queue accounts.
    pub conn_queue_bytes_max: Cell<u64>,
    /// The most bytes any connection of this cell was charged for its
    /// replies since boot (ADR-0249 D8; cell scope, `# Tripwires`): its
    /// promised receivers and its output's replies. Its messages are none of
    /// it.
    pub conn_reply_bytes_max: Cell<u64>,
    /// The most unsent bytes the output cap has read of a connection of this
    /// cell since boot, replies and messages (ADR-0249 D10; cell scope,
    /// `# Tripwires`).
    pub conn_output_unsent_bytes_max: Cell<u64>,
    /// The most stream entries any connection of this cell has had out since
    /// boot, each reserved for a remote op or its stream's (ADR-0229 D5; cell
    /// scope, `# Tripwires`).
    pub conn_streams_max: Cell<u64>,
    /// Commands and queued replies this cell's pumps held outside dispatch
    /// for want of room in their connection's reply account, and a subscribe
    /// command's windows of confirmations that waited for it, each once
    /// (ADR-0249 D8; cell scope, `# Tripwires`).
    pub conn_reply_holds: Cell<u64>,
    /// The waits of this cell's sends for a place at their pair or for the
    /// gate's room, whatever task sends: a run with none paced no dispatch
    /// (cell scope).
    #[cfg(feature = "test-support")]
    pub send_waits: Cell<u64>,
    /// The times this cell's pumps held a statement, an index's or a
    /// namespace's change, a node setting or a checkpoint's request behind
    /// their connection's own commands in a durable namespace (cell scope).
    #[cfg(feature = "test-support")]
    pub program_holds: Cell<u64>,
    /// The receives this cell's connections disarmed at a queue's high water
    /// (ADR-0229 D7; cell scope, `# Tripwires`).
    pub conn_recv_disarms: Cell<u64>,
    /// The cell's readers under ADR-0229 D7 (cell scope, `# Tripwires`):
    /// stops at a queue's high water, a resumed reader's among them
    /// (`conn_stops`); the most bytes a stopped connection's stash held
    /// (`conn_stash_bytes_max`), and the bytes the stashes' growth moved
    /// (`conn_stash_bytes_moved`); the most bytes a parser's carry held
    /// after a feed (`conn_carry_bytes_max`).
    pub conn_stops: Cell<u64>,
    pub conn_stash_bytes_max: Cell<u64>,
    pub conn_stash_bytes_moved: Cell<u64>,
    /// Connections closed because their stash passed the receive pool's
    /// bytes, derived never, and those whose stash the allocator refused.
    pub conn_stash_closes: Cell<u64>,
    pub conn_stash_alloc_refused: Cell<u64>,
    pub conn_carry_bytes_max: Cell<u64>,
    /// The bytes reserved for the occupied slots' queues, 37,408 B a slot at
    /// its admission (ADR-0229 D7): the backing's, which is more than the
    /// cap's entries take. Not resident bytes: the whole pages inside go
    /// back to the kernel at the admission, an idle queue holds the page its
    /// block begins in, and a queue that filled keeps what it wrote until
    /// its close, so `conn_state_bytes`, which the resident attribution
    /// sums, leaves them out.
    pub conn_queue_reserved_bytes: Cell<u64>,
    /// Accepts refused because their queue could not be built, answered as
    /// one past `maxclients` is.
    pub conn_queue_refused: Cell<u64>,
    /// The cell's resume passes (ADR-0229 D7; cell scope, `# Tripwires`):
    /// all of them, those whose lap reached every slot, the slots they
    /// visited, each at most once a pass, and the most bytes one fed, as its
    /// budget counts them.
    pub resume_passes: Cell<u64>,
    pub resume_laps: Cell<u64>,
    pub resume_visits: Cell<u64>,
    pub resume_pass_bytes_max: Cell<u64>,
    /// Parks the cell took with a resume pass owed and no stall holding it,
    /// derived never: a park waits for the next event, and the client with
    /// it (ADR-0229 D7; cell scope, `# Tripwires`).
    pub resume_owed_parks: Cell<u64>,
    /// Parks refused because a resume pass was owed: the loop asked to
    /// park and the veto bound.
    pub resume_park_vetoes: Cell<u64>,
    /// The closing connections whose names still count as receivers, each
    /// waiting for a later turn's lap, and all that ever waited (ADR-0196 A2;
    /// cell scope, `# Tripwires`), published at the lap.
    pub close_falls_owed: Cell<u64>,
    pub close_falls_deferred: Cell<u64>,
    /// The fabric gate's derived-never counters (ADR-0177 D4; cell scope,
    /// `# Tripwires`), published at the stats flush: reserves that found
    /// every holder taken (`gate_full`) and completions for no holder that
    /// awaits one (`gate_stale`).
    pub gate_full: Cell<u64>,
    pub gate_stale: Cell<u64>,
    /// First polls that found the cell's wait pool empty or their list
    /// without their key (`wait_nodes_full`; ADR-0177 D5, cell scope,
    /// `# Tripwires`): derived never, published at the stats flush.
    pub wait_nodes_full: Cell<u64>,
    /// Publish fan legs this cell's owner pump could not stage on the
    /// credit general sends leave free, each then sent as a general op
    /// (ADR-0192 D3). Cell scope; 0 by the reserve's proof, so any other
    /// reading is a finding (`INFO` `# Tripwires`).
    pub fabric_reserve_refused_cell: Cell<u64>,
    /// Idle connections closed by `timeout` (ADR-0193 D4; `INFO stats
    /// idle_disconnections`, cell scope).
    pub idle_disconnections: Cell<u64>,
    /// Sweep visits that found a connection the server owes work past
    /// `timeout` by its clock, and kept it (ADR-0193 D4; `INFO stats
    /// idle_sweep_deferrals_cell`). Its unit is visits, one per such
    /// connection per MAINTAIN, not connections.
    pub idle_sweep_deferrals_cell: Cell<u64>,
    /// A close's drain (ADR-0123 A2, ADR-0196; `INFO stats`, cell scope): commands dequeued from a
    /// closing or draining slot; inbox entries a draining slot's parser parsed; `Peer` run-outs
    /// that found no take of the inbox since their stamp and waited; deliveries a flushing slot, or
    /// one whose kill is marked, answered with nothing written. With them, of the readers that hold
    /// kept bytes (ADR-0229 D7): resumes of one whose stream ended, and `QUIT`s a draining slot's
    /// pump dequeued ahead of them. Lifetime counters, statistics only.
    pub closed_queue_commands: Cell<u64>,
    pub closed_reader_entries: Cell<u64>,
    pub closed_reader_resumes: Cell<u64>,
    pub draining_reader_quits: Cell<u64>,
    pub reader_take_waits: Cell<u64>,
    pub flushing_deliveries_dropped: Cell<u64>,
    /// Replies PARSE wrote while the pump owed the connection earlier ones
    /// (a `-LOADING` refusal, a protocol error), queued behind them so they
    /// leave in pipeline order (`INFO stats`, cell scope).
    pub parse_replies_queued: Cell<u64>,
    /// Table commands `resolve` admitted, whose origin guards then ran, and
    /// those whose handler ran (ADR-0143 A1.3; `INFO stats`, cell scope).
    pub table_commands_resolved_cell: Cell<u64>,
    pub table_handlers_run_cell: Cell<u64>,
    /// Draining slots: ADR-0123 A1's third population, beside `active`
    /// (`connected_clients`); a gauge, cell scope, flushed by MAINTAIN.
    pub draining_connections: Cell<u64>,
    /// `JSON.*` replies this cell refused over `doc-max-reply-bytes` and
    /// the reply bytes those refusals built and discarded — the CPU the
    /// limit cost (ADR-0099 A1; `INFO stats`, cell scope). Lifetime counters that saturate at
    /// `u64::MAX`: metrics only, no accounting reads them.
    #[cfg(feature = "doc")]
    pub json_reply_refusals_cell: Cell<u64>,
    #[cfg(feature = "doc")]
    pub json_reply_refused_bytes_cell: Cell<u64>,
    /// `JSON.*` commands whose meter was spent on this cell (ADR-0217 D6;
    /// `INFO stats`, cell scope). A lifetime metric that saturates.
    #[cfg(feature = "doc")]
    pub json_path_walks_refused_cell: Cell<u64>,
    /// `JSON.*` commands a filter test's spent fuel refused on this cell
    /// (ADR-0246 D4; `INFO stats`, cell scope), apart from the meter's. A
    /// lifetime metric that saturates.
    #[cfg(feature = "doc")]
    pub json_path_filter_fuel_refused_cell: Cell<u64>,
    /// The index this cell's last refusal of its own rebuild named, until its
    /// program applies: the `inf_canary_ddl_held_refusal_sets_no_delay` plant's.
    #[cfg(inf_canary_ddl_held_refusal_sets_no_delay)]
    pub idx_refused_last: Cell<Option<inf_store::IndexId>>,
    /// Durable-plane gauges (M2-S08, flushed by MAINTAIN — the S21
    /// vocabulary for `INFO persistence`).
    pub log_records_appended: Cell<u64>,
    pub log_pending_bytes: Cell<u64>,
    pub log_last_durable_lsn: Cell<u64>,
    pub log_watermark_lag: Cell<u64>,
    pub log_fsyncs_completed: Cell<u64>,
    pub log_acks_gated: Cell<u64>,
    /// M2-S22 tripwire + attribution observables: cumulative frames
    /// queued (one per LOG-step writev — `log_writes_per_iter` divides
    /// this by `raw_iterations`) and the staging domain's resident bytes
    /// (2 × buffer capacity by construction — the L5 log-staging domain).
    pub log_frames_queued: Cell<u64>,
    pub log_staging_bytes: Cell<u64>,
    /// Typed `-BUSY` staging-admission refusals (v0.4.0-alpha
    /// instrument fix; **re-scoped by M4.5-S27/ADR-0083 D5 to
    /// client-visible refusals only** — parks are counted separately):
    /// after ADR-0083 D1 the only remaining emitter is the doc path's
    /// exact late admission, so a non-zero rate here is a finding.
    pub log_admission_busy: Cell<u64>,
    /// M4.5-S27 (ADR-0083 D2): typed never-fits refusals — the staged
    /// record can never fit any drain (`est > max_record_len`).
    pub log_admission_oversized: Cell<u64>,
    /// M4.5-S27 (ADR-0083 D5): pacing observables — commands currently
    /// parked on the drain waitlist, cumulative park episodes, the
    /// configured staging capacity (per buffer), and the frame-write
    /// submit → `LogWritten` stall percentiles (µs) — the staging
    /// drain's binding variable.
    pub log_admission_parked: Cell<u64>,
    pub log_admission_parked_total: Cell<u64>,
    pub log_staging_capacity: Cell<u64>,
    pub log_write_stall_p50_us: Cell<u64>,
    pub log_write_stall_p99_us: Cell<u64>,
    pub log_write_stall_p999_us: Cell<u64>,
    /// M4.5-S27 (ADR-0083 D5): per-reason durability-fsync counts (the
    /// S29 named observability gap).
    pub fsyncs_linked: Cell<u64>,
    pub fsyncs_seal: Cell<u64>,
    pub fsyncs_standalone: Cell<u64>,
    pub fsyncs_completion: Cell<u64>,
    /// M4.5-S34 (ADR-0086): barrier class of the active log segment (1 =
    /// write-through/FUA, 0 = FLUSH), write-through ticket count and
    /// latency, the two write-amplification disclosures of the direct
    /// class (v3 padding, pre-zeroing), rotation shape, and the
    /// `barrier_class_degraded` tripwire.
    pub barrier_class_fua: Cell<u64>,
    /// The configured class beside the active segment's (M4.5-S42
    /// follow-up): `io_class_configured`.
    pub io_class_configured_fua: Cell<u64>,
    pub fsyncs_fua: Cell<u64>,
    pub fua_p50_us: Cell<u64>,
    pub fua_p99_us: Cell<u64>,
    pub log_padding_bytes: Cell<u64>,
    pub zero_fill_bytes: Cell<u64>,
    pub rotations_unzeroed: Cell<u64>,
    pub rotations_upgrade: Cell<u64>,
    pub reopened_packed_tails: Cell<u64>,
    pub barrier_class_degraded: Cell<u64>,
    /// M4.5-S35 (ADR-0087 D5): the frame pipeline's configured depth, its
    /// observed high-water mark, and its two bounded waits.
    pub frames_in_flight: Cell<u64>,
    pub frames_in_flight_max: Cell<u64>,
    /// M4.5-S36 (ADR-0088 D7, ADR-0178 D5): the device budget's ledger —
    /// one `ClassCounters` per class in `IoClass::ALL` order — model
    /// presence, the cell's byte shares, the seal pacer's wait episodes,
    /// the checkpoint domain's bytes, the derived trigger and the
    /// `write_amp_milli_log_checkpoint` figure (+ its undefined flag).
    pub io_budget: Cell<[inf_runtime::ClassCounters; inf_runtime::IoClass::COUNT]>,
    pub io_budget_model_absent: Cell<u64>,
    pub io_budget_write_bytes_per_s: Cell<u64>,
    pub io_budget_read_bytes_per_s: Cell<u64>,
    pub frame_waits_pace: Cell<u64>,
    pub log_frame_bytes: Cell<u64>,
    pub ckpt_bytes_total: Cell<u64>,
    pub ckpt_bytes_last: Cell<u64>,
    pub ckpt_padding_bytes: Cell<u64>,
    pub manifest_bytes_total: Cell<u64>,
    pub ckpt_interval_bytes: Cell<u64>,
    pub ckpt_records_since_begin: Cell<u64>,
    /// ADR-0088 D4 as amended: the replay term and the byte cap.
    pub ckpt_replay_bytes_per_s: Cell<u64>,
    pub ckpt_cap_bytes: Cell<u64>,
    pub ckpt_io_mode_buffered: Cell<u64>,
    pub ckpt_io_mode_downgrades: Cell<u64>,
    pub write_amp_milli_log_checkpoint: Cell<u64>,
    pub write_amp_log_checkpoint_undefined: Cell<u64>,
    /// M4.5-S39b (ADR-0090 D4 as amended): the accounted host-write
    /// figure (zero-fill included) and its ratio, the recycle pool's
    /// counters, and the two recovery facts of this cell's boot.
    pub accounted_host_write_bytes: Cell<u64>,
    pub write_amp_milli_accounted_host: Cell<u64>,
    pub segments_recycled: Cell<u64>,
    pub recycle_misses: Cell<u64>,
    pub recycle_fallbacks: Cell<u64>,
    pub recycle_pool_bytes: Cell<u64>,
    pub recycle_pool_full: Cell<u64>,
    pub recycle_sentinels: Cell<u64>,
    pub segment_rotations: Cell<u64>,
    pub segment_preallocs: Cell<u64>,
    pub segment_inline_preallocs: Cell<u64>,
    pub segment_prealloc_failures: Cell<u64>,
    pub recycle_waits_started: Cell<u64>,
    pub recycle_waits_satisfied: Cell<u64>,
    pub recycle_waits_expired: Cell<u64>,
    pub recycle_wait_active_bytes_max: Cell<u64>,
    pub recover_segment_residue_stops: Cell<u64>,
    pub recover_recycled_residue_slacks: Cell<u64>,
    /// Epoch-classified discarded-life residue the boot lifted past
    /// (ADR-0031 D5 as amended; the F-L14-01 regime's observable).
    pub recover_stale_residue_slacks: Cell<u64>,
    /// M4.5-S39d: this cell's boot recovery decomposed (loop-resident
    /// boots only; zero on a memory node).
    pub recover_phases: Cell<crate::recover::RecoverPhases>,
    pub recover_stale_files_removed: Cell<u64>,
    /// Records recovered (checkpoint + tail applied) — the fixed-work
    /// identity a recovery row checks across arms.
    pub recover_records: Cell<u64>,
    /// Tail records applied after the checkpoint's begin (ADR-0124 D4's
    /// observable: a boot after a clean stop replays nothing).
    pub recover_replay_records: Cell<u64>,
    /// ADR-0174 D6: the node fold of every cell's tiered boot replay
    /// (summed; the step-charge gauge the largest), taken once when every
    /// cell is ready — zero without a recovery board.
    pub recover_tier_replay: Cell<crate::recover::TierReplayStats>,
    /// ADR-0174 A1.2: the node fold of every cell's step facts (the work
    /// gauge the largest, the counters summed), taken with the tiered fold
    /// — zero without a recovery board.
    pub recover_step_facts: Cell<crate::recover::StepFacts>,
    /// ADR-0043 A1.5: the node fold of the cells' document replay facts.
    pub recover_doc_replay: Cell<crate::recover::DocReplayStats>,
    /// M4.5-S37 step 1 (`bench-diagnostics` only): plain SETs the
    /// ceiling arm wrote blind over a cold candidate.
    #[cfg(feature = "bench-diagnostics")]
    pub blind_overwrites_ceiling: Cell<u64>,
    /// M4.5-S37 (ADR-0093 D2 step 7): eligible shadow writes refused at
    /// the plane's staging/disk gate (the store's counters carry the
    /// store-side refusals).
    pub shadow_fallback_staging: Cell<u64>,
    pub frame_waits_barrier: Cell<u64>,
    pub frame_waits_rotation: Cell<u64>,
    pub frame_waits_reorder: Cell<u64>,
    /// Staged frames that found no segment and could make none, once per held
    /// frame, cell scope: no legal log geometry holds one (ADR-0221 D3).
    pub frame_waits_space: Cell<u64>,
    /// The fsync ledger's holds, cell scope, once per held frame: a frame
    /// held for the rotation's unfolded seal, and one held for a full ack
    /// map; and MAINTAIN ticks that skipped a prealloc or zero-fill barrier
    /// at its class's budget. The last two are derived never to occur.
    pub frame_waits_ledger: Cell<u64>,
    pub frame_waits_ack_map: Cell<u64>,
    pub ledger_prealloc_deferrals: Cell<u64>,
    /// The extent-seal window (ADR-0163 D2), cell scope: frames held for an
    /// outstanding extent barrier, per episode; blob writers' park episodes;
    /// turns that found the window full (0 by `len + w ≤ 16`).
    pub frame_waits_extent: Cell<u64>,
    pub extent_parks: Cell<u64>,
    pub turn_refused: Cell<u64>,
    pub frame_waits_fill: Cell<u64>,
    pub fill_window_us: Cell<u64>,
    pub fill_target_bytes: Cell<u64>,
    /// The most timers this cell has held armed at once since its loop was
    /// built, cell scope: published by MAINTAIN on every cell, durable or
    /// not, so a memory-only cell shows its accept retry too.
    pub timers_armed_max: Cell<u64>,
    /// M4.5-S43 (ADR-0092): the FLUSH-class group hold — episodes, the
    /// window in force, the adaptive target.
    pub frame_waits_group: Cell<u64>,
    pub flush_group_window_us: Cell<u64>,
    pub frame_records_last: Cell<u64>,
    pub group_round_target: Cell<u64>,
    /// M4.5-S42 (ADR-0091 D5): where the device model came from.
    pub io_provenance: Cell<crate::IoProvenance>,
    /// Fuzzy-checkpoint gauges (M2-S10, flushed by MAINTAIN).
    pub ckpts_completed: Cell<u64>,
    /// F-L03-04 witness: publications that walked a tiered table under
    /// an older checkpoint id (sticky, cell scope).
    pub ckpt_walks_behind: Cell<u64>,
    /// ADR-0117: sections sealed for the section bound (cell scope).
    pub ckpt_bound_splits: Cell<u64>,
    /// ADR-0221 D3: MAINTAIN slices that found a checkpoint due and no
    /// place for its begin marker (cell scope).
    pub ckpt_begins_unplaced: Cell<u64>,
    /// The checkpoints that a tiered table's disk pressure began (cell scope).
    pub ckpt_pressure: Cell<crate::ckpt::PressureStats>,
    /// ADR-0221 D3: attempts that began at an ended attempt's marker.
    pub ckpt_marker_reuses: Cell<u64>,
    /// The publication gate and the footer's sync (ADR-0221 D2, D6).
    pub ckpt_end_syncs: Cell<u64>,
    pub ckpt_end_sync_ns_sum: Cell<u64>,
    pub ckpt_gate_waits: Cell<u64>,
    pub ckpt_gate_wait_ns_max: Cell<u64>,
    pub ckpt_gate_wait_ns_sum: Cell<u64>,
    /// Tier files the commit in flight waits to have sealed (ADR-0247 D3).
    pub ckpt_commit_seals_owed: Cell<u64>,
    pub manifest_abandoned: Cell<u64>,
    pub ckpts_aborted: Cell<u64>,
    pub ckpt_last_unix_ms: Cell<u64>,
    pub ckpt_last_begin_lsn: Cell<u64>,
    pub ckpt_buffer_bytes: Cell<u64>,
    /// MANIFEST + truncation gauges (M2-S11, flushed by MAINTAIN).
    pub manifests_published: Cell<u64>,
    pub manifests_aborted: Cell<u64>,
    pub segments_truncated: Cell<u64>,
    pub log_segments_live: Cell<u64>,
    /// Checkpoint operator surface (M2-S20): the streaming-now flag, and
    /// the newest durable MANIFEST publication this cell has observed,
    /// which `LASTSAVE` answers (ADR-0159 A1.4) and `rdb_last_save_time`
    /// with it (`interfaces-m2.md`, "Cells never fold the whole board").
    pub ckpt_in_progress: Cell<u64>,
    pub lastsave: crate::control::LastSave,
    /// ADR-0189 D11: the catalog writer's node gauges and counters, which
    /// `INFO persistence` reads as it renders (`None` with no control
    /// plane: every one renders 0).
    pub ddl_gauges: RefCell<Option<std::sync::Arc<crate::control::DdlGauges>>>,
    /// The node's retirement board (ADR-0156 D3), whose worker counters
    /// `INFO` reads as it renders (`None` with no control plane: 0).
    pub retire_board: RefCell<Option<std::sync::Arc<inf_foundation::grants::RetireBoard>>>,
    /// M2-S21: windowed rates (previous everysec-tick window) + fsync
    /// latency percentiles (µs) + checkpoint age (s).
    pub fsyncs_per_sec: Cell<u64>,
    pub acks_per_sec: Cell<u64>,
    pub fsync_p50_us: Cell<u64>,
    pub fsync_p99_us: Cell<u64>,
    pub fsync_p999_us: Cell<u64>,
    /// M2.5-S07 group formation: records covered per durability fsync.
    pub fsync_group_p50: Cell<u64>,
    pub fsync_group_p99: Cell<u64>,
    pub ckpt_age_s: Cell<u64>,
    /// Boot-recovery gauges (M2-S15, flushed by MAINTAIN while any cell
    /// is loading; `loading` drops to 0 the iteration after all-ready).
    pub loading: Cell<u64>,
    pub loading_start_unix_ms: Cell<u64>,
    pub loading_total_bytes: Cell<u64>,
    pub loading_loaded_bytes: Cell<u64>,
    pub loading_cells_ready: Cell<u64>,
    /// The node's one memory board: every cell of a node holds the same,
    /// set by the node's assembly before the cell serves. `None` in bare
    /// harnesses, where `INFO` renders cell scope and labels it.
    pub memory_board: RefCell<Option<std::sync::Arc<crate::control::MemoryBoard>>>,
    /// The boot's board, set when this cell's recovery begins; `None` on a
    /// node with no durable plane, whose boot owes no barrier.
    pub recovery_board: RefCell<Option<std::sync::Arc<crate::control::RecoveryBoard>>>,
    /// Read-only process gauges; the process supervisor alone samples the OS.
    /// Bare deterministic harnesses render zeros until they attach a board.
    pub process_board: RefCell<Option<std::sync::Arc<crate::ProcessBoard>>>,
    /// CLIENT registry for this cell's connections (single-threaded),
    /// shared with the [`ClientAdmission`] minted with it, which alone
    /// inserts a row; every reader of the node can update one only.
    pub clients: Rc<RefCell<ClientRegistry>>,
    /// Typed CONFIG store (M1-S03 freeze: keys + hot-reload classes).
    pub config: RefCell<ConfigStore>,
    /// Per-cell recycled JSON parser (M3-S11): scratch buffers survive
    /// across commands (the S05 lever-G seam); limits re-point per
    /// target namespace via `set_limits`.
    #[cfg(feature = "doc")]
    pub json_parser: RefCell<inf_doc::JsonParser>,
    /// Per-cell recycled ingest output buffer (`parse_into`'s half of
    /// the same seam).
    #[cfg(feature = "doc")]
    pub json_ingest_buf: RefCell<Vec<u8>>,
    /// Commands the planted zero-index tax ran (`inf_canary_zero_index_tax`,
    /// its build alone), cumulative per boot, population this cell: the
    /// plant's engagement, read by a bench's handle and by `INFO`.
    #[cfg(inf_canary_zero_index_tax)]
    pub(crate) zero_index_tax: Cell<u64>,
    /// Present only around an admitted durable JSON write. Presence is the
    /// capture flag and carries the exact aggregate/single-record limits,
    /// so stale limits without capture are unrepresentable (ADR-0043 D8).
    #[cfg(feature = "doc")]
    pub(crate) doc_log_admission: Cell<Option<DocLogAdmission>>,
    /// Per-cell recycled document-effect scratch, consumed immediately by
    /// the durable staging hook after command execution (ADR-0043 D2/D5).
    #[cfg(feature = "doc")]
    pub(crate) doc_log: RefCell<json::DocLogScratch>,
}

/// A node whose path cache was keyed under a secret its keyspace does not
/// hold: the plane is refused before any owner serves (ADR-0239 D2.3). Each
/// side is named by its key's identity, which names a key without revealing it.
#[cfg(feature = "doc")]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PathCacheKeyMismatch {
    /// The identity of the key the node's path cache holds.
    pub cache: inf_foundation::KeyHashId,
    /// The identity of the key the keyspace's secret derives for the cache.
    pub keyspace: inf_foundation::KeyHashId,
}

#[cfg(feature = "doc")]
impl core::fmt::Display for PathCacheKeyMismatch {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        let PathCacheKeyMismatch { cache, keyspace } = self;
        write!(f, "keyed {cache}, where the keyspace's secret derives {keyspace}")
    }
}

/// Cell-owned command state, built only after cache reservation succeeds.
/// The default-initializable state stays inline; field access through
/// Deref adds no allocation or shared ownership (ADR-0146 D2).
#[derive(Debug)]
pub struct NodeInfo {
    state: NodeState,
    pub(crate) cache_boot: crate::cache_boot::CacheBootReadiness,
    /// The arrival this node owes its boot group: held from
    /// [`into_boot_group`](Self::into_boot_group) until its plane's build
    /// takes it; `None` when none is owed (a standalone node, or taken).
    boot_arrival: RefCell<Option<crate::CacheBootPermit>>,
    /// One compiled-path cache shared by this cell's connections and namespaces.
    #[cfg(feature = "doc")]
    pub path_cache: RefCell<inf_doc::ProgramCache>,
}

impl core::ops::Deref for NodeInfo {
    type Target = NodeState;

    fn deref(&self) -> &NodeState {
        &self.state
    }
}

impl core::ops::DerefMut for NodeInfo {
    fn deref_mut(&mut self) -> &mut NodeState {
        &mut self.state
    }
}

/// A `NodeState` cell domain: its INFO field name and its reader.
pub(crate) type NodeMemoryDomain = (&'static str, fn(&NodeState) -> u64);

/// The cell domains `NodeState` holds that are terms of `used_memory`, each
/// by its INFO field name and its reader: the one list `memory_gauges_of`
/// sums. Each is a `CellSum` row of `tripwire::ATTRIBUTION_DOMAINS` (L5), so
/// a domain billed here is one the node-wide fold compares with RSS; a test
/// iterates this table against that one.
pub(crate) const NODE_MEMORY_DOMAINS: &[NodeMemoryDomain] = &[
    (tw::WIRE_BUFFERS_BYTES, |node| node.wire_buffers_bytes.get()),
    (tw::CONN_STATE_BYTES, |node| node.conn_state_bytes.get()),
    (tw::QUERY_LEG_FRAME_BYTES, |node| node.query_leg_frame_bytes.get()),
    (tw::QUERY_STATEMENT_CACHE_BYTES, |node| node.query_statement_cache_bytes.get()),
];

/// Fold a keyspace report plus this cell's node-side bytes into the
/// memory gauges `INFO` renders and the board publishes — one
/// definition shared by the plane's MAINTAIN publisher and the INFO
/// render, so the two can never drift.
pub(crate) fn memory_gauges_of(
    report: &inf_store::MemoryReport,
    node: &NodeInfo,
    ks: &inf_store::Keyspace,
) -> crate::control::MemoryGauges {
    // ADR-0122 A2: the per-db counts ride the same publication, so
    // `# Keyspace` folds like `# Memory` and never drifts from it.
    let mut db_keys = [0u64; inf_store::DEFAULT_DBS];
    let mut db_expires = [0u64; inf_store::DEFAULT_DBS];
    for (db, store) in ks.dbs() {
        if let (Some(k), Some(e)) = (db_keys.get_mut(db), db_expires.get_mut(db)) {
            *k = store.len() as u64;
            *e = store.stats().ttl_live;
        }
    }
    let node_bytes: u64 = NODE_MEMORY_DOMAINS.iter().map(|(_, bytes)| bytes(node)).sum();
    crate::control::MemoryGauges {
        used_bytes: report.attributed_bytes() + node_bytes,
        pool_used_bytes: ks.pool_used_bytes(),
        docs_live: report.docs_live,
        doc_tape_bytes: report.doc_tape_bytes,
        doc_arena_bytes: report.doc_arena_bytes,
        doc_resident_bytes: report.doc_resident_bytes,
        doc_intern_bytes: report.doc_intern_bytes,
        doc_slack_bytes: report.doc_slack_bytes,
        doc_scratch_bytes: report.doc_scratch_bytes,
        doc_path_cache_bytes: report.doc_path_cache_bytes,
        idx_tree_bytes: report.idx_tree_bytes,
        idx_slack_bytes: report.idx_slack_bytes,
        pubsub_barrier_holds: node.pubsub_barrier_holds_cell.get(),
        pubsub_reserved_skips: node.pubsub_reserved_skips_cell.get(),
        db_keys,
        db_expires,
    }
}

impl NodeInfo {
    /// Assemble this cell's state from validated boot configuration before accepting
    /// connections. A refused cache reservation publishes no node or config. The
    /// client registry is minted here with its one admission, returned beside the
    /// node for the plane that accepts this cell's connections; a node built with
    /// no plane drops it. `hasher` is the node's key hasher, its keyspace's: the
    /// path cache keys under its own derivation of it (ADR-0239 D2.2).
    pub fn try_new(
        config: ConfigStore,
        hasher: inf_foundation::KeyHasher,
    ) -> Result<(Self, ClientAdmission), std::collections::TryReserveError> {
        #[cfg(feature = "doc")]
        let path_cache = inf_doc::ProgramCache::try_new(config.path_cache_capacity(), hasher)?;
        // A build without documents keeps no table a client fills by path (L11).
        #[cfg(not(feature = "doc"))]
        let _ = hasher;
        let (clients, admission) = ClientRegistry::with_admission();
        let node = Self {
            state: NodeState { config: RefCell::new(config), clients, ..NodeState::default() },
            cache_boot: crate::cache_boot::CacheBootReadiness::Standalone,
            boot_arrival: RefCell::new(None),
            #[cfg(feature = "doc")]
            path_cache: RefCell::new(path_cache),
        };
        Ok((node, admission))
    }

    /// A node under the fixed test secret, beside a keyspace of
    /// `StoreConfig::default()`'s (ADR-0239 D2.2): fixtures and bare harnesses.
    pub fn try_default() -> Result<(Self, ClientAdmission), std::collections::TryReserveError> {
        Self::try_new(ConfigStore::default(), inf_foundation::KeyHasher::default())
    }

    /// Installs the boot reader and holds this cell's arrival, which only
    /// the build of the node's plane completes, once every owner of the
    /// cell exists; a refused build drops it, failing the group, so no peer
    /// arms its listener (ADR-0149 D1). The non-cloneable permit makes the
    /// cache reservation precede readiness (ADR-0146).
    pub fn into_boot_group(mut self, permit: crate::CacheBootPermit) -> Rc<Self> {
        self.cache_boot = permit.reader();
        self.boot_arrival = RefCell::new(Some(permit));
        Rc::new(self)
    }

    /// The arrival this node owes its boot group, taken once, by
    /// `ServerPlane::new` before its build. Completing it takes plane
    /// start's witness, so a take anywhere else can only drop it, failing
    /// the group (ADR-0149 D1).
    pub(crate) fn take_boot_arrival(&self) -> Option<crate::CacheBootPermit> {
        self.boot_arrival.take()
    }

    /// Publish this cell's memory gauges to the node board and return the
    /// node-wide fold — `None` without a board (bare harness): the caller
    /// renders cell scope and labels it (M3-S25 fix).
    pub(crate) fn publish_and_total_memory(
        &self,
        gauges: crate::control::MemoryGauges,
    ) -> Option<crate::control::MemoryGauges> {
        let board = self.memory_board.borrow();
        let board = board.as_ref()?;
        board.slot(self.cell.get()).publish(gauges);
        Some(board.totals())
    }

    /// Publish this cell's `everysec` mark to the node board as a wall
    /// instant (ADR-0263 D3).
    pub(crate) fn publish_everysec_mark(&self, mark: crate::durable::EverysecMark) {
        if let Some(board) = self.memory_board.borrow().as_ref() {
            let oldest_unix_ms = mark.oldest.map(|since| wall_ms(self, since));
            board.slot(self.cell.get()).publish_everysec(oldest_unix_ms, mark.age_ms_max);
        }
    }

    /// The node's `everysec` ages at `now`; both 0 on a node with no board.
    pub(crate) fn everysec_ages(&self, now: Nanos) -> crate::control::EverysecAges {
        let board = self.memory_board.borrow();
        board.as_ref().map(|board| board.everysec_ages(wall_ms(self, now))).unwrap_or_default()
    }

    /// Add the document pools that are owned once per cell rather than once
    /// per namespace/store. Called only by tooling/INFO after the keyspace
    /// report is assembled; never on the command hot path.
    #[cfg(feature = "doc")]
    pub(crate) fn add_cell_doc_memory(&self, report: &mut inf_store::MemoryReport) {
        report.doc_path_cache_bytes = self.path_cache.borrow().bytes() as u64;
        report.doc_scratch_bytes += self.json_parser.borrow().scratch_bytes() as u64
            + self.json_ingest_buf.borrow().capacity() as u64
            + self.doc_log.borrow().bytes() as u64;
    }

    /// Whether this node's path cache derived its key from `keyspace`, the
    /// keyspace's hasher, as the plane's build checks before any owner serves
    /// (ADR-0239 D2.3): the node and the keyspace are built by two call
    /// sites, so their agreement is checked where they meet.
    #[cfg(feature = "doc")]
    pub(crate) fn check_path_cache_key(
        &self,
        keyspace: inf_foundation::KeyHasher,
    ) -> Result<(), PathCacheKeyMismatch> {
        let cache = self.path_cache.borrow().key_identity();
        let keyspace = keyspace.derive(inf_doc::DOC_PATH_CACHE_DOMAIN).identity();
        if cache == keyspace { Ok(()) } else { Err(PathCacheKeyMismatch { cache, keyspace }) }
    }
}

/// Namespace route selected for one connection. The third state is the
/// fail-closed form of `--conn-default-ns`: an operator required a named
/// namespace, but the catalog cannot currently resolve it.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum ConnNamespace {
    Default,
    Named(inf_store::NsId),
    RequiredUnavailable,
}

impl ConnNamespace {
    #[inline]
    pub fn named(self) -> Option<inf_store::NsId> {
        match self {
            ConnNamespace::Named(ns) => Some(ns),
            ConnNamespace::Default | ConnNamespace::RequiredUnavailable => None,
        }
    }

    #[inline]
    pub fn unavailable(self) -> bool {
        self == ConnNamespace::RequiredUnavailable
    }
}

/// Per-connection execution state (protocol negotiated via `HELLO`,
/// database selected via `SELECT` — M1-S08, subscriptions via
/// `(P)SUBSCRIBE` — M1-S10).
#[derive(Debug)]
pub struct ConnCx {
    pub proto: Protocol,
    pub id: u64,
    /// Selected default namespace (`SELECT 0..15`); 0 unless SELECTed.
    pub db: u16,
    /// Selected namespace route. The ordinary memory path is `Default`;
    /// `RequiredUnavailable` refuses data instead of silently using db0.
    pub ns: ConnNamespace,
    /// The channels and glob patterns subscribed to, one bounded set
    /// ordered by name (ADR-0248 D8). Empty, it holds no heap, so a
    /// connection that subscribes to nothing pays one pointer's test.
    pub subscriptions: crate::pubsub::Subscriptions,
    /// Shared node stats for `INFO` (zeroed default outside a node).
    pub node: Rc<NodeInfo>,
    /// Set by `QUIT`: reply `+OK`, then the plane closes the connection after
    /// flushing. Interior-mutable so a `&ConnCx` handler can request it.
    pub close_requested: Cell<bool>,
    /// The execution was composed by a plane program (a move leg, a
    /// fabric `Apply` carrying the program mark) — never a client
    /// connection. `INTERNAL` rows execute only under it (ADR-0115).
    pub program: bool,
    /// The fabric-origin mark a client's remote apply executes under on
    /// its owner: `JSON.GET`'s whole form opens a stream through it
    /// (ADR-0229 D5). Unmarked for every connection and every program.
    pub stream: StreamOrigin,
}

/// [`ConnCx::stream`]: unmarked, its default, but on an owner executing a
/// client's remote apply.
#[derive(Debug, Default)]
pub struct StreamOrigin {
    #[cfg(feature = "doc")]
    pub(crate) mark: Option<Rc<crate::plane::StreamMark>>,
}

impl ConnCx {
    /// Mirrors db and subscription counts into the cell's client registry
    /// (F-L15-09) — called where they change, so `CLIENT LIST` from any
    /// connection reads tracked state; an update, so an id whose row
    /// left the registry gains none. `program` contexts (fabric legs) are
    /// never clients.
    pub(crate) fn publish_client_state(&self) {
        if self.program {
            return;
        }
        let sub = u32::try_from(self.subscriptions.names(pubsub::SubKind::Channel).len())
            .unwrap_or(u32::MAX);
        let psub = u32::try_from(self.subscriptions.names(pubsub::SubKind::Pattern).len())
            .unwrap_or(u32::MAX);
        self.node.clients.borrow_mut().note_conn_state(self.id, self.db, sub, psub);
    }
}

impl ConnCx {
    /// Standalone connection state for embedded command harnesses. Production
    /// connections share their plane's already constructed NodeInfo.
    pub fn try_default() -> Result<ConnCx, std::collections::TryReserveError> {
        let (node, admission) = NodeInfo::try_default()?;
        // Id 1's row, as a connection's at admission: no plane key, the
        // placeholder address, created at 0.
        admission.register(1, None, "0.0.0.0:0".to_string(), 0);
        let node = Rc::new(node);
        Ok(ConnCx {
            proto: Protocol::Resp2,
            id: 1,
            db: 0,
            ns: ConnNamespace::Default,
            subscriptions: pubsub::Subscriptions::default(),
            node,
            close_requested: Cell::new(false),
            program: false,
            stream: StreamOrigin::default(),
        })
    }
}

/// Argument-vector view: the parser's borrowed [`ArgvRef`] on the fast path,
/// plain owned slices on the queued/remote paths. Monomorphized per caller —
/// the owned path previously re-encoded to RESP and re-parsed per command,
/// which the M0-E8 cross-cell profile flagged exactly as the reserved note
/// predicted (allocator + `format!` machinery outweighing store work).
pub trait Argv {
    fn arg(&self, i: usize) -> &[u8];
    fn len(&self) -> usize;
    fn is_empty(&self) -> bool {
        self.len() == 0
    }
    /// The first key with its hash, if the batch these came in made it.
    fn hashed_key(&self) -> Option<HashedKey<'_>> {
        None
    }
}

impl Argv for ArgvRef<'_> {
    #[inline]
    fn arg(&self, i: usize) -> &[u8] {
        ArgvRef::arg(self, i)
    }

    #[inline]
    fn len(&self) -> usize {
        ArgvRef::len(self)
    }
}

impl Argv for [&[u8]] {
    #[inline]
    fn arg(&self, i: usize) -> &[u8] {
        self[i]
    }

    #[inline]
    fn len(&self) -> usize {
        <[&[u8]]>::len(self)
    }
}

/// Owned slices with their first key's hash, or none.
struct KeyedSlices<'a> {
    argv: &'a [&'a [u8]],
    first: Option<HashedKey<'a>>,
}

impl Argv for KeyedSlices<'_> {
    #[inline]
    fn arg(&self, i: usize) -> &[u8] {
        self.argv[i]
    }

    #[inline]
    fn len(&self) -> usize {
        self.argv.len()
    }

    #[inline]
    fn hashed_key(&self) -> Option<HashedKey<'_>> {
        self.first
    }
}

/// Commands that can recover or inspect a connection whose configured
/// default namespace was unavailable at accept time. No command in this set
/// reads or mutates the implicit numbered database.
pub(crate) fn unavailable_default_allows(id: CommandId) -> bool {
    matches!(
        id,
        CommandId::Ping
            | CommandId::Echo
            | CommandId::Hello
            | CommandId::Quit
            | CommandId::Command
            | CommandId::Client
            | CommandId::Config
            | CommandId::Info
            | CommandId::Select
            | CommandId::InfNs
    )
}

/// Executes one parsed command against the cell's keyspace, appending the
/// reply to `out`. `now` is injected (L7) — same clock the store's TTLs
/// live on. Keyspace-level commands (SELECT, FLUSHALL, cross-db COPY,
/// INF.NS, INFO, CONFIG) dispatch here; everything else runs against the
/// connection's selected database.
/// `GET` and `SET` look their key up by the hash that comes with `argv`,
/// where one does; every other command hashes its own.
#[allow(clippy::wildcard_enum_match_arm, reason = "ADR-0143: column handler")]
pub fn execute(
    argv: &(impl Argv + ?Sized),
    ks: &mut Keyspace,
    cx: &mut ConnCx,
    now: Nanos,
    out: &mut ReplyBuf,
) {
    let Some(meta) = lookup(argv.arg(0)) else {
        let mut w = RespWriter::new(out, cx.proto);
        return unknown_command(argv, &mut w);
    };
    // ADR-0115: a fabric-program primitive is unknown to every client —
    // decided at lookup, before arity, as Redis decides internal commands.
    if meta.flags.contains(CmdFlags::INTERNAL) && !cx.program {
        let mut w = RespWriter::new(out, cx.proto);
        return unknown_command(argv, &mut w);
    }
    if !arity_ok(meta, argv.len()) {
        let mut w = RespWriter::new(out, cx.proto);
        return arity_error(meta.name, &mut w);
    }
    if cx.ns.unavailable() && !unavailable_default_allows(meta.id) {
        let mut w = RespWriter::new(out, cx.proto);
        return w
            .error("ERR configured default namespace is unavailable; use SELECT or INF.NS USE");
    }
    // M1-S07 OOM gate: DENYOOM commands enter through metadata, never
    // per-handler checks (kernel rule). The first test is one branch on a
    // cached flag; only genuine pressure pays the inline eviction
    // escalation, and `noeviction`/unfreeable pressure answers the
    // Redis-exact OOM error. A connection on a named memory namespace
    // with its own MAXMEMORY consults that namespace's flag *instead of*
    // the global one (M4-S27, ADR-0068 D4) — the match dispatches on
    // `cx.ns`, state this path already resolved, so the numbered-DB arm
    // executes the M1 instructions unchanged (A/B: .artifacts/m4/s27/).
    if meta.flags.contains(CmdFlags::DENYOOM) {
        let refused = match cx.ns.named() {
            Some(ns) => match ks.ns_free_for_write(ns, now) {
                Some(verdict) => verdict.is_err(),
                None => ks.over_limit() && ks.free_for_write(now).is_err(),
            },
            None => ks.over_limit() && ks.free_for_write(now).is_err(),
        };
        if refused {
            let mut w = RespWriter::new(out, cx.proto);
            return w.error("OOM command not allowed when used memory > 'maxmemory'.");
        }
    }
    // M1-S10: a RESP2 subscriber may only run the subscribe family + PING
    // (Redis `processCommand` order: after the OOM gate). RESP3 lifts this.
    if pubsub::subscriber_restricted(cx) && !pubsub::allowed_in_subscriber_mode(meta.id) {
        let sub = (argv.len() > 1).then(|| argv.arg(1));
        let mut w = RespWriter::new(out, cx.proto);
        return pubsub::restricted_error(meta.id, meta.name, sub, &mut w);
    }
    match meta.id {
        // ---- keyspace-level commands (M1-E3/E4) ----
        CommandId::Select => {
            let mut w = RespWriter::new(out, cx.proto);
            select(argv, ks, cx, &mut w);
        }
        CommandId::Flushall => {
            let mut w = RespWriter::new(out, cx.proto);
            // A durable flush is not built: refuse (ADR-0015).
            if ks.ns_iter().any(|s| s.mode == inf_store::NsMode::Durable) {
                return w.error("ERR FLUSHALL on a node with durable namespaces is not supported");
            }
            flush(argv, ks, None, now, &mut w);
        }
        CommandId::Flushdb => {
            let db = cx.db;
            let mut w = RespWriter::new(out, cx.proto);
            if cx.ns.named().is_some() {
                return w.error("ERR FLUSHDB on a named namespace is not supported");
            }
            flush(argv, ks, Some(db), now, &mut w);
        }
        CommandId::Copy => {
            let db = cx.db;
            let mut w = RespWriter::new(out, cx.proto);
            if cx.ns.named().is_some() {
                return w.error("ERR COPY within a named namespace is not supported");
            }
            copy(argv, ks, db, now, &mut w);
        }
        CommandId::Info => {
            let mut w = RespWriter::new(out, cx.proto);
            admin::info(argv, ks, &cx.node, now, &mut w);
        }
        CommandId::Config => {
            let mut w = RespWriter::new(out, cx.proto);
            admin::config(argv, ks, &cx.node, &mut w);
        }
        CommandId::InfNs => {
            let node = Rc::clone(&cx.node);
            let mut w = RespWriter::new(out, cx.proto);
            admin::inf_ns(argv, ks, cx, &node, &mut w);
        }
        // ---- pub/sub (M1-S10): conn-state ops here; registries, delivery,
        // and fan-out are plane state, so inside a node the plane intercepts
        // these before `execute` and this path is the planeless fallback
        // (compat candidate, embedded) — the single-connection view, which
        // is byte-exact Redis behavior for one client on one server.
        CommandId::Subscribe | CommandId::Psubscribe => {
            let kind = if meta.id == CommandId::Subscribe {
                pubsub::SubKind::Channel
            } else {
                pubsub::SubKind::Pattern
            };
            let names: Vec<&[u8]> = (1..argv.len()).map(|i| argv.arg(i)).collect();
            let held_on = pubsub::HeldOn::ContextAlone;
            if let Err(refusal) = pubsub::apply_subscribe(&names, kind, held_on, cx, out) {
                RespWriter::new(out, cx.proto).error(refusal.render());
            }
        }
        CommandId::Unsubscribe | CommandId::Punsubscribe => {
            let kind = if meta.id == CommandId::Unsubscribe {
                pubsub::SubKind::Channel
            } else {
                pubsub::SubKind::Pattern
            };
            let names: Vec<&[u8]> = (1..argv.len()).map(|i| argv.arg(i)).collect();
            pubsub::apply_unsubscribe(pubsub::Ends::whole(&names), kind, cx, out);
        }
        CommandId::Publish => pubsub::publish_fallback(argv.arg(1), argv.arg(2), cx, out),
        CommandId::Pubsub => {
            let args: Vec<&[u8]> = (1..argv.len()).map(|i| argv.arg(i)).collect();
            pubsub::pubsub_fallback(&args, cx, out);
        }
        _ => {
            if let Some(id) = cx.ns.named() {
                // Tiered namespaces are plane-resident (M4-S26): their
                // command path needs the reactor (cold-read suspension,
                // WAL staging), so the planeless fallback refuses rather
                // than silently serving the empty CellStore shell — for
                // a command that addresses the keyspace. A connection-
                // level command (`HELLO`, `PING`, `CLIENT`, … —
                // `KeyspaceScope::None`, ADR-0108) touches no store and
                // executes here whatever the binding: review of
                // 2026-08-30, the batch-8 residual — `HELLO` on a
                // tiered-bound connection answered this refusal.
                if ks.is_tiered(id)
                    && inf_wire::keyspace_scope(meta, (argv.len() > 1).then(|| argv.arg(1)))
                        != inf_wire::KeyspaceScope::None
                {
                    let mut w = RespWriter::new(out, cx.proto);
                    return w.error("ERR tiered namespaces require the server plane (M4-S26)");
                }
                // Named-namespace path (M2-S08): resolve by id — the
                // registry is authoritative, so a namespace dropped after
                // `INF.NS USE` answers a typed error, never a ghost store.
                let Some(mut store) = ks.ns_store_mut(id) else {
                    let mut w = RespWriter::new(out, cx.proto);
                    return w.error("ERR the selected namespace was dropped (INF.NS USE again)");
                };
                execute_db(meta, argv, &mut store, cx, now, out);
            } else {
                let db = usize::from(cx.db);
                execute_db(meta, argv, &mut ks.db_mut(db), cx, now, out);
            }
        }
    }
    // Mutations refresh the cached pressure flags: the global half is a no-op
    // without a limit, and the per-namespace half walks every named store on
    // every write.
    if meta.flags.contains(CmdFlags::WRITE) {
        ks.refresh_pressure();
    }
}

/// Executes one command against the selected database's store (the M0-S15
/// body, unchanged in shape — keyspace-level commands never reach here).
fn execute_db(
    meta: &'static inf_wire::CommandMeta,
    argv: &(impl Argv + ?Sized),
    store: &mut StoreMut<'_>,
    cx: &mut ConnCx,
    now: Nanos,
    out: &mut ReplyBuf,
) {
    let mut w = RespWriter::new(out, cx.proto);
    match meta.id {
        // Checkpoint operator surface (M2-S20): on a node the plane
        // intercepts these before `execute` (they speak to the control
        // handle); this is the planeless fallback (compat candidate,
        // embedded) — the documented no-durable-plane error.
        CommandId::InfCkpt | CommandId::Bgsave | CommandId::Lastsave => {
            w.error("ERR checkpointing requires a durable node (no data dir)");
        }
        CommandId::Ping => {
            if argv.len() > 2 {
                w.error("ERR wrong number of arguments for 'ping' command");
            } else if pubsub::subscriber_restricted(cx) {
                // RESP2 subscriber mode: `[pong, <arg|"">]` (Redis shape).
                let arg = (argv.len() == 2).then(|| argv.arg(1));
                pubsub::subscriber_ping(arg, cx.proto, out);
            } else if argv.len() == 2 {
                w.bulk(argv.arg(1));
            } else {
                w.simple("PONG");
            }
        }
        CommandId::Echo => w.bulk(argv.arg(1)),
        CommandId::Hello => admin::hello(argv, cx, out),
        // QUIT: acknowledge, then ask the plane to close after the reply
        // flushes (Redis `quitCommand`). Allowed in RESP2 subscriber mode.
        CommandId::Quit => {
            w.simple("OK");
            cx.close_requested.set(true);
        }
        CommandId::Get => match store.get_str_hashed(first_key(argv, store), now) {
            // Planted-bug canary (F-L19-04, `scripts/sim-canaries.sh`):
            // one byte appended to every value. The shared-store replay
            // cannot see it; the simulator's independent model must.
            #[cfg(inf_canary_reply_lie)]
            Ok(Some(value)) => w.bulk(&[value, b"!"].concat()),
            #[cfg(not(inf_canary_reply_lie))]
            Ok(Some(value)) => w.bulk(value),
            Ok(None) => w.null(),
            Err(e) => op_error(e, &mut w),
        },
        CommandId::Set => set(argv, store, &cx.node, now, &mut w),
        CommandId::Setnx => {
            let opts = SetOptions { cond: SetCond::IfAbsent, ..Default::default() };
            match store.set(argv.arg(1), argv.arg(2), opts, now) {
                Ok(SetOutcome::Applied { .. }) => w.int(1),
                Ok(SetOutcome::Skipped { .. }) => w.int(0),
                Err(e) => op_error(e, &mut w),
            }
        }
        CommandId::Setex | CommandId::Psetex => {
            let ms = if meta.id == CommandId::Setex { 1000 } else { 1 };
            let unit = ExpireUnit { ms, absolute: false };
            let at = match set_expire_deadline(&cx.node, now, argv.arg(2), unit) {
                Ok(at) => at,
                Err(message) => return w.error(&message(&meta.name.to_ascii_lowercase())),
            };
            let opts = SetOptions { expire: SetExpire::from(at), ..Default::default() };
            match store.set(argv.arg(1), argv.arg(3), opts, now) {
                Ok(_) => w.simple("OK"),
                Err(e) => op_error(e, &mut w),
            }
        }
        CommandId::Getset => {
            let opts = SetOptions { get_old: true, ..Default::default() };
            match store.set(argv.arg(1), argv.arg(2), opts, now) {
                Ok(SetOutcome::Applied { old } | SetOutcome::Skipped { old }) => match old {
                    Some(value) => w.bulk(&value),
                    None => w.null(),
                },
                Err(e) => op_error(e, &mut w),
            }
        }
        CommandId::Getdel => match store.getdel(argv.arg(1), now) {
            Some(value) => w.bulk(&value),
            // The store answers `None` for both missing keys and
            // non-string records (ADR-0037 D6); the command layer owns
            // the split (M3-S11 matrix) — the second probe rides the
            // cold miss path only.
            None if store.exists(argv.arg(1), now) => op_error(OpError::WrongType, &mut w),
            None => w.null(),
        },
        CommandId::Getex => getex(argv, store, &cx.node, now, &mut w),
        CommandId::Del | CommandId::Unlink => {
            w.int(store.del_keys((1..argv.len()).map(|i| argv.arg(i)), now));
        }
        CommandId::Exists | CommandId::Touch => {
            let mut found = 0;
            for i in 1..argv.len() {
                found += i64::from(store.exists(argv.arg(i), now));
            }
            w.int(found);
        }
        CommandId::Type => match store.type_of(argv.arg(1), now) {
            // An out-of-line string is a string to the client (M4-S17) —
            // storage placement is never wire-visible.
            Some(inf_store::TypeTag::String | inf_store::TypeTag::StringExtent) => {
                w.simple("string")
            }
            // RedisJSON's module type name; S11 oracle-pins + allowlists it
            // in the generic-command interaction matrix.
            Some(inf_store::TypeTag::JsonDoc) => w.simple("ReJSON-RL"),
            None => w.simple("none"),
        },
        CommandId::Incr => incr(store, argv.arg(1), 1, now, &mut w),
        CommandId::Decr => incr(store, argv.arg(1), -1, now, &mut w),
        CommandId::IncrBy => {
            let Ok(delta) = parse_i64(argv.arg(2)) else {
                return w.error("ERR value is not an integer or out of range");
            };
            incr(store, argv.arg(1), delta, now, &mut w);
        }
        CommandId::DecrBy => {
            let Ok(delta) = parse_i64(argv.arg(2)) else {
                return w.error("ERR value is not an integer or out of range");
            };
            let Some(delta) = delta.checked_neg() else {
                return w.error("ERR decrement would overflow");
            };
            incr(store, argv.arg(1), delta, now, &mut w);
        }
        CommandId::IncrByFloat => {
            let Some(delta) = parse_f64(argv.arg(2)) else {
                return w.error("ERR value is not a valid float");
            };
            match store.incr_by_float(argv.arg(1), delta, now) {
                Ok(text) => w.bulk(&text),
                Err(e) => op_error(e, &mut w),
            }
        }
        CommandId::Append => match store.append(argv.arg(1), argv.arg(2), now) {
            Ok(len) => w.int(len as i64),
            Err(e) => op_error(e, &mut w),
        },
        CommandId::Strlen => match store.strlen(argv.arg(1), now) {
            Ok(len) => w.int(len as i64),
            Err(e) => op_error(e, &mut w),
        },
        // ---- M1-S01 · string family ----
        CommandId::Mget => {
            let keys: Vec<&[u8]> = (1..argv.len()).map(|i| argv.arg(i)).collect();
            w.array_header(keys.len());
            store.get_many(&keys, now, |_, value| match value {
                Some(v) => w.bulk(v),
                None => w.null(),
            });
        }
        CommandId::Mset => mset(argv, store, now, &mut w),
        CommandId::Msetnx => msetnx(argv, store, now, &mut w),
        CommandId::Getrange | CommandId::Substr => {
            let (Ok(start), Ok(end)) = (parse_i64(argv.arg(2)), parse_i64(argv.arg(3))) else {
                return w.error("ERR value is not an integer or out of range");
            };
            match store.get_range(argv.arg(1), start, end, now) {
                Ok(slice) => w.bulk(slice),
                Err(e) => op_error(e, &mut w),
            }
        }
        CommandId::Setrange => {
            let Ok(offset) = parse_i64(argv.arg(2)) else {
                return w.error("ERR value is not an integer or out of range");
            };
            if offset < 0 {
                return w.error("ERR offset is out of range");
            }
            match store.set_range(argv.arg(1), offset as usize, argv.arg(3), now) {
                Ok(len) => w.int(len as i64),
                Err(e) => op_error(e, &mut w),
            }
        }
        // ---- M1-S02 · key management ----
        CommandId::Rename => match store.rename(argv.arg(1), argv.arg(2), now) {
            Ok(true) => w.simple("OK"),
            Ok(false) => w.error("ERR no such key"),
            Err(e) => op_error(e, &mut w),
        },
        CommandId::Renamenx => {
            if !store.exists(argv.arg(1), now) {
                return w.error("ERR no such key");
            }
            // Same key answers `:0` before the store is touched (Redis
            // `renameGenericCommand`; RENAME's same-key case is `+OK`).
            if argv.arg(1) == argv.arg(2) || store.exists(argv.arg(2), now) {
                return w.int(0);
            }
            match store.rename(argv.arg(1), argv.arg(2), now) {
                Ok(true) => w.int(1),
                Ok(false) => w.error("ERR no such key"),
                Err(e) => op_error(e, &mut w),
            }
        }
        CommandId::Dbsize => w.int(store.len() as i64),
        CommandId::Keys => keys(argv.arg(1), store, now, cx.proto, out),
        CommandId::Randomkey => {
            let roll = next_rand(&cx.node);
            match store.random_key(roll, now) {
                Some(key) => w.bulk(&key),
                None => w.null(),
            }
        }
        CommandId::Scan => scan(argv, store, now, cx.proto, out),
        CommandId::Object => object(argv, store, &cx.node, now, &mut w),
        CommandId::Debug => admin::debug(argv, store, now, &mut w),
        // ---- M1-S03 · expiry completion + introspection ----
        CommandId::Expire | CommandId::Pexpire => {
            let unit_ms = if meta.id == CommandId::Expire { 1000 } else { 1 };
            expire(argv, store, now, Deadline::Relative { unit_ms }, meta.name, &cx.node, &mut w);
        }
        CommandId::Expireat | CommandId::Pexpireat => {
            let unit_ms = if meta.id == CommandId::Expireat { 1000 } else { 1 };
            expire(
                argv,
                store,
                now,
                Deadline::AbsoluteUnix { unit_ms },
                meta.name,
                &cx.node,
                &mut w,
            );
        }
        CommandId::Ttl | CommandId::Pttl => {
            let value = match store.ttl(argv.arg(1), now) {
                Ttl::Missing => -2,
                Ttl::NoExpiry => -1,
                // Redis rounds TTL to the nearest second ((ms + 500) / 1000).
                Ttl::Ms(ms) => {
                    if meta.id == CommandId::Ttl {
                        ((ms + 500) / 1000) as i64
                    } else {
                        ms as i64
                    }
                }
            };
            w.int(value);
        }
        CommandId::Expiretime | CommandId::Pexpiretime => {
            let value = match store.expire_at(argv.arg(1), now) {
                Ttl::Missing => -2,
                Ttl::NoExpiry => -1,
                Ttl::Ms(at_internal_ms) => {
                    let unix_ms = unix_from_internal_ms(&cx.node, at_internal_ms);
                    if meta.id == CommandId::Expiretime { unix_ms / 1000 } else { unix_ms }
                }
            };
            w.int(value);
        }
        CommandId::Persist => {
            let removed = store.expire(argv.arg(1), None, ExpireCond::Always, now);
            w.int(i64::from(removed));
        }
        CommandId::Command => admin::command_introspection(argv, &mut w),
        CommandId::Client => admin::client(argv, cx, now, out),
        CommandId::Lolwut => w.bulk(b"InfinityDB ver. 0.1.0-alpha.0\n"),
        // ---- internal fabric-program ops ----
        CommandId::InfTake | CommandId::InfPeek => {
            if argv.len() == 2 {
                inf_take_peek(argv, store, meta.id == CommandId::InfTake, now, &mut w);
            } else {
                inf_move_snapshot(argv, store, meta.id, &cx.node, now, &mut w);
            }
        }
        CommandId::InfPut => inf_move_put(argv, store, &cx.node, now, &mut w),
        // ---- `JSON.*` document family (ADR-0239) ----
        CommandId::JsonSet
        | CommandId::JsonGet
        | CommandId::JsonMget
        | CommandId::JsonDel
        | CommandId::JsonForget
        | CommandId::JsonType
        | CommandId::JsonNumIncrBy
        | CommandId::JsonNumMultBy
        | CommandId::JsonStrAppend
        | CommandId::JsonStrLen
        | CommandId::JsonToggle
        | CommandId::JsonClear
        | CommandId::JsonArrAppend
        | CommandId::JsonArrInsert
        | CommandId::JsonArrIndex
        | CommandId::JsonArrLen
        | CommandId::JsonArrPop
        | CommandId::JsonArrTrim
        | CommandId::JsonObjKeys
        | CommandId::JsonObjLen
        | CommandId::JsonMerge
        | CommandId::JsonDebug => {
            #[cfg(feature = "doc")]
            crate::json::execute_json(meta.id, argv, store, cx, now, &mut w);
            // Slim builds carry no document code (L11): the registry rows
            // exist, the capability does not — unknown-command is the
            // honest answer.
            #[cfg(not(feature = "doc"))]
            unknown_command(argv, &mut w);
        }
        CommandId::Select
        | CommandId::Flushdb
        | CommandId::Flushall
        | CommandId::Copy
        | CommandId::Info
        | CommandId::Config
        | CommandId::InfNs
        | CommandId::Subscribe
        | CommandId::Unsubscribe
        | CommandId::Psubscribe
        | CommandId::Punsubscribe
        | CommandId::Publish
        | CommandId::Pubsub => {
            unreachable!("keyspace-level and pub/sub commands dispatch in execute()")
        }
    }
}

/// Executes a command from owned argument slices — the queued-behind-async
/// and remote-`Apply` paths — through the same [`Argv`]-generic body as the
/// fast path. Arguments arriving here were already parsed under the
/// originating connection's `ParserLimits`; the store enforces its own
/// record bounds, so no protocol-side recheck is needed.
pub fn execute_slices(
    argv: &[&[u8]],
    ks: &mut Keyspace,
    cx: &mut ConnCx,
    now: Nanos,
    out: &mut ReplyBuf,
) {
    execute_keyed_slices(argv, None, ks, cx, now, out);
}

/// [`execute_slices`], with the first key's hash if the caller's batch computed
/// it.
#[inline]
pub(crate) fn execute_keyed_slices(
    argv: &[&[u8]],
    first: Option<HashedKey<'_>>,
    ks: &mut Keyspace,
    cx: &mut ConnCx,
    now: Nanos,
    out: &mut ReplyBuf,
) {
    debug_assert!(!argv.is_empty(), "empty argv is a caller bug");
    execute(&KeyedSlices { argv, first }, ks, cx, now, out);
}

/// A command's first key with its hash: the batch's pair, or one made here.
#[inline]
fn first_key<'k>(argv: &'k (impl Argv + ?Sized), store: &StoreMut<'_>) -> HashedKey<'k> {
    let (key, first) = (argv.arg(1), argv.hashed_key());
    debug_assert!(first.is_none_or(|first| first.key() == key), "the batch's key is another's");
    first.unwrap_or_else(|| store.hashed(key))
}

// ---- wall clock (M1-S03) -----------------------------------------------------

/// Current wall-clock milliseconds (Unix epoch) through the injected anchor.
pub(crate) fn wall_ms(node: &NodeInfo, now: Nanos) -> u64 {
    let (internal_anchor, unix_anchor) = node.wall_anchor.get();
    now.as_millis().saturating_sub(internal_anchor).saturating_add(unix_anchor)
}

/// The store deadline for a Unix-epoch instant (ADR-0111 A1): an instant
/// before the internal clock's origin is expired at every reading of the
/// clock, its first millisecond included, and instants past the store's
/// u40-ms bound saturate to it. Every instant Redis represents in i64 ms
/// lands somewhere on the internal clock — this never refuses.
fn absolute_deadline(node: &NodeInfo, unix_ms: i64) -> InternalDeadline {
    let (internal_anchor, unix_anchor) = node.wall_anchor.get();
    let clamp = |v: u64| i64::try_from(v).unwrap_or(i64::MAX);
    let internal =
        unix_ms.saturating_sub(clamp(unix_anchor)).saturating_add(clamp(internal_anchor));
    InternalDeadline::from_internal_ms(internal)
}

/// The store deadline `ttl_ms` after `now` (ADR-0111). Redis refuses only
/// when the Unix-ms sum overflows `i64` (`expire.c`: `when > LLONG_MAX -
/// basetime`); a negative TTL is already expired (delete on apply) and a
/// far-future one saturates to the store bound.
fn relative_deadline(node: &NodeInfo, now: Nanos, ttl_ms: i64) -> Option<InternalDeadline> {
    let base = i64::try_from(wall_ms(node, now)).unwrap_or(i64::MAX);
    ttl_ms.checked_add(base)?;
    let now_ms = i64::try_from(now.as_millis()).unwrap_or(i64::MAX);
    Some(InternalDeadline::from_internal_ms(now_ms.saturating_add(ttl_ms)))
}

/// Unix-epoch milliseconds for an internal deadline (EXPIRETIME family).
fn unix_from_internal_ms(node: &NodeInfo, internal_ms: u64) -> i64 {
    let (internal_anchor, unix_anchor) = node.wall_anchor.get();
    internal_ms as i64 - internal_anchor as i64 + unix_anchor as i64
}

/// SplitMix64 step over the node's injected RNG state (L7: the seed is
/// injected; the stream is deterministic).
pub(crate) fn next_rand(node: &NodeInfo) -> u64 {
    let s = node.rng_state.get().wrapping_add(0x9E37_79B9_7F4A_7C15);
    node.rng_state.set(s);
    let mut z = s;
    z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    z ^ (z >> 31)
}

// ---- SET ---------------------------------------------------------------------

fn set(
    argv: &(impl Argv + ?Sized),
    store: &mut StoreMut<'_>,
    node: &NodeInfo,
    now: Nanos,
    w: &mut RespWriter<'_>,
) {
    let mut opts = SetOptions::default();
    let mut expire: Option<(&[u8], ExpireUnit)> = None;
    let mut i = 3;
    // Redis `parseExtendedStringArgumentsOrReply`: an option conflicts
    // only with a *different* one of its family (`NX XX`, `EX … PX …`,
    // `EX … KEEPTTL`); a repeat is accepted, the last value wins
    // (batch 52, review of 2026-08-30 — `NX NX` and `EX 1 EX 2` were
    // syntax errors here, oracle-pinned otherwise).
    while i < argv.len() {
        let opt = argv.arg(i);
        if opt.eq_ignore_ascii_case(b"NX") || opt.eq_ignore_ascii_case(b"XX") {
            let cond = if opt.eq_ignore_ascii_case(b"NX") {
                SetCond::IfAbsent
            } else {
                SetCond::IfPresent
            };
            if opts.cond != SetCond::Always && opts.cond != cond {
                return w.error("ERR syntax error");
            }
            opts.cond = cond;
        } else if opt.eq_ignore_ascii_case(b"GET") {
            opts.get_old = true;
        } else if opt.eq_ignore_ascii_case(b"KEEPTTL") {
            if expire.is_some() {
                return w.error("ERR syntax error");
            }
            opts.expire = SetExpire::Keep;
        } else if let Some(unit) = expire_option(opt) {
            if opts.expire == SetExpire::Keep
                || expire.is_some_and(|(_, prev)| prev != unit)
                || i + 1 >= argv.len()
            {
                return w.error("ERR syntax error");
            }
            expire = Some((argv.arg(i + 1), unit));
            i += 1;
        } else {
            return w.error("ERR syntax error");
        }
        i += 1;
    }
    // Syntax first, the value after (Redis's order), before any write.
    if let Some((raw, unit)) = expire {
        match set_expire_deadline(node, now, raw, unit) {
            Ok(at) => opts.expire = SetExpire::from(at),
            Err(message) => return w.error(&message("set")),
        }
    }
    match store.set_hashed(first_key(argv, store), argv.arg(2), opts, now) {
        Ok(outcome) => {
            let (applied, old) = match outcome {
                SetOutcome::Applied { old } => (true, old),
                SetOutcome::Skipped { old } => (false, old),
            };
            if opts.get_old {
                match old {
                    Some(value) => w.bulk(&value),
                    None => w.null(),
                }
            } else if applied {
                w.simple("OK");
            } else {
                w.null();
            }
        }
        Err(e) => op_error(e, w),
    }
}

// ---- GETEX -------------------------------------------------------------------

fn getex(
    argv: &(impl Argv + ?Sized),
    store: &mut StoreMut<'_>,
    node: &NodeInfo,
    now: Nanos,
    w: &mut RespWriter<'_>,
) {
    let mut update = TtlUpdate::Keep;
    let mut expire: Option<(&[u8], ExpireUnit)> = None;
    let mut i = 2;
    // The same family rule as SET: `PERSIST PERSIST` and `EX 1 EX 2`
    // are accepted, `EX … PERSIST` and `EX … PX …` are syntax errors.
    while i < argv.len() {
        let opt = argv.arg(i);
        if opt.eq_ignore_ascii_case(b"PERSIST") {
            if expire.is_some() {
                return w.error("ERR syntax error");
            }
            update = TtlUpdate::Persist;
        } else if let Some(unit) = expire_option(opt) {
            if matches!(update, TtlUpdate::Persist)
                || expire.is_some_and(|(_, prev)| prev != unit)
                || i + 1 >= argv.len()
            {
                return w.error("ERR syntax error");
            }
            expire = Some((argv.arg(i + 1), unit));
            i += 1;
        } else {
            return w.error("ERR syntax error");
        }
        i += 1;
    }
    if let Some((raw, unit)) = expire {
        match set_expire_deadline(node, now, raw, unit) {
            Ok(at) => update = TtlUpdate::from(at),
            // Redis reads the value after its lookup: a missing key
            // answers nil and a document WRONGTYPE whatever the value
            // says (oracle-pinned). The probe is on the error path only.
            Err(message) => {
                return match store.type_of(argv.arg(1), now) {
                    None => w.null(),
                    Some(inf_store::TypeTag::JsonDoc) => op_error(OpError::WrongType, w),
                    Some(_) => w.error(&message("getex")),
                };
            }
        }
    }
    match store.get_ex(argv.arg(1), update, now) {
        Some(value) => w.bulk(&value),
        // Missing vs non-string: the command layer owns the split
        // (ADR-0037 D6 / M3-S11 matrix) — second probe on the cold path.
        None if store.exists(argv.arg(1), now) => op_error(OpError::WrongType, w),
        None => w.null(),
    }
}

// ---- MSET / MSETNX -----------------------------------------------------------

/// Bounds pre-pass for the multi-pair writes (review of 2026-08-30, H2 /
/// F-L13-06, F-L17-11, ADR-0098): every pair validates before any pair
/// applies — Redis's MSET is atomic, and the durable emission gate needs
/// an error reply to imply zero mutation. The store's own `check_bounds`
/// stays as the per-write invariant; this is the command-shape gate.
fn pairs_within_bounds(argv: &(impl Argv + ?Sized)) -> bool {
    let mut i = 1;
    while i < argv.len() {
        if argv.arg(i).len() > MAX_KEY_LEN || argv.arg(i + 1).len() > MAX_VAL_LEN {
            return false;
        }
        i += 2;
    }
    true
}

fn mset(argv: &(impl Argv + ?Sized), store: &mut StoreMut<'_>, now: Nanos, w: &mut RespWriter<'_>) {
    if argv.len().is_multiple_of(2) {
        return arity_error("MSET", w);
    }
    if !pairs_within_bounds(argv) {
        return op_error(OpError::TooLarge, w);
    }
    let mut i = 1;
    while i < argv.len() {
        // Deterministic stand-in for arena OOM after a prefix applied —
        // with bounds pre-validated, the only remaining mid-way failure
        // (review of 2026-08-30, H2 — the staged-prefix crash-matrix row).
        if i > 1 && inf_foundation::fault::fire(crate::fault::MSET_MIDWAY_OOM) {
            return op_error(OpError::OutOfMemory, w);
        }
        // Single-cell MSET is atomic by single-threadedness; an OOM
        // mid-way surfaces as the error, and the durable emission gate
        // stages the applied prefix despite it (ADR-0098 — recovery
        // replays the live store, never a silent rollback).
        if let Err(e) = store.set(argv.arg(i), argv.arg(i + 1), SetOptions::default(), now) {
            return op_error(e, w);
        }
        i += 2;
    }
    w.simple("OK");
}

fn msetnx(
    argv: &(impl Argv + ?Sized),
    store: &mut StoreMut<'_>,
    now: Nanos,
    w: &mut RespWriter<'_>,
) {
    if argv.len().is_multiple_of(2) {
        return arity_error("MSETNX", w);
    }
    // Bounds are command validity (like arity), so they precede the NX
    // existence gate (ADR-0098).
    if !pairs_within_bounds(argv) {
        return op_error(OpError::TooLarge, w);
    }
    let mut i = 1;
    while i < argv.len() {
        if store.exists(argv.arg(i), now) {
            return w.int(0);
        }
        i += 2;
    }
    let mut i = 1;
    while i < argv.len() {
        // Same mid-way stand-in as `mset` (one point, both apply loops).
        if i > 1 && inf_foundation::fault::fire(crate::fault::MSET_MIDWAY_OOM) {
            return op_error(OpError::OutOfMemory, w);
        }
        if let Err(e) = store.set(argv.arg(i), argv.arg(i + 1), SetOptions::default(), now) {
            return op_error(e, w);
        }
        i += 2;
    }
    w.int(1);
}

// ---- COPY ----------------------------------------------------------------------

/// `COPY src dst [DB n] [REPLACE]` — cross-db is real with namespaces v1
/// (M1-S08); the source database is the connection's selected db.
fn copy(
    argv: &(impl Argv + ?Sized),
    ks: &mut Keyspace,
    src_db: u16,
    now: Nanos,
    w: &mut RespWriter<'_>,
) {
    let mut replace = false;
    let mut dst_db = src_db;
    let mut i = 3;
    while i < argv.len() {
        let opt = argv.arg(i);
        if opt.eq_ignore_ascii_case(b"REPLACE") {
            replace = true;
        } else if opt.eq_ignore_ascii_case(b"DB") {
            if i + 1 >= argv.len() {
                return w.error("ERR syntax error");
            }
            match parse_i64(argv.arg(i + 1)) {
                Ok(n) if (0..i64::from(DATABASES)).contains(&n) => dst_db = n as u16,
                Ok(_) => return w.error("ERR DB index is out of range"),
                Err(()) => return w.error("ERR value is not an integer or out of range"),
            }
            i += 1;
        } else {
            return w.error("ERR syntax error");
        }
        i += 1;
    }
    // Same key is only an error within one database (Redis: cross-db
    // self-copy is legal).
    if argv.arg(1) == argv.arg(2) && src_db == dst_db {
        return w.error("ERR source and destination objects are the same");
    }
    let (src_db, dst_db) = (usize::from(src_db), usize::from(dst_db));
    match ks.copy_between(src_db, argv.arg(1), dst_db, argv.arg(2), replace, now) {
        Ok(CopyResult::Copied) => w.int(1),
        Ok(CopyResult::SourceMissing | CopyResult::DestinationExists) => w.int(0),
        Err(e) => op_error(e, w),
    }
}

/// `FLUSHDB` (the selected db) / `FLUSHALL` (every db) — this cell's slice.
fn flush(
    argv: &(impl Argv + ?Sized),
    ks: &mut Keyspace,
    db: Option<u16>,
    now: Nanos,
    w: &mut RespWriter<'_>,
) {
    for i in 1..argv.len() {
        let opt = argv.arg(i);
        if !opt.eq_ignore_ascii_case(b"ASYNC") && !opt.eq_ignore_ascii_case(b"SYNC") {
            return w.error("ERR syntax error");
        }
    }
    match db {
        Some(db) => ks.flush_ns(inf_store::NsId(u32::from(db)), now),
        None => ks.flush_all(now),
    }
    w.simple("OK");
}

// ---- KEYS / SCAN ---------------------------------------------------------------

fn keys(pattern: &[u8], store: &mut StoreMut<'_>, now: Nanos, proto: Protocol, out: &mut ReplyBuf) {
    // Bounded per-cell slice semantics arrive with the plane's scatter
    // (M1-S02); locally this is one full home-group sweep.
    let mut hits: Vec<Vec<u8>> = Vec::new();
    let mut cursor = 0u64;
    loop {
        cursor = store.scan(cursor, usize::MAX, now, |key| {
            if glob_match(pattern, key, false) {
                hits.push(key.to_vec());
            }
        });
        if cursor == 0 {
            break;
        }
    }
    let mut w = RespWriter::new(out, proto);
    w.array_header(hits.len());
    for key in &hits {
        w.bulk(key);
    }
}

fn scan(
    argv: &(impl Argv + ?Sized),
    store: &mut StoreMut<'_>,
    now: Nanos,
    proto: Protocol,
    out: &mut ReplyBuf,
) {
    let mut w = RespWriter::new(out, proto);
    let Some(cursor) = parse_cursor(argv.arg(1)) else {
        return w.error("ERR invalid cursor");
    };
    let mut pattern: Option<&[u8]> = None;
    let mut count: usize = 10;
    let mut type_filter: Option<&[u8]> = None;
    let mut i = 2;
    while i < argv.len() {
        let opt = argv.arg(i);
        if opt.eq_ignore_ascii_case(b"MATCH") && i + 1 < argv.len() {
            pattern = Some(argv.arg(i + 1));
            i += 2;
        } else if opt.eq_ignore_ascii_case(b"COUNT") && i + 1 < argv.len() {
            match parse_i64(argv.arg(i + 1)) {
                Ok(n) if n >= 1 => count = n as usize,
                Ok(_) => return w.error("ERR syntax error"),
                Err(()) => return w.error("ERR value is not an integer or out of range"),
            }
            i += 2;
        } else if opt.eq_ignore_ascii_case(b"TYPE") && i + 1 < argv.len() {
            type_filter = Some(argv.arg(i + 1));
            i += 2;
        } else {
            return w.error("ERR syntax error");
        }
    }
    // The TYPE filter compares its argument with `string` and reads no
    // record's type: `TYPE string` returns every key, documents included, and
    // any other type yields nothing (the cursor still advances — Redis shape).
    let type_excludes = type_filter.is_some_and(|t| !t.eq_ignore_ascii_case(b"string"));
    let mut hits: Vec<Vec<u8>> = Vec::new();
    let next = store.scan(cursor, count, now, |key| {
        if type_excludes {
            return;
        }
        if pattern.is_none_or(|p| glob_match(p, key, false)) {
            hits.push(key.to_vec());
        }
    });
    w.array_header(2);
    let mut cursor_text = [0u8; 20];
    w.bulk(fmt_u64(&mut cursor_text, next));
    w.array_header(hits.len());
    for key in &hits {
        w.bulk(key);
    }
}

/// SCAN cursors are decimal u64 (Redis `strtoull` shape). `pub` (hidden)
/// for the fuzz target only — command code stays the consumer.
#[doc(hidden)]
#[cfg_attr(
    not(test),
    deny(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        clippy::cast_possible_wrap,
        clippy::arithmetic_side_effects
    )
)]
pub fn parse_cursor(bytes: &[u8]) -> Option<u64> {
    if bytes.is_empty() || bytes.len() > 20 || !bytes.iter().all(u8::is_ascii_digit) {
        return None;
    }
    core::str::from_utf8(bytes).ok()?.parse().ok()
}

// ---- OBJECT --------------------------------------------------------------------

fn object(
    argv: &(impl Argv + ?Sized),
    store: &mut StoreMut<'_>,
    node: &NodeInfo,
    now: Nanos,
    w: &mut RespWriter<'_>,
) {
    let sub = argv.arg(1);
    if sub.eq_ignore_ascii_case(b"HELP") {
        w.array_header(2);
        w.bulk(b"OBJECT <subcommand> [<arg> [value] [opt] ...]. Subcommands are:");
        w.bulk(b"ENCODING <key> | REFCOUNT <key> | IDLETIME <key> | FREQ <key>");
        return;
    }
    let known = [&b"ENCODING"[..], b"REFCOUNT", b"IDLETIME", b"FREQ"]
        .iter()
        .any(|s| sub.eq_ignore_ascii_case(s));
    if !known || argv.len() != 3 {
        return object_subcommand_error(sub, w);
    }
    let key = argv.arg(2);
    // Missing key is a null reply, not an error (Redis 8, oracle-pinned).
    let Some((encoding, int_value)) = store.object_encoding(key, now) else {
        return w.null();
    };
    if sub.eq_ignore_ascii_case(b"ENCODING") {
        w.bulk(encoding.name().as_bytes());
    } else if sub.eq_ignore_ascii_case(b"REFCOUNT") {
        // Redis shared integers (0..10000) report INT_MAX.
        let shared = matches!(int_value, Some(v) if (0..10_000).contains(&v));
        w.int(if shared { 2_147_483_647 } else { 1 });
    } else if sub.eq_ignore_ascii_case(b"IDLETIME") {
        // No LRU clock yet (eviction engine is M1-E3) — honest zero,
        // recorded deviation.
        w.int(0);
    } else {
        // FREQ requires an LFU policy, exactly like Redis. The value is the
        // CMS Morris estimate (recorded deviation: Redis's log-counter
        // scale differs; both are opaque popularity scores).
        let lfu = node.config.borrow().get("maxmemory-policy").is_some_and(|p| p.contains("lfu"));
        if lfu {
            w.int(i64::from(store.object_freq(key, now).unwrap_or(0)));
        } else {
            w.error(
                "ERR An LFU maxmemory policy is not selected, access frequency not tracked. \
                     Please note that when switching between policies at runtime LRU and LFU data \
                     will take some time to adjust.",
            );
        }
    }
}

// Redis 8 unknown-subcommand format (oracle-pinned).
fn object_subcommand_error(sub: &[u8], w: &mut RespWriter<'_>) {
    w.error(&format!(
        "ERR unknown subcommand '{}'. Try OBJECT HELP.",
        String::from_utf8_lossy(sub)
    ));
}

// ---- SELECT --------------------------------------------------------------------

/// `SELECT 0..15` maps to the default namespaces (M1-S08). The selection
/// is connection state — the plane serializes it in pipeline order exactly
/// like HELLO's protocol switch (a conn-state barrier).
fn select(argv: &(impl Argv + ?Sized), ks: &mut Keyspace, cx: &mut ConnCx, w: &mut RespWriter<'_>) {
    match parse_i64(argv.arg(1)) {
        Ok(n) if (0..i64::from(DATABASES)).contains(&n) => {
            cx.db = n as u16;
            cx.ns = ConnNamespace::Default; // explicit escape from a required default
            // Materialize eagerly: a SELECTed db is about to be used.
            let _ = ks.db_mut(n as usize);
            cx.publish_client_state();
            w.simple("OK");
        }
        Ok(_) => w.error("ERR DB index is out of range"),
        Err(()) => w.error("ERR value is not an integer or out of range"),
    }
}

// ---- EXPIRE family -------------------------------------------------------------

/// How the third argument converts to an absolute internal deadline.
#[derive(Copy, Clone)]
enum Deadline {
    /// EXPIRE/PEXPIRE: `now + value × unit`.
    Relative { unit_ms: i64 },
    /// EXPIREAT/PEXPIREAT: Unix `value × unit` through the wall anchor.
    AbsoluteUnix { unit_ms: i64 },
}

fn expire(
    argv: &(impl Argv + ?Sized),
    store: &mut StoreMut<'_>,
    now: Nanos,
    deadline: Deadline,
    name: &str,
    node: &NodeInfo,
    w: &mut RespWriter<'_>,
) {
    let Ok(value) = parse_i64(argv.arg(2)) else {
        return w.error("ERR value is not an integer or out of range");
    };
    let (mut nx, mut xx, mut gt, mut lt) = (false, false, false, false);
    for i in 3..argv.len() {
        match argv.arg(i) {
            f if f.eq_ignore_ascii_case(b"NX") => nx = true,
            f if f.eq_ignore_ascii_case(b"XX") => xx = true,
            f if f.eq_ignore_ascii_case(b"GT") => gt = true,
            f if f.eq_ignore_ascii_case(b"LT") => lt = true,
            other => {
                return w
                    .error(&format!("ERR Unsupported option {}", String::from_utf8_lossy(other)));
            }
        }
    }
    if nx && (xx || gt || lt) {
        return w.error("ERR NX and XX, GT or LT options at the same time are not compatible");
    }
    if gt && lt {
        return w.error("ERR GT and LT options at the same time are not compatible");
    }
    // XX composes with GT/LT (the store cond is single-valued; an XX
    // pre-check on the TTL state reproduces the conjunction exactly).
    if xx && !matches!(store.ttl(argv.arg(1), now), Ttl::Ms(_)) {
        return w.int(0);
    }
    let cond = if nx {
        ExpireCond::IfNoExpiry
    } else if gt {
        ExpireCond::IfGreater
    } else if lt {
        ExpireCond::IfLess
    } else {
        ExpireCond::Always
    };
    // Redis's arithmetic (`expire.c`): seconds must fit i64 ms, a relative
    // TTL must not overflow when the wall clock is added; nothing else
    // refuses — negatives delete on apply, the far future saturates.
    let at = match deadline {
        Deadline::Relative { unit_ms } => {
            value.checked_mul(unit_ms).and_then(|ms| relative_deadline(node, now, ms))
        }
        Deadline::AbsoluteUnix { unit_ms } => {
            value.checked_mul(unit_ms).map(|unix| absolute_deadline(node, unix))
        }
    };
    let Some(at) = at else {
        return w
            .error(&format!("ERR invalid expire time in '{}' command", name.to_ascii_lowercase()));
    };
    let applied = store.expire(argv.arg(1), Some(at), cond, now);
    w.int(i64::from(applied));
}

// ---- INCR family ----------------------------------------------------------------

fn incr(store: &mut StoreMut<'_>, key: &[u8], delta: i64, now: Nanos, w: &mut RespWriter<'_>) {
    match store.incr_by(key, delta, now) {
        Ok(value) => w.int(value),
        Err(e) => op_error(e, w),
    }
}

// ---- INF.TAKE / INF.PEEK (fabric-program primitives) ------------------------------

/// `INF.TAKE key` → `[value, pttl_ms]` removing the key; `INF.PEEK` reads
/// without removal. `pttl_ms = -1` ⇒ no TTL. Missing key ⇒ null array.
/// Atomic at the owning cell by single-threadedness — the cross-cell
/// RENAME/COPY program rides these (M1-S02).
fn inf_take_peek(
    argv: &(impl Argv + ?Sized),
    store: &mut StoreMut<'_>,
    take: bool,
    now: Nanos,
    w: &mut RespWriter<'_>,
) {
    let key = argv.arg(1);
    let pttl: i64 = match store.ttl(key, now) {
        Ttl::Missing => return w.null_array(),
        Ttl::NoExpiry => -1,
        Ttl::Ms(ms) => ms as i64,
    };
    w.array_header(2);
    if take {
        match store.getdel(key, now) {
            Some(value) => w.bulk(&value),
            None => w.null(), // unreachable: resolved above at the same `now`
        }
    } else {
        match store.get(key, now) {
            Some(value) => w.bulk(value),
            None => w.null(),
        }
    }
    w.int(pttl);
}

/// ADR-0110: the move snapshot and cleanup compare bytes plus an absolute
/// deadline. No store borrow or record identity survives a fabric hop.
#[allow(clippy::wildcard_enum_match_arm, reason = "ADR-0143: column handler")]
fn inf_move_snapshot(
    argv: &(impl Argv + ?Sized),
    store: &mut StoreMut<'_>,
    command: CommandId,
    node: &NodeInfo,
    now: Nanos,
    w: &mut RespWriter<'_>,
) {
    let expected = match command {
        CommandId::InfPeek
            if (argv.len() == 3
                || (argv.len() == 4 && argv.arg(3).eq_ignore_ascii_case(b"NOSTATS")))
                && argv.arg(2).eq_ignore_ascii_case(b"ABS") =>
        {
            None
        }
        CommandId::InfTake if argv.len() == 5 && argv.arg(2).eq_ignore_ascii_case(b"IF") => {
            match parse_i64(argv.arg(4)) {
                Ok(deadline) if deadline >= -1 => Some(deadline),
                _ => return w.error("ERR invalid move snapshot deadline"),
            }
        }
        _ => return w.error("ERR syntax error"),
    };
    let key = argv.arg(1);
    let deadline = match store.expire_at(key, now) {
        Ttl::Missing => return if expected.is_some() { w.int(0) } else { w.null_array() },
        Ttl::NoExpiry => -1,
        Ttl::Ms(ms) => unix_from_internal_ms(node, ms),
    };
    let value = if expected.is_some() || argv.len() == 4 {
        store.peek_str(key, now)
    } else {
        store.get_str(key, now)
    };
    let value = match value {
        Ok(Some(value)) => value,
        Ok(None) => return if expected.is_some() { w.int(0) } else { w.null_array() },
        // A changed type is a mismatched cleanup, not permission to delete.
        Err(_) if expected.is_some() => return w.int(0),
        Err(error) => return op_error(error, w),
    };
    if let Some(expected) = expected {
        if deadline != expected || value != argv.arg(3) {
            return w.int(0);
        }
        // Comparison and removal share one owner execution and one `now`.
        let removed = store.del(key, now);
        debug_assert!(removed, "snapshot matched a live key at this same instant");
        return w.int(i64::from(removed));
    }
    w.array_header(2);
    w.bulk(value);
    w.int(deadline);
}

/// `INF.PUT key value deadline [NX]` — the RENAME/RENAMENX destination leg
/// (ADR-0110 third amendment). A bounded put whose admission is RENAME's
/// (the registry row carries no DENYOOM; Redis admits both renames under
/// `maxmemory`), whose deadline is the snapshot's absolute Unix ms (`-1` =
/// none, saturating like every deadline — ADR-0111), and whose replies are
/// `SET`'s (`+OK`, null on a refused NX) so the program's parser is one.
/// The arena's own refusal (`OpError::OutOfMemory`) still answers OOM.
fn inf_move_put(
    argv: &(impl Argv + ?Sized),
    store: &mut StoreMut<'_>,
    node: &NodeInfo,
    now: Nanos,
    w: &mut RespWriter<'_>,
) {
    let cond = match argv.len() {
        4 => SetCond::Always,
        5 if argv.arg(4).eq_ignore_ascii_case(b"NX") => SetCond::IfAbsent,
        _ => return w.error("ERR syntax error"),
    };
    let expire = match parse_i64(argv.arg(3)) {
        Ok(-1) => SetExpire::Clear,
        Ok(unix_ms) if unix_ms > 0 => SetExpire::from(absolute_deadline(node, unix_ms)),
        _ => return w.error("ERR invalid move snapshot deadline"),
    };
    let opts = SetOptions { cond, expire, get_old: false };
    match store.set(argv.arg(1), argv.arg(2), opts, now) {
        Ok(SetOutcome::Applied { .. }) => w.simple("OK"),
        Ok(SetOutcome::Skipped { .. }) => w.null(),
        Err(e) => op_error(e, w),
    }
}

// ---- shared helpers ---------------------------------------------------------------

/// Longest command name echoed back (Redis: `%.128s` on the name).
const UNKNOWN_NAME_MAX: usize = 128;
/// Byte budget for the whole argument tail (Redis: arguments are appended
/// while the tail is under 128 bytes, each truncated to what is left).
const UNKNOWN_ARGS_BUDGET: usize = 128;

// Format pinned byte-exact against Redis 8.0.5 by the compat harness:
// `'arg1' 'arg2' ` — space-separated, trailing space, no parentheses. The
// *bounds* are the oracle's too (`server.c`): without them 20 arguments of
// `max_frame_bytes` each build a ~20 MB reply per bogus command. Argument
// bytes go out raw (`error_bytes`) — they need not be UTF-8, and a lossy
// conversion would change the byte budget as well as the bytes. CR/LF
// inside them cannot break framing: `RespWriter` sanitizes the line
// (ADR-0097 — review finding C6, where these bytes forged a second reply).
/// The unknown-command reply for a client-typed `INTERNAL` row, refused
/// at the plane's dispatch funnels before any routing (ADR-0115).
pub(crate) fn unknown_command_reply(argv: &[&[u8]], proto: Protocol, out: &mut ReplyBuf) {
    unknown_command(argv, &mut RespWriter::new(out, proto));
}

fn unknown_command(argv: &(impl Argv + ?Sized), w: &mut RespWriter<'_>) {
    // One allocation, always: the message is bounded by its own two caps.
    let mut text = Vec::with_capacity(UNKNOWN_NAME_MAX + UNKNOWN_ARGS_BUDGET + 64);
    text.extend_from_slice(b"ERR unknown command '");
    let name = argv.arg(0);
    text.extend_from_slice(&name[..name.len().min(UNKNOWN_NAME_MAX)]);
    text.extend_from_slice(b"', with args beginning with: ");
    let mut spent = 0usize;
    for i in 1..argv.len() {
        if spent >= UNKNOWN_ARGS_BUDGET {
            break;
        }
        let arg = argv.arg(i);
        let take = arg.len().min(UNKNOWN_ARGS_BUDGET - spent);
        text.push(b'\'');
        text.extend_from_slice(&arg[..take]);
        text.extend_from_slice(b"' ");
        // The quotes and the separator count against the budget, as in the
        // oracle's `sdscatprintf(args, "'%.*s' ", ...)`.
        spent += take + 3;
    }
    w.error_bytes(&text);
}

pub(crate) fn arity_error(name: &str, w: &mut RespWriter<'_>) {
    w.error(&format!("ERR wrong number of arguments for '{}' command", name.to_ascii_lowercase()));
}

pub(crate) fn op_error(e: OpError, w: &mut RespWriter<'_>) {
    match e {
        OpError::NotInt => w.error("ERR value is not an integer or out of range"),
        OpError::Overflow => w.error("ERR increment or decrement would overflow"),
        OpError::NotFloat => w.error("ERR value is not a valid float"),
        OpError::NanOrInf => w.error("ERR increment would produce NaN or Infinity"),
        OpError::OutOfMemory => w.error("OOM command not allowed when used memory > 'maxmemory'."),
        OpError::TooLarge => w.error("ERR key or value exceeds InfinityDB M0 record bounds"),
        OpError::WrongType => {
            w.error("WRONGTYPE Operation against a key holding the wrong kind of value")
        }
        // M4-S21 (ADR-0063 D1): the DISKFULL extension class — no Redis
        // analog; first-word error class like OOM/NOSPACE. Byte shape
        // pinned by `diskfull_error_shapes`; the compat matrix documents
        // it as an extension. Reads, deletes, expiry, and in-place
        // updates never produce this — only new-tier-byte placements.
        OpError::DiskFull(inf_store::DiskFullCause::Budget { used, budget }) => w.error(&format!(
            "DISKFULL tiered namespace disk budget exhausted (used={used} budget={budget})"
        )),
        OpError::DiskFull(inf_store::DiskFullCause::Device) => {
            w.error("DISKFULL tier device out of space (ENOSPC)")
        }
        // The bracket refused before anything changed (ADR-0072 D7.1).
        OpError::IndexMaintenance(refusal) => w.error(index_refusal(refusal).render()),
    }
}

// A write's keys are argv entries besides its name, and the parser and the
// fabric each cap a request's argv: so no client's write set passes the
// store's cap, and `WriteSetKeys` never answers a client.
const _: () = assert!(
    inf_wire::ParserLimits::for_bulk_cap(0).max_args <= inf_store::limits::WRITE_SET_KEYS_MAX,
    "a client request's keys fit a bracket's write set"
);
const _: () = assert!(
    inf_fabric::MAX_APPLY_ARGS <= inf_store::limits::WRITE_SET_KEYS_MAX,
    "a remote leg's keys fit a bracket's write set"
);

/// An index bracket's refusal as its class (ADR-0139 A1.4, ADR-0172 D2):
/// the store names the cause, and every site renders the reply from here.
pub(crate) fn index_refusal(refusal: inf_store::IdxMaintRefusal) -> inf_wire::Refusal {
    use inf_store::IdxMaintRefusal;
    use inf_wire::{Domain, Refusal};
    match refusal {
        IdxMaintRefusal::EntryFlood => Refusal::LimitReached(Domain::Index),
        IdxMaintRefusal::WriteSetKeys => Refusal::LimitReached(Domain::Index),
        IdxMaintRefusal::ReserveMemory => Refusal::ResourceRefused(Domain::Index),
        IdxMaintRefusal::ReserveIds => Refusal::LimitReached(Domain::Index),
        IdxMaintRefusal::NoBracket => Refusal::LimitReached(Domain::IndexBracket),
        IdxMaintRefusal::RebuildWindowWalking => Refusal::CapacityBusy(Domain::Index),
        // The plant: the stopped window answers as the walking one, so its
        // client retries a write that cannot pass until a rebuild runs.
        IdxMaintRefusal::RebuildWindowStopped if cfg!(inf_canary_window_reply_unsplit) => {
            Refusal::CapacityBusy(Domain::Index)
        }
        IdxMaintRefusal::RebuildWindowStopped => Refusal::LimitReached(Domain::Index),
    }
}

/// A `SET`/`GETEX` expire option: its unit in ms and whether the value is
/// a Unix instant (`EXAT`/`PXAT`) or a TTL (`EX`/`PX`).
#[derive(Copy, Clone, PartialEq, Eq)]
pub(crate) struct ExpireUnit {
    ms: i64,
    absolute: bool,
}

pub(crate) fn expire_option(opt: &[u8]) -> Option<ExpireUnit> {
    if opt.eq_ignore_ascii_case(b"EX") {
        Some(ExpireUnit { ms: 1000, absolute: false })
    } else if opt.eq_ignore_ascii_case(b"PX") {
        Some(ExpireUnit { ms: 1, absolute: false })
    } else if opt.eq_ignore_ascii_case(b"EXAT") {
        Some(ExpireUnit { ms: 1000, absolute: true })
    } else if opt.eq_ignore_ascii_case(b"PXAT") {
        Some(ExpireUnit { ms: 1, absolute: true })
    } else {
        None
    }
}

/// The deadline of a `SET`/`SETEX`/`PSETEX`/`GETEX` expire value — Redis's
/// one gate (`getExpireMillisecondsOrReply`; review 2026-08-30, M1 /
/// F-L13-02, width ADR-0111): an integer, **> 0 for every option**,
/// seconds that fit i64 ms, and a relative sum that fits i64 Unix ms.
/// Every instant that passes is stored (saturating at the store bound);
/// a positive past `EXAT`/`PXAT` is born expired. `Err` carries the
/// message builder (the command name differs).
fn set_expire_deadline(
    node: &NodeInfo,
    now: Nanos,
    raw: &[u8],
    unit: ExpireUnit,
) -> Result<InternalDeadline, fn(&str) -> String> {
    let Ok(value) = parse_i64(raw) else {
        return Err(|_| "ERR value is not an integer or out of range".to_owned());
    };
    let at = if value <= 0 {
        None
    } else if unit.absolute {
        value.checked_mul(unit.ms).map(|unix| absolute_deadline(node, unix))
    } else {
        value.checked_mul(unit.ms).and_then(|ms| relative_deadline(node, now, ms))
    };
    at.ok_or(|name| format!("ERR invalid expire time in '{name}' command"))
}

/// Redis `string2ll`: optional sign, no leading zeros (and no `-0` —
/// oracle-pinned against Redis 8.0.5), no '+', i64 range.
pub(crate) fn parse_i64(bytes: &[u8]) -> Result<i64, ()> {
    if bytes.is_empty() || bytes.len() > 21 {
        return Err(());
    }
    let (neg, digits) = match bytes[0] {
        b'-' => (true, &bytes[1..]),
        _ => (false, bytes),
    };
    if digits.is_empty()
        || !digits.iter().all(u8::is_ascii_digit)
        || (digits[0] == b'0' && (digits.len() > 1 || neg))
    {
        return Err(());
    }
    let mut acc: i64 = 0;
    for &d in digits {
        acc = acc
            .checked_mul(10)
            .and_then(|a| {
                let v = i64::from(d - b'0');
                if neg { a.checked_sub(v) } else { a.checked_add(v) }
            })
            .ok_or(())?;
    }
    Ok(acc)
}

/// Redis `strtold`-shape float argument parse (INCRBYFLOAT delta): strict
/// full-string, no whitespace, NaN rejected.
fn parse_f64(bytes: &[u8]) -> Option<f64> {
    let s = core::str::from_utf8(bytes).ok()?;
    if s.is_empty() || s.starts_with(char::is_whitespace) || s.ends_with(char::is_whitespace) {
        return None;
    }
    let v: f64 = s.parse().ok()?;
    if v.is_nan() { None } else { Some(v) }
}

/// u64 → ASCII into a caller stack buffer (cursor formatting).
pub(crate) fn fmt_u64(buf: &mut [u8; 20], mut v: u64) -> &[u8] {
    let mut at = buf.len();
    loop {
        at -= 1;
        buf[at] = b'0' + (v % 10) as u8;
        v /= 10;
        if v == 0 {
            break;
        }
    }
    &buf[at..]
}

/// Plane hook (M1-S02 `DEBUG SLEEP`): when `argv` is a well-formed
/// `DEBUG SLEEP <seconds>`, the duration the executing cell should stall its
/// connection plane (fabric service continues — deadlock safety; recorded
/// deviation: Redis blocks the whole server).
pub fn stall_request(argv: &[&[u8]]) -> Option<Nanos> {
    if argv.len() != 3
        || !argv[0].eq_ignore_ascii_case(b"DEBUG")
        || !argv[1].eq_ignore_ascii_case(b"SLEEP")
    {
        return None;
    }
    let secs: f64 = core::str::from_utf8(argv[2]).ok()?.parse().ok()?;
    if !secs.is_finite() || secs <= 0.0 {
        return None;
    }
    Some(Nanos((secs * 1e9) as u64))
}

#[allow(clippy::disallowed_types, reason = "test-only: std containers in test code (ADR-0163 D2)")]
#[cfg(test)]
mod tests {
    use super::*;
    use inf_store::StoreConfig;
    use inf_wire::{ConnParser, Parsed, ParserLimits, ReplyStream};

    /// L5: every cell domain `used_memory` sums from `NodeState` is a
    /// `CellSum` row of the attribution domains the node-wide fold compares
    /// with RSS, the statement cache's included (ADR-0238 D5.5). Oracle: the
    /// attribution list, read by name. Red when a row is dropped from it.
    #[test]
    fn every_node_memory_domain_is_a_cell_sum_attribution_domain() {
        use inf_foundation::tripwire::{ATTRIBUTION_DOMAINS, Population};
        let names: Vec<&str> = NODE_MEMORY_DOMAINS.iter().map(|(name, _)| *name).collect();
        assert!(names.contains(&tw::QUERY_STATEMENT_CACHE_BYTES), "VACUOUS: {names:?}");
        for name in names {
            let row = ATTRIBUTION_DOMAINS.iter().find(|(domain, _)| *domain == name);
            let population = row.map(|(_, population)| *population);
            assert_eq!(population, Some(Population::CellSum), "{name}: no cell-sum domain row");
        }
    }

    /// `RejectClass::ALL` is every class once, in `INFO`'s order. Each class
    /// is noted its position in `ALL` plus one times, and the counters must
    /// read as the literal below, which names every field: a class missing
    /// from `ALL` leaves its field 0, one listed twice sums both its places,
    /// and two out of order swap their counts. A new class builds only once
    /// `Rejections::counter` names its field, and this test only once the
    /// literal does.
    #[test]
    fn reject_class_all_is_every_class_once() {
        let mut counts = QueryCounters::default();
        for (times, class) in (1_u64..).zip(RejectClass::ALL) {
            for _ in 0..times {
                counts.note_rejection(class);
            }
        }
        let want = Rejections {
            text: 1,
            no_access_path: 2,
            resolution: 3,
            cursor: 4,
            capacity: 5,
            leg: 6,
            internal: 7,
        };
        assert_eq!(counts.rejections, want, "ALL against the named counters");
        for (times, class) in (1_u64..).zip(RejectClass::ALL) {
            assert_eq!(counts.rejections(class), times, "{} read back", class.name());
        }
        let names: std::collections::BTreeSet<&str> =
            RejectClass::ALL.iter().map(|class| class.name()).collect();
        assert_eq!(names.len(), RejectClass::ALL.len(), "one INFO line a class: {names:?}");
    }

    /// M4-S21 (ADR-0063 D1): the `DISKFULL` extension error's wire
    /// shapes, byte-pinned — the compat register's shape source until
    /// command wiring makes the refusal reachable over TCP (the
    /// deviation the ledger records). Both RESP protocols render error
    /// lines identically.
    #[test]
    fn diskfull_error_shapes() {
        use inf_store::DiskFullCause;
        for proto in [inf_wire::Protocol::Resp2, inf_wire::Protocol::Resp3] {
            let mut out = ReplyStream::new(Vec::new());
            let mut w = RespWriter::new(out.open(), proto);
            op_error(
                OpError::DiskFull(DiskFullCause::Budget { used: 16_252_928, budget: 16_777_216 }),
                &mut w,
            );
            assert_eq!(
                out.as_bytes(),
                b"-DISKFULL tiered namespace disk budget exhausted (used=16252928 \
                  budget=16777216)\r\n"
                    .to_vec(),
                "{proto:?}"
            );
            let mut out = ReplyStream::new(Vec::new());
            let mut w = RespWriter::new(out.open(), proto);
            op_error(OpError::DiskFull(DiskFullCause::Device), &mut w);
            assert_eq!(
                out.as_bytes(),
                b"-DISKFULL tier device out of space (ENOSPC)\r\n".to_vec(),
                "{proto:?}"
            );
        }
    }

    fn run_at(cx: &mut ConnCx, store: &mut Keyspace, now: Nanos, parts: &[&[u8]]) -> Vec<u8> {
        let mut wire = format!("*{}\r\n", parts.len()).into_bytes();
        for p in parts {
            wire.extend_from_slice(format!("${}\r\n", p.len()).as_bytes());
            wire.extend_from_slice(p);
            wire.extend_from_slice(b"\r\n");
        }
        let mut parser = ConnParser::new(ParserLimits::default());
        let mut iter = parser.feed(&wire);
        let Some(Parsed::Command(argv)) = iter.next() else { panic!("one command") };
        let mut out = ReplyStream::new(Vec::new());
        execute(&argv, store, cx, now, out.open());
        out.into_vec()
    }

    fn run(cx: &mut ConnCx, store: &mut Keyspace, parts: &[&[u8]]) -> Vec<u8> {
        run_at(cx, store, Nanos(1), parts)
    }

    /// Batch 44 (review of 2026-08-30, F-L17-11 verified against ADR-0098
    /// D4): the durable emission gate stages on a non-error reply, so
    /// every write-class command must be all-or-nothing — an error reply
    /// implies zero mutation — unless it is in `stages_despite_error`.
    /// ADR-0098's "M5 checklist item" is mechanical here: every `WRITE`
    /// row of the registry needs at least one argv template (a new
    /// multi-key write with none fails this test by name), every command
    /// must produce at least one error reply across its templates, and
    /// after every error reply the keyspace digest is byte-identical.
    /// The pool covers the §5.5 blind spots (a 9-byte key, a 6-byte
    /// value), a 256-byte key and a `MAX_VAL_LEN + 1` value (the two
    /// bounds), an expiring key, a document, and an absent key; argv are
    /// slices (the queued/remote paths execute slices; the 16 MiB bulk
    /// exceeds the test parser's frame cap).
    #[test]
    fn an_error_reply_never_leaves_a_mutation_for_any_write_command() {
        use inf_wire::COMMANDS;

        let mut cx =
            ConnCx { program: true, ..ConnCx::try_default().expect("fixture cache allocation") };
        let mut store = Keyspace::new(
            StoreConfig::default(),
            &inf_foundation::bounded::CapCensus::new(inf_foundation::CellId(0)).0,
        );
        let big_key = vec![b'k'; MAX_KEY_LEN + 1];
        let big_val = vec![b'v'; MAX_VAL_LEN + 1];
        let pool: Vec<(&[u8], Vec<u8>)> = vec![
            (b"{k}", b"a".to_vec()),
            (b"{k9}", b"k9bytes__".to_vec()),
            (b"{ke}", b"e".to_vec()),
            (b"{kj}", b"j".to_vec()),
            (b"{km}", b"missing".to_vec()),
            (b"{bigk}", big_key),
            (b"{v}", b"v".to_vec()),
            (b"{v6}", b"sixval".to_vec()),
            (b"{bigv}", big_val),
            (b"{num}", b"5".to_vec()),
            (b"{bad}", b"notanumber".to_vec()),
            (b"{neg}", b"-1".to_vec()),
            (b"{huge}", b"99999999999999999999".to_vec()),
            (b"{json}", br#"{"a":1,"arr":[1,2],"s":"x","b":true}"#.to_vec()),
            (b"{badjson}", b"{bad".to_vec()),
            (b"{path}", b"$.arr".to_vec()),
            (b"{spath}", b"$.s".to_vec()),
            (b"{bpath}", b"$.b".to_vec()),
            (b"{badpath}", b"$[".to_vec()),
        ];
        let fill = |tok: &str| -> Vec<u8> {
            pool.iter()
                .find(|(t, _)| *t == tok.as_bytes())
                .map_or_else(|| tok.as_bytes().to_vec(), |(_, v)| v.clone())
        };
        let keys: Vec<Vec<u8>> = [b"a".as_slice(), b"k9bytes__", b"e", b"j", b"missing"]
            .iter()
            .map(|k| k.to_vec())
            .collect();
        let seed = |cx: &mut ConnCx, store: &mut Keyspace| {
            assert_eq!(run(cx, store, &[b"SET", b"a", b"old"]), b"+OK\r\n");
            assert_eq!(run(cx, store, &[b"SET", b"k9bytes__", b"sixval"]), b"+OK\r\n");
            assert_eq!(run(cx, store, &[b"SET", b"e", b"ev", b"PX", b"100000"]), b"+OK\r\n");
            #[cfg(feature = "doc")]
            assert_eq!(
                run(
                    cx,
                    store,
                    &[b"JSON.SET", b"j", b"$", br#"{"a":1,"arr":[1,2],"s":"x","b":true}"#]
                ),
                b"+OK\r\n"
            );
            run(cx, store, &[b"DEL", b"missing"]);
        };
        let digest = |cx: &mut ConnCx, store: &mut Keyspace| -> Vec<u8> {
            let mut d = run(cx, store, &[b"DBSIZE"]);
            for k in &keys {
                let ty = run(cx, store, &[b"TYPE", k]);
                d.extend_from_slice(&ty);
                d.extend_from_slice(&run(cx, store, &[b"PTTL", k]));
                if ty.starts_with(b"+string") {
                    d.extend_from_slice(&run(cx, store, &[b"GET", k]));
                } else if !ty.starts_with(b"+none") {
                    #[cfg(feature = "doc")]
                    d.extend_from_slice(&run(cx, store, &[b"JSON.GET", k]));
                }
            }
            d
        };

        // One template list per write-class command: valid shapes seed
        // the partial-apply paths, invalid ones drive the error replies.
        type T = &'static [&'static [&'static str]];
        let templates: &[(&str, T)] = &[
            (
                "SET",
                &[
                    &["{k}", "{v}"],
                    &["{k}", "{bigv}"],
                    &["{bigk}", "{v}"],
                    &["{k}", "{v}", "EX", "0"],
                    &["{k}", "{v}", "EX", "{bad}"],
                    &["{k}", "{v}", "NX", "XX"],
                    &["{k}", "{v}", "PX", "{huge}"],
                    &["{k}", "{v}", "GET", "EX", "{neg}"],
                    &["{kj}", "{v}", "GET"],
                ],
            ),
            ("SETNX", &[&["{km}", "{v}"], &["{k}", "{bigv}"], &["{bigk}", "{v}"], &["{k}"]]),
            (
                "SETEX",
                &[
                    &["{k}", "{num}", "{v}"],
                    &["{k}", "0", "{v}"],
                    &["{k}", "{bad}", "{v}"],
                    &["{k}", "{num}", "{bigv}"],
                    &["{bigk}", "{num}", "{v}"],
                ],
            ),
            (
                "PSETEX",
                &[
                    &["{k}", "{num}", "{v}"],
                    &["{k}", "{neg}", "{v}"],
                    &["{k}", "{huge}", "{v}"],
                    &["{k}", "{num}", "{bigv}"],
                ],
            ),
            (
                "GETSET",
                &[&["{k}", "{v}"], &["{kj}", "{v}"], &["{k}", "{bigv}"], &["{bigk}", "{v}"]],
            ),
            ("GETDEL", &[&["{k}"], &["{kj}"], &["{km}"], &["{k}", "{v}"]]),
            ("DEL", &[&["{k}", "{km}", "{k9}"], &["{bigk}"], &[]]),
            ("INCR", &[&["{k}"], &["{km}"], &["{kj}"], &["{bigk}"]]),
            ("DECR", &[&["{k}"], &["{kj}"], &["{k}", "{num}"]]),
            (
                "INCRBY",
                &[&["{k}", "{num}"], &["{k}", "{bad}"], &["{k}", "{huge}"], &["{kj}", "{num}"]],
            ),
            ("DECRBY", &[&["{k}", "{num}"], &["{k}", "{bad}"], &["{k9}", "{num}"]]),
            (
                "APPEND",
                &[&["{k}", "{v}"], &["{k}", "{bigv}"], &["{kj}", "{v}"], &["{bigk}", "{v}"]],
            ),
            (
                "EXPIRE",
                &[
                    &["{k}", "{num}"],
                    &["{k}", "{bad}"],
                    &["{k}", "{num}", "NX", "XX"],
                    &["{k}", "{num}", "BOGUS"],
                    &["{k}", "{huge}"],
                ],
            ),
            ("PEXPIRE", &[&["{k}", "{num}"], &["{k}", "{bad}"], &["{k}", "{num}", "GT", "LT"]]),
            ("PERSIST", &[&["{ke}"], &["{k}", "{v}"], &["{bigk}"]]),
            (
                "MSET",
                &[
                    &["{k}", "{v}", "{bigk}", "{v}"],
                    &["{k}", "{v}", "{k9}", "{bigv}"],
                    &["{k}", "{v}", "{k9}"],
                    &["{k}", "{v}", "{k9}", "{v6}"],
                ],
            ),
            (
                "MSETNX",
                &[
                    &["{km}", "{v}", "{bigk}", "{v}"],
                    &["{km}", "{v}", "{k}", "{bigv}"],
                    &["{km}", "{v}"],
                    &["{km}", "{v}", "{k9}"],
                ],
            ),
            (
                "SETRANGE",
                &[
                    &["{k}", "0", "{v}"],
                    &["{k}", "{neg}", "{v}"],
                    &["{k}", "{huge}", "{v}"],
                    &["{k}", "536870911", "{v}"],
                    &["{kj}", "0", "{v}"],
                    &["{k}", "1", "{bigv}"],
                ],
            ),
            (
                "GETEX",
                &[
                    &["{k}", "EX", "{num}"],
                    &["{k}", "EX", "0"],
                    &["{k}", "EX", "{bad}"],
                    &["{k}", "BOGUS"],
                    &["{kj}", "PERSIST"],
                    &["{k}", "PX", "{huge}"],
                ],
            ),
            (
                "INCRBYFLOAT",
                &[
                    &["{k}", "1.5"],
                    &["{k}", "{bad}"],
                    &["{k}", "inf"],
                    &["{kj}", "1"],
                    &["{k9}", "1e400"],
                ],
            ),
            (
                "RENAME",
                &[
                    &["{k}", "{k9}"],
                    &["{k}", "{bigk}"],
                    &["{km}", "{k}"],
                    &["{bigk}", "{k}"],
                    &["{k}"],
                ],
            ),
            (
                "RENAMENX",
                &[&["{k}", "{km}"], &["{k}", "{bigk}"], &["{km}", "{k}"], &["{k}", "{k9}"]],
            ),
            (
                "COPY",
                &[
                    &["{k}", "{km}"],
                    &["{k}", "{bigk}"],
                    &["{km}", "{k}"],
                    &["{k}", "{k9}"],
                    &["{k}", "{km}", "DB", "{bad}"],
                    &["{k}", "{km}", "DB", "99999"],
                    &["{k}", "{km}", "BOGUS"],
                ],
            ),
            ("UNLINK", &[&["{k9}", "{km}"], &["{bigk}"], &[]]),
            ("FLUSHDB", &[&["BOGUS"], &["ASYNC", "SYNC"]]),
            ("FLUSHALL", &[&["BOGUS"], &["ASYNC", "SYNC"]]),
            (
                "EXPIREAT",
                &[&["{k}", "{huge}"], &["{k}", "{bad}"], &["{k}", "{neg}"], &["{k}", "1", "BOGUS"]],
            ),
            ("PEXPIREAT", &[&["{k}", "{huge}"], &["{k}", "{bad}"], &["{k}", "{num}", "NX", "XX"]]),
            (
                "INF.TAKE",
                &[
                    &["{k}"],
                    &["{km}"],
                    &["{k}", "IF", "{bad}", "{bad}"],
                    &["{k}", "IF", "{v}", "{bad}"],
                    &["{bigk}"],
                ],
            ),
            (
                "INF.PUT",
                &[
                    &["{km}", "{v}", "-1"],
                    &["{km}", "{v}", "{bad}"],
                    &["{bigk}", "{v}", "-1"],
                    &["{km}", "{bigv}", "-1"],
                    &["{km}", "{v}", "-1", "BOGUS"],
                    &["{k}", "{v}", "-1", "NX"],
                ],
            ),
            (
                "JSON.SET",
                &[
                    &["{kj}", "$", "{json}"],
                    &["{kj}", "$", "{badjson}"],
                    &["{kj}", "{badpath}", "{json}"],
                    &["{kj}", "$.new", "{json}", "XX", "NX"],
                    &["{k}", "$", "{json}"],
                    &["{bigk}", "$", "{json}"],
                    &["{km}", "$.a", "{json}"],
                ],
            ),
            ("JSON.DEL", &[&["{kj}", "{path}"], &["{kj}", "{badpath}"], &["{k}"], &["{km}"]]),
            ("JSON.FORGET", &[&["{kj}", "{badpath}"], &["{k}", "$"], &["{km}", "$"]]),
            (
                "JSON.NUMINCRBY",
                &[
                    &["{kj}", "$.a", "{num}"],
                    &["{kj}", "$.a", "{bad}"],
                    &["{kj}", "{badpath}", "{num}"],
                    &["{k}", "$.a", "{num}"],
                    &["{kj}", "$.a", "1e400"],
                ],
            ),
            (
                "JSON.NUMMULTBY",
                &[
                    &["{kj}", "$.a", "{num}"],
                    &["{kj}", "$.a", "{bad}"],
                    &["{k}", "$.a", "{num}"],
                    &["{km}", "$.a", "{num}"],
                ],
            ),
            (
                "JSON.STRAPPEND",
                &[
                    &["{kj}", "{spath}", "\"y\""],
                    &["{kj}", "{spath}", "{badjson}"],
                    &["{kj}", "{spath}", "1"],
                    &["{kj}", "{badpath}", "\"y\""],
                    &["{k}", "{spath}", "\"y\""],
                ],
            ),
            (
                "JSON.TOGGLE",
                &[
                    &["{kj}", "{bpath}"],
                    &["{kj}", "{badpath}"],
                    &["{k}", "{bpath}"],
                    &["{km}", "{bpath}"],
                ],
            ),
            ("JSON.CLEAR", &[&["{kj}", "{path}"], &["{kj}", "{badpath}"], &["{k}"], &["{km}"]]),
            (
                "JSON.ARRAPPEND",
                &[
                    &["{kj}", "{path}", "3"],
                    &["{kj}", "{path}", "3", "{badjson}"],
                    &["{kj}", "{badpath}", "3"],
                    &["{k}", "{path}", "3"],
                    &["{kj}", "{path}"],
                ],
            ),
            (
                "JSON.ARRINSERT",
                &[
                    &["{kj}", "{path}", "0", "3"],
                    &["{kj}", "{path}", "0", "3", "{badjson}"],
                    &["{kj}", "{path}", "{bad}", "3"],
                    &["{kj}", "{path}", "99", "3"],
                    &["{k}", "{path}", "0", "3"],
                ],
            ),
            (
                "JSON.ARRPOP",
                &[
                    &["{kj}", "{path}"],
                    &["{kj}", "{path}", "{bad}"],
                    &["{kj}", "{badpath}"],
                    &["{k}"],
                    &["{kj}", "{path}", "99"],
                ],
            ),
            (
                "JSON.ARRTRIM",
                &[
                    &["{kj}", "{path}", "0", "0"],
                    &["{kj}", "{path}", "{bad}", "0"],
                    &["{kj}", "{badpath}", "0", "0"],
                    &["{k}", "{path}", "0", "0"],
                ],
            ),
            (
                "JSON.MERGE",
                &[
                    &["{kj}", "$", "{json}"],
                    &["{kj}", "$", "{badjson}"],
                    &["{kj}", "{badpath}", "{json}"],
                    &["{k}", "$", "{json}"],
                    &["{bigk}", "$", "{json}"],
                ],
            ),
        ];

        let mut cases = 0usize;
        let mut errors_seen = 0usize;
        let mut covered: Vec<&str> = Vec::new();
        for (name, shapes) in templates {
            let meta =
                lookup(name.as_bytes()).unwrap_or_else(|| panic!("{name} is not a registry row"));
            assert!(meta.flags.contains(CmdFlags::WRITE), "{name} is not a write-class row");
            #[cfg(not(feature = "doc"))]
            if name.starts_with("JSON.") {
                continue;
            }
            covered.push(name);
            let mut errors_for_this = 0usize;
            for shape in shapes.iter() {
                seed(&mut cx, &mut store);
                let before = digest(&mut cx, &mut store);
                let owned: Vec<Vec<u8>> = std::iter::once(name.as_bytes().to_vec())
                    .chain(shape.iter().map(|tok| fill(tok)))
                    .collect();
                let argv: Vec<&[u8]> = owned.iter().map(Vec::as_slice).collect();
                let mut reply = ReplyStream::new(Vec::new());
                let out = reply.open();
                execute(argv.as_slice(), &mut store, &mut cx, Nanos(1), out);
                cases += 1;
                assert!(!out.bytes().is_empty(), "{name} {shape:?} wrote no frame");
                if out.is_error() {
                    errors_seen += 1;
                    errors_for_this += 1;
                    let after = digest(&mut cx, &mut store);
                    assert_eq!(
                        after,
                        before,
                        "{name} {:?} replied {:?} and mutated the keyspace",
                        shape,
                        String::from_utf8_lossy(&out.bytes()[..out.bytes().len().min(80)])
                    );
                }
            }
            assert!(errors_for_this > 0, "{name}: no template produced an error reply");
        }
        // Every WRITE row is covered, or the M5 rule has an unchecked command.
        let uncovered: Vec<&str> = COMMANDS
            .iter()
            .filter(|m| m.flags.contains(CmdFlags::WRITE))
            .filter(|m| !covered.contains(&m.name))
            .filter(|m| cfg!(feature = "doc") || !m.name.starts_with("JSON."))
            .map(|m| m.name)
            .collect();
        assert!(uncovered.is_empty(), "write-class rows without a template: {uncovered:?}");
        eprintln!("{} write rows, {cases} cases, {errors_seen} error replies", covered.len());
        let minimum_cases = if cfg!(feature = "doc") { 150 } else { 128 };
        assert!(cases >= minimum_cases && errors_seen >= 80, "{cases} cases, {errors_seen} errors");
    }

    /// Every command writes at least one top-level frame (ADR-0190 D2): a
    /// reply opened past an earlier reply's bytes ends longer than it
    /// began, for every registry row, at its arity's shapes (none, exact,
    /// one over) and in both connection kinds. The origin refuses a
    /// zero-byte leg, so an arm that writes nothing would turn a command
    /// into a cross-cell refusal; this row names the arm instead.
    #[test]
    fn every_command_writes_at_least_one_frame() {
        use inf_wire::COMMANDS;

        const ARGS: [&[u8]; 8] = [b"k", b"1", b"v", b"0", b"x", b"2", b"y", b"3"];
        for meta in &COMMANDS {
            let exact = usize::from(meta.arity.unsigned_abs());
            for program in [false, true] {
                let mut cx = ConnCx { program, ..ConnCx::try_default().expect("fixture cache") };
                let mut store = Keyspace::new(
                    StoreConfig::default(),
                    &inf_foundation::bounded::CapCensus::new(inf_foundation::CellId(0)).0,
                );
                for argc in [1, exact, exact + 1] {
                    let argv: Vec<&[u8]> = std::iter::once(meta.name.as_bytes())
                        .chain(ARGS.iter().copied().cycle().take(argc.saturating_sub(1)))
                        .collect();
                    let mut buf = ReplyStream::new(Vec::new());
                    RespWriter::new(buf.open(), Protocol::Resp2).simple("earlier");
                    let out = buf.open();
                    execute(argv.as_slice(), &mut store, &mut cx, Nanos(1), out);
                    assert!(
                        !out.bytes().is_empty(),
                        "{} with {argc} args wrote no frame",
                        meta.name
                    );
                }
            }
        }
    }

    /// ADR-0098: on one cell's memory store an over-bound pair anywhere
    /// refuses the whole `MSET` with zero mutation, so an error reply implies
    /// nothing changed there (the premise the durable emission gate stands
    /// on). A cross-cell `MSET` skips the bounds pre-pass and a tiered `MSET`
    /// judges only its pairs' sizes first, then applies pair by pair; this
    /// test covers neither.
    #[test]
    fn mset_bounds_failure_applies_nothing() {
        let mut cx = ConnCx::try_default().expect("fixture cache allocation");
        let mut store = Keyspace::new(
            StoreConfig::default(),
            &inf_foundation::bounded::CapCensus::new(inf_foundation::CellId(0)).0,
        );
        assert_eq!(run(&mut cx, &mut store, &[b"SET", b"a", b"old"]), b"+OK\r\n");
        let long_key = vec![b'k'; 256];
        let reply = run(&mut cx, &mut store, &[b"MSET", b"a", b"new", &long_key, b"v"]);
        assert!(reply.starts_with(b"-ERR key or value exceeds"), "{reply:?}");
        assert_eq!(
            run(&mut cx, &mut store, &[b"GET", b"a"]),
            b"$3\r\nold\r\n",
            "an erroring MSET must apply none of its pairs"
        );
        // Over-bound value in the last pair, fresh first key: same
        // contract (slice argv — a 16 MiB bulk exceeds the test parser's
        // frame cap, and the queued/remote paths execute slices anyway).
        let big_val = vec![b'v'; MAX_VAL_LEN + 1];
        let argv: Vec<&[u8]> = vec![b"MSET", b"fresh", b"x", b"b", &big_val];
        let mut reply = ReplyStream::new(Vec::new());
        execute(argv.as_slice(), &mut store, &mut cx, Nanos(1), reply.open());
        let reply = reply.into_vec();
        assert!(reply.starts_with(b"-ERR key or value exceeds"), "{reply:?}");
        assert_eq!(run(&mut cx, &mut store, &[b"GET", b"fresh"]), b"$-1\r\n");
    }

    /// The MSETNX half of the same contract. Bounds are command validity
    /// (like arity), so they precede the NX existence gate.
    #[test]
    fn msetnx_bounds_failure_applies_nothing() {
        let mut cx = ConnCx::try_default().expect("fixture cache allocation");
        let mut store = Keyspace::new(
            StoreConfig::default(),
            &inf_foundation::bounded::CapCensus::new(inf_foundation::CellId(0)).0,
        );
        let long_key = vec![b'k'; 256];
        let reply = run(&mut cx, &mut store, &[b"MSETNX", b"fresh", b"v", &long_key, b"w"]);
        assert!(reply.starts_with(b"-ERR key or value exceeds"), "{reply:?}");
        assert_eq!(
            run(&mut cx, &mut store, &[b"GET", b"fresh"]),
            b"$-1\r\n",
            "an erroring MSETNX must apply none of its pairs"
        );
        // An existing key alongside an over-bound pair: validity first.
        assert_eq!(run(&mut cx, &mut store, &[b"SET", b"held", b"1"]), b"+OK\r\n");
        let reply = run(&mut cx, &mut store, &[b"MSETNX", b"held", b"2", &long_key, b"w"]);
        assert!(reply.starts_with(b"-ERR key or value exceeds"), "{reply:?}");
        assert_eq!(run(&mut cx, &mut store, &[b"GET", b"held"]), b"$1\r\n1\r\n");
    }

    /// C6 (review 2026-08-30, `F-L12-04` / `F-L00-25`): the unknown-command
    /// reply interpolates raw client bytes, so it is where a client's own
    /// argument can forge a *second* reply frame. Two contracts are pinned
    /// here, both read off **redis-server 8.0.5**:
    ///
    /// 1. **Framing** — the reply is exactly one RESP frame whatever the
    ///    argument bytes are (the sanitizer lives in `RespWriter`, so this
    ///    is the command layer's end of that contract).
    /// 2. **Bounds** — `server.c` truncates the name to 128 bytes and
    ///    appends arguments *while the tail is under 128 bytes*, each
    ///    truncated to the remaining budget. The old 20-argument cap had no
    ///    byte bound at all: 20 × 1 MiB of argument built a ~20 MB `String`
    ///    per bogus command.
    #[test]
    fn unknown_command_reply_is_bounded_and_framed_like_the_oracle() {
        let mut cx = ConnCx::try_default().expect("fixture cache allocation");
        let mut store = Keyspace::new(
            StoreConfig::default(),
            &inf_foundation::bounded::CapCensus::new(inf_foundation::CellId(0)).0,
        );
        // One frame: a terminating CRLF and no other CR or LF anywhere.
        let framed = |reply: &[u8]| -> bool {
            reply.ends_with(b"\r\n")
                && !reply[..reply.len() - 2].iter().any(|b| *b == b'\r' || *b == b'\n')
        };

        // Name truncated at 128 bytes (oracle: 300 N's -> 128 N's).
        let long_name = vec![b'N'; 300];
        let reply = run(&mut cx, &mut store, &[&long_name, b"x"]);
        let want = format!(
            "-ERR unknown command '{}', with args beginning with: 'x' \r\n",
            "N".repeat(128)
        );
        assert_eq!(reply, want.as_bytes(), "{}", String::from_utf8_lossy(&reply));

        // One long argument truncated to the 128-byte budget.
        let long_arg = vec![b'A'; 300];
        let reply = run(&mut cx, &mut store, &[b"NOSUCHCMD", &long_arg]);
        let want = format!(
            "-ERR unknown command 'NOSUCHCMD', with args beginning with: '{}' \r\n",
            "A".repeat(128)
        );
        assert_eq!(reply, want.as_bytes(), "{}", String::from_utf8_lossy(&reply));

        // The budget is spent across arguments: 'A*100' costs 103 bytes, so
        // the next argument gets 25 and the third is never reached.
        let a = vec![b'A'; 100];
        let b = vec![b'B'; 100];
        let c = vec![b'C'; 100];
        let reply = run(&mut cx, &mut store, &[b"NOSUCHCMD", &a, &b, &c]);
        let want = format!(
            "-ERR unknown command 'NOSUCHCMD', with args beginning with: '{}' '{}' \r\n",
            "A".repeat(100),
            "B".repeat(25)
        );
        assert_eq!(reply, want.as_bytes(), "{}", String::from_utf8_lossy(&reply));

        // Many short arguments stop at the same byte budget (oracle: a22).
        let args: Vec<Vec<u8>> = (0..30).map(|i| format!("a{i}").into_bytes()).collect();
        let mut parts: Vec<&[u8]> = vec![b"NOSUCHCMD"];
        parts.extend(args.iter().map(|a| a.as_slice()));
        let reply = run(&mut cx, &mut store, &parts);
        let mut tail = String::new();
        for i in 0..=22 {
            tail.push_str(&format!("'a{i}' "));
        }
        let want =
            format!("-ERR unknown command 'NOSUCHCMD', with args beginning with: {tail}\r\n");
        assert_eq!(reply, want.as_bytes(), "{}", String::from_utf8_lossy(&reply));

        // Framing: CR/LF in the name and in an argument stay inside one frame.
        let reply = run(&mut cx, &mut store, &[b"BAD\r\n+INJECTED", b"x"]);
        assert_eq!(
            reply,
            b"-ERR unknown command 'BAD  +INJECTED', with args beginning with: 'x' \r\n"
        );
        assert!(framed(&reply));
        let reply = run(&mut cx, &mut store, &[b"NOSUCHCMD", b"a\r\n$3\r\nfoo"]);
        assert_eq!(
            reply,
            b"-ERR unknown command 'NOSUCHCMD', with args beginning with: 'a  $3  foo' \r\n"
        );
        assert!(framed(&reply));

        // A name that is nothing but CR/LF collapses to spaces, and the
        // empty argument tail keeps the oracle's trailing space.
        let reply = run(&mut cx, &mut store, &[b"BAD\r\n"]);
        assert_eq!(reply, b"-ERR unknown command 'BAD  ', with args beginning with: \r\n");
        assert!(framed(&reply));
    }

    #[test]
    fn hello_switches_protocol_and_rejects_unknown_versions() {
        let mut cx = ConnCx::try_default().expect("fixture cache allocation");
        let mut store = Keyspace::new(
            StoreConfig::default(),
            &inf_foundation::bounded::CapCensus::new(inf_foundation::CellId(0)).0,
        );
        // RESP2 null is the bulk form.
        assert_eq!(run(&mut cx, &mut store, &[b"GET", b"missing"]), b"$-1\r\n");
        // Bad versions: NOPROTO, protocol unchanged.
        let reply = run(&mut cx, &mut store, &[b"HELLO", b"9"]);
        assert_eq!(reply, b"-NOPROTO unsupported protocol version\r\n");
        assert_eq!(cx.proto, Protocol::Resp2);
        let reply = run(&mut cx, &mut store, &[b"HELLO", b"abc"]);
        assert_eq!(reply, b"-NOPROTO unsupported protocol version\r\n");
        // HELLO 3 switches: the reply itself is a RESP3 map, and nulls
        // become the RESP3 `_` form afterwards.
        let reply = run(&mut cx, &mut store, &[b"HELLO", b"3"]);
        assert_eq!(cx.proto, Protocol::Resp3);
        assert!(reply.starts_with(b"%7\r\n"), "RESP3 map: {reply:?}");
        assert_eq!(run(&mut cx, &mut store, &[b"GET", b"missing"]), b"_\r\n");
        // And back down to RESP2.
        let reply = run(&mut cx, &mut store, &[b"HELLO", b"2"]);
        assert!(reply.starts_with(b"*14\r\n"), "RESP2 flat array: {reply:?}");
        assert_eq!(run(&mut cx, &mut store, &[b"GET", b"missing"]), b"$-1\r\n");
    }

    #[test]
    fn quit_replies_ok_and_requests_close() {
        let mut cx = ConnCx::try_default().expect("fixture cache allocation");
        let mut store = Keyspace::new(
            StoreConfig::default(),
            &inf_foundation::bounded::CapCensus::new(inf_foundation::CellId(0)).0,
        );
        assert_eq!(run(&mut cx, &mut store, &[b"QUIT"]), b"+OK\r\n");
        assert!(cx.close_requested.get(), "QUIT must request a connection close");
        // QUIT is allowed in RESP2 subscriber mode (Redis), unlike normal
        // commands, which get the subscriber-restriction error there.
        cx.subscriptions.hold_for_test(pubsub::SubKind::Channel, b"chan");
        cx.close_requested.set(false);
        assert_eq!(run(&mut cx, &mut store, &[b"QUIT"]), b"+OK\r\n");
        assert!(cx.close_requested.get());
    }

    /// Batch 46 (review of 2026-08-30, F-L13-03): Redis's
    /// `renameGenericCommand` answers the same-key case before it touches
    /// the store — `:0` for RENAMENX, `+OK` for RENAME.
    #[test]
    fn renamenx_onto_itself_answers_zero_like_redis() {
        let mut cx = ConnCx::try_default().expect("fixture cache allocation");
        let mut store = Keyspace::new(
            StoreConfig::default(),
            &inf_foundation::bounded::CapCensus::new(inf_foundation::CellId(0)).0,
        );
        assert_eq!(run(&mut cx, &mut store, &[b"SET", b"k", b"v"]), b"+OK\r\n");
        assert_eq!(run(&mut cx, &mut store, &[b"RENAMENX", b"k", b"k"]), b":0\r\n");
        assert_eq!(run(&mut cx, &mut store, &[b"RENAME", b"k", b"k"]), b"+OK\r\n");
        assert_eq!(run(&mut cx, &mut store, &[b"GET", b"k"]), b"$1\r\nv\r\n");
        assert_eq!(
            run(&mut cx, &mut store, &[b"RENAMENX", b"absent", b"absent"]),
            b"-ERR no such key\r\n"
        );
    }

    #[test]
    fn record_bound_deviation_is_a_typed_error() {
        let mut cx = ConnCx::try_default().expect("fixture cache allocation");
        let mut store = Keyspace::new(
            StoreConfig::default(),
            &inf_foundation::bounded::CapCensus::new(inf_foundation::CellId(0)).0,
        );
        let long_key = vec![b'k'; 256];
        let reply = run(&mut cx, &mut store, &[b"SET", &long_key, b"v"]);
        assert!(reply.starts_with(b"-ERR key or value exceeds"), "{reply:?}");
    }

    #[test]
    fn mget_mset_roundtrip() {
        let mut cx = ConnCx::try_default().expect("fixture cache allocation");
        let mut store = Keyspace::new(
            StoreConfig::default(),
            &inf_foundation::bounded::CapCensus::new(inf_foundation::CellId(0)).0,
        );
        assert_eq!(run(&mut cx, &mut store, &[b"MSET", b"a", b"1", b"b", b"2"]), b"+OK\r\n");
        assert_eq!(
            run(&mut cx, &mut store, &[b"MGET", b"a", b"nope", b"b"]),
            b"*3\r\n$1\r\n1\r\n$-1\r\n$1\r\n2\r\n"
        );
        // Odd pair count is the arity error.
        assert_eq!(
            run(&mut cx, &mut store, &[b"MSET", b"a", b"1", b"b"]),
            b"-ERR wrong number of arguments for 'mset' command\r\n".to_vec()
        );
        // MSETNX all-or-nothing.
        assert_eq!(run(&mut cx, &mut store, &[b"MSETNX", b"a", b"9", b"new", b"x"]), b":0\r\n");
        assert_eq!(run(&mut cx, &mut store, &[b"GET", b"new"]), b"$-1\r\n");
        assert_eq!(run(&mut cx, &mut store, &[b"MSETNX", b"n1", b"1", b"n2", b"2"]), b":1\r\n");
    }

    /// Review 2026-08-30 (M1 / F-L13-02): `SET`/`GETEX` with an absolute
    /// deadline ≤ 0 are argument errors in Redis, refused before the
    /// write — pre-fix the store applied them and the key was born
    /// expired (destroyed under a `+OK`). GETEX validates after its
    /// lookup: a missing key answers nil and a document WRONGTYPE,
    /// whatever the value says.
    #[test]
    fn set_and_getex_refuse_non_positive_absolute_deadlines_before_the_write() {
        let mut cx = ConnCx::try_default().expect("fixture cache allocation");
        let mut store = Keyspace::new(
            StoreConfig::default(),
            &inf_foundation::bounded::CapCensus::new(inf_foundation::CellId(0)).0,
        );
        cx.node.wall_anchor.set((1_000, 5_000_000));
        let now = Nanos::from_millis(1_000);
        assert_eq!(run_at(&mut cx, &mut store, now, &[b"SET", b"k", b"v"]), b"+OK\r\n");
        let cases: [(&[u8], &[u8]); 4] =
            [(b"EXAT", b"0"), (b"EXAT", b"-1"), (b"PXAT", b"0"), (b"PXAT", b"-1")];
        for (opt, value) in cases {
            let ctx =
                format!("{} {}", String::from_utf8_lossy(opt), String::from_utf8_lossy(value));
            assert_eq!(
                run_at(&mut cx, &mut store, now, &[b"SET", b"k", b"v2", opt, value]),
                b"-ERR invalid expire time in 'set' command\r\n",
                "SET {ctx}"
            );
            assert_eq!(
                run_at(&mut cx, &mut store, now, &[b"GETEX", b"k", opt, value]),
                b"-ERR invalid expire time in 'getex' command\r\n",
                "GETEX {ctx}"
            );
        }
        assert_eq!(run_at(&mut cx, &mut store, now, &[b"GET", b"k"]), b"$1\r\nv\r\n");
        assert_eq!(run_at(&mut cx, &mut store, now, &[b"TTL", b"k"]), b":-1\r\n");
        // GETEX: the lookup precedes the value (Redis 8.0.5, oracle-pinned).
        assert_eq!(run_at(&mut cx, &mut store, now, &[b"GETEX", b"nk", b"EXAT", b"0"]), b"$-1\r\n");
        assert_eq!(
            run_at(&mut cx, &mut store, now, &[b"GETEX", b"nk", b"EX", b"notanint"]),
            b"$-1\r\n"
        );
        #[cfg(feature = "doc")]
        {
            assert_eq!(
                run_at(&mut cx, &mut store, now, &[b"JSON.SET", b"d", b"$", b"{}"]),
                b"+OK\r\n"
            );
            assert_eq!(
                run_at(&mut cx, &mut store, now, &[b"GETEX", b"d", b"EXAT", b"0"]),
                b"-WRONGTYPE Operation against a key holding the wrong kind of value\r\n"
            );
        }
    }

    /// Review 2026-08-30 follow-up (batch 17, ADR-0111): Redis decides an
    /// expire argument in i64 Unix milliseconds — seconds must fit i64 ms,
    /// a relative TTL adds the wall clock and must not exceed `i64::MAX`,
    /// and every instant it represents is *accepted*. The engine refused
    /// past year 2554 (`ms_to_nanos` overflowed `u64`) and refused the
    /// lower side too (`PEXPIREAT i64::MIN`). Accepted instants saturate
    /// into the store's u40-ms bound — the recorded clamp deviation.
    #[test]
    fn far_future_deadlines_follow_redis_arithmetic_and_saturate() {
        let mut cx = ConnCx::try_default().expect("fixture cache allocation");
        let mut store = Keyspace::new(
            StoreConfig::default(),
            &inf_foundation::bounded::CapCensus::new(inf_foundation::CellId(0)).0,
        );
        // Anchor: internal 1000 ms == unix 1_757_000_000_000 ms (2025-09).
        cx.node.wall_anchor.set((1_000, 1_757_000_000_000));
        let now = Nanos::from_millis(1_000);
        let ok: &[u8] = b"+OK\r\n";
        let one: &[u8] = b":1\r\n";
        let invalid = |name: &str| format!("-ERR invalid expire time in '{name}' command\r\n");
        let set = |cx: &mut ConnCx, store: &mut Keyspace| {
            assert_eq!(run_at(cx, store, now, &[b"SET", b"k", b"v"]), ok);
        };
        let exists =
            |cx: &mut ConnCx, store: &mut Keyspace| run_at(cx, store, now, &[b"EXISTS", b"k"]);
        // Redis 8.0.5, oracle-pinned (scratch probe 2026-09-08): every
        // accept/refuse below matches the real server's reply.
        let accepted: &[&[&[u8]]] = &[
            &[b"SET", b"k", b"v", b"PXAT", b"9223372036854775807"],
            &[b"SET", b"k", b"v", b"EXAT", b"9223372036854775"],
            &[b"SET", b"k", b"v", b"EX", b"9223000000000000"],
            &[b"SET", b"k", b"v", b"PX", b"9223000000000000000"],
            &[b"SETEX", b"k", b"9223000000000000", b"v"],
            &[b"PSETEX", b"k", b"9223000000000000000", b"v"],
        ];
        for argv in accepted {
            assert_eq!(run_at(&mut cx, &mut store, now, argv), ok, "{argv:?}");
            assert_eq!(exists(&mut cx, &mut store), one, "{argv:?} must leave a live key");
        }
        let refused: &[(&[&[u8]], &str)] = &[
            (&[b"SET", b"k", b"v", b"EXAT", b"9223372036854776"], "set"),
            (&[b"SET", b"k", b"v", b"PX", b"9223372036854775807"], "set"),
            (&[b"SET", b"k", b"v", b"EX", b"9223372036854775"], "set"),
            (&[b"SETEX", b"k", b"9223372036854775", b"v"], "setex"),
            (&[b"PSETEX", b"k", b"9223372036854775807", b"v"], "psetex"),
            (&[b"GETEX", b"k", b"EX", b"9223372036854775"], "getex"),
            (&[b"GETEX", b"k", b"PX", b"9223372036854775807"], "getex"),
            (&[b"EXPIREAT", b"k", b"9223372036854775807"], "expireat"),
            (&[b"EXPIRE", b"k", b"9223372036854775"], "expire"),
            (&[b"PEXPIRE", b"k", b"9223372036854775807"], "pexpire"),
            (&[b"EXPIRE", b"k", b"-9223372036854775808"], "expire"),
            (&[b"EXPIREAT", b"k", b"-9223372036854775808"], "expireat"),
        ];
        for (argv, name) in refused {
            assert_eq!(
                run_at(&mut cx, &mut store, now, argv),
                invalid(name).as_bytes(),
                "{argv:?}"
            );
        }
        // Accepted instants past the store bound saturate to it: the key
        // lives, and the read-backs report the bound (the ADR-0008 clamp).
        set(&mut cx, &mut store);
        assert_eq!(
            run_at(
                &mut cx,
                &mut store,
                now,
                &[b"SET", b"k", b"v", b"PXAT", b"9223372036854775807"]
            ),
            ok
        );
        const BOUND_MS: u64 = (1 << 40) - 1; // inf-store's u40 record bound
        let pttl = format!(":{}\r\n", BOUND_MS - 1_000);
        assert_eq!(run_at(&mut cx, &mut store, now, &[b"PTTL", b"k"]), pttl.as_bytes());
        let pexpiretime = format!(":{}\r\n", BOUND_MS - 1_000 + 1_757_000_000_000);
        assert_eq!(
            run_at(&mut cx, &mut store, now, &[b"PEXPIRETIME", b"k"]),
            pexpiretime.as_bytes()
        );
        assert_eq!(
            run_at(&mut cx, &mut store, now, &[b"GETEX", b"k", b"PXAT", b"9223372036854775807"]),
            b"$1\r\nv\r\n"
        );
        assert_eq!(
            run_at(&mut cx, &mut store, now, &[b"GETEX", b"k", b"EXAT", b"9223372036854775"]),
            b"$1\r\nv\r\n"
        );
        for argv in [
            &[b"PEXPIREAT".as_slice(), b"k", b"9223372036854775807"],
            &[b"EXPIREAT", b"k", b"9223372036854775"],
            &[b"EXPIRE", b"k", b"9223000000000000"],
            &[b"PEXPIRE", b"k", b"9223000000000000000"],
        ] {
            assert_eq!(run_at(&mut cx, &mut store, now, argv), one, "{argv:?}");
            assert_eq!(exists(&mut cx, &mut store), one, "{argv:?}");
        }
        // The lower side: milliseconds never refuse — a pre-epoch instant
        // deletes on apply, exactly as any past deadline does.
        for argv in [
            &[b"PEXPIREAT".as_slice(), b"k", b"-9223372036854775808"],
            &[b"EXPIREAT", b"k", b"-9223372036854775"],
            &[b"EXPIRE", b"k", b"-9223372036854775"],
            &[b"PEXPIRE", b"k", b"-9223372036854775808"],
        ] {
            set(&mut cx, &mut store);
            assert_eq!(run_at(&mut cx, &mut store, now, argv), one, "{argv:?}");
            assert_eq!(exists(&mut cx, &mut store), b":0\r\n", "{argv:?} deletes on apply");
        }
    }

    /// ADR-0110 third amendment (batch 17): `INF.PUT key value deadline
    /// [NX]` is the move's destination leg — a bounded put whose admission
    /// is RENAME's (no DENYOOM), whose deadline is absolute Unix ms or `-1`,
    /// and whose replies are SET's so the program's parser is unchanged.
    #[test]
    fn inf_put_is_a_bounded_put_admitted_like_rename() {
        // ADR-0115: the leg runs under the program context.
        let mut cx =
            ConnCx { program: true, ..ConnCx::try_default().expect("fixture cache allocation") };
        let mut store = Keyspace::new(
            StoreConfig::default(),
            &inf_foundation::bounded::CapCensus::new(inf_foundation::CellId(0)).0,
        );
        cx.node.wall_anchor.set((1_000, 5_000_000));
        let now = Nanos::from_millis(1_000);
        assert_eq!(run_at(&mut cx, &mut store, now, &[b"INF.PUT", b"k", b"v", b"-1"]), b"+OK\r\n");
        assert_eq!(run_at(&mut cx, &mut store, now, &[b"GET", b"k"]), b"$1\r\nv\r\n");
        assert_eq!(run_at(&mut cx, &mut store, now, &[b"TTL", b"k"]), b":-1\r\n");
        // NX against a live key answers SET's null; the value stands.
        assert_eq!(
            run_at(&mut cx, &mut store, now, &[b"INF.PUT", b"k", b"v2", b"5100000", b"NX"]),
            b"$-1\r\n"
        );
        assert_eq!(run_at(&mut cx, &mut store, now, &[b"GET", b"k"]), b"$1\r\nv\r\n");
        // An absolute deadline lands exactly (unix 5_100_000 → internal 101 s).
        assert_eq!(
            run_at(&mut cx, &mut store, now, &[b"INF.PUT", b"k", b"v2", b"5100000"]),
            b"+OK\r\n"
        );
        assert_eq!(run_at(&mut cx, &mut store, now, &[b"PEXPIRETIME", b"k"]), b":5100000\r\n");
        assert_eq!(run_at(&mut cx, &mut store, now, &[b"GET", b"k"]), b"$2\r\nv2\r\n");
        // A document at the destination is overwritten, as RENAME does.
        #[cfg(feature = "doc")]
        {
            assert_eq!(
                run_at(&mut cx, &mut store, now, &[b"JSON.SET", b"d", b"$", b"{}"]),
                b"+OK\r\n"
            );
            assert_eq!(
                run_at(&mut cx, &mut store, now, &[b"INF.PUT", b"d", b"s", b"-1"]),
                b"+OK\r\n"
            );
            assert_eq!(run_at(&mut cx, &mut store, now, &[b"TYPE", b"d"]), b"+string\r\n");
        }
        // Validation precedes any write: the deadline is `-1` or positive.
        for bad in [&b"0"[..], b"-2", b"x", b"9223372036854775808"] {
            assert_eq!(
                run_at(&mut cx, &mut store, now, &[b"INF.PUT", b"k", b"v3", bad]),
                b"-ERR invalid move snapshot deadline\r\n",
                "{}",
                String::from_utf8_lossy(bad)
            );
        }
        assert_eq!(
            run_at(&mut cx, &mut store, now, &[b"INF.PUT", b"k", b"v3", b"-1", b"BOGUS"]),
            b"-ERR syntax error\r\n"
        );
        assert_eq!(
            run_at(&mut cx, &mut store, now, &[b"INF.PUT", b"k", b"v3"]),
            b"-ERR wrong number of arguments for 'inf.put' command\r\n"
        );
        assert_eq!(run_at(&mut cx, &mut store, now, &[b"GET", b"k"]), b"$2\r\nv2\r\n");
        // Bounds are the store's, refused typed before any write.
        let long_key = vec![b'k'; 256];
        assert_eq!(
            run_at(&mut cx, &mut store, now, &[b"INF.PUT", &long_key, b"v", b"-1"]),
            b"-ERR key or value exceeds InfinityDB M0 record bounds\r\n"
        );
        // Admission is RENAME's: under `maxmemory` with `noeviction`, SET
        // answers OOM and the put lands (Redis admits RENAME there).
        run_at(
            &mut cx,
            &mut store,
            now,
            &[b"CONFIG", b"SET", b"maxmemory", b"1", b"maxmemory-policy", b"noeviction"],
        );
        assert_eq!(
            run_at(&mut cx, &mut store, now, &[b"SET", b"x", b"y"]),
            b"-OOM command not allowed when used memory > 'maxmemory'.\r\n"
        );
        assert_eq!(run_at(&mut cx, &mut store, now, &[b"INF.PUT", b"x", b"y", b"-1"]), b"+OK\r\n");
        assert_eq!(run_at(&mut cx, &mut store, now, &[b"GET", b"x"]), b"$1\r\ny\r\n");
    }

    /// ADR-0115: the fabric-program primitives are internal commands in
    /// Redis 8's sense — a client typing one gets the unknown-command
    /// reply (before arity, as Redis decides), also under `maxmemory`;
    /// only a program-composed execution runs them.
    #[test]
    fn internal_commands_are_unknown_to_clients() {
        let mut cx = ConnCx::try_default().expect("fixture cache allocation");
        let mut store = Keyspace::new(
            StoreConfig::default(),
            &inf_foundation::bounded::CapCensus::new(inf_foundation::CellId(0)).0,
        );
        let unknown = |argv: &[&[u8]]| {
            let mut text = b"-ERR unknown command '".to_vec();
            text.extend_from_slice(argv[0]);
            text.extend_from_slice(b"', with args beginning with: ");
            for arg in &argv[1..] {
                text.push(b'\'');
                text.extend_from_slice(arg);
                text.extend_from_slice(b"' ");
            }
            text.extend_from_slice(b"\r\n");
            text
        };
        for argv in [
            &[b"INF.PUT".as_slice(), b"k", b"v", b"-1"][..],
            &[b"INF.TAKE", b"k"],
            &[b"INF.PEEK", b"k", b"ABS"],
            &[b"INF.PUT"], // arity would answer differently: lookup decides first
            &[b"inf.put", b"k", b"v", b"-1"],
        ] {
            assert_eq!(run(&mut cx, &mut store, argv), unknown(argv), "{argv:?}");
        }
        assert_eq!(run(&mut cx, &mut store, &[b"GET", b"k"]), b"$-1\r\n", "nothing landed");
        run(
            &mut cx,
            &mut store,
            &[b"CONFIG", b"SET", b"maxmemory", b"1", b"maxmemory-policy", b"noeviction"],
        );
        let argv: &[&[u8]] = &[b"INF.PUT", b"k", b"v", b"-1"];
        assert_eq!(run(&mut cx, &mut store, argv), unknown(argv), "under maxmemory too");
        assert_eq!(run(&mut cx, &mut store, &[b"COMMAND", b"INFO", b"INF.PUT"]), b"*1\r\n$-1\r\n");
        assert!(
            run(&mut cx, &mut store, &[b"COMMAND", b"GETKEYS", b"INF.PUT", b"k", b"v", b"-1"])
                .starts_with(b"-ERR Invalid command specified"),
        );
        let listed = run(&mut cx, &mut store, &[b"COMMAND"]);
        assert!(!listed.windows(7).any(|w| w == b"inf.put"), "COMMAND hides internal rows");
        // The program's own execution runs the leg.
        cx.program = true;
        assert_eq!(run(&mut cx, &mut store, argv), b"+OK\r\n");
        assert_eq!(run(&mut cx, &mut store, &[b"INF.PEEK", b"k"]), b"*2\r\n$1\r\nv\r\n:-1\r\n");
    }

    #[test]
    fn expireat_family_uses_the_wall_anchor() {
        let mut cx = ConnCx::try_default().expect("fixture cache allocation");
        let mut store = Keyspace::new(
            StoreConfig::default(),
            &inf_foundation::bounded::CapCensus::new(inf_foundation::CellId(0)).0,
        );
        // Anchor: internal 1000 ms == unix 5_000_000 ms.
        cx.node.wall_anchor.set((1_000, 5_000_000));
        let now = Nanos::from_millis(1_000);
        assert_eq!(run_at(&mut cx, &mut store, now, &[b"SET", b"k", b"v"]), b"+OK\r\n");
        // EXPIREAT unix 5_100 s = unix ms 5_100_000 → internal 101_000 ms.
        assert_eq!(run_at(&mut cx, &mut store, now, &[b"EXPIREAT", b"k", b"5100"]), b":1\r\n");
        assert_eq!(run_at(&mut cx, &mut store, now, &[b"TTL", b"k"]), b":100\r\n");
        assert_eq!(run_at(&mut cx, &mut store, now, &[b"EXPIRETIME", b"k"]), b":5100\r\n");
        assert_eq!(run_at(&mut cx, &mut store, now, &[b"PEXPIRETIME", b"k"]), b":5100000\r\n");
        // Past EXPIREAT deletes.
        assert_eq!(run_at(&mut cx, &mut store, now, &[b"EXPIREAT", b"k", b"4999"]), b":1\r\n");
        assert_eq!(run_at(&mut cx, &mut store, now, &[b"EXISTS", b"k"]), b":0\r\n");
        // SET ... EXAT in the past: applied, born expired.
        assert_eq!(
            run_at(&mut cx, &mut store, now, &[b"SET", b"p", b"v", b"EXAT", b"1"]),
            b"+OK\r\n"
        );
        assert_eq!(run_at(&mut cx, &mut store, now, &[b"GET", b"p"]), b"$-1\r\n");
    }

    /// An instant before the internal clock's origin is expired at every
    /// reading of that clock, its first millisecond included (ADR-0111
    /// A1). `infinityd` anchors the wall clock at the origin, and a
    /// pipeline queued in the listener's backlog runs inside that
    /// millisecond: an instant clamped onto the origin was served there
    /// (Redis 8.0.5 answers nil). The control is an instant *at* the
    /// origin: a real deadline, served through its own millisecond as
    /// Redis serves `PXAT now`, so a sentinel test on internal 0 is red.
    #[test]
    fn pre_origin_instants_are_expired_in_the_clocks_first_millisecond() {
        let origin_unix_ms: &[u8] = b"1757000000000";
        for now in [Nanos(1), Nanos(999_999)] {
            let mut cx = ConnCx::try_default().expect("fixture cache allocation");
            let mut store = Keyspace::new(
                StoreConfig::default(),
                &inf_foundation::bounded::CapCensus::new(inf_foundation::CellId(0)).0,
            );
            // The boot anchor: internal 0 ms == unix 1_757_000_000_000 ms.
            cx.node.wall_anchor.set((0, 1_757_000_000_000));
            let mut at = |argv: &[&[u8]]| run_at(&mut cx, &mut store, now, argv);
            assert_eq!(at(&[b"SET", b"sxp", b"v", b"EXAT", b"1"]), b"+OK\r\n", "{now}");
            assert_eq!(at(&[b"GET", b"sxp"]), b"$-1\r\n", "SET EXAT 1 at {now}");
            assert_eq!(at(&[b"TTL", b"sxp"]), b":-2\r\n", "{now}");
            // The overwrite answers the old value and leaves no key.
            assert_eq!(at(&[b"SET", b"g", b"old"]), b"+OK\r\n");
            assert_eq!(at(&[b"SET", b"g", b"v", b"PXAT", b"1", b"GET"]), b"$3\r\nold\r\n");
            assert_eq!(at(&[b"EXISTS", b"g"]), b":0\r\n", "SET PXAT 1 GET at {now}");
            // GETEX and EXPIREAT delete on apply.
            assert_eq!(at(&[b"SET", b"x", b"v"]), b"+OK\r\n");
            assert_eq!(at(&[b"GETEX", b"x", b"EXAT", b"1"]), b"$1\r\nv\r\n");
            assert_eq!(at(&[b"EXISTS", b"x"]), b":0\r\n", "GETEX EXAT 1 at {now}");
            assert_eq!(at(&[b"SET", b"r", b"v"]), b"+OK\r\n");
            assert_eq!(at(&[b"PEXPIRE", b"r", b"-5"]), b":1\r\n");
            assert_eq!(at(&[b"EXISTS", b"r"]), b":0\r\n", "PEXPIRE -5 at {now}");
            // Control: an instant at the origin is live through its
            // millisecond, and LT against it is the pre-origin instant's
            // win (Redis: 1 < origin, applied, already expired: deleted).
            assert_eq!(at(&[b"SET", b"o", b"v", b"PXAT", origin_unix_ms]), b"+OK\r\n");
            assert_eq!(at(&[b"GET", b"o"]), b"$1\r\nv\r\n", "PXAT origin at {now}");
            assert_eq!(at(&[b"PEXPIREAT", b"o", b"1", b"GT"]), b":0\r\n");
            assert_eq!(at(&[b"PEXPIREAT", b"o", b"1", b"LT"]), b":1\r\n", "LT at {now}");
            assert_eq!(at(&[b"EXISTS", b"o"]), b":0\r\n", "PEXPIREAT 1 LT at {now}");
            // The cross-cell move's destination put carries a snapshot
            // deadline through the same seam.
            let mut out = ReplyStream::new(Vec::new());
            let mut w = RespWriter::new(out.open(), Protocol::Resp2);
            let put: &[&[u8]] = &[b"INF.PUT", b"m", b"v", b"1"];
            inf_move_put(put, &mut store.db_mut(0), &cx.node, now, &mut w);
            assert_eq!(out.as_bytes(), b"+OK\r\n");
            assert_eq!(run_at(&mut cx, &mut store, now, &[b"EXISTS", b"m"]), b":0\r\n", "{now}");
        }
    }

    #[test]
    fn object_encoding_tracks_int_embstr_raw() {
        let mut cx = ConnCx::try_default().expect("fixture cache allocation");
        let mut store = Keyspace::new(
            StoreConfig::default(),
            &inf_foundation::bounded::CapCensus::new(inf_foundation::CellId(0)).0,
        );
        run(&mut cx, &mut store, &[b"SET", b"n", b"123"]);
        assert_eq!(run(&mut cx, &mut store, &[b"OBJECT", b"ENCODING", b"n"]), b"$3\r\nint\r\n");
        assert_eq!(run(&mut cx, &mut store, &[b"OBJECT", b"REFCOUNT", b"n"]), b":2147483647\r\n");
        run(&mut cx, &mut store, &[b"SET", b"s", b"short"]);
        assert_eq!(run(&mut cx, &mut store, &[b"OBJECT", b"ENCODING", b"s"]), b"$6\r\nembstr\r\n");
        let long = vec![b'x'; 45];
        run(&mut cx, &mut store, &[b"SET", b"l", &long]);
        assert_eq!(run(&mut cx, &mut store, &[b"OBJECT", b"ENCODING", b"l"]), b"$3\r\nraw\r\n");
        // APPEND forces raw even when short and numeric.
        run(&mut cx, &mut store, &[b"SET", b"a", b"12"]);
        run(&mut cx, &mut store, &[b"APPEND", b"a", b"3"]);
        assert_eq!(run(&mut cx, &mut store, &[b"OBJECT", b"ENCODING", b"a"]), b"$3\r\nraw\r\n");
        assert_eq!(run(&mut cx, &mut store, &[b"OBJECT", b"REFCOUNT", b"a"]), b":1\r\n");
    }

    #[test]
    fn scan_walks_the_whole_keyspace() {
        let mut cx = ConnCx::try_default().expect("fixture cache allocation");
        let mut store = Keyspace::new(
            StoreConfig::default(),
            &inf_foundation::bounded::CapCensus::new(inf_foundation::CellId(0)).0,
        );
        for i in 0..500 {
            let key = format!("k:{i}");
            run(&mut cx, &mut store, &[b"SET", key.as_bytes(), b"v"]);
        }
        let mut seen = std::collections::HashSet::new();
        let mut cursor: Vec<u8> = b"0".to_vec();
        loop {
            let reply = run(&mut cx, &mut store, &[b"SCAN", &cursor, b"COUNT", b"17"]);
            let text = String::from_utf8(reply).expect("ascii");
            let mut lines = text.split("\r\n");
            assert_eq!(lines.next(), Some("*2"));
            let _len = lines.next().expect("cursor len");
            cursor = lines.next().expect("cursor").as_bytes().to_vec();
            let rest: Vec<&str> = lines.collect();
            assert!(rest[0].starts_with('*'), "inner array header: {rest:?}");
            for chunk in rest[1..].chunks(2) {
                if chunk.len() == 2 && chunk[0].starts_with('$') && !chunk[1].is_empty() {
                    seen.insert(chunk[1].to_string());
                }
            }
            if cursor == b"0" {
                break;
            }
        }
        assert_eq!(seen.len(), 500, "every key emitted at least once");
    }

    #[test]
    fn stall_request_parses_debug_sleep_only() {
        assert_eq!(stall_request(&[b"DEBUG", b"SLEEP", b"0.5"]), Some(Nanos(500_000_000)));
        assert_eq!(stall_request(&[b"DEBUG", b"SLEEP", b"0"]), None);
        assert_eq!(stall_request(&[b"DEBUG", b"JMAP"]), None);
        assert_eq!(stall_request(&[b"GET", b"k", b"x"]), None);
    }

    // ---- M1-E4 · namespaces v1 -------------------------------------------------

    #[test]
    fn select_isolates_databases_and_flushdb_scopes() {
        let mut cx = ConnCx::try_default().expect("fixture cache allocation");
        let mut ks = Keyspace::new(
            StoreConfig::default(),
            &inf_foundation::bounded::CapCensus::new(inf_foundation::CellId(0)).0,
        );
        assert_eq!(run(&mut cx, &mut ks, &[b"SET", b"k", b"zero"]), b"+OK\r\n");
        assert_eq!(run(&mut cx, &mut ks, &[b"SELECT", b"1"]), b"+OK\r\n");
        assert_eq!(cx.db, 1);
        // Identical key, different namespace: never aliases (M1-S08 AC).
        assert_eq!(run(&mut cx, &mut ks, &[b"GET", b"k"]), b"$-1\r\n");
        assert_eq!(run(&mut cx, &mut ks, &[b"SET", b"k", b"one"]), b"+OK\r\n");
        assert_eq!(run(&mut cx, &mut ks, &[b"DBSIZE"]), b":1\r\n");
        assert_eq!(run(&mut cx, &mut ks, &[b"FLUSHDB"]), b"+OK\r\n");
        assert_eq!(run(&mut cx, &mut ks, &[b"DBSIZE"]), b":0\r\n");
        assert_eq!(run(&mut cx, &mut ks, &[b"SELECT", b"0"]), b"+OK\r\n");
        assert_eq!(run(&mut cx, &mut ks, &[b"GET", b"k"]), b"$4\r\nzero\r\n");
        // FLUSHALL clears every db.
        run(&mut cx, &mut ks, &[b"FLUSHALL"]);
        assert_eq!(run(&mut cx, &mut ks, &[b"DBSIZE"]), b":0\r\n");
        // Bounds + error wording.
        assert_eq!(
            run(&mut cx, &mut ks, &[b"SELECT", b"16"]),
            b"-ERR DB index is out of range\r\n"
        );
        assert_eq!(
            run(&mut cx, &mut ks, &[b"SELECT", b"abc"]),
            b"-ERR value is not an integer or out of range\r\n"
        );
    }

    #[test]
    fn copy_crosses_databases_with_ttl_and_encoding() {
        let mut cx = ConnCx::try_default().expect("fixture cache allocation");
        let mut ks = Keyspace::new(
            StoreConfig::default(),
            &inf_foundation::bounded::CapCensus::new(inf_foundation::CellId(0)).0,
        );
        let now = Nanos::from_millis(1_000);
        run_at(&mut cx, &mut ks, now, &[b"SET", b"src", b"v", b"PX", b"5000"]);
        run_at(&mut cx, &mut ks, now, &[b"APPEND", b"src", b"!"]); // raw encoding
        assert_eq!(
            run_at(&mut cx, &mut ks, now, &[b"COPY", b"src", b"src", b"DB", b"3"]),
            b":1\r\n"
        );
        run_at(&mut cx, &mut ks, now, &[b"SELECT", b"3"]);
        assert_eq!(run_at(&mut cx, &mut ks, now, &[b"GET", b"src"]), b"$2\r\nv!\r\n");
        assert_eq!(run_at(&mut cx, &mut ks, now, &[b"PTTL", b"src"]), b":5000\r\n");
        assert_eq!(
            run_at(&mut cx, &mut ks, now, &[b"OBJECT", b"ENCODING", b"src"]),
            b"$3\r\nraw\r\n"
        );
        // Destination exists without REPLACE: 0.
        assert_eq!(run_at(&mut cx, &mut ks, now, &[b"SELECT", b"0"]), b"+OK\r\n");
        assert_eq!(
            run_at(&mut cx, &mut ks, now, &[b"COPY", b"src", b"src", b"DB", b"3"]),
            b":0\r\n"
        );
        // Same key + same db is the Redis error; cross-db self-copy is legal.
        assert_eq!(
            run_at(&mut cx, &mut ks, now, &[b"COPY", b"src", b"src"]),
            b"-ERR source and destination objects are the same\r\n"
        );
    }

    #[test]
    fn inf_ns_registry_surface() {
        let mut cx = ConnCx::try_default().expect("fixture cache allocation");
        let mut ks = Keyspace::new(
            StoreConfig::default(),
            &inf_foundation::bounded::CapCensus::new(inf_foundation::CellId(0)).0,
        );
        assert_eq!(
            run(
                &mut cx,
                &mut ks,
                &[
                    b"INF.NS",
                    b"CREATE",
                    b"cache",
                    b"EVICTION",
                    b"allkeys-lfu",
                    b"MAXMEMORY",
                    b"16mb"
                ]
            ),
            b"+OK\r\n"
        );
        assert_eq!(
            run(&mut cx, &mut ks, &[b"INF.NS", b"CREATE", b"cache"]),
            b"-ERR namespace already exists\r\n"
        );
        // M2-S08: the M1 "not yet supported" rejection is gone. Durable
        // creation on the *planeless* tier still refuses (no control plane
        // to persist the catalog, no cell log) — with its own documented
        // error; the node path is exercised in tests/node_e2e.rs.
        let reply = run(&mut cx, &mut ks, &[b"INF.NS", b"CREATE", b"ledger", b"MODE", b"durable"]);
        assert!(reply.starts_with(b"-ERR durable namespaces need the node runtime"), "{reply:?}");
        // FSYNC without durable mode is a typed error (registry rule).
        let reply = run(&mut cx, &mut ks, &[b"INF.NS", b"CREATE", b"c2", b"FSYNC", b"always"]);
        assert!(reply.starts_with(b"-ERR FSYNC applies to MODE durable"), "{reply:?}");
        // INF.NS USE selects a named namespace; SELECT returns to defaults.
        assert_eq!(run(&mut cx, &mut ks, &[b"INF.NS", b"USE", b"cache"]), b"+OK\r\n");
        assert!(cx.ns.named().is_some(), "USE selects the named namespace");
        assert_eq!(run(&mut cx, &mut ks, &[b"SELECT", b"0"]), b"+OK\r\n");
        assert_eq!(cx.ns, ConnNamespace::Default, "SELECT returns to the defaults");
        let list = run(&mut cx, &mut ks, &[b"INF.NS", b"LIST"]);
        let text = String::from_utf8(list).expect("ascii");
        assert!(text.starts_with("*17\r\n"), "16 defaults + 1 named: {text}");
        assert!(text.contains("cache"), "{text}");
        let info = String::from_utf8(run(&mut cx, &mut ks, &[b"INF.NS", b"INFO", b"cache"]))
            .expect("ascii");
        assert!(info.contains("allkeys-lfu"), "{info}");
        assert!(info.contains("16777216"), "{info}");
        let db_info =
            String::from_utf8(run(&mut cx, &mut ks, &[b"INF.NS", b"INFO", b"db0"])).expect("ascii");
        assert!(db_info.contains("memory"), "{db_info}");
        assert_eq!(run(&mut cx, &mut ks, &[b"INF.NS", b"DROP", b"cache"]), b"+OK\r\n");
        assert_eq!(
            run(&mut cx, &mut ks, &[b"INF.NS", b"DROP", b"db0"]),
            b"-ERR db0..db15 are reserved default namespaces (SELECT)\r\n"
        );
    }

    #[test]
    fn unavailable_configured_default_refuses_data_until_explicit_selection() {
        let mut cx = ConnCx {
            ns: ConnNamespace::RequiredUnavailable,
            ..ConnCx::try_default().expect("fixture cache allocation")
        };
        let mut ks = Keyspace::new(
            StoreConfig::default(),
            &inf_foundation::bounded::CapCensus::new(inf_foundation::CellId(0)).0,
        );
        let refusal =
            b"-ERR configured default namespace is unavailable; use SELECT or INF.NS USE\r\n";
        assert_eq!(run(&mut cx, &mut ks, &[b"SET", b"k", b"v"]), refusal);
        assert_eq!(run(&mut cx, &mut ks, &[b"GET", b"k"]), refusal);
        assert_eq!(run(&mut cx, &mut ks, &[b"PING"]), b"+PONG\r\n");
        assert_eq!(run(&mut cx, &mut ks, &[b"SELECT", b"0"]), b"+OK\r\n");
        assert_eq!(run(&mut cx, &mut ks, &[b"SET", b"k", b"v"]), b"+OK\r\n");
    }

    // ---- M1-E5 · pub/sub (exec-layer fallback + subscriber mode) -----------------

    #[test]
    fn resp2_subscriber_mode_restricts_and_reshapes_ping() {
        let mut cx = ConnCx::try_default().expect("fixture cache allocation");
        let mut ks = Keyspace::new(
            StoreConfig::default(),
            &inf_foundation::bounded::CapCensus::new(inf_foundation::CellId(0)).0,
        );
        run(&mut cx, &mut ks, &[b"SET", b"k", b"v"]);
        assert_eq!(
            run(&mut cx, &mut ks, &[b"SUBSCRIBE", b"news"]),
            b"*3\r\n$9\r\nsubscribe\r\n$4\r\nnews\r\n:1\r\n"
        );
        // Disallowed commands answer the Redis-exact context error.
        assert_eq!(
            run(&mut cx, &mut ks, &[b"GET", b"k"]),
            b"-ERR Can't execute 'get': only (P|S)SUBSCRIBE / (P|S)UNSUBSCRIBE / PING / QUIT / \
                 RESET are allowed in this context\r\n"
                .to_vec()
        );
        // PING reshapes to [pong, <arg|"">] in RESP2 subscriber mode.
        assert_eq!(run(&mut cx, &mut ks, &[b"PING"]), b"*2\r\n$4\r\npong\r\n$0\r\n\r\n");
        assert_eq!(run(&mut cx, &mut ks, &[b"PING", b"hi"]), b"*2\r\n$4\r\npong\r\n$2\r\nhi\r\n");
        // Bare UNSUBSCRIBE drops everything and lifts the restriction.
        assert_eq!(
            run(&mut cx, &mut ks, &[b"UNSUBSCRIBE"]),
            b"*3\r\n$11\r\nunsubscribe\r\n$4\r\nnews\r\n:0\r\n"
        );
        assert_eq!(run(&mut cx, &mut ks, &[b"GET", b"k"]), b"$1\r\nv\r\n");
        // With no subscriptions, bare UNSUBSCRIBE is the single nil frame.
        assert_eq!(
            run(&mut cx, &mut ks, &[b"UNSUBSCRIBE"]),
            b"*3\r\n$11\r\nunsubscribe\r\n$-1\r\n:0\r\n"
        );
    }

    #[test]
    fn resp3_lifts_the_restriction_and_self_delivers() {
        let mut cx = ConnCx::try_default().expect("fixture cache allocation");
        let mut ks = Keyspace::new(
            StoreConfig::default(),
            &inf_foundation::bounded::CapCensus::new(inf_foundation::CellId(0)).0,
        );
        run(&mut cx, &mut ks, &[b"HELLO", b"3"]);
        assert_eq!(
            run(&mut cx, &mut ks, &[b"SUBSCRIBE", b"alpha"]),
            b">3\r\n$9\r\nsubscribe\r\n$5\r\nalpha\r\n:1\r\n"
        );
        // RESP3: other commands keep working while subscribed.
        assert_eq!(run(&mut cx, &mut ks, &[b"SET", b"k", b"v"]), b"+OK\r\n");
        // Self-delivery: the receiver count precedes the push frame
        // (oracle-pinned Redis order).
        assert_eq!(
            run(&mut cx, &mut ks, &[b"PUBLISH", b"alpha", b"msg"]),
            b":1\r\n>3\r\n$7\r\nmessage\r\n$5\r\nalpha\r\n$3\r\nmsg\r\n"
        );
        // Single-connection PUBSUB views.
        assert_eq!(run(&mut cx, &mut ks, &[b"PUBSUB", b"CHANNELS"]), b"*1\r\n$5\r\nalpha\r\n");
        assert_eq!(
            run(&mut cx, &mut ks, &[b"PUBSUB", b"NUMSUB", b"alpha", b"none"]),
            b"*4\r\n$5\r\nalpha\r\n:1\r\n$4\r\nnone\r\n:0\r\n"
        );
        assert_eq!(run(&mut cx, &mut ks, &[b"PUBSUB", b"NUMPAT"]), b":0\r\n");
        // Pattern subscription joins the count + pmessage self-delivery.
        run(&mut cx, &mut ks, &[b"PSUBSCRIBE", b"al*"]);
        assert_eq!(run(&mut cx, &mut ks, &[b"PUBSUB", b"NUMPAT"]), b":1\r\n");
        assert_eq!(
            run(&mut cx, &mut ks, &[b"PUBLISH", b"alpha", b"x"]),
            b":2\r\n>3\r\n$7\r\nmessage\r\n$5\r\nalpha\r\n$1\r\nx\r\n\
              >4\r\n$8\r\npmessage\r\n$3\r\nal*\r\n$5\r\nalpha\r\n$1\r\nx\r\n"
                .to_vec()
        );
        assert_eq!(
            run(&mut cx, &mut ks, &[b"PUBSUB", b"BOGUS"]),
            b"-ERR Unknown PUBSUB subcommand or wrong number of arguments for 'BOGUS'\r\n".to_vec()
        );
    }

    // ---- M1-E3 · eviction + OOM honesty ------------------------------------------

    #[test]
    fn oom_gate_denies_writes_allows_reads_and_recovers() {
        let mut cx = ConnCx::try_default().expect("fixture cache allocation");
        let mut ks = Keyspace::new(
            StoreConfig::default(),
            &inf_foundation::bounded::CapCensus::new(inf_foundation::CellId(0)).0,
        );
        run(&mut cx, &mut ks, &[b"SET", b"k", b"v"]);
        // maxmemory 1 byte: below the fixed floor, unfreeable — every
        // DENYOOM command answers the Redis-exact OOM error under
        // noeviction AND under volatile policies with nothing volatile.
        for policy in [
            &b"noeviction"[..],
            b"volatile-lru",
            b"volatile-random",
            b"volatile-ttl",
            b"volatile-lfu",
        ] {
            run(
                &mut cx,
                &mut ks,
                &[b"CONFIG", b"SET", b"maxmemory", b"1", b"maxmemory-policy", policy],
            );
            assert_eq!(
                run(&mut cx, &mut ks, &[b"SET", b"x", b"y"]),
                b"-OOM command not allowed when used memory > 'maxmemory'.\r\n",
                "policy {}",
                String::from_utf8_lossy(policy)
            );
            assert_eq!(
                run(&mut cx, &mut ks, &[b"INCR", b"ctr"]),
                b"-OOM command not allowed when used memory > 'maxmemory'.\r\n"
            );
            // Reads and freeing writes stay allowed (DENYOOM membership).
            assert_eq!(run(&mut cx, &mut ks, &[b"GET", b"k"]), b"$1\r\nv\r\n");
            assert_eq!(run(&mut cx, &mut ks, &[b"DEL", b"nope"]), b":0\r\n");
        }
        // allkeys-* with an unreachable floor: evicts what it can, then the
        // honest OOM (Redis behaves identically with maxmemory=1).
        run(&mut cx, &mut ks, &[b"CONFIG", b"SET", b"maxmemory-policy", b"allkeys-lru"]);
        assert_eq!(
            run(&mut cx, &mut ks, &[b"SET", b"x", b"y"]),
            b"-OOM command not allowed when used memory > 'maxmemory'.\r\n"
        );
        // Lifting the limit recovers immediately (hot-per-cell push at SET).
        run(&mut cx, &mut ks, &[b"CONFIG", b"SET", b"maxmemory", b"0"]);
        assert_eq!(run(&mut cx, &mut ks, &[b"SET", b"x", b"y"]), b"+OK\r\n");
    }

    /// M4-S27 (ADR-0068 D4): the DENYOOM gate is namespace-scoped — a
    /// connection on a named memory namespace with its own MAXMEMORY
    /// answers OOM at *its* budget (the Redis-exact error shape) while
    /// numbered-db connections on the same keyspace keep writing; lifting
    /// the budget recovers; with an eviction policy the namespace frees
    /// its own keys inline instead of refusing.
    #[test]
    fn per_ns_budget_gate_scopes_oom_to_the_namespace() {
        let mut cx = ConnCx::try_default().expect("fixture cache allocation");
        let mut ks = Keyspace::new(
            StoreConfig::default(),
            &inf_foundation::bounded::CapCensus::new(inf_foundation::CellId(0)).0,
        );
        assert_eq!(
            run(&mut cx, &mut ks, &[b"INF.NS", b"CREATE", b"cache", b"MAXMEMORY", b"1"]),
            b"+OK\r\n"
        );
        assert_eq!(run(&mut cx, &mut ks, &[b"INF.NS", b"USE", b"cache"]), b"+OK\r\n");
        // First write lands (the gate reads the cached flag, refreshed
        // after mutations); the second answers the namespace's honest OOM
        // — the effective policy inherits the node default `noeviction`.
        assert_eq!(run(&mut cx, &mut ks, &[b"SET", b"k", b"v1"]), b"+OK\r\n");
        assert_eq!(
            run(&mut cx, &mut ks, &[b"SET", b"k", b"v2"]),
            b"-OOM command not allowed when used memory > 'maxmemory'.\r\n"
        );
        // Reads and freeing writes stay allowed inside the namespace.
        assert_eq!(run(&mut cx, &mut ks, &[b"GET", b"k"]), b"$2\r\nv1\r\n");
        // The scope is the namespace, not the node: db0 keeps writing.
        assert_eq!(run(&mut cx, &mut ks, &[b"SELECT", b"0"]), b"+OK\r\n");
        assert_eq!(run(&mut cx, &mut ks, &[b"SET", b"free", b"v"]), b"+OK\r\n");
        // Back on the namespace: a real budget plus an eviction policy
        // hot-reload keeps the namespace serving (the inline-reclaim storm
        // itself is proven in inf-store's evict suite).
        assert_eq!(run(&mut cx, &mut ks, &[b"INF.NS", b"USE", b"cache"]), b"+OK\r\n");
        assert_eq!(
            run(
                &mut cx,
                &mut ks,
                &[
                    b"INF.NS",
                    b"SET",
                    b"cache",
                    b"MAXMEMORY",
                    b"1mb",
                    b"EVICTION",
                    b"allkeys-random"
                ],
            ),
            b"+OK\r\n"
        );
        for i in 0..50 {
            let key = format!("grow:{i}");
            assert_eq!(
                run(&mut cx, &mut ks, &[b"SET", key.as_bytes(), &[0x61; 512]]),
                b"+OK\r\n",
                "writes under an evicting per-ns budget must keep landing"
            );
        }
        // Removing the budget disarms the per-ns gate entirely.
        assert_eq!(
            run(&mut cx, &mut ks, &[b"INF.NS", b"SET", b"cache", b"MAXMEMORY", b"0"]),
            b"+OK\r\n"
        );
        assert_eq!(run(&mut cx, &mut ks, &[b"SET", b"k", b"v3"]), b"+OK\r\n");
    }

    #[test]
    fn config_maxmemory_has_observable_effect_within_one_round() {
        // The M1-S03 AC unblocked by E3: CONFIG SET maxmemory + an eviction
        // policy makes pressure observable without any plane in the loop —
        // the exec-layer push applies it to this cell immediately, and the
        // eviction MAINTAIN slice (driven here directly) frees to the
        // watermark.
        let mut cx = ConnCx::try_default().expect("fixture cache allocation");
        let mut ks = Keyspace::new(
            StoreConfig::default(),
            &inf_foundation::bounded::CapCensus::new(inf_foundation::CellId(0)).0,
        );
        for i in 0..500 {
            let key = format!("fill:{i}");
            run(&mut cx, &mut ks, &[b"SET", key.as_bytes(), &[0x61; 200]]);
        }
        let live = ks.report().records_live_bytes;
        let limit = ks.used_bytes() - live + live / 2;
        let limit_text = limit.to_string();
        run(&mut cx, &mut ks, &[b"CONFIG", b"SET", b"maxmemory-policy", b"allkeys-random"]);
        run(&mut cx, &mut ks, &[b"CONFIG", b"SET", b"maxmemory", limit_text.as_bytes()]);
        assert!(ks.over_limit(), "pressure visible immediately after CONFIG SET");
        let mut rounds = 0;
        while ks.over_limit() && rounds < 10_000 {
            let spares = &mut inf_store::TrimAllowance::tick();
            ks.evict_tick(
                Nanos(1),
                inf_store::EvictBudget::default(),
                spares,
                &mut inf_store::DeathRun::new(),
            );
            rounds += 1;
        }
        assert!(ks.used_bytes() <= limit, "MAINTAIN slices must reach the new budget");
        let info = String::from_utf8(run(&mut cx, &mut ks, &[b"INFO", b"stats"])).expect("ascii");
        assert!(!info.contains("evicted_keys:0"), "evicted_keys must be real: {info}");
    }

    /// `FLUSHDB` of an indexed db frees none of its trees: `INFO` counts
    /// their bytes until the MAINTAIN ticks free them, and counts what they
    /// freed.
    #[cfg(feature = "doc")]
    #[test]
    fn info_reads_the_trim_of_a_flushed_index() {
        use inf_store::{IndexId, IndexKeyType, IndexSpec, IndexState, NsId, PkRef};
        let mut cx = ConnCx::try_default().expect("fixture cache allocation");
        let mut ks = Keyspace::new(
            StoreConfig::default(),
            &inf_foundation::bounded::CapCensus::new(inf_foundation::CellId(0)).0,
        );
        let id = IndexId(1);
        ks.idx_create(IndexSpec {
            id,
            generation: 1,
            ns: NsId(0),
            name: b"by-n".to_vec(),
            program: inf_doc::path::compile(b"$.n").expect("a path").as_bytes().to_vec(),
            key_type: IndexKeyType::Utf8,
            state: IndexState::Declared,
        })
        .expect("declare");
        for v in 0..20_000u64 {
            let key = format!("{v:048}");
            let inserted = ks.idx_tree_insert(NsId(0), id, key.as_bytes(), PkRef::from_key_hash(v));
            assert_eq!(inserted, Some(Ok(true)));
        }
        let mut read = |ks: &mut Keyspace| {
            let reply = run(&mut cx, ks, &[b"INFO", b"everything"]);
            let info = String::from_utf8(reply).expect("ascii");
            let names = ["idx_trim_allocations", "idx_tree_unsliced_drops", "idx_reserve_short"];
            let gauges = ["idx_heap_free_bytes", "idx_heap_pinned_bytes", "idx_tree_bytes"];
            let line = |name: &str| {
                let at = info.lines().find_map(|l| l.strip_prefix(&format!("{name}:")));
                at.unwrap_or_else(|| panic!("no {name} in {info}")).trim().parse::<u64>()
            };
            (names.map(line).map(Result::unwrap), gauges.map(line).map(Result::unwrap))
        };
        let (counters, [free, pinned, bytes]) = read(&mut ks);
        assert_eq!((counters, pinned), ([0; 3], 0));
        assert!(free < bytes / 4, "{free} of {bytes}");
        let mut other = ConnCx::try_default().expect("fixture cache allocation");
        assert_eq!(run(&mut other, &mut ks, &[b"FLUSHDB"]), b"+OK\r\n");
        let (counters, [free, pinned, after]) = read(&mut ks);
        assert_eq!((counters, pinned, after), ([0; 3], 0, bytes), "a flush frees nothing");
        assert!(free > bytes / 4, "its heap is free space: {free} of {bytes}");
        let mut freed = 0;
        while let step @ 1.. = ks.idx_trim_tick(u32::MAX, &mut inf_store::TrimAllowance::tick()) {
            freed += u64::from(step);
        }
        let (counters, [_, _, kept]) = read(&mut ks);
        assert_eq!(counters, [freed, 0, 0]);
        assert!(kept < bytes / 20, "{kept} of {bytes}");
    }
}
