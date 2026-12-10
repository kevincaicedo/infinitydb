//! `ServerPlane` — the M0 node assembly: one cell's complete data plane,
//! implementing [`CellPlane`] over any backend driver (uring in `infinityd`,
//! kqueue on the dev tier, the sim driver in `inf-sim`).
//!
//! ## Shape
//! - **Connections** live in a slab keyed `{slot:24, gen:32}` — exactly the
//!   completion-token model, so a stale completion can never touch a reused
//!   slot.
//! - **Local commands** (every key owned by this cell, or no keys) execute
//!   synchronously inside PARSE+EXECUTE — the L6 fast path pays nothing.
//! - **Remote commands** run on a per-connection *pump* future. The pump
//!   dispatches commands in pipeline order with one remote op in flight per
//!   unit of its task's gate units at once (the M0-E8 cross-cell remediation:
//!   one-hop-at-a-time execution was the 85% penalty), then emits replies
//!   strictly in command order — out-of-order completions park in the
//!   [`FabricGate`] until their turn. Sends always leave from the single
//!   pump, so per-key order rides the per-destination ring FIFO. The pump
//!   suspends on the front reply's gate and on a [`WaitList`] when fabric
//!   credits are exhausted. While a pump is active, later commands queue
//!   behind it; past a watermark the connection's recv is disarmed — credit
//!   backpressure reaches TCP (master plan §6.1). `HELLO` mutates
//!   connection state (protocol), so it dispatches only once every earlier
//!   reply has been emitted (a pipeline barrier).
//! - **Cross-cell vocabulary** (M0-experimental `Apply`, reshaped by M4):
//!   single-owner commands ship as `Op::Apply { cmd: protocol, args: argv }`
//!   and return the owner's raw RESP reply — byte-exact by construction —
//!   as `Outcome::Bytes` or `Outcome::ErrorReply`, tagged from the reply's
//!   outcome, never from its bytes (ADR-0190 D3). `DEL`/`EXISTS` (the
//!   only multi-key M0 commands) split per key and aggregate typed
//!   `Outcome::Int` replies.
//! - **Observer seam**: every apply point (local execution, and the owner
//!   side of a remote `Apply`) reports `(argv, reply, now)` — `inf-sim`'s
//!   linearizability oracle hangs off this; [`NoopObserver`] monomorphizes
//!   to nothing in `infinityd`.

use core::cell::{Cell, RefCell};
#[allow(clippy::disallowed_types, reason = "container: A")]
use std::collections::VecDeque;
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering, fence};

use inf_alloc::{BufferId, LeaseKind};
use inf_fabric::{
    ApplyArgs, CellFabric, ErrCode, FabricToken, MAX_APPLY_ARGS, MAX_INLINE_APPLY_ARGS, Op, Outcome,
};
use inf_foundation::CellId;
use inf_foundation::bounded::{
    Cap, CapCensus, CapError, CappedDeque, Reserve, Reserved, ServeMark,
};
use inf_foundation::time::Nanos;
#[cfg(feature = "doc")]
use inf_log::DocLineage;
use inf_log::fs::{SegmentFs, StdSegmentFs};
use inf_log::{FsyncClass, MutationEffect, SegmentRotor};
use inf_runtime::{CellExecutor, ExecutorLayout, GroupClass, TaskId, park};
use inf_runtime::{
    CellPlane, Completion, CompletionResult, CompletionToken, Delivery, FabricAdmission,
    FabricGate, GatePermit, GateUnits, GateWait, IoClass, IoOp, Issue, LoopCx, OwnerPhase, Pinned,
    RawFd, TimerNotice, TimerOutcome, TimerOwner, TimerSet, TokenClass, WaitList, WaitNodes,
    WaitPool,
};
#[cfg(feature = "doc")]
use inf_store::JsonLogDecision;
use inf_store::{
    EvictBudget, ExpiryBudget, FabricIn, Keyspace, KeyspaceSeed, LogFullImage, NsId, NsMode,
    SlotRouter, TrimAllowance, WallAnchor,
};
use inf_wire::{
    ArgvRef, CmdFlags, CommandId, ConnParser, ErrorPassthrough, OpenReply, OwnedReply, Parsed,
    ParserLimits, Protocol, ReplyBuf, ReplyOutcome, ReplyStream, RespWriter, SuccessView,
    ZeroByteReply, arity_ok, extract_keys, lookup,
};

#[cfg(test)]
#[path = "cache_boot_tests.rs"]
mod cache_boot_tests;
mod cell_loop;
mod conn;
mod credit;
mod dispatch;
mod fabric;
mod guards;
mod idx_ddl;
mod ns_ddl;
mod observer;
#[cfg(feature = "test-support")]
mod retained_sim;
pub use observer::{NoopObserver, Observed, PlaneObserver, RetainedStep, StreamEvent};
mod publish;
mod pumps;
// The subscribe family's canaries that are another order of its steps.
#[cfg(any(
    inf_canary_push_confirm_before_ack,
    inf_canary_push_effective_at_dispatch,
    inf_canary_push_unsub_at_dispatch
))]
mod push_plants;
mod scatter;
#[cfg(test)]
#[path = "seed_tests.rs"]
mod seed_tests;
mod shared;
mod tasks;
mod tiered;
mod timers;
// The owner split's one caller is the JSON gather, so both carry its feature.
#[cfg(feature = "doc")]
mod json_gather;
#[cfg(feature = "doc")]
mod split;
mod stream_consumer;
use stream_consumer::{ConsumerStreams, route_stream_result};
mod stream_hooks;
// A producer streams only `JSON.GET`'s whole form, so it carries its feature.
#[cfg(feature = "doc")]
mod stream_producer;
#[cfg(feature = "doc")]
pub(crate) use stream_producer::{StreamMark, WholeOpen};
mod table_lane;

pub use conn::OwnedOutcome;
use conn::{
    CONN_SLOT_CAP, ClosedBy, ConfirmStep, Conn, ConnAdmission, ConnSlab, ConnSlot, DueArm, Emitted,
    Idleness, Link, MAXCLIENTS_REFUSAL, OwnedCmd, ParseTarget, PeerStream, RunOut, SelfFrames,
    Sink, SlotMut, SweepClock,
};
pub(crate) use conn::{Confirming, MessageFrame};
// The receive arm's states, read by the plane's tests; RESPOND reads them
// through `Conn::arm_due_receive`.
#[cfg(test)]
use conn::RecvArm;
use credit::{
    FanLegs, FanReserve, Paced, PairHead, PairWake, PlaneFabric, PointOp, PubFanArgv, Turn,
};
pub use credit::{MeshConfigRefused, checked_mesh_config};
use dispatch::Drained;
use dispatch::{
    CountedLegs, LegWindow, Legs, OrderedLegs, PendingReply, close_after_reply, is_scatter, pump,
    render_outcome, send_windowed,
};
use fabric::{
    StagedApply, flush_apply_stage, flush_parse_stage, handle_fabric_op, parse_stageable,
    stage_argv_block, stage_argv_block_argv, stage_or_handle, staged_outcome, wake_pairs,
    wire_reply,
};
#[cfg(feature = "doc")]
pub use json_gather::parse_json_mget_leg;
use ns_ddl::{
    SendNow, SendRefused, Sent, dispatch_ns, program_ckpt, program_ns_ddl, send_apply,
    send_apply_ns, send_fan_leg, try_send_apply,
};
use publish::{
    SubNotes, dispatch_pubsub, enforce_output_cap, flush_sub_deltas, handle_pubsub_apply,
    owner_pub_pump, subscribe, unsubscribe, unsubscribe_closed_conn,
};
use pumps::{compact_pump, gated_pump, ns_apply_pump, shadow_pump};
use scatter::{
    CROSS_CELL_EXECUTION_FAILED, CountedFold, ScatterScope, error_reply, extract_keys_iter,
    extract_keys_slices, int_reply, keyspace_level, ns_dbsize_local, parse_publisher_tag,
    peer_cells, program_keys, program_move, program_msetnx, program_randomkey, program_scan,
    read_array_leg, run_local, simple_reply, stages, u64_decimal,
};
pub use scatter::{
    fold_live_entries, parse_array_header, parse_counts, parse_scan_head, parse_take_reply,
};
#[cfg(all(feature = "doc", feature = "test-support"))]
pub use shared::BracketPlant;
use shared::{
    ApplyGate, ClientAck, DurableAdmission, GatedBook, NsApplyOutcome, NsApplyRead, Parked,
    ParkedDeques, ParkedFull, PeerDeques, apply_drop, handle_ns_apply, tier_to_fan,
};
pub(crate) use tasks::PlaneStarted;
use tasks::{PeerPumps, PlaneTasks};

/// ADR-0189 D4's fail-stop: a namespace change `META` holds that this cell
/// cannot apply, or a leg the origin reads as refused. A cell left on the
/// old value would serve and export it, so the node stops with
/// [`EXIT_DURABLE_FAILSTOP`](crate::EXIT_DURABLE_FAILSTOP), the stderr line
/// naming the arm; the boot serves `META`'s value on every cell.
fn ddl_fail_stop(arm: &str, detail: &str) -> ! {
    eprintln!("namespace DDL {arm} failed (fail-stop): {detail}");
    std::process::exit(crate::EXIT_DURABLE_FAILSTOP);
}
pub(crate) use timers::DurableTimers;
use timers::ServerTimers;
pub use timers::{TimerAssemblyError, TimerRole};

use crate::control::{
    BoardSweep, CellIssuer, CheckpointEpoch, CkptFinalCredit, CkptQuota, ControlHandle,
    IssuerRefused, RecoveryBoard,
};
use crate::durable::{DrainHold, DurableCell, DurableConfig, DurableOwners, LogAdmission};
#[cfg(feature = "doc")]
use crate::exec::DocLogAdmission;
use crate::exec::{
    COLD_GAUGES, ColdGauge, ConnCx, ConnNamespace, NodeInfo, NodeState, TIER_FLUSH_GAUGES,
    TierFlushGauge, execute, execute_slices, stall_request, unavailable_default_allows,
};
use crate::limits::ACCEPT_RETRY;
use crate::pubsub::{self, PubSubCell, PushTarget, Reservation, Side, SubKind, SubVerb};
use crate::recover::{RecoverPhase, Recovery, RecoveryProgress};

// ---- shared data definitions (behaviour lives in the child modules) ----------

/// One local fast-path command staged by the parse-batch prefetch (M2.5
/// Phase H, ADR-0029 lever 2 — the ADR-0005 pipeline shape on the batch the
/// parse loop naturally provides): argv flat-copied into the stage scratch,
/// key hash computed (and index probe lines prefetched) at stage time.
/// Execution reads `ConnCx` live at flush, so stage-time state is only ever
/// a prefetch hint — never an execution input (conn-state mutators are
/// flush barriers besides).
pub(super) struct StagedParse {
    /// Offset of the flat argv block in the stage scratch.
    off: u32,
    /// `hasher.hash(argv[1])` when the command carries a key.
    hash: u64,
    has_key: bool,
    /// The parse loop's lookup of `argv[0]`, which the flush's index
    /// bracket reads instead of a second one.
    meta: Option<&'static inf_wire::CommandMeta>,
}

/// One fabric-origin namespace apply parked for its origin's FIFO pump
/// (M4-S26 tiered; M4.5-S27 added flat durable applies under staging
/// pressure). Its origin is its deque's; its argv one flat copy behind one
/// pointer (ADR-0177 D6).
pub(super) struct NsApply {
    token: FabricToken,
    args: OwnedCmd,
    ns: NsId,
    proto: Protocol,
    /// The frame's program mark (ADR-0115), carried to the pump.
    program: bool,
}

/// One fabric-origin PUBLISH parked at the owner cell: its origin is its
/// deque's, and its frame `[channel, payload]` or `[channel, payload,
/// conn, seq]` one flat copy (ADR-0177 D6). The publisher tag `(conn, seq)`
/// is the origin's (ADR-0101 D1/D2): opaque here, echoed on the origin
/// cell's fan leg only.
pub(super) struct OwnerPub {
    token: FabricToken,
    frame: OwnedCmd,
}

impl OwnerPub {
    fn channel(&self) -> &[u8] {
        self.frame.arg(0)
    }

    fn payload(&self) -> &[u8] {
        self.frame.arg(1)
    }

    /// The publisher tag, when the frame carries one.
    fn tag(&self) -> Option<(&[u8], &[u8])> {
        (self.frame.argc() == 4).then(|| (self.frame.arg(2), self.frame.arg(3)))
    }
}

/// One origin's `always` verdict slot (ADR-0177 D3, D6): `Open` from before
/// the apply's first effect, named by its [`GatedTicket`]'s number, then the
/// reply that waits for this cell's fsync watermark to cover its `seq`.
pub(super) enum Gated {
    Open { ticket: u32 },
    Verdict(GatedVerdict),
}

/// A gated reply: the fabric token it answers, its record's `seq`, and its
/// bytes and outcome (ADR-0190 D1), the bytes behind one pointer.
pub(super) struct GatedVerdict {
    token: FabricToken,
    seq: u64,
    reply: Box<[u8]>,
    outcome: ReplyOutcome,
}

impl GatedVerdict {
    /// The verdict of `reply`, gated on `seq`. A buffer exactly its bytes
    /// (a reply detached from FABRIC-IN's scratch) becomes the verdict's
    /// without a copy; a larger one (a pump's pooled buffer) is copied once,
    /// exact, and goes back to the cell's pool.
    fn new<O: PlaneObserver + 'static, F: SegmentFs + Clone + 'static>(
        shared: &Shared<O, F>,
        token: FabricToken,
        seq: u64,
        reply: OwnedReply,
    ) -> GatedVerdict {
        let outcome = reply.outcome();
        let buf = reply.into_bytes();
        let bytes = if buf.len() == buf.capacity() {
            buf.into_boxed_slice()
        } else {
            let exact = Box::<[u8]>::from(buf.as_slice());
            shared.recycle_reply_buf(buf);
            exact
        };
        GatedVerdict { token, seq, reply: bytes, outcome }
    }

    fn parked_bytes(&self) -> u64 {
        self.reply.len() as u64
    }
}

impl Parked for NsApply {
    fn parked_bytes(&self) -> u64 {
        self.args.len_bytes()
    }

    fn waits(&self) -> bool {
        true
    }
}

impl Parked for OwnerPub {
    fn parked_bytes(&self) -> u64 {
        self.frame.len_bytes()
    }

    fn waits(&self) -> bool {
        true
    }
}

impl Parked for Gated {
    fn parked_bytes(&self) -> u64 {
        match self {
            Gated::Open { .. } => 0,
            Gated::Verdict(verdict) => verdict.parked_bytes(),
        }
    }

    /// An open slot is its apply's, still running; a verdict waits for the
    /// `gated` task.
    fn waits(&self) -> bool {
        match self {
            Gated::Open { .. } => false,
            Gated::Verdict(_) => true,
        }
    }
}

// ADR-0177 D6: a peer's `d` entries fit one deque's backing at the ceiling of
// credits, so each entry stays within `PARKED_ENTRY_BYTES_MAX`.
const _: () = assert!(
    core::mem::size_of::<NsApply>() <= crate::limits::PARKED_ENTRY_BYTES_MAX,
    "a parked namespace apply fits a parked entry"
);
const _: () = assert!(
    core::mem::size_of::<OwnerPub>() <= crate::limits::PARKED_ENTRY_BYTES_MAX,
    "a parked publish fits a parked entry"
);
const _: () = assert!(
    core::mem::size_of::<Gated>() <= crate::limits::PARKED_ENTRY_BYTES_MAX,
    "a gated verdict fits a parked entry"
);

/// A connection queue's entry: a command PARSE deferred to the pump, or a
/// reply PARSE wrote while the pump owed the connection earlier replies (a
/// `-LOADING` refusal, a protocol error), queued so it leaves after them.
enum Queued {
    Command(OwnedCmd),
    Reply(OwnedReply),
}

impl Queued {
    /// The heap bytes the entry holds.
    fn mem(&self) -> usize {
        match self {
            Queued::Command(cmd) => cmd.mem(),
            Queued::Reply(reply) => reply.bytes().len(),
        }
    }

    /// Returns the entry's buffer to its pool.
    fn recycle<O: PlaneObserver + 'static, F: SegmentFs + Clone + 'static>(
        self,
        shared: &Shared<O, F>,
    ) {
        match self {
            Queued::Command(cmd) => shared.recycle_cmd_buf(cmd.into_buf()),
            Queued::Reply(reply) => shared.recycle_reply_buf(reply.into_bytes()),
        }
    }
}

/// A connection's queue, oldest entry first, with its byte account.
#[allow(clippy::disallowed_types, reason = "container: A")]
#[derive(Default)]
pub(super) struct ConnQueue {
    entries: VecDeque<Queued>,
    bytes: QueueBytes,
}

/// A connection's queue account (ADR-0229 D7): the flat bytes of the
/// commands PARSE queued, and of the one its pump took and holds until it
/// executes it or stages its last op. Its two marks arm the receive beside
/// the count's: at `CONN_QUEUE_BYTES_HIGH_WATER` it disarms, and it re-arms
/// at or under `CONN_QUEUE_BYTES_LOW_WATER`. A queued reply is no command
/// and takes no charge here.
#[derive(Default)]
struct QueueBytes {
    bytes: u64,
}

impl QueueBytes {
    /// Whether an account of `bytes` is at its high water (ADR-0229 D7):
    /// the one reading of the mark, by the receive's disarm once a received
    /// buffer is queued; the bound that leaves the queue is
    /// [`crate::limits::CONN_QUEUE_BYTES_HIGH_WATER`]'s crossing.
    fn at_high_water(bytes: u64) -> bool {
        // Canary: the mark is never read, so the count alone disarms the
        // receive and PARSE queues whole buffers past the mark.
        !cfg!(inf_canary_queue_bytes_unmarked)
            && bytes >= crate::limits::CONN_QUEUE_BYTES_HIGH_WATER
    }
}

/// An entry the pump took from its queue: a command it holds, or a reply.
enum Taken {
    Command(HeldCmd),
    Reply(OwnedReply),
}

/// A command its pump took from the queue: its flat bytes, its charge, stay
/// in the queue's account until [`ConnQueue::release`] takes it back, once
/// the pump executed it or staged its last op, and hands the command back
/// for recycling. Built only by the queue's pop and neither `Copy` nor
/// `Clone`, so its bytes leave the account once, and the charge is the
/// command's own length, never a second word beside it.
#[must_use = "a held command's bytes return to its queue's account"]
struct HeldCmd {
    cmd: OwnedCmd,
}

impl core::ops::Deref for HeldCmd {
    type Target = OwnedCmd;

    fn deref(&self) -> &OwnedCmd {
        &self.cmd
    }
}

impl ConnQueue {
    /// Queues `entries`, each command charged its flat bytes.
    fn extend(&mut self, entries: Vec<Queued>) {
        for entry in &entries {
            if let Queued::Command(cmd) = entry {
                self.bytes.bytes += cmd.len_bytes();
            }
        }
        self.entries.extend(entries);
    }

    /// The oldest entry; a command comes held, its bytes still in the
    /// account while the pump holds it.
    fn pop_front(&mut self) -> Option<Taken> {
        Some(match self.entries.pop_front()? {
            Queued::Command(cmd) => {
                // Canary: a command the pump takes leaves the account at
                // once, so the receive re-arms while the pump holds it.
                if cfg!(inf_canary_queue_held_uncharged) {
                    self.bytes.bytes -= cmd.len_bytes();
                }
                Taken::Command(HeldCmd { cmd })
            }
            Queued::Reply(reply) => Taken::Reply(reply),
        })
    }

    /// A held command's bytes leave the account, the pump having executed
    /// it or staged its last op; the command returns for recycling.
    fn release(&mut self, held: HeldCmd) -> OwnedCmd {
        let bytes = if cfg!(inf_canary_queue_held_uncharged) { 0 } else { held.cmd.len_bytes() };
        debug_assert!(self.bytes.bytes >= bytes, "a queue releases what it charged");
        self.bytes.bytes -= bytes;
        held.cmd
    }

    /// The account's bytes: queued commands and the one the pump holds.
    pub(super) fn bytes(&self) -> u64 {
        self.bytes.bytes
    }

    /// Whether a receive disarms: the count's high water or the bytes'.
    fn at_high_water(&self) -> bool {
        self.entries.len() >= PENDING_HIGH_WATER || QueueBytes::at_high_water(self.bytes.bytes)
    }

    /// Whether a disarmed receive re-arms: the count and the bytes each at
    /// or under its low water.
    fn at_low_water(&self) -> bool {
        self.entries.len() <= PENDING_LOW_WATER
            && self.bytes.bytes <= crate::limits::CONN_QUEUE_BYTES_LOW_WATER
    }

    #[cfg(test)]
    fn len(&self) -> usize {
        self.entries.len()
    }

    fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    fn iter(&self) -> impl Iterator<Item = &Queued> {
        self.entries.iter()
    }

    /// Takes every entry out, each command's bytes with it; a command the
    /// pump holds stays charged until its release.
    fn drain(&mut self) -> impl Iterator<Item = Queued> {
        for entry in &self.entries {
            if let Queued::Command(cmd) = entry {
                self.bytes.bytes -= cmd.len_bytes();
            }
        }
        self.entries.drain(..)
    }
}

/// The queue's account (ADR-0229 D7): F1's queue oracle at its owner.
#[cfg(test)]
mod queue_bytes_tests {
    use super::{ConnQueue, OwnedCmd, Queued};
    use crate::limits::{CONN_QUEUE_BYTES_HIGH_WATER, CONN_QUEUE_BYTES_LOW_WATER};

    fn command(bytes: usize) -> Queued {
        Queued::Command(OwnedCmd::from_staged(vec![0; bytes]))
    }

    /// A command its pump took stays charged until its release (K29), a
    /// drained command leaves with the drain, and the byte marks arm the
    /// receive beside the count's.
    #[test]
    fn a_held_command_stays_charged_until_its_release() {
        let mut queue = ConnQueue::default();
        let half = usize::try_from(CONN_QUEUE_BYTES_HIGH_WATER / 2).expect("fits");
        queue.extend(vec![command(half), command(half), command(8)]);
        assert_eq!(queue.bytes(), CONN_QUEUE_BYTES_HIGH_WATER + 8);
        assert!(queue.at_high_water(), "the bytes' high water disarms with three entries");
        let Some(super::Taken::Command(held)) = queue.pop_front() else {
            panic!("a held command");
        };
        assert_eq!(queue.bytes(), CONN_QUEUE_BYTES_HIGH_WATER + 8, "the held command left");
        let drained = queue.drain().count();
        assert_eq!(drained, 2);
        assert_eq!(queue.bytes() as usize, half, "the held command stays charged");
        assert!(!queue.at_low_water(), "a held command keeps the receive disarmed");
        let _ = queue.release(held);
        assert_eq!(queue.bytes(), 0);
        assert!(queue.at_low_water());
        queue.extend(vec![command(usize::try_from(CONN_QUEUE_BYTES_LOW_WATER).expect("fits"))]);
        assert!(queue.at_low_water(), "the low water re-arms at its value");
    }
}

#[derive(Copy, Clone, PartialEq, Eq, Debug)]
pub(super) struct ConnKey {
    slot: u32,
    generation: u32,
}

pub(super) struct Shared<O: PlaneObserver + 'static, F: SegmentFs + Clone + 'static> {
    cell: CellId,
    cells: u16,
    router: SlotRouter,
    /// The node's key hasher (ADR-0232) — the keyspace's own value,
    /// copied so the stage-time prefetch hashes exactly as the store
    /// probes (no ambient constant, no second source of truth).
    hasher: inf_foundation::KeyHasher,
    /// Forces every key local — the cross-cell penalty A/B leg (§6 gate).
    route_local_only: bool,
    /// `DEBUG SLEEP` cell stall: connection parse/respond pause until this
    /// injected-clock instant (fabric service continues — deadlock safety).
    stall_until: Cell<Nanos>,
    store: RefCell<Keyspace>,
    fabric: RefCell<PlaneFabric>,
    conns: RefCell<ConnSlab>,
    /// The fabric gate (ADR-0177 D4): it mints every request's key and
    /// holds its waiter; each send borrows it for one synchronous step, and
    /// each reply's waiter for its life.
    gate: RefCell<FabricGate<OwnedOutcome>>,
    /// The cell's wait nodes (ADR-0177 D5): every wait list of the cell
    /// takes them, its durable and tiered cells' among them.
    wait_nodes: WaitNodes,
    /// Each pair's FIFO of sends waiting behind its head (ADR-0229 D7): a
    /// waiter is woken only when the head's leaving promotes it.
    credit_waiters: WaitList<CellId>,
    /// Each pair's FIFO head, woken at each settled charge of its pair to
    /// retry: at most one waiter a peer.
    pair_heads: WaitList<CellId>,
    /// Each peer's pumps waiting for a route slot to stage a stream's step
    /// (ADR-0229 D3 until the fair cursor): a read result grants the head.
    step_waiters: WaitList<CellId>,
    observer: Observed<O>,
    node: Rc<NodeInfo>,
    /// Loop-granularity clock for futures (set each step from `cx.now`).
    now: Cell<Nanos>,
    /// Recycled reply buffers (gate values, pump-local replies) — the
    /// remote path's per-op heap traffic was a top M0-R1 cost. Bounded by
    /// [`REPLY_POOL_MAX`]/[`REPLY_POOL_BUF_CAP`].
    reply_pool: RefCell<Vec<Vec<u8>>>,
    /// Recycled `OwnedCmd` flat buffers (deferred commands) — one
    /// malloc/free per queued command otherwise; on the natural-routing
    /// leg every remote command defers (M2.5 Phase H). Bounded by
    /// [`CMD_POOL_MAX`]/[`CMD_POOL_BUF_CAP`].
    cmd_pool: RefCell<Vec<Vec<u8>>>,
    /// Running capacity sums of the two recycle pools (L5 — the
    /// `reply_pool_bytes`/`cmd_pool_bytes` gauges): maintained at the
    /// push/pop sites so the MAINTAIN flush never walks up to 4096
    /// buffers per pool (v0.4.0-alpha RSS-attribution instrument).
    reply_pool_bytes: Cell<u64>,
    cmd_pool_bytes: Cell<u64>,
    recv_dropped: Cell<u64>,
    /// Accept completions that failed (F-L11-05): `INFO stats
    /// accept_errors`, never connection housekeeping.
    accept_errors: Cell<u64>,
    /// Leaf ops dropped from a batch nested inside a batch (F-L18-06).
    /// The codec refuses that shape on the wire, so this counts only an
    /// in-process producer that bypassed it — a tripwire, not a stat.
    nested_batch_ops_dropped: Cell<u64>,
    /// Progress-lane frames (`StreamStep`, `StreamResult`, and a reply's
    /// `StreamReady`) that reached a cell holding no stream table: the
    /// cells run one binary, so a peer that sends one is a protocol
    /// violation, diagnosed here and never answered (ADR-0229 D4).
    stream_ops_unowned: Cell<u64>,
    /// The producer's S stream slots and its fabric-origin mark (ADR-0229 D9).
    #[cfg(feature = "doc")]
    producer: Rc<StreamMark>,
    /// Accept hand-off (ADR-0128, lane L11 N19): where the kernel does
    /// not spread a listener group, the accepting cell rotates accepted
    /// sockets across the node. `handoff_next` is this cell's own cursor;
    /// `adopted` holds fds peers handed here, admitted after FABRIC-IN;
    /// `adopt_acks` the tokens whose `Reply { Ok }` returns a credit and
    /// completes no gate.
    accept_handoff: Cell<bool>,
    handoff_next: Cell<u16>,
    adopted: RefCell<Vec<RawFd>>,
    adopt_acks: RefCell<Vec<u64>>,
    /// Pub/sub registries (M1-S10): local subscriber lists, owner-side
    /// per-cell counts, the replicated pattern index.
    pubsub: RefCell<PubSubCell<ConnKey>>,
    /// Fabric-origin PUBLISHes awaiting this cell's owner pump: per origin,
    /// FIFO, so per-publisher delivery order holds across fan-outs (a
    /// publisher's frames come from one origin); the pump takes the origins
    /// in rotation (ADR-0177 D6).
    owner_pubs: RefCell<PeerDeques<OwnerPub>>,
    /// The owner pump read every origin's publishes empty and parked:
    /// FABRIC-IN wakes it when it queues one.
    pub_pump_parked: Cell<bool>,
    /// The cell's one publish-fan reserve (ADR-0192 D3): the owner pump,
    /// made at plane start and never ending, takes it at its first poll and
    /// holds it for the cell's life, so one fan is open at a time.
    fan_reserve: Cell<Option<FanReserve>>,
    /// The connection knobs (ADR-0123 D5, ADR-0193 D3): `maxclients` share,
    /// `timeout`, `tcp-keepalive`, both output-buffer classes — read at
    /// assembly, refreshed by the MAINTAIN config sweep.
    knobs: Cell<crate::config::ConnKnobs>,
    /// `proto-max-bulk-len` as parser limits (ADR-0122): taken by every
    /// accept, pushed to every live parser by the same sweep.
    parser_limits: Cell<ParserLimits>,
    /// The durable plane (ADR-0015): `None` = memory-only cell — the
    /// zero-cost branch every memory-path check reduces to.
    durable: RefCell<Option<DurableCell<F>>>,
    /// The cell's cap census (ADR-0163 D2): every capped container of the
    /// cell registers its row here. Built once, with the cell's id, by
    /// [`ServerPlane::new`], beside its one serve mark, which the cell's
    /// loop takes as its first iteration begins.
    census: Rc<CapCensus>,
    /// The tiered plane half (M4-S26): flush pipelines, cold-read
    /// custody, MAINTAIN drivers. `None` until the durable plane exists
    /// (a tiered namespace is a configuration of `MODE durable` —
    /// ADR-0062 D1); inner state stays empty until one materializes.
    tier: RefCell<Option<crate::tier_cell::TierCell<F>>>,
    /// Fabric-origin tiered applies (M4-S26): per-origin FIFO queues. A
    /// tiered apply can suspend on a cold read, so it cannot run inside
    /// the synchronous FABRIC-IN drain — each origin's applies run on
    /// one FIFO pump future. Per-connection command order is preserved
    /// (the fabric delivers per-pair FIFO; the pump applies in arrival
    /// order); cross-origin applies interleave freely. Recorded bound:
    /// fabric-origin cold-read concurrency is `cells − 1` per owner.
    /// M4.5-S27 (ADR-0083 D1): flat durable-namespace applies join the
    /// same per-origin queue under staging pressure — pacing instead of
    /// the owner-side `-BUSY` refusal — and whenever the pump already
    /// holds this origin's work (FIFO = apply order). Each origin's deque
    /// is over its data credits `d` (ADR-0177 D6).
    ns_applies: RefCell<PeerDeques<NsApply>>,
    /// Per origin, its pump read the origin's queue empty and parked:
    /// FABRIC-IN wakes it when it queues an apply. While clear the pump
    /// holds the origin's order, which the divert reads.
    ns_pump_parked: RefCell<Vec<bool>>,
    /// Gated `always` verdicts, per origin in `seq` order (ADR-0177 D3,
    /// D6): an apply, inline or on its origin's pump, opens its slot before
    /// its first effect and fills it with its verdict, then moves on
    /// (holding the FIFO across the durability wait serialized every origin
    /// to one write per fsync, M4.5-S29). The one `gated` task publishes
    /// every verdict the watermark covers (ADR-0015 D6: the client-visible
    /// ack never precedes this cell's fsync).
    gated: Rc<GatedBook>,
    /// The `gated` task, made at plane start and never ending, found no
    /// verdict pending and parked; FABRIC-IN wakes it when one waits.
    gated_pump_parked: Cell<bool>,
    /// The plane's task classes (ADR-0177 D2): each task the plane makes is
    /// reserved through them, in `plane/tasks.rs`.
    tasks: PlaneTasks,
    /// The peer pumps' ids, set at plane start; `None` at one cell.
    peer_pumps: core::cell::OnceCell<Option<PeerPumps>>,
    /// PARSE's completed takes of the inbox (ADR-0196 D2): each adds 1
    /// after the last entry it took, wrapping, compared with `!=` only. A
    /// `Peer` run-out ends its parser once the count moved past the take
    /// count stamped when the slot entered its `Peer` state.
    inbox_takes: Cell<u64>,
    /// The pumps whose `Peer` run-out found no take since its stamp, each
    /// waiting for PARSE's next take, which wakes them all.
    reader_waiters: WaitList<()>,
    /// How many pumps wait on `reader_waiters`: PARSE's guard, so a take
    /// with none waiting pays one load and one branch. A gauge, cell scope.
    reader_waiting: Cell<u64>,
    /// The marked slots whose receive is owed one `RecvArm` (ADR-0196
    /// A1.3): a pump's `QUIT` and the stop's mark have no loop context to
    /// push it, so RESPOND pushes it for each key still `Flushing` `Open`.
    /// At most one entry a mark, so at most the occupied slots.
    mark_rearms: RefCell<Vec<ConnKey>>,
    /// Node control-thread handle (id allocation + catalog persistence).
    control: RefCell<Option<Arc<ControlHandle>>>,
    /// DDL pumps parked on catalog persistence (ADR-0015 D3).
    ddl_waiters: WaitList<u8>,
    /// What this cell's validate leg of the index DDL program under the
    /// ticket reserved, until its apply or release leg (ADR-0216 D3):
    /// one program holds the ticket, so one slot.
    idx_reserved: RefCell<Option<idx_ddl::IdxReserved>>,
    /// The cell's retry delay for its own rebuild programs (ADR-0216 D6):
    /// before this instant of the loop's injected clock step (2) starts
    /// none, whichever request is next. A refused end alone writes it; 0 at
    /// the start, so a cell never refused waits for nothing. Volatile, as
    /// the requests are.
    idx_rebuild_due: Cell<Nanos>,
    /// The delay a refusal sets `idx_rebuild_due` by: `IDX_REBUILD_RETRY`
    /// unless a test host set another at or above its floor.
    #[cfg(feature = "test-support")]
    idx_rebuild_retry: Cell<Nanos>,
    /// The index id step (2) last started a program for: the next is the
    /// first asked after it, wrapping.
    #[cfg(feature = "doc")]
    idx_rebuild_after: Cell<Option<inf_store::IndexId>>,
    /// Whether the cell's one `idx-rebuild` slot holds a task (ADR-0233 D2):
    /// written by the task's own guard alone, set as its future begins and
    /// cleared as it ends, so step (2) asks no permit while it runs.
    idx_rebuild_held: Cell<bool>,
    /// The ticks step (2) still holds a due start, its two late-start plants'.
    #[cfg(any(inf_canary_ddl_rebuild_late, inf_canary_ddl_next_starts_late))]
    idx_rebuild_late: Cell<u8>,
    /// The `inf_canary_ddl_fan_once` plant's marks read already.
    #[cfg(inf_canary_ddl_fan_once)]
    idx_marks_seen: Cell<Vec<(usize, u64)>>,
    /// `INF.CKPT WAIT` pumps parked on checkpoint-board publications
    /// (M2-S20 — the persist-epoch waitlist class).
    ckpt_waiters: WaitList<u8>,
    /// Last persist epoch MAINTAIN observed (edge-detects wakes).
    ddl_epoch_seen: Cell<u64>,
    /// Last DDL-ticket generation MAINTAIN observed (ADR-0108 D1: a
    /// release wakes the pumps parked on the ticket).
    ddl_gen_seen: Cell<u64>,
    /// This cell's checkpoint quota (ADR-0159 A1.2): a producer reserves
    /// every unit its program will issue before its first effect. Wired
    /// with `control` by `set_control` (one call sets both); `None`
    /// exactly when it is.
    ckpt_quota: RefCell<Option<CkptQuota>>,
    /// This cell's sweep of the checkpoint board (ADR-0159 D4, A1.4): its
    /// completed observation, which all-cell `WAIT` and DROP pacing read,
    /// and `LASTSAVE`'s floor, which every `WAIT CELL k` on this cell
    /// raises as it confirms. Both write `node.lastsave`. Stepped once per
    /// MAINTAIN.
    ckpt_sweep: RefCell<BoardSweep>,
    /// Node is loading (M2-S15): commands without the LOADING flag answer
    /// `-LOADING` until every cell's recovery completes. One predictable
    /// `Cell<bool>` load on the command path; false forever after boot.
    loading: Cell<bool>,
    /// A test's command table, for the fork's misses (ADR-0143 A1.5). A
    /// shipped build reads the static `inf_wire::TABLE` instead
    /// ([`Shared::table_index`]), so no field of `Shared` moves for it.
    #[cfg(test)]
    table: Cell<&'static inf_wire::TableIndex>,
    /// Fabric-apply staged prefetch (M2.5 Phase H, ADR-0005 shape): FABRIC-IN
    /// stages drained applies, prefetches the whole batch's store lines, then
    /// executes. Off by default until its binding A/B (`--fabric-apply-prefetch`).
    apply_prefetch: Cell<bool>,
    /// Parse-batch staged prefetch (M2.5 Phase H, the ADR-0029 second lever —
    /// the same ADR-0005 shape on the client parse loop's local fast path):
    /// PARSE stages fast-path commands (flat copy + hash + probe-line
    /// prefetch), then executes the batch in parse order. Off by default
    /// until its binding A/B (`--parse-batch-prefetch`).
    parse_prefetch: Cell<bool>,
    /// Commands the parse stage executed, cumulative per boot, population
    /// this cell: the engagement count of a test that drives that entry.
    parse_stage_commands: Cell<u64>,
    /// Commands the planted zero-index tax ran (`inf_canary_zero_index_tax`,
    /// its build alone), cumulative per boot, population this cell: the
    /// plant's engagement, read through the bench's handle.
    #[cfg(inf_canary_zero_index_tax)]
    zero_index_tax: Cell<u64>,
    /// The defect planted in this cell's next numbered-db index bracket, a
    /// test host's entry ([`BracketPlant`]); its write takes it.
    #[cfg(all(feature = "doc", feature = "test-support"))]
    bracket_plant: Cell<Option<BracketPlant>>,
    /// A planted `TokenLost`'s begun bracket owes its loss: set at its begin,
    /// taken at its end after the body, in place of the commit half.
    #[cfg(all(feature = "doc", feature = "test-support"))]
    bracket_token_lost: Cell<bool>,
    /// De-async dispatch (M2.5 Phase H, ADR-0030 D4): the pump tries a
    /// synchronous fast path per command (single-owner remote `Apply`,
    /// local mirror) before constructing the `dispatch_one` future.
    /// Rejected by A/B (2026-07-10, ADR-0034): the machinery it removes
    /// measured ~2% of the natural mix — the L6 fast path was already
    /// near-zero-cost. Default off; kept as the A/B instrument for the
    /// S19 8-cell re-read (`--deasync-dispatch`).
    deasync_dispatch: Cell<bool>,
    /// M4.5-S37 step 1 (`bench-diagnostics` only): the blind-overwrite
    /// ceiling arm — a plain SET whose only candidate is cold skips the
    /// verifying read and inserts as if absent. Unsound by construction
    /// (the cold record is orphaned); it bounds the cold read's cost.
    #[cfg(feature = "bench-diagnostics")]
    pub(crate) blind_overwrite_ceiling: Cell<bool>,
}

/// Commands queued behind an active pump before recv is disarmed (bounded
/// everything — the backpressure watermark).
const PENDING_HIGH_WATER: usize = 1024;
/// Re-arm recv once the queue drains to this.
const PENDING_LOW_WATER: usize = 64;
/// Max fabric ops drained per FABRIC-IN step (bounded drain).
const FABRIC_DRAIN_MAX: usize = 1024;
/// The frames one FABRIC-IN drain at [`FABRIC_DRAIN_MAX`] can return, the
/// fabric's packed overshoot past its budget included: the room each
/// buffer kept one entry a drained frame reserves at the build, so none
/// grows under legal load (L5).
const FABRIC_DRAIN_FRAMES_MAX: usize = FABRIC_DRAIN_MAX + inf_fabric::DRAIN_FRAMES_PAST_BUDGET_MAX;
/// Replies (of any kind) awaiting in-order emission per connection; locals
/// executed eagerly behind a slow remote stage their bytes here.
const PENDING_REPLIES_MAX: usize = 256;
/// Reply-pool bounds: buffers kept per cell, and the largest buffer worth
/// keeping (anything bigger is freed, so one giant value can't pin memory).
/// Sized to the parked-reply working set — up to `conns × GATE_UNITS_PER_CONN_TASK`
/// `Bytes` gate values hold pool buffers at once on the natural-routing
/// leg; at 256 the pool exhausted and the overflow paid malloc/free per
/// reply (M2.5 Phase H allocator lever). Worst-case retention is
/// `REPLY_POOL_MAX × REPLY_POOL_BUF_CAP` = 16 MiB/cell, reached only if a
/// ≥ 4 KiB-reply workload actually held that many buffers concurrently
/// (the pool only keeps what the workload used; L5 note in the ledger).
const REPLY_POOL_MAX: usize = 4096;
const REPLY_POOL_BUF_CAP: usize = 4096;
/// Deferred-command pool bounds (`OwnedCmd` flat buffers), mirroring the
/// reply pool: the queue depth behind an active pump is bounded by
/// `PENDING_HIGH_WATER` per connection, and buffers recycle at dispatch.
const CMD_POOL_MAX: usize = 4096;
const CMD_POOL_BUF_CAP: usize = 4096;
/// Argv views for dispatch live on the stack up to this arity (M2.5
/// Phase H: `OwnedCmd::slices` was one heap `Vec` per dispatched command);
/// wider commands (MSET…) fall back to the heap.
const ARGV_INLINE: usize = 16;
/// Hard cap on wheel fires per expiry MAINTAIN slice — the debt-aware
/// escalation (M1-S05) may multiply the deficit budget, never exceed this.
const MAX_EXPIRY_FIRES_PER_SLICE: u32 = 4096;
/// Wheel cursor steps, and sweep slots, one Maintenance unit pays for: a
/// step or a slot is one table read, where a fire is a bounded group walk
/// and costs a unit by itself (ADR-0008 A1 rule 6).
const EXPIRY_WALK_PER_UNIT: u32 = 64;

/// SCAN cursor layout (M1-S02): `{cell:16 | per-cell cursor:48}`.
const SCAN_CELL_SHIFT: u32 = 48;
const SCAN_LOCAL_MASK: u64 = (1 << SCAN_CELL_SHIFT) - 1;

/// The store one applied command addressed (review of 2026-08-30,
/// F-L19-05 / ADR-0105): a replay model must apply the same argv to the
/// same store, so the apply seam names it. Mirrors `ConnCx::{db, ns}` as
/// they stood *when the command executed* — before a conn-state command
/// (`SELECT`, `INF.NS USE`) takes effect — and the `(db | ns)` an
/// `Apply`/`ApplyNs` leg carried on the owner side.
#[derive(Copy, Clone, PartialEq, Eq, PartialOrd, Ord, Debug)]
pub enum ExecScope {
    /// Numbered database `db` of the default namespace.
    Db(u16),
    /// A named namespace.
    Ns(NsId),
    /// The connection's configured default namespace is unavailable
    /// (`--conn-default-ns` fail-closed state, M4.5-S40): data commands
    /// answered the typed refusal against no store.
    Unavailable,
}

impl ExecScope {
    fn of(cx: &ConnCx) -> ExecScope {
        match cx.ns {
            ConnNamespace::Named(ns) => ExecScope::Ns(ns),
            ConnNamespace::Default => ExecScope::Db(cx.db),
            ConnNamespace::RequiredUnavailable => ExecScope::Unavailable,
        }
    }
}

/// Where an applied command came from.
#[derive(Copy, Clone, PartialEq, Eq, Debug)]
pub enum ExecOrigin {
    /// A connection on this cell (slab slot, generation).
    Conn(u32, u32),
    /// A fabric `Apply` on behalf of the origin cell.
    Fabric(CellId),
}

/// Who composed an `Apply`'s argv (ADR-0115): a plane program — the move
/// legs, the pub/sub and DDL fabric vocabulary — or a client whose command
/// the plane forwards or scatters. Rides the codec's program mark; the
/// receiver executes `INTERNAL` rows and the pre-registry vocabulary only
/// under `Program`.
#[derive(Copy, Clone, PartialEq, Eq, Debug)]
enum ApplyOrigin {
    Client,
    Program,
}

/// One cell's data plane. Construct per cell, drive with
/// [`CellLoop::run_iteration`](inf_runtime::CellLoop::run_iteration).
pub struct ServerPlane<
    O: PlaneObserver + 'static = NoopObserver,
    F: SegmentFs + Clone + 'static = StdSegmentFs,
> {
    shared: Rc<Shared<O, F>>,
    listener: RawFd,
    /// The one handle that inserts a client row: an accept registers its
    /// client through it, and no command's context holds it.
    admission: crate::ClientAdmission,
    started: bool,
    /// Recv completions staged from step 1 for PARSE+EXECUTE (step 3+4).
    inbox: Vec<(ConnKey, BufferId, u32)>,
    /// Reusable FABRIC-IN scratch: owner-side reply bytes for this drain,
    /// one reply opened per op it answers.
    reply_scratch: ReplyStream,
    /// Fabric-apply prefetch batch (reused across FABRIC-IN steps).
    apply_stage: Vec<StagedApply>,
    apply_stage_bytes: Vec<u8>,
    /// Parse-batch prefetch stage (M2.5 Phase H, ADR-0029 lever 2; reused
    /// across PARSE steps — one connection buffer at a time, flushed at
    /// every barrier).
    parse_stage: Vec<StagedParse>,
    parse_stage_bytes: Vec<u8>,
    /// Reusable FABRIC-IN scratch: replies staged while the fabric is
    /// borrowed by `drain`, sent the moment it ends.
    staged_replies: Vec<(CellId, FabricToken, StagedReply)>,
    /// The wakes one FABRIC-IN pass's step results owe.
    stream_wakes: stream_consumer::StreamWakes,
    /// The producer's step answers of one FABRIC-IN and their chunks.
    #[cfg(feature = "doc")]
    producer_out: stream_producer::ProducerOut,
    /// A test node's reply order: each drain's replies newest first, so an
    /// origin's fan reads its legs' replies out of send order; and the
    /// largest drain so reversed, the hook's engagement.
    #[cfg(test)]
    reverse_replies: bool,
    #[cfg(test)]
    reversed_batch_max: usize,
    /// Doorbell-wakeup park board (M0-R1): this cell sets `[cell]` in the
    /// park handshake; peers read it at flush. Single-writer per slot — the
    /// same blessed class as the fabric doorbells, NOT shared mutable
    /// data-plane state.
    park_flags: Option<Arc<Vec<AtomicBool>>>,
    /// `expiry_debt` backlog (ms the wheel trails `now`) from the previous
    /// expiry slice — drives the M1-S05 debt-aware budget escalation.
    expiry_lag: u64,
    /// Last CONFIG-store version pushed into the keyspace (M1-E3
    /// `hot-per-cell` sweep — one u64 compare per MAINTAIN, no re-parse).
    config_pushed: u64,
    /// The accept retry's timer owner (ADR-0154 D4), reserved by `new`
    /// before the loop exists.
    accept_retry: TimerOwner,
    /// What the durable plane takes once, at its build: the durable roles'
    /// timer owners, reserved with the accept retry's, and the seat of the
    /// cell's one ack gate, answered by the pool's build (ADR-0177 D5).
    /// `None` from then on; a cell whose durable plane is never enabled
    /// keeps them unused.
    durable_owners: Option<DurableOwners>,
    /// Accepted fds are TCP sockets (`infinityd`, the e2e harness): the
    /// plane sets `tcp-keepalive` on them (ADR-0123 D3). The DST models
    /// no TCP stack and leaves this off.
    tcp_transport: bool,
    /// Last manual-checkpoint epoch observed on the control handle
    /// (M2-S10 — one relaxed load per MAINTAIN, edge-detected).
    ckpt_epoch_seen: u64,
    /// Early fabric publish at the head of MAINTAIN (M2.5-S21 lever,
    /// A/B-gated): remote ops staged during EXECUTE reach peers before
    /// this cell's MAINTAIN/LOG/RESPOND instead of at step 8.
    early_fabric_flush: bool,
    /// In-flight loop-resident boot recovery (M2-S15); `None` once this
    /// cell's log is recovered (or on memory-only cells).
    boot: Option<BootRecovery<F>>,
    /// Fatal boot-recovery error (§8.4): the assembly polls this after
    /// each iteration and fail-stops the process.
    boot_error: Option<std::io::Error>,
    /// Node recovery board while any cell is still loading (M2-S15);
    /// dropped once `all_ready` is observed.
    loading_board: Option<Arc<RecoveryBoard>>,
    /// MAINTAIN countdown for the memory-board publication (M3-S25): the
    /// keyspace-report walk is cheap but not free, so peers' `INFO`
    /// totals refresh on a coarse cadence instead of every iteration.
    memory_publish_in: u32,
    /// This cell's stop-checkpoint credit (ADR-0159 D3) until a stop takes
    /// it; wired with the control handle by `set_control`.
    final_credit: Option<CkptFinalCredit>,
    /// This cell's tier-file transport part (ADR-0156 D2) from its arrival
    /// until `enable_durable` moves it into the tier cell's grants; held
    /// here, it is the stop's to retire (a cell still recovering).
    held_part: Option<crate::tier_retire::CellPart<F::File>>,
    /// The tier-file retirement role's owner (ADR-0154 A1) until
    /// `enable_durable` hands it to the tier cell; a cell with no durable
    /// plane keeps it Idle here, as it keeps the everysec role's.
    tier_retire_timer: Option<inf_runtime::TimerOwner>,
    /// The graceful stop (ADR-0124 D2); `None` while serving.
    stop: Option<StopDrive>,
    /// Take a checkpoint before the final sync of a stop (D2 step 3).
    stop_checkpoint: bool,
}

/// One cell's loop-resident boot recovery (M2-S15): the [`Recovery`]
/// machine plus the config that seeds `enable_durable` on completion.
struct BootRecovery<F: SegmentFs> {
    rec: Recovery<F>,
    /// The filesystem tier, cloned into the ckpt/manifest drivers at
    /// `enable_durable` (M2-S19: `StdSegmentFs` on the node, `SimDisk`
    /// in the simulator).
    fs: F,
    cfg: DurableConfig,
    cell_id: u16,
    /// Earliest next step under the test-only throttle (`Nanos(0)` = now).
    next_due: Nanos,
    /// M4.5-S39d: the phase the previous step ran and the loop instant it
    /// ran at — the delta to the next step is that phase's time.
    last_step: Option<(RecoverPhase, Nanos)>,
}

/// An owner-side reply produced during the FABRIC-IN drain (ranges index
/// into the reply scratch buffer).
enum StagedReply {
    /// A reply's bytes in the drain's scratch with its outcome, read from
    /// the reply's writer, never chosen (ADR-0190 D2).
    Bytes(usize, usize, ReplyOutcome),
    Int(i64),
    Nil,
    /// The adopt ack (ADR-0128), or an applied namespace DDL leg
    /// (ADR-0189 D5): its variant is all it carries, and it returns the
    /// origin's credit.
    Ok,
    /// Typed refusal for an op the M0 plane does not speak.
    Refused,
    /// An opened stream and its frame's bytes: its `StreamReady` (ADR-0229 D4).
    #[cfg(feature = "doc")]
    Stream(inf_fabric::StreamId, u64),
}

/// Where a cell is in its graceful stop (ADR-0124 D2): `Serving` until
/// [`ServerPlane::request_stop`]; `Draining` while connections flush and
/// close; `Quiet` once none is live — the cell still applies peers' hops
/// and waits for the assembly's [`ServerPlane::finish_stop`] (every cell
/// quiet: no client-driven hop is in flight anywhere); then the stop
/// checkpoint publishes and the final sync lands; `Drained` once nothing
/// durable is in motion.
#[derive(Copy, Clone, PartialEq, Eq, Debug)]
pub enum StopPhase {
    Serving,
    Draining,
    Quiet,
    Drained,
}

/// A cell's connection owners, as [`ServerPlane::conn_owners`] reads them:
/// raw counts, which the simulator compares (ADR-0177 D2's O1).
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct ConnOwners {
    /// `conn` tasks whose slots the executor holds: alive, and Retired (a
    /// finished task whose slot a waker or a queued wake still names, until
    /// the `run_ready` that reclaims it).
    pub held: u32,
    /// Of `held`, the Retired.
    pub retired: u32,
    /// Occupied connection slots: the slab's count.
    pub slots: usize,
    /// The `conn` class's slots, the cell's connection share `C`.
    pub share: u32,
}

/// What a cell's stop waits on (ADR-0199 D3): the wait the drain's last
/// MAINTAIN step returned from. Every wait of the drive names its variant,
/// so a stop that cannot end says why, beside its phase.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum StopHold {
    /// Connection slots still occupied: flushing, closing or draining.
    Connections { live: usize },
    /// This cell is `Quiet`; the assembly has not yet seen every cell
    /// `Quiet` ([`ServerPlane::finish_stop`]).
    NodeQuiet,
    /// The stop checkpoint of this epoch is not yet published on the
    /// cell's board slot.
    StopCheckpoint { epoch: u64 },
    /// The final sync was requested in this step.
    FinalSyncRequested,
    /// The durable cell is not quiescent: the first of its terms that
    /// holds it.
    Durable(DrainHold),
    /// The tier-file transport is not retired: where it stands (a job out,
    /// the worker's lane not yet released, a block not yet freed).
    Transport(crate::tier_retire::TransportPhase),
}

/// The drain's own state (one `Option` check per MAINTAIN while serving).
struct StopDrive {
    phase: StopPhase,
    /// Every occupied slot has had the stop's mark.
    conns_marked: bool,
    /// The assembly saw every cell `Quiet` (`finish_stop`).
    finish: bool,
    /// The stop checkpoint (ADR-0159 D3).
    checkpoint: StopCheckpoint,
    final_sync_requested: bool,
    /// The wait the last step returned from; `None` before the first step
    /// and once `Drained`.
    hold: Option<StopHold>,
}

/// A stop's checkpoint (ADR-0159 D3): the cell's final credit until the
/// drain issues it — once, after every cell is `Quiet` — then the epoch
/// the drain waits for this cell to publish.
enum StopCheckpoint {
    /// No control plane is wired: the stop takes no checkpoint.
    Unwired,
    Ready(CkptFinalCredit),
    Requested(CheckpointEpoch),
}

/// Why [`ServerPlane::new`] built no plane: what was built dropped while
/// the census assembles, and of its node only the boot arrival it owed, if
/// any, was taken, and dropped, failing its group; nothing was written.
#[derive(Clone, PartialEq, Eq, Debug)]
pub enum PlaneBuildError {
    /// The keyspace's seed was refused (ADR-0189 D4): a catalog the seeding
    /// refuses, a spec refused, or a seeded table's build refused.
    Seed(inf_store::NsError),
    /// The timer assembly was refused.
    Timers(TimerAssemblyError),
    /// A per-origin deque was refused (ADR-0177 D6): the mesh's credits
    /// past their ceiling, or the allocator.
    Parked(inf_foundation::bounded::CapError),
    /// The task classes' caps or their registration were refused
    /// (ADR-0177 D1, D2): a connection share past its ceiling.
    Tasks(inf_foundation::bounded::CapError),
    /// The executor's storage was refused (ADR-0177 D2).
    Executor(inf_runtime::ExecutorInitError),
    /// A plane-start pump found its class full at assembly: the class's
    /// cap is short of the plane's own demand.
    Assembly(inf_foundation::bounded::AssemblyFull),
    /// The fabric gate's holders were refused (ADR-0177 D4): `H` past its
    /// ceiling, or the allocator.
    Gate(inf_foundation::bounded::CapError),
    /// The pair-charge map's cap or build (ADR-0229 D7).
    PairCharges(inf_foundation::bounded::CapError),
    /// The cell's wait nodes were refused (ADR-0177 D5).
    WaitNodes(inf_foundation::bounded::CapError),
    /// A keyed wait list's keys were refused (ADR-0177 D5): the cells past
    /// their ceiling, the map's build, or a key past its cap.
    Waiters(inf_runtime::KeysRefused),
    /// The producer's stream limits were refused (ADR-0229 D9): a node of
    /// more cells than a cell's stream slots.
    ReplyStreams(inf_foundation::bounded::CapError),
}

/// The plane's fabric gate (ADR-0177 D4); under `fault-points` with its
/// holder slots at the first generation `config` names.
fn build_gate(
    config: &crate::config::ConfigStore,
    origin: u16,
    units: u32,
    holders: Option<inf_foundation::bounded::Cap>,
    census: &Rc<CapCensus>,
    nodes: &WaitNodes,
) -> Result<FabricGate<OwnedOutcome>, inf_foundation::bounded::CapError> {
    #[cfg(feature = "fault-points")]
    if let Some(first) = config.gate_first_generation() {
        return FabricGate::build_at_generation(origin, units, holders, census, nodes, first);
    }
    #[cfg(not(feature = "fault-points"))]
    let _ = config;
    FabricGate::build(origin, units, holders, census, nodes)
}

impl core::fmt::Display for PlaneBuildError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            // A refused seed is the boot's error, and its text is the
            // refusal's `Debug`, which names the variant and its fields.
            PlaneBuildError::Seed(refused) => write!(f, "{refused:?}"),
            PlaneBuildError::Timers(refused) => write!(f, "{refused}"),
            PlaneBuildError::Parked(refused) => write!(f, "a per-origin deque: {refused}"),
            PlaneBuildError::Tasks(refused) => write!(f, "the plane's task classes: {refused}"),
            PlaneBuildError::Executor(refused) => write!(f, "{refused}"),
            PlaneBuildError::Assembly(refused) => write!(f, "{refused}"),
            PlaneBuildError::Gate(refused) => write!(f, "the fabric gate: {refused}"),
            PlaneBuildError::PairCharges(refused) => write!(f, "the pair charges: {refused}"),
            PlaneBuildError::WaitNodes(refused) => write!(f, "the wait nodes: {refused}"),
            PlaneBuildError::Waiters(refused) => write!(f, "{refused}"),
            PlaneBuildError::ReplyStreams(refused) => write!(f, "the reply streams: {refused}"),
        }
    }
}

impl std::error::Error for PlaneBuildError {}

/// What [`ServerPlane::new`] returns: the plane, its cell's serve mark, its
/// cell's timer set and its cell's executor.
type PlaneOwners<O, F> = (ServerPlane<O, F>, ServeMark, TimerSet, CellExecutor);

impl<O: PlaneObserver + 'static, F: SegmentFs + Clone + 'static> ServerPlane<O, F> {
    /// `listener` must be a listening fd this plane's driver will own.
    /// Returns the plane, its cell's serve mark, its cell's timer set and its
    /// cell's executor, its plane-start pumps made (ADR-0177 D2):
    /// the cap census is built here, once, with `cell`; then on it the
    /// keyspace from `seed` ([`KeyspaceSeed::build`], its one builder), so
    /// every capped store of the cell registers on that census; then the set
    /// and the server's timer owners (`ServerTimers::build`, their one
    /// constructor), before anything is written to `node`; the plane keeps
    /// the owners, and `node` is written once nothing can refuse. The host
    /// hands the mark and the set to the cell's loop, which takes the mark
    /// as its first iteration begins (ADR-0163 D2, ADR-0154 D1, ADR-0189
    /// D4). A node in a boot group arrives here, last: its arrival completes
    /// with plane start's witness, which exists only once every owner of the
    /// cell does, and nothing fallible follows it (ADR-0149 D1).
    ///
    /// # Errors
    /// A [`PlaneBuildError`]: no plane, what was built dropped while the
    /// census assembles, and nothing written to `node`; of `node` only its
    /// boot arrival, if it owed one, was taken, and dropped, failing its
    /// group, so no peer arms its listener (ADR-0149 D1). The timer
    /// assembly's is derived never on a correct build but for the
    /// allocator's refusal; a deque's, but for the allocator's and a mesh
    /// past `FABRIC_CREDITS_PER_PEER_MAX` that no mesh check passed.
    #[allow(clippy::too_many_arguments)] // construction-time wiring, not an API surface
    pub fn new(
        cell: CellId,
        cells: u16,
        listener: RawFd,
        seed: KeyspaceSeed,
        fabric: CellFabric,
        node: Rc<NodeInfo>,
        admission: crate::ClientAdmission,
        observer: O,
        route_local_only: bool,
    ) -> Result<(ServerPlane<O, F>, ServeMark, TimerSet, CellExecutor), PlaneBuildError> {
        // Taken before the build's first owner, so each of its refusals drops
        // the arrival and fails the group; completing it takes the witness
        // only a started plane returns (ADR-0149 D1).
        let arrival = node.take_boot_arrival();
        let (built, started) = Self::build(
            cell,
            cells,
            listener,
            seed,
            fabric,
            node,
            admission,
            observer,
            route_local_only,
        )?;
        if let Some(arrival) = arrival {
            arrival.complete(started);
        }
        Ok(built)
    }

    /// [`new`](Self::new)'s build: every owner of the cell, then plane start,
    /// whose witness it returns beside them; `node` is written after plane
    /// start, the build's last refusal.
    #[allow(clippy::too_many_arguments)] // construction-time wiring, not an API surface
    fn build(
        cell: CellId,
        cells: u16,
        listener: RawFd,
        seed: KeyspaceSeed,
        fabric: CellFabric,
        node: Rc<NodeInfo>,
        admission: crate::ClientAdmission,
        observer: O,
        route_local_only: bool,
    ) -> Result<(PlaneOwners<O, F>, PlaneStarted), PlaneBuildError> {
        let (census, serve_mark) = CapCensus::new(cell);
        let share = node.config.borrow().boot_share(cells);
        let caps = crate::limits::plane_task_caps(share, cells).map_err(PlaneBuildError::Tasks)?;
        // `H` is checked against the key's index field before anything is built.
        let holders = crate::limits::gate_holders(&caps, cells, fabric.data_credits())
            .map_err(PlaneBuildError::Gate)?;
        let mut layout = ExecutorLayout::new(&census);
        let tasks =
            PlaneTasks::register::<O, F>(&mut layout, &caps).map_err(PlaneBuildError::Tasks)?;
        let mut executor = layout.build().map_err(PlaneBuildError::Executor)?;
        // The cell's wait nodes, one for each task slot, before any wait list (ADR-0177 D5).
        let node_cap = crate::limits::wait_nodes(&caps).map_err(PlaneBuildError::WaitNodes)?;
        let WaitPool { nodes: wait_nodes, seat: ack_seat } =
            WaitNodes::build(node_cap, &census).map_err(PlaneBuildError::WaitNodes)?;
        let streams =
            crate::limits::reply_stream_limits(cells).map_err(PlaneBuildError::ReplyStreams)?;
        let store = seed.build(&census, Some(streams)).map_err(PlaneBuildError::Seed)?;
        #[cfg(feature = "doc")]
        let producer =
            StreamMark::build(streams.streams_max).map_err(PlaneBuildError::ReplyStreams)?;
        let (timer_set, timers) = ServerTimers::build(&census).map_err(PlaneBuildError::Timers)?;
        let parked = ParkedDeques::build(cell, cells, fabric.data_credits(), &census)
            .map_err(PlaneBuildError::Parked)?;
        let units = crate::limits::gate_units(&caps);
        let gate = build_gate(&node.config.borrow(), cell.0, units, holders, &census, &wait_nodes)
            .map_err(PlaneBuildError::Gate)?;
        // The keyed lists, each key held from the build (ADR-0177 D5): the credit list's peers,
        // and the one key the DDL and checkpoint pumps wait on.
        let credit_keys = crate::limits::credit_waiter_keys(cells)
            .map_err(|refused| PlaneBuildError::Waiters(inf_runtime::KeysRefused::Cap(refused)))?;
        let peers = (0..cells).filter(|&peer| peer != cell.0).map(CellId);
        // Canary: the credit list's build also holds the cell's own id.
        #[cfg(inf_canary_credit_waiter_key_extra)]
        let peers = peers.chain([cell]);
        let credit_waiters = WaitList::keyed(&wait_nodes, credit_keys, &census, peers)
            .map_err(PlaneBuildError::Waiters)?;
        let head_keys = crate::limits::pair_head_keys(cells)
            .map_err(|refused| PlaneBuildError::Waiters(inf_runtime::KeysRefused::Cap(refused)))?;
        let heads = (0..cells).filter(|&peer| peer != cell.0).map(CellId);
        let pair_heads = WaitList::keyed(&wait_nodes, head_keys, &census, heads)
            .map_err(PlaneBuildError::Waiters)?;
        let step_keys = crate::limits::step_waiter_keys(cells)
            .map_err(|refused| PlaneBuildError::Waiters(inf_runtime::KeysRefused::Cap(refused)))?;
        let step_peers = (0..cells).filter(|&peer| peer != cell.0).map(CellId);
        let step_waiters = WaitList::keyed(&wait_nodes, step_keys, &census, step_peers)
            .map_err(PlaneBuildError::Waiters)?;
        // Canary: the DDL list's build holds a second key.
        #[cfg(inf_canary_ddl_waiter_key_extra)]
        let ddl_keys_held = [0u8, 1];
        #[cfg(not(inf_canary_ddl_waiter_key_extra))]
        let ddl_keys_held = [0u8];
        let ddl_keys = Some(crate::limits::DDL_WAITER_KEYS);
        let ddl_waiters = WaitList::keyed(&wait_nodes, ddl_keys, &census, ddl_keys_held)
            .map_err(PlaneBuildError::Waiters)?;
        // Canary: the checkpoint list's build holds a second key.
        #[cfg(inf_canary_ckpt_waiter_key_extra)]
        let ckpt_keys_held = [0u8, 1];
        #[cfg(not(inf_canary_ckpt_waiter_key_extra))]
        let ckpt_keys_held = [0u8];
        let ckpt_keys = Some(crate::limits::CKPT_WAITER_KEYS);
        let ckpt_waiters = WaitList::keyed(&wait_nodes, ckpt_keys, &census, ckpt_keys_held)
            .map_err(PlaneBuildError::Waiters)?;
        let reader_waiters = WaitList::unit(&wait_nodes);
        // ADR-0123 D5: the connection knobs before the first accept.
        let knobs = crate::config::conn_knobs(&node.config.borrow(), cells);
        let (fabric, fan_reserve) =
            PlaneFabric::new(fabric, &census).map_err(PlaneBuildError::PairCharges)?;
        let gated = Rc::new(GatedBook::new(parked.gated, Rc::clone(&node)));
        let plane = ServerPlane {
            shared: Rc::new(Shared {
                cell,
                cells,
                router: SlotRouter::new_contiguous(cells),
                hasher: store.hasher(),
                route_local_only,
                stall_until: Cell::new(Nanos(0)),
                store: RefCell::new(store),
                fabric: RefCell::new(fabric),
                conns: RefCell::new(ConnSlab::new(
                    usize::try_from(caps.conn.entries_max()).unwrap_or(usize::MAX),
                )),
                gate: RefCell::new(gate),
                wait_nodes,
                credit_waiters,
                pair_heads,
                step_waiters,
                observer: Observed::new(observer),
                node,
                now: Cell::new(Nanos(0)),
                reply_pool: RefCell::new(Vec::new()),
                cmd_pool: RefCell::new(Vec::new()),
                reply_pool_bytes: Cell::new(0),
                cmd_pool_bytes: Cell::new(0),
                recv_dropped: Cell::new(0),
                accept_errors: Cell::new(0),
                nested_batch_ops_dropped: Cell::new(0),
                stream_ops_unowned: Cell::new(0),
                #[cfg(feature = "doc")]
                producer,
                accept_handoff: Cell::new(false),
                handoff_next: Cell::new(0),
                adopted: RefCell::new(Vec::new()),
                adopt_acks: RefCell::new(Vec::new()),
                pubsub: RefCell::new(PubSubCell::new(cells)),
                owner_pubs: RefCell::new(parked.owner_pubs),
                pub_pump_parked: Cell::new(false),
                fan_reserve: Cell::new(Some(fan_reserve)),
                knobs: Cell::new(knobs),
                parser_limits: Cell::new(ParserLimits::default()),
                durable: RefCell::new(None),
                census,
                tier: RefCell::new(None),
                ns_applies: RefCell::new(parked.ns_applies),
                ns_pump_parked: RefCell::new(vec![false; usize::from(cells)]),
                gated,
                gated_pump_parked: Cell::new(false),
                tasks,
                peer_pumps: core::cell::OnceCell::new(),
                inbox_takes: Cell::new(0),
                reader_waiters,
                reader_waiting: Cell::new(0),
                mark_rearms: RefCell::new(Vec::new()),
                control: RefCell::new(None),
                ddl_waiters,
                idx_reserved: RefCell::new(None),
                idx_rebuild_due: Cell::new(Nanos(0)),
                #[cfg(feature = "test-support")]
                idx_rebuild_retry: Cell::new(crate::limits::IDX_REBUILD_RETRY),
                #[cfg(feature = "doc")]
                idx_rebuild_after: Cell::new(None),
                idx_rebuild_held: Cell::new(false),
                #[cfg(any(inf_canary_ddl_rebuild_late, inf_canary_ddl_next_starts_late))]
                idx_rebuild_late: Cell::new(if cfg!(inf_canary_ddl_rebuild_late) { 2 } else { 0 }),
                #[cfg(inf_canary_ddl_fan_once)]
                idx_marks_seen: Cell::new(Vec::new()),
                ckpt_waiters,
                ddl_epoch_seen: Cell::new(0),
                ddl_gen_seen: Cell::new(0),
                ckpt_quota: RefCell::new(None),
                #[cfg(not(inf_canary_ckpt_sweep_own_slot_zero))]
                ckpt_sweep: RefCell::new(BoardSweep::new(cell)),
                // Canary: every cell's sweep watches slot 0 as its own.
                #[cfg(inf_canary_ckpt_sweep_own_slot_zero)]
                ckpt_sweep: RefCell::new(BoardSweep::new(CellId(0))),
                loading: Cell::new(false),
                #[cfg(test)]
                table: Cell::new(&inf_wire::TABLE),
                apply_prefetch: Cell::new(false),
                parse_prefetch: Cell::new(false),
                parse_stage_commands: Cell::new(0),
                #[cfg(inf_canary_zero_index_tax)]
                zero_index_tax: Cell::new(0),
                #[cfg(all(feature = "doc", feature = "test-support"))]
                bracket_plant: Cell::new(None),
                #[cfg(all(feature = "doc", feature = "test-support"))]
                bracket_token_lost: Cell::new(false),
                deasync_dispatch: Cell::new(false),
                #[cfg(feature = "bench-diagnostics")]
                blind_overwrite_ceiling: Cell::new(false),
            }),
            listener,
            admission,
            started: false,
            inbox: Vec::new(),
            reply_scratch: ReplyStream::new(Vec::new()),
            apply_stage: Vec::new(),
            apply_stage_bytes: Vec::new(),
            parse_stage: Vec::new(),
            parse_stage_bytes: Vec::new(),
            staged_replies: Vec::new(),
            stream_wakes: stream_consumer::StreamWakes::for_drain(),
            #[cfg(feature = "doc")]
            producer_out: stream_producer::ProducerOut::for_drain(),
            #[cfg(test)]
            reverse_replies: false,
            #[cfg(test)]
            reversed_batch_max: 0,
            park_flags: None,
            expiry_lag: 0,
            // MAX forces one push on the first MAINTAIN (boot-time config).
            config_pushed: u64::MAX,
            accept_retry: timers.accept_retry,
            durable_owners: Some(DurableOwners { timers: timers.durable, ack_seat }),
            tcp_transport: false,
            ckpt_epoch_seen: 0,
            early_fabric_flush: false,
            boot: None,
            boot_error: None,
            loading_board: None,
            memory_publish_in: 1,
            final_credit: None,
            held_part: None,
            tier_retire_timer: Some(timers.tier_retire),
            stop: None,
            stop_checkpoint: true,
        };
        // Plane start (ADR-0177 D2): the peer pumps, in the cell's setup,
        // before its loop exists; each parks at its first poll.
        let (peer_pumps, started) = tasks::start_peer_pumps(&mut executor, &plane.shared)
            .map_err(PlaneBuildError::Assembly)?;
        let set = plane.shared.peer_pumps.set(peer_pumps);
        debug_assert!(set.is_ok(), "plane start runs once");
        // The node's writes, past the last refusal: a refused build leaves
        // `node` as it came, but for the arrival `new` took.
        let node = &plane.shared.node;
        node.cell.set(cell.0);
        node.cells.set(cells);
        node.cap_census.replace(Some(Rc::clone(&plane.shared.census)));
        Ok(((plane, serve_mark, timer_set, executor), started))
    }

    /// Starts loop-resident boot recovery (M2-S15): the cell serves from
    /// its first iteration — answering `-LOADING` per the wire-layer gate —
    /// while MAINTAIN replays the cell log in bounded steps;
    /// [`enable_durable`](Self::enable_durable) fires internally on
    /// completion and the cell's board slot flips ready. Requires
    /// [`set_control`](Self::set_control) first (the board lives there).
    /// `now` is the injected clock instant recovery replays records under
    /// (one instant for the whole replay — L7, same contract as
    /// `open_cell_log`). `pinned` is the pin of the loop that will drive
    /// this cell (ADR-0222 D3), asked before the first read whether its ring
    /// holds `cfg.data_dir` and the path still names that directory: where
    /// not, nothing is recovered, the cell stays loading, and
    /// [`take_boot_error`](Self::take_boot_error) has the refusal.
    ///
    /// # Panics
    /// If the control handle is not wired yet.
    pub fn begin_recovery(
        &mut self,
        fs: F,
        cfg: &DurableConfig,
        cell_id: u16,
        now: Nanos,
        pinned: &Pinned,
    ) {
        let board = {
            let control = self.shared.control.borrow();
            let control = control.as_ref().expect("set_control before begin_recovery");
            Arc::clone(control.recovery_board())
        };
        self.loading_board = Some(board);
        self.shared.loading.set(true);
        if let Err(refused) = crate::data_dir_lock::still_owned(pinned, &cfg.data_dir) {
            self.boot_error = Some(std::io::Error::other(refused));
            return;
        }
        let anchor = self.shared.wall_anchor();
        self.boot = Some(BootRecovery {
            // Loop-resident boots defer boot-metadata fsyncs into driver
            // barriers (M2.5-S01): ready never blocks on the device.
            rec: Recovery::new(
                fs.clone(),
                cell_id,
                cfg,
                anchor,
                now,
                Rc::clone(&self.shared.census),
            )
            .deferred_boot_sync(),
            fs,
            cfg: cfg.clone(),
            cell_id,
            next_due: Nanos(0),
            last_step: None,
        });
    }

    /// Fatal boot-recovery error, if one occurred (§8.4 fail-stop): the
    /// assembly polls this after each iteration and refuses to serve.
    pub fn take_boot_error(&mut self) -> Option<std::io::Error> {
        self.boot_error.take()
    }

    /// One bounded boot-recovery step (M2-S15), driven from MAINTAIN.
    /// Unthrottled boots replay flat-out (`before_park` keeps the loop
    /// polling); the test-only throttle paces steps against the loop
    /// clock, bounded below by the park timeout.
    fn drive_recovery(&mut self, cx: &mut LoopCx<'_>) {
        let Some(boot) = self.boot.as_mut() else { return };
        if cx.now < boot.next_due {
            return;
        }
        // Publish the phase BEFORE stepping (M2.5-S01): a step that stalls
        // inside the kernel leaves the board naming the stuck phase, so a
        // wedged cell is diagnosable from the control thread's narration
        // instead of silent (the ADR-0022 D7 signature).
        // Per-phase time (M4.5-S39d): the loop clock between consecutive
        // steps is the earlier step's phase — one injected instant per
        // iteration, never an ambient clock in cell code (L7).
        let phase = boot.rec.phase();
        if let Some((prev, at)) = boot.last_step.replace((phase, cx.now)) {
            boot.rec.credit_phase_time(prev, cx.now.0.saturating_sub(at.0));
        }
        if let Some(board) = &self.loading_board {
            board.slot(boot.cell_id).publish_phase(phase.code());
        }
        let before = boot.rec.bytes_consumed();
        let step = {
            let mut store = self.shared.store.borrow_mut();
            boot.rec.step(&mut store, boot.cfg.recover.step_bytes)
        };
        // Pace on bytes actually read — never the slack credits progress
        // also carries (a near-empty prealloc'd segment must not charge
        // its extent to the throttle clock).
        let used = boot.rec.bytes_consumed() - before;
        if used > 0 {
            if let Some(rate) = boot.cfg.recover.throttle_bytes_per_sec {
                let delay = used.saturating_mul(1_000_000_000) / rate.max(1);
                boot.next_due = Nanos(cx.now.0.saturating_add(delay));
            }
            // Charged, never budget-gated: boot replay outranks the idle
            // maintenance classes (foreground is `-LOADING`-only here).
            cx.charge(GroupClass::Maintenance, u32::try_from(used / 1024).unwrap_or(u32::MAX));
        }
        if let Some(board) = &self.loading_board {
            let (segs_done, segs_total) = boot.rec.segments_progress();
            board.slot(boot.cell_id).publish(
                boot.rec.bytes_done(),
                boot.rec.bytes_total(),
                segs_done,
                segs_total,
            );
        }
        match step {
            Ok(RecoveryProgress::Working) => {}
            Ok(RecoveryProgress::Complete) => {
                let mut boot = self.boot.take().expect("boot present");
                let fs = boot.fs;
                let barrier_dirs = boot.rec.take_boot_barrier_dirs();
                let recovered_tiers = boot.rec.take_recovered_tiers();
                let (rotor, stats, seed) = boot.rec.finish();
                match self.enable_durable(fs, &boot.cfg, boot.cell_id, rotor, seed) {
                    Ok(()) => {
                        // Recovered tiered namespaces' plane half
                        // (M4-S26; ADR-0057 D6): the flush pipeline
                        // resumes with the manifested catalog and the
                        // cold-read table inherits the boot-opened fds.
                        if let Err(err) = self.install_recovered_tiers(recovered_tiers) {
                            self.boot_error = Some(err);
                            return;
                        }
                        // Boot-metadata durability rides driver barriers at
                        // the head of the commit ledger (M2.5-S01): every
                        // durable ack is fenced behind them by the
                        // done-prefix rule; ready flips now, without
                        // waiting on the device.
                        if let Some(cell) = self.shared.durable.borrow_mut().as_mut() {
                            cell.arm_boot_barriers(cx, barrier_dirs);
                            // The durable plane exists from here: its tick
                            // starts, once (ADR-0154 D4).
                            cell.arm_everysec(cx);
                        }
                        self.shared
                            .node
                            .recover_segment_residue_stops
                            .set(stats.segment_residue_stops);
                        self.shared
                            .node
                            .recover_recycled_residue_slacks
                            .set(stats.recycled_residue_slacks);
                        self.shared
                            .node
                            .recover_stale_residue_slacks
                            .set(stats.stale_residue_slacks);
                        self.shared.node.recover_phases.set(stats.phases);
                        self.shared.node.recover_stale_files_removed.set(stats.stale_files_removed);
                        self.shared
                            .node
                            .recover_records
                            .set(stats.ckpt_records + stats.records_applied);
                        self.shared.node.recover_replay_records.set(stats.records_applied);
                        if let Some(board) = &self.loading_board {
                            let slot = board.slot(boot.cell_id);
                            slot.publish_tier_replay(stats.tier_replay);
                            slot.publish_step_facts(stats.step);
                            slot.mark_ready(
                                stats.ckpt_records + stats.records_applied,
                                stats.torn_truncated_at,
                                crate::control::RecoveredResidue {
                                    segment_residue_stops: stats.segment_residue_stops,
                                    recycled_residue_slacks: stats.recycled_residue_slacks,
                                    stale_residue_slacks: stats.stale_residue_slacks,
                                },
                                stats.phases,
                                stats.records_skipped_unknown_ns,
                            );
                        }
                    }
                    Err(err) => self.boot_error = Some(err),
                }
            }
            Err(err) => {
                self.boot = None;
                self.boot_error = Some(err);
            }
        }
    }

    /// Installs every recovered tiered namespace's owner at the position the
    /// node's directory names Declared for it (ADR-0148 D2, D5), before the
    /// cell serves. The writer seeded the directory from the same catalog
    /// the store recovered, so a refusal is a boot error, never a guess.
    fn install_recovered_tiers(
        &mut self,
        recovered: Vec<crate::recover::RecoveredTierNs<F>>,
    ) -> std::io::Result<()> {
        if recovered.is_empty() {
            return Ok(());
        }
        let ks = self.shared.store.borrow();
        let mut tier = self.shared.tier.borrow_mut();
        let tier = tier.as_mut().expect("enable_durable built tier state");
        for rt in recovered {
            let spec = ks
                .ns_get_by_id(rt.ns)
                .and_then(|spec| spec.tier)
                .expect("recovered namespace carries a tier block");
            let permit = tier.admit_install(rt.ns).map_err(|refused| {
                std::io::Error::other(format!(
                    "the recovered tiered namespace {} has no grant this cell can install: \
                     {refused}",
                    rt.ns.0
                ))
            })?;
            tier.install_recovered(permit, &spec, rt.flush, rt.files);
        }
        Ok(())
    }

    /// Enables the durable plane for this cell: the
    /// assembly runs recovery first (`recover::open_cell_log`) and hands
    /// the tail-opened rotor plus the recovered manifest here, before the
    /// loop starts. `cell_id` names the shard directory the checkpoint and
    /// manifest drivers write under. `cfg` is the configuration `rotor` was
    /// recovered under (`begin_recovery` stores that one value): the cell
    /// builds its staging ring from `cfg.geometry`, and a frame the ring
    /// seals fits the rotor's segment only because both come from that one
    /// geometry (ADR-0191 D4).
    ///
    /// The durable plane takes the plane's three durable timer owners
    /// (everysec, fill hold, group hold), which it holds for the cell's life,
    /// and with them the seat its ack gate is built on (ADR-0177 D5).
    ///
    /// # Errors
    /// Checkpoint-directory scan failure (boot-time listing), with the
    /// owners handed back to the plane; a second enable, which no caller
    /// makes, finds them taken.
    pub fn enable_durable(
        &mut self,
        fs: F,
        cfg: &DurableConfig,
        cell_id: u16,
        rotor: SegmentRotor<F>,
        recovered: Option<crate::RecoveredManifest>,
    ) -> std::io::Result<()> {
        let Some(owners) = self.durable_owners.take() else {
            return Err(std::io::Error::other("the durable plane is enabled once"));
        };
        let shard_dir = cfg.data_dir.join(format!("shard-{cell_id}"));
        let ckpt_dir = shard_dir.join("ckpt");
        let ckpt = match crate::ckpt::CkptCell::new(fs.clone(), ckpt_dir.clone(), cell_id, cfg.ckpt)
        {
            Ok(ckpt) => ckpt,
            Err(err) => {
                self.durable_owners = Some(owners);
                return Err(err);
            }
        };
        // The cell's tiered grants (ADR-0148 D2): the node's directory, this
        // cell's receipts and its transport part, from the catalog writer's
        // control plane; a cell with none installs no tiered owner. A part
        // with no receipts stays held, the stop's to retire.
        let held_part = &mut self.held_part;
        let grants = self.shared.control.borrow().as_ref().and_then(|control| {
            let receipts = control.take_tier_receipts(cell_id)?;
            let part = held_part.take()?;
            let directory = Arc::clone(control.tier_directory());
            let board = Arc::clone(control.retire_board());
            let wake = control.retire_wake();
            Some(crate::tier_cell::CellGrants::new(directory, receipts, part, board, wake))
        });
        let mut tier = crate::tier_cell::TierCell::new(
            fs.clone(),
            u32::from(cell_id),
            shard_dir.clone(),
            Rc::clone(&self.shared.census),
            self.shared.wait_nodes.clone(),
            grants,
        );
        // The durable cell's retirement role (ADR-0154 A1): its tier cell
        // arms it at a retried file's due.
        if let Some(owner) = self.tier_retire_timer.take() {
            tier.set_retire_timer(owner);
        }
        *self.shared.tier.borrow_mut() = Some(tier);
        let manifest = crate::ckpt::ManifestCell::new(
            fs,
            shard_dir,
            ckpt_dir,
            cell_id,
            self.shared.hasher.identity(),
            recovered,
        );
        let durable = DurableCell::new(
            cfg,
            rotor,
            ckpt,
            manifest,
            &self.shared.census,
            &self.shared.wait_nodes,
            owners,
        );
        *self.shared.durable.borrow_mut() = Some(durable);
        Ok(())
    }

    /// The tiered MAINTAIN half (M4-S26): the directory pass (a receipt
    /// for each grant Retiring that this cell never held, ADR-0148 D3), the
    /// per-namespace drivers of every Live owner (demote → the round's
    /// advance → release, admission cadence, extent reclaim, retirement
    /// unlink), then the cell's one turn (the plan pass and the issue pass,
    /// which offer the round's groups to the device budget — ADR-0178 D3's
    /// tier row), spawn compaction read chains, drain the dropped
    /// namespaces' owners, and drain queued cold-read intents into
    /// `IoOp::TierRead`s — once per reactor iteration (the S10 admission
    /// rule). Zero-cost when no tiered namespace was ever created: one
    /// `None` check.
    fn tier_maintain(&mut self, cx: &mut LoopCx<'_>) {
        use crate::tier_cell::TaskRoom;
        /// The plane's flush admission: a short borrow of the durable
        /// cell per offer (the tier borrow is held by the caller; the
        /// durable cell is not — no nested `RefCell` conflict). Every
        /// group is offered at its exact size, so nothing is settled
        /// after the answer.
        struct DurableFlushAdmission<'a, F: SegmentFs> {
            durable: &'a RefCell<Option<DurableCell<F>>>,
        }
        impl<F: SegmentFs> crate::tier_cell::FlushAdmission for DurableFlushAdmission<'_, F> {
            fn admit(&mut self, bytes: u64, ops: u64) -> Issue {
                match self.durable.borrow_mut().as_mut() {
                    Some(cell) => cell.offer_background(IoClass::TierFlush, bytes, ops),
                    None => Issue::Now,
                }
            }
        }
        let compact_reads: Vec<crate::tier_cell::CompactRead>;
        let shadow_reads: Vec<(NsId, inf_store::ShadowRead)>;
        // ADR-0177 D2: a read is taken only by spending a slot of its class's
        // room, read once a pass, so no namespace is marked in flight with
        // none to run it; a namespace the room cannot serve is counted.
        let waits = &self.shared.node.tier_maint_task_waits;
        let mut compact_room = TaskRoom::new(self.shared.tasks.compact_room(cx.executor), waits);
        let mut shadow_room = TaskRoom::new(self.shared.tasks.shadow_room(cx.executor), waits);
        let mut flush_ops: Vec<IoOp> = Vec::new();
        let cold = {
            let mut tier_slot = self.shared.tier.borrow_mut();
            let Some(tier) = tier_slot.as_mut() else { return };
            tier.directory_pass();
            if tier.positions_held() == 0 && tier.cold.is_none() {
                return;
            }
            // F3: a cell's store holds a tiered table iff its position is
            // Live with that id; both change in one step of each apply.
            debug_assert!(
                {
                    let ks = self.shared.store.borrow();
                    let tables = ks.ns_iter().filter(|spec| spec.tier.is_some()).count();
                    tables == tier.live_count()
                        && tier.live().all(|t| ks.tiered_store(t.ns).is_some())
                },
                "a tiered table without its Live owner, or an owner without its table"
            );
            // The durable plane is read, never borrowed mutably, while the
            // namespaces' drivers run: each tick of the reclaim marks reads
            // its staged seq, its watermark and ack classes in this step.
            let durable = self.shared.durable.borrow();
            let transition_idle = durable.as_ref().is_some_and(DurableCell::ckpt_transition_idle);
            let mut ks = self.shared.store.borrow_mut();
            let now_us = cx.now.as_micros();
            let pass = tier.maintain_pass(
                &mut ks,
                durable.as_ref(),
                transition_idle,
                now_us,
                &mut compact_room,
            );
            drop(durable);
            let mut units = pass.units;
            compact_reads = pass.reads;
            // A tier fsync failure is fatal: fsync failure is fail-stop
            // (ADR-0056 D4).
            let mut fatal = pass.fatal.map(|err| err.to_string());
            // ADR-0178 D3: the cell's turn offers each ready group to the
            // durable cell's device budget at its exact device size (the
            // tier cell has no budget of its own — one owner per fact).
            // No durable plane ⇒ admit all.
            if fatal.is_none() {
                let mut admission = DurableFlushAdmission { durable: &self.shared.durable };
                match tier.turn(&mut ks, now_us, &mut flush_ops, &mut admission) {
                    Ok(staged) if staged > 0 => units += 1 + (staged / 4096) as u32,
                    Ok(_) => {}
                    // An unaddressable round write position (ADR-0167 D4)
                    // is fatal; typed I/O refusals already latched the
                    // device-full state inside the plan.
                    Err(err) if err.is_fatal() => fatal = Some(err.to_string()),
                    Err(_) => {}
                }
            }
            // M4.5-S37 (ADR-0093 D4): the shadow reconciler's reads —
            // oldest winner first, bounded per table, Foreground once
            // the pinned suffix crosses half its cap.
            shadow_reads = tier.shadow_pass(&mut ks, &mut shadow_room);
            // ADR-0189 D9: a dropped namespace's files unlink only once
            // the catalog swap carrying the drop is durable. The pass borrows
            // the node-shared handle: a clone writes its count (L1).
            let control = self.shared.control.borrow();
            let durable = self.shared.durable.borrow();
            units += tier.retire_walk(
                cx.now,
                |epoch| control.as_ref().is_none_or(|control| control.persisted(epoch)),
                |fence| durable.as_ref().is_none_or(|cell| cell.commit.settled_through(fence)),
            );
            drop((control, durable));
            tier.arm_retire_role(&mut cx.timers());
            if units > 0 {
                cx.charge(GroupClass::Maintenance, units);
            }
            if let Some(detail) = fatal {
                drop(ks);
                let mut durable = self.shared.durable.borrow_mut();
                let cell = durable.as_mut().expect("tiered namespaces require the durable plane");
                cell.fail_stop("tier flush", &detail);
            }
            // Reactor-drive flush observables (M4.5-S31, ADR-0084 D6).
            let stats = &tier.flush_stats;
            let files_sealed: u64 = tier.live().map(|t| t.flush.sealed().len() as u64).sum();
            let mut gauges = [0u64; TIER_FLUSH_GAUGES];
            let files_active = tier.live().filter(|t| t.flush.active().is_some()).count() as u64;
            for (slot, value) in [
                (TierFlushGauge::Rounds, stats.rounds),
                (TierFlushGauge::WriteRetries, stats.write_retries),
                (TierFlushGauge::StaleCompletions, stats.stale_completions),
                (TierFlushGauge::RoundP50Us, stats.round_us.percentile(50.0)),
                (TierFlushGauge::RoundP99Us, stats.round_us.percentile(99.0)),
                (TierFlushGauge::RoundsInflight, tier.flush_rounds_inflight()),
                (TierFlushGauge::FilesSealed, files_sealed),
                (TierFlushGauge::FilesActive, files_active),
                (TierFlushGauge::GroupsDeferred, stats.groups_deferred),
                (TierFlushGauge::GroupWaitNsMax, stats.group_wait_us_max.saturating_mul(1_000)),
                (TierFlushGauge::TurnWaits, stats.turn_waits),
                (TierFlushGauge::PlanWaits, stats.plan_waits),
                (TierFlushGauge::TurnContended, stats.turn_contended),
                (TierFlushGauge::RoundsPlanned, stats.rounds_planned),
                (TierFlushGauge::FileIdsExhausted, stats.file_ids_exhausted),
            ] {
                gauges[slot as usize] = value;
            }
            self.shared.node.tier_flush.set(gauges);
            let (capacity, written) = tier.window_bytes();
            self.shared.node.tier_window_capacity_bytes.set(capacity);
            self.shared.node.tier_window_written_bytes.set(written);
            self.shared.node.tier_ns_positions.set(tier.positions_held());
            self.shared.node.tier_position_conflicts.set(tier.position_conflicts());
            let gauges = tier.retire_gauges();
            let (node, retire) = (&self.shared.node, gauges.stats);
            node.tier_retire_jobs_out.set(gauges.jobs_out);
            node.tier_files_retired.set(retire.files_retired);
            node.tier_retire_errors_transient.set(retire.errors_transient);
            node.tier_retire_errors_operator.set(retire.errors_operator);
            node.tier_retire_results_stale.set(retire.stale);
            node.tier_retire_pending.set(gauges.pending);
            node.tier_create_residues.set(gauges.residues);
            tier.cold.clone()
        };
        // Reactor-drive flush ops (M4.5-S31): pushed outside the tier
        // borrow — REAP routes their completions back via
        // `on_flush_completion`.
        for op in flush_ops {
            cx.push(op);
        }
        // Each read was taken by spending a slot of its room, read in this
        // step with nothing else reserving either class: each spawn meets a
        // slot (ADR-0177 D2).
        for read in compact_reads {
            if !tasks::spawn_compact(cx.executor, &self.shared, read) {
                unreachable!("MAINTAIN spawns a read only for a slot its room spent");
            }
        }
        for (ns, read) in shadow_reads {
            if !tasks::spawn_shadow(cx.executor, &self.shared, ns, read) {
                unreachable!("MAINTAIN spawns a read only for a slot its room spent");
            }
        }
        // Extent-seal fdatasyncs (ADR-0061 D3): each barrier is in the
        // ledger and its extent-seal window entry; the op rides the driver
        // once, at most the window's 16 a tick (ADR-0163 D2).
        if let Some(cell) = self.shared.durable.borrow_mut().as_mut() {
            cell.commit.issue_extent_syncs(|sync| {
                if let Some(fd) = sync.fd {
                    cx.push(IoOp::Fdatasync {
                        fd,
                        token: crate::durable::fsync_token(sync.ticket),
                    });
                }
            });
        }
        if let Some(cold) = cold {
            // ADR-0178 D2, ADR-0088 D5: maintain-class reads consult the durable
            // cell's budget; foreground reads are charged, never refused.
            let durable = &self.shared.durable;
            cold.drain_budgeted(
                |class, bytes| match durable.borrow_mut().as_mut() {
                    Some(cell) => match class {
                        inf_runtime::ReadClass::Foreground => {
                            cell.charge_foreground(IoClass::ColdReadForeground, bytes, 1);
                            Issue::Now
                        }
                        inf_runtime::ReadClass::Maintain => {
                            cell.offer_background(IoClass::ColdReadMaintain, bytes, 1)
                        }
                    },
                    None => Issue::Now,
                },
                |class, unused_bytes, unused_ops| {
                    if let Some(cell) = durable.borrow_mut().as_mut() {
                        let io_class = match class {
                            inf_runtime::ReadClass::Foreground => IoClass::ColdReadForeground,
                            inf_runtime::ReadClass::Maintain => IoClass::ColdReadMaintain,
                        };
                        cell.refund_background_or_foreground(io_class, unused_bytes, unused_ops);
                    }
                },
                |op| cx.push(op),
            );
            // The ADR-0064 D3 split scrape + ADR-0055 cold counters,
            // flushed into per-cell gauges (`INFO tiering` renders them;
            // the worst cell binds harness-side).
            let tier = self.shared.tier.borrow();
            let tier = tier.as_ref().expect("cold engine implies tier state");
            let counters = cold.counters();
            // ADR-0055 D5: `1 − device/logical` — 0 at zero coalescing
            // (the v0.4.0-alpha soak rendered the inverted
            // `enqueued/issued`, 1000 exactly there — instrument fix).
            let coalesce_milli = counters.coalesce_ratio_milli();
            self.shared.node.cold_pool_bytes.set(cold.pool_reserved_bytes());
            self.shared.node.tiering_split.set([
                tier.ram_hit_us.percentile(50.0),
                tier.ram_hit_us.percentile(99.0),
                tier.ram_hit_us.percentile(99.9),
                tier.cold_us.percentile(50.0),
                tier.cold_us.percentile(99.0),
                tier.cold_us.percentile(99.9),
                cold.qd_percentile(99.0),
                coalesce_milli,
                cold.inflight_total() as u64,
                cold.queue_depth() as u64,
                cold.latency_percentile_us(99.0),
                counters.issued,
                counters.enqueued,
                counters.pool_dry,
                counters.queue_full,
            ]);
            let (members, windows) = cold.delivery_pending();
            let mut gauges = [0u64; COLD_GAUGES];
            for (slot, value) in [
                (ColdGauge::DeliveryWork, counters.delivery_work),
                (ColdGauge::DeliveryWorkTurnMax, u64::from(counters.delivery_work_turn_max)),
                (ColdGauge::DeliveryPendingMembers, members),
                (ColdGauge::DeliveryPendingWindows, windows),
                (ColdGauge::DeliveryDelayP99Us, cold.delivery_delay_percentile_us(99.0)),
                (ColdGauge::ReceiptsForeign, counters.receipts_foreign),
                (ColdGauge::LinksStale, counters.links_stale),
                (ColdGauge::IdentityExhausted, cold.identity_refusals()),
                (ColdGauge::IdentityPairsUsed, cold.identity_pairs_used()),
                (ColdGauge::GateFull, cold.cold_gate_full()),
            ] {
                gauges[slot as usize] = value;
            }
            self.shared.node.cold.set(gauges);
        }
    }

    /// Checkpoint gauges for tests/stats (`None` = memory-only cell).
    pub fn ckpt_stats(&self) -> Option<crate::ckpt::CkptStats> {
        self.shared.durable.borrow().as_ref().map(DurableCell::ckpt_stats)
    }

    /// Manifest/truncation gauges for tests/stats (`None` = memory-only
    /// cell — M2-S11).
    pub fn manifest_stats(&self) -> Option<crate::ckpt::ManifestStats> {
        self.shared.durable.borrow().as_ref().map(DurableCell::manifest_stats)
    }

    /// Wires the node control-thread handle (DDL id allocation + catalog
    /// persistence — ADR-0015 D2/D3) with this cell's checkpoint allowance
    /// from the same boot (ADR-0159 A1.2: one call sets both). Also hands
    /// `INFO` the node-wide memory board (M3-S25 attribution fix).
    ///
    /// # Errors
    /// [`IssuerRefused`] when `issuer` was minted by another handle's
    /// partition, the handle's board does not hold this plane's cell count,
    /// or `issuer` was minted for another cell (`IssuerMismatch`). Nothing
    /// is wired, and the allowance comes back in the error.
    pub fn set_control(
        &mut self,
        control: Arc<ControlHandle>,
        issuer: CellIssuer,
    ) -> Result<(), IssuerRefused> {
        let issuer = issuer.check_wiring(&control, self.shared.cell, self.shared.cells)?;
        *self.shared.node.memory_board.borrow_mut() = Some(Arc::clone(control.memory_board()));
        *self.shared.node.ddl_gauges.borrow_mut() = Some(Arc::clone(control.ddl_gauges()));
        *self.shared.node.retire_board.borrow_mut() = Some(Arc::clone(control.retire_board()));
        *self.shared.control.borrow_mut() = Some(control);
        *self.shared.ckpt_quota.borrow_mut() = Some(issuer.quota);
        self.final_credit = Some(issuer.final_credit);
        Ok(())
    }

    /// Holds this cell's tier-file transport part (ADR-0156 D2): an
    /// infallible store right after the plane's construction, before any
    /// fallible step, so the part lives in the plane from its arrival on;
    /// `enable_durable` moves it into the tier cell's grants.
    pub fn hold_tier_part(&mut self, part: crate::tier_retire::CellPart<F::File>) {
        debug_assert!(self.held_part.is_none(), "a cell holds one part");
        self.held_part = Some(part);
    }

    /// Durable counters for tests/stats (`None` = memory-only cell).
    pub fn durable_stats(&self) -> Option<crate::durable::DurableStats> {
        self.shared.durable.borrow().as_ref().map(DurableCell::stats)
    }

    /// The tier-flush gauges as the last tiered MAINTAIN flushed them
    /// (the simulator's turn oracles read them between scheduler steps);
    /// all zero on a cell that never created a tiered namespace.
    pub fn tier_flush_gauges(&self) -> [u64; TIER_FLUSH_GAUGES] {
        self.shared.node.tier_flush.get()
    }

    /// The tier-file retirement role's phase on the cell's timer set and
    /// the latest due a consumed `Retry` set (ADR-0154 A1), `None` on a cell
    /// whose tier cell holds no role: read by the role's crate test between
    /// scheduler steps.
    pub fn tier_retire_role_for_sim(
        &self,
        timers: &inf_runtime::TimerSet,
    ) -> Option<(inf_runtime::OwnerPhase, Nanos)> {
        self.shared.tier.borrow().as_ref().and_then(|tier| tier.retire_role(timers))
    }

    /// What keeps this cell from quiescence for a retirement window's
    /// opening, read between scheduler steps: its tiered half's counts (none
    /// without a tier), whether its commit ledger has settled every entry,
    /// and whether no checkpoint streams and no MANIFEST swap is pending.
    pub fn quiescence_for_sim(&self) -> (crate::tier_cell::TierQuiescence, bool, bool) {
        let control = self.shared.control.borrow().clone();
        let durable = self.shared.durable.borrow();
        let settled =
            |fence| durable.as_ref().is_none_or(|cell| cell.commit.settled_through(fence));
        let persisted = |epoch| control.as_ref().is_none_or(|control| control.persisted(epoch));
        let tier = self.shared.tier.borrow();
        let q = tier.as_ref().map(|tier| tier.quiescence(persisted, settled)).unwrap_or_default();
        let ledger = durable.as_ref().is_none_or(|cell| cell.commit.settled_through(u64::MAX));
        let idle = durable.as_ref().is_none_or(DurableCell::ckpt_transition_idle);
        (q, ledger, idle)
    }

    /// The cell's tier-file jobs out (0 without a tier), read from its part
    /// for the simulator's held-worker cycle between scheduler steps.
    pub fn tier_retire_jobs_out_for_sim(&self) -> u64 {
        self.shared.tier.borrow().as_ref().map_or(0, |tier| tier.retire_gauges().jobs_out)
    }

    /// Checkpoint `(completed, aborted)` for the simulator's oracles
    /// (M4.5-S36) — used only between scheduler steps.
    pub fn ckpt_stats_for_sim(&self) -> (u64, u64) {
        self.shared.durable.borrow().as_ref().map_or((0, 0), |cell| {
            let s = cell.ckpt_stats();
            (s.completed, s.aborted)
        })
    }

    /// Pumps parked on this cell's checkpoint waitlist (`INF.CKPT WAIT`,
    /// DROP pacing), for the simulator's loop-tier tests: used only
    /// between scheduler steps.
    pub fn ckpt_waiters_for_sim(&self) -> usize {
        self.shared.ckpt_waiters.waiting()
    }

    /// Waits parked on this cell's durability watermark (`always` acks; 0
    /// on a cell with no durable plane), for the simulator's loop-tier
    /// tests: used only between scheduler steps.
    pub fn ack_waiters_for_sim(&self) -> usize {
        self.shared.durable.borrow().as_ref().map_or(0, |cell| cell.ack_gate.waiting())
    }

    /// Whether this cell's durability watermark gate owes a wake (a covered `always` ack may
    /// be left queued; false on a cell with no durable plane), for the simulator's loop-tier
    /// tests: used only between scheduler steps.
    pub fn ack_wakes_owed_for_sim(&self) -> bool {
        self.shared.durable.borrow().as_ref().is_some_and(|cell| cell.ack_gate.owes())
    }

    /// A read-only view of this cell's durability watermark waits (`None` on a cell with no
    /// durable plane), which outlives the cell: the simulator reads through it what a
    /// teardown left queued. Used only between scheduler steps.
    pub fn ack_waiting_view_for_sim(&self) -> Option<inf_runtime::WaitingView> {
        self.shared.durable.borrow().as_ref().map(|cell| cell.ack_gate.waiting_view())
    }

    /// Cold-read members this cell's turns have yet to visit (its cold
    /// host's pending delivery; 0 on a cell with no cold host), for the
    /// simulator's park test: used only between scheduler steps.
    pub fn cold_pending_for_sim(&self) -> u64 {
        let tier = self.shared.tier.borrow();
        tier.as_ref().and_then(|t| t.cold.as_ref()).map_or(0, |cold| cold.delivery_pending().0)
    }

    /// Wires this plane's slot of the doorbell-wakeup park board (the same
    /// `Arc` goes to every cell's fabric via `CellFabric::set_wakeups`).
    pub fn set_park_flags(&mut self, flags: Arc<Vec<AtomicBool>>) {
        self.park_flags = Some(flags);
    }

    /// Enables the M2.5-S21 early fabric publish (A/B lever): remote ops
    /// staged during EXECUTE are published at the head of MAINTAIN.
    /// Accepted fds are real TCP sockets: apply `tcp-keepalive` at accept
    /// (ADR-0123 D3). Off by default (the DST's fds are not sockets).
    pub fn set_tcp_transport(&mut self, on: bool) {
        self.tcp_transport = on;
    }

    /// Rotates accepted sockets across the node's cells over the fabric
    /// (ADR-0128): the accepting cell keeps every `cells`-th socket and
    /// hands the rest off round-robin. For a tier whose kernel does not
    /// spread a `SO_REUSEPORT` group (XNU hands every connection to one
    /// listener); `infinityd --accept-handoff on|off`, on by default on
    /// macOS.
    pub fn set_accept_handoff(&mut self, on: bool) {
        self.shared.accept_handoff.set(on);
    }

    /// The hand-off leg of an accept: `true` when the socket left for a
    /// peer and nothing more happens here. A single cell, a draining
    /// cell, this cell's own turn, or a peer without credit keep the
    /// socket local — the hand-off is a spread, never a gate on
    /// admission.
    fn try_handoff(&mut self, fd: RawFd) -> bool {
        let shared = &self.shared;
        if !shared.accept_handoff.get() || shared.cells < 2 || self.stop.is_some() {
            return false;
        }
        let turn = shared.handoff_next.get();
        shared.handoff_next.set((turn + 1) % shared.cells);
        let to = CellId(turn);
        let Ok(fd) = u32::try_from(fd) else { return false };
        if to == shared.cell {
            return false;
        }
        let mut fabric = shared.fabric.borrow_mut();
        let token = fabric.next_token();
        // A general send: a refusal, the reserve's included, keeps the
        // socket local, as a peer without credit always did.
        if fabric.stage_general(Turn::Fresh(to), &PointOp::adopt_conn(token, fd)).is_err() {
            return false;
        }
        shared.adopt_acks.borrow_mut().push(token.0);
        true
    }

    /// Sockets peers handed this cell during FABRIC-IN (ADR-0128): each
    /// is admitted exactly as this cell's own accept would be — the same
    /// `maxclients` share, keepalive, client id and recv arm.
    fn admit_adopted(&mut self, cx: &mut LoopCx<'_>) {
        if self.shared.adopted.borrow().is_empty() {
            return;
        }
        let adopted: Vec<RawFd> = self.shared.adopted.borrow_mut().drain(..).collect();
        for fd in adopted {
            self.admit_accepted(cx, fd);
        }
    }

    /// One accepted socket becomes a connection of this cell (or is
    /// refused: a drain admits nothing, `maxclients`, a full slab).
    fn admit_accepted(&mut self, cx: &mut LoopCx<'_>, fd: RawFd) {
        // A drain admits nothing (ADR-0124 D2 step 1): closed
        // unanswered — the `SO_REUSEPORT` group still routes here,
        // and the `maxclients` frame would be a lie.
        if self.stop.is_some() {
            self.close_unadmitted(cx, fd);
            return;
        }
        let knobs = self.shared.knobs.get();
        // `maxclients` (ADR-0123 D1, A1): this cell's active clients under
        // its share of the hot value, and its occupied slots, a draining one
        // included, under the boot share; past either the socket gets
        // Redis's error and a close.
        match self.shared.conns.borrow().admits(knobs.maxclients_share) {
            ConnAdmission::Admitted => {}
            ConnAdmission::ActiveShare | ConnAdmission::Occupied => {
                self.refuse_accept(cx, fd);
                return;
            }
        }
        let ns = self.conn_default_ns();
        let parser_limits = self.shared.parser_limits.get();
        let node = Rc::clone(&self.shared.node);
        let now_ms = cx.now.as_millis();
        let inserted = tasks::admit_conn(cx.executor, &self.shared, |pump| {
            let conn_cx = ConnCx {
                proto: Protocol::Resp2,
                id: 0,
                db: 0,
                program: false,
                stream: crate::exec::StreamOrigin::default(),
                ns,
                sub_channels: Vec::new(),
                sub_patterns: Vec::new(),
                node,
                close_requested: Cell::new(false),
            };
            Conn::admitted(pump, conn_cx, Link::new(fd, now_ms), ConnParser::new(parser_limits))
        });
        let Some(key) = inserted else {
            // Admission bound (batch 12): the slab is full below
            // the token slot width, or the `conn` class is full (a closed
            // connection's pump still ending holds its task) — the same
            // refusal as the `maxclients` share.
            self.refuse_accept(cx, fd);
            return;
        };
        if self.tcp_transport {
            // New connections only (Redis's `tcp-keepalive`
            // semantics); failure is ignored like `TCP_NODELAY`'s.
            let _ = inf_runtime::net::set_keepalive(fd, knobs.keepalive_secs);
        }
        // The client id (ADR-0124 D6): `cell << 48 | seq`, seq from 1
        // — node-unique and never reused, so a sibling's `CLIENT
        // KILL ID` can never reach another connection (pre-fix ids
        // were the slab key: 0 for the first, and equal across cells).
        let node = &self.shared.node;
        let seq = node.next_client_id.get() + 1;
        node.next_client_id.set(seq);
        let id = (u64::from(self.shared.cell.0) << 48) | seq;
        self.shared.with_conn(key, |conn| conn.cx.id = id);
        node.total_connections.set(node.total_connections.get() + 1);
        // Peer address capture is a recorded deviation (CLIENT LIST
        // placeholder) until the accept path carries peernames.
        self.admission.register(
            id,
            Some(key.packed()),
            "0.0.0.0:0".to_string(),
            cx.now.as_millis(),
        );
        cx.push(IoOp::RecvArm { fd, token: Self::token(TokenClass::Recv, key) });
    }

    pub fn set_early_fabric_flush(&mut self, on: bool) {
        self.early_fabric_flush = on;
    }

    /// Enables the M2.5 Phase-H fabric-apply staged prefetch (A/B lever,
    /// ADR-0005 shape): FABRIC-IN stages drained applies, prefetches the
    /// batch's store lines, then executes in arrival order.
    pub fn set_fabric_apply_prefetch(&mut self, on: bool) {
        self.shared.apply_prefetch.set(on);
    }

    /// Parse-batch staged prefetch (M2.5 Phase H, ADR-0029 lever 2): the
    /// parse loop stages local fast-path commands, prefetches the batch's
    /// store lines, then executes in parse order.
    pub fn set_parse_batch_prefetch(&mut self, on: bool) {
        self.shared.parse_prefetch.set(on);
    }

    /// Commands this cell's parse stage executed since boot.
    pub fn parse_stage_commands(&self) -> u64 {
        self.shared.parse_stage_commands.get()
    }

    /// Commands the planted zero-index tax ran on this cell since boot (its
    /// build alone).
    #[cfg(inf_canary_zero_index_tax)]
    pub fn zero_index_tax(&self) -> u64 {
        self.shared.zero_index_tax.get()
    }

    /// Plants a defect in this cell's next numbered-db index bracket (see
    /// [`BracketPlant`]): a test host's entry to the refusals a client meets
    /// only through a defect of the plane.
    #[cfg(all(feature = "doc", feature = "test-support"))]
    pub fn plant_index_bracket(&mut self, plant: BracketPlant) {
        self.shared.bracket_plant.set(Some(plant));
    }

    /// Whether a planted bracket defect still waits for its write: `false`
    /// once a write took it, the plant's engagement.
    #[cfg(all(feature = "doc", feature = "test-support"))]
    pub fn index_bracket_planted(&self) -> bool {
        self.shared.bracket_plant.get().is_some()
    }

    /// Whether this cell holds a validate leg's reservation (ADR-0216 D3):
    /// none once no program holds the ticket.
    #[cfg(all(feature = "doc", feature = "test-support"))]
    pub fn idx_reservation_held(&self) -> bool {
        self.shared.idx_reserved.borrow().is_some()
    }

    /// A `CREATE`'s apply on this cell alone, as its fan reaches the cell at
    /// any delay after a peer's: the declaration, its empty tree queued. A
    /// test host's entry: the catalog is not told.
    ///
    /// # Errors
    /// As [`Keyspace::idx_create`](inf_store::Keyspace::idx_create).
    #[cfg(all(feature = "doc", feature = "test-support"))]
    pub fn idx_declare_here(
        &mut self,
        spec: inf_store::IndexSpec,
    ) -> Result<(), inf_store::IndexError> {
        self.shared.store.borrow_mut().idx_create(spec)
    }

    /// The rebuild's apply on this cell alone, as the node-wide rebuild's fan
    /// runs it on each cell (ADR-0216 D2; ADR-0139 A1.1 step 3): the index's
    /// next generation, a fresh tree, and the walk whose end closes a window
    /// a lost bracket opened. A test host's entry: the catalog is not told.
    /// Answers the new generation.
    ///
    /// # Errors
    /// `Unknown` for an undeclared index, `InvalidTransition` unless `Ready`.
    #[cfg(all(feature = "doc", feature = "test-support"))]
    pub fn idx_rebuild(&mut self, id: inf_store::IndexId) -> Result<u64, inf_store::IndexError> {
        let mut store = self.shared.store.borrow_mut();
        let spec = store.idx_registry().get_by_id(id).ok_or(inf_store::IndexError::Unknown)?;
        let generation = spec.generation + 1;
        store.idx_rebuild(id, generation)?;
        Ok(generation)
    }

    /// De-async dispatch (M2.5 Phase H, ADR-0030 D4 lever): the pump
    /// attempts a synchronous fast path per command before falling back to
    /// the async `dispatch_one`.
    pub fn set_deasync_dispatch(&mut self, on: bool) {
        self.shared.deasync_dispatch.set(on);
    }

    /// M4.5-S37 step 1: arms the blind-overwrite ceiling instrument
    /// (`bench-diagnostics` builds only — an unsound measurement arm,
    /// never a serving configuration).
    #[cfg(feature = "bench-diagnostics")]
    pub fn set_blind_overwrite_ceiling(&mut self, on: bool) {
        self.shared.blind_overwrite_ceiling.set(on);
    }

    /// Live connections (tests, stats).
    /// Begins the graceful stop (ADR-0124 D2); idempotent. From the next
    /// MAINTAIN on, accepts are closed unanswered, every connection
    /// flushes and closes, a durable cell takes its stop checkpoint and
    /// final sync, and [`stop_phase`](Self::stop_phase) reaches
    /// `Drained`.
    pub fn request_stop(&mut self) {
        if self.stop.is_none() {
            let checkpoint =
                self.final_credit.take().map_or(StopCheckpoint::Unwired, StopCheckpoint::Ready);
            self.stop = Some(StopDrive {
                phase: StopPhase::Draining,
                conns_marked: false,
                finish: false,
                checkpoint,
                final_sync_requested: false,
                hold: None,
            });
        }
    }

    /// The assembly's word that every cell is `Quiet` (ADR-0124 D3): no
    /// client-driven hop is in flight anywhere, so this cell's stop
    /// checkpoint and final sync capture everything. Idempotent; a no-op
    /// before [`request_stop`](Self::request_stop).
    pub fn finish_stop(&mut self) {
        if let Some(stop) = self.stop.as_mut() {
            stop.finish = true;
        }
    }

    /// Where the cell is in its stop.
    #[must_use]
    pub fn stop_phase(&self) -> StopPhase {
        self.stop.as_ref().map_or(StopPhase::Serving, |s| s.phase)
    }

    /// What the cell's stop waits on, as its last drain step named it
    /// (ADR-0199 D3); `None` while serving, before the first step and once
    /// `Drained`.
    #[must_use]
    pub fn stop_hold(&self) -> Option<StopHold> {
        self.stop.as_ref().and_then(|s| s.hold)
    }

    /// Whether a stop takes a checkpoint before its final sync (on by
    /// default — the next boot then replays nothing; `infinityd
    /// --shutdown-checkpoint off`).
    pub fn set_stop_checkpoint(&mut self, on: bool) {
        self.stop_checkpoint = on;
    }

    /// One MAINTAIN step of the drain (ADR-0124 D2). Returns without
    /// touching anything while serving; records the wait a step returns
    /// from, and `Drained` once none is left.
    fn drive_stop(&mut self) {
        let Some(stop) = self.stop.as_mut() else { return };
        if stop.phase == StopPhase::Drained {
            return;
        }
        let now = self.shared.now.get();
        let drained = Self::drain_step(stop, &self.shared, self.stop_checkpoint)
            .and_then(|()| Self::transport_step(&self.shared, &mut self.held_part, now));
        match drained {
            Ok(()) => {
                stop.phase = StopPhase::Drained;
                stop.hold = None;
            }
            Err(hold) => stop.hold = Some(hold),
        }
    }

    /// The stop's transport rows (ADR-0156 D3, ADR-0157 D4), after the final
    /// sync's quiescence: one step a turn of the tier cell's part and of a
    /// part still held (a cell stopped while it recovers), never waiting;
    /// `Ok` once both are Retired, so the cell is `Drained` only with no job
    /// out and both backings retired.
    fn transport_step(
        shared: &Shared<O, F>,
        held: &mut Option<crate::tier_retire::CellPart<F::File>>,
        now: Nanos,
    ) -> Result<(), StopHold> {
        use crate::tier_retire::TransportPhase;
        let tier = shared.tier.borrow_mut().as_mut().map(|tier| tier.transport_stop_step(now));
        let held = match held.as_mut() {
            Some(part) => match shared.control.borrow().as_ref() {
                Some(control) => part.stop_step(control.retire_board(), &control.retire_wake()),
                // Unreachable: a part arrives only with its control plane.
                None => part.phase(),
            },
            None => TransportPhase::Retired,
        };
        for phase in [tier.unwrap_or(TransportPhase::Retired), held] {
            if phase != TransportPhase::Retired {
                return Err(StopHold::Transport(phase));
            }
        }
        Ok(())
    }

    /// One step of the transport's stop on a test host's thread, never
    /// waiting (ADR-0156 D3): the ready results consumed, Closing entered,
    /// and once every position is Free the cell's endpoints released and the
    /// bell rung; later steps join and retire a block a ring. `Retired` once
    /// nothing is left; a threaded fixture's hard end loops it through
    /// `retire_with`. It changes no durable state the cell owns.
    #[cfg(any(test, feature = "test-support"))]
    pub fn retire_step(&mut self) -> crate::tier_retire::RetireStep {
        let now = self.shared.now.get();
        match Self::transport_step(&self.shared, &mut self.held_part, now) {
            Ok(()) => crate::tier_retire::RetireStep::Retired,
            Err(_) => crate::tier_retire::RetireStep::Pending,
        }
    }

    /// Cuts this cell's transport part with its lane from `worker`, as a
    /// process exit would: the simulator's node at its end, a test host's
    /// drop. Nothing on a part already Retired.
    #[cfg(any(test, feature = "test-support"))]
    pub fn cut_tier_part(&mut self, worker: &mut crate::tier_retire::RetireWorker<F::File>) {
        let cell = self.shared.cell.0;
        let Some(lane) = worker.lane_mut(cell) else { return };
        if let Some(part) = self.held_part.as_mut() {
            crate::tier_retire::cut_for_sim(part, lane);
        }
        if let Some(grants) = self.shared.tier.borrow_mut().as_mut().and_then(|t| t.grants_mut()) {
            crate::tier_retire::cut_for_sim(grants.part_mut(), lane);
        }
    }

    /// The drain's steps in order (ADR-0124 D2), each wait named by the
    /// hold it returns (ADR-0199 D3); `Ok` once nothing is left to wait on.
    fn drain_step(
        stop: &mut StopDrive,
        shared: &Shared<O, F>,
        stop_checkpoint: bool,
    ) -> Result<(), StopHold> {
        // Step 2: connections flush and close (QUIT's path — bytes read
        // after the mark are dropped; a command in flight finishes). The
        // stop's one walk marks every slot: an active one flushes, and a
        // `Peer` parser of any other state ends, so what is parsed and
        // queued runs and what is not yet parsed is released (ADR-0196
        // A1.1).
        if !stop.conns_marked {
            stop.conns_marked = true;
            Self::mark_every_slot(shared);
        }
        // A draining slot's pump still running its queue or shipping its
        // 1→0 deltas sends fabric ops; its slot stays occupied until the
        // pump returns, so it ends before the node-wide barrier too.
        let live = shared.conns.borrow().live();
        if live > 0 {
            return Err(StopHold::Connections { live });
        }
        stop.phase = StopPhase::Quiet;
        if !stop.finish {
            return Err(StopHold::NodeQuiet);
        }
        // Steps 3–4: a durable cell publishes its stop checkpoint, then
        // its final sync lands. A cell still in boot recovery has no
        // durable plane yet: it acked nothing, and its disk is the
        // previous life's — Drained.
        let mut durable = shared.durable.borrow_mut();
        if let Some(cell) = durable.as_mut() {
            let control = shared.control.borrow();
            if stop_checkpoint && let Some(control) = control.as_ref() {
                let me = shared.cell.0;
                // ADR-0159 D3: the final credit issues once, after the
                // all-cells-Quiet barrier, even past ordinary exhaustion.
                // `set_control` accepted only this cell's credit, so it
                // raises the slot waited on below.
                let checkpoint = core::mem::replace(&mut stop.checkpoint, StopCheckpoint::Unwired);
                stop.checkpoint = match checkpoint {
                    StopCheckpoint::Ready(credit) => StopCheckpoint::Requested(credit.issue()),
                    StopCheckpoint::Unwired | StopCheckpoint::Requested(_) => checkpoint,
                };
                if let StopCheckpoint::Requested(epoch) = stop.checkpoint
                    && control.ckpt_board().slot(me).published() < epoch.get()
                {
                    return Err(StopHold::StopCheckpoint { epoch: epoch.get() });
                }
            }
            if !stop.final_sync_requested {
                stop.final_sync_requested = true;
                cell.request_final_sync();
                return Err(StopHold::FinalSyncRequested);
            }
            cell.quiescent().map_err(StopHold::Durable)?;
        }
        Ok(())
    }

    /// The stop's mark of every occupied slot (ADR-0124 D2, ADR-0196 A1.1).
    fn mark_every_slot(shared: &Shared<O, F>) {
        let mut rearms = shared.mark_rearms.borrow_mut();
        let mut conns = shared.conns.borrow_mut();
        conns.for_each_keyed_mut(|key, conn| {
            // Canary: the stop's mark reaches active slots alone, so a
            // `Peer` parser keeps its held bytes past the stop.
            #[cfg(inf_canary_stop_skips_peer_reader)]
            if !matches!(conn.slot(), ConnSlot::Active { .. }) {
                return;
            }
            if conn.mark(shared.step_at(key)) {
                rearms.push(key);
            }
        });
    }

    pub fn connections(&self) -> usize {
        self.shared.conns.borrow().live()
    }

    /// Takes of fabric holders past the key's generation field: the
    /// near-wrap leg's engagement (`fault-points` only).
    #[cfg(feature = "fault-points")]
    pub fn gate_wrapped_takes(&self) -> u64 {
        self.shared.gate.borrow().wrapped_takes()
    }

    /// First polls that found the cell's wait pool empty or their list
    /// without their key (`wait_nodes_full`): derived never (ADR-0177 D5).
    pub fn wait_nodes_full(&self) -> u64 {
        self.shared.wait_nodes.full()
    }

    /// The fabric gate's reserves that found every holder taken
    /// (`gate_full`): derived never (ADR-0177 D4, E7).
    pub fn gate_full(&self) -> u64 {
        self.shared.gate.borrow().full()
    }

    /// The cold gate's requests refused for no free route or holder
    /// (`cold_gate_full`): derived never while its cap is its product
    /// (ADR-0177 D4); 0 on a cell with no cold engine. Not the fabric gate's
    /// `gate_full`.
    pub fn cold_gate_full(&self) -> u64 {
        let tier = self.shared.tier.borrow();
        tier.as_ref().and_then(|tier| tier.cold.as_ref()).map_or(0, |cold| cold.cold_gate_full())
    }

    /// The fabric gate's completions for no holder that awaits one
    /// (`gate_stale`): derived never (ADR-0177 D4, E8).
    pub fn gate_stale(&self) -> u64 {
        self.shared.gate.borrow().stale()
    }

    /// O1's two owners (ADR-0177 D2): the `conn` tasks `executor`, this
    /// cell's, holds and how many of them are Retired, and the occupied
    /// connection slots, with the class's slots `C` that bound both. A
    /// connection's slot vacates as its pump returns, so the tasks alive
    /// equal the slots at every step; the simulator judges it.
    pub fn conn_owners(&self, executor: &CellExecutor) -> ConnOwners {
        let (held, retired, share) = self.shared.tasks.conn_tasks(executor);
        ConnOwners { held, retired, slots: self.connections(), share }
    }

    /// Outstanding async work: pending fabric replies + credit waiters.
    /// Quiescence (sim) means zero.
    pub fn suspended(&self) -> usize {
        self.shared.gate.borrow().holders()
            + self.shared.credit_waiters.waiting()
            + self.shared.pair_heads.waiting()
            + self.shared.step_waiters.waiting()
    }

    /// The request bytes this cell, as an origin, holds in flight toward
    /// `peer`, both lanes, and the waiters in that pair's FIFO (ADR-0229
    /// D7): the DST's pair oracle and its engagement read them between
    /// iterations (tooling, never the data plane).
    pub fn pair_bytes_for_sim(&self, peer: CellId) -> (u64, u32) {
        self.shared.fabric.borrow().pair_for_sim(peer)
    }

    /// This cell's fabric counters (the DST's drain-fairness oracle,
    /// F-L12-02; tooling — never the data plane).
    pub fn fabric_stats(&self) -> inf_fabric::FabricStats {
        self.shared.fabric.borrow().stats()
    }

    /// This cell's cap census (ADR-0163 D2): the DST's census oracle reads
    /// its rows, phase and violations between scheduler iterations.
    pub fn cap_census(&self) -> &CapCensus {
        &self.shared.census
    }

    /// Memory attribution for this cell's keyspace slice (sim accounting
    /// oracle, tooling — never the data plane).
    pub fn keyspace_report(&self) -> inf_store::MemoryReport {
        self.shared.store.borrow().report()
    }

    /// Read-only keyspace access for DST oracles (M3-S23, ADR-0045 D5):
    /// the equivalence oracle compares live state against an independent
    /// log replay. Borrowed only between scheduler iterations — never
    /// across one (the suspension custody rule binds the harness too).
    pub fn keyspace(&self) -> core::cell::Ref<'_, Keyspace> {
        self.shared.store.borrow()
    }

    /// Every live entry on this cell at `now` — `(scope, key, value,
    /// expiry deadline in internal ms)` — across the numbered dbs and the
    /// materialized memory / flat-durable named namespaces (review of
    /// 2026-08-30, F-L19-06: the sim's content oracle compares values and
    /// deadlines, not key sets or counts). Expired-but-unreaped records are
    /// reaped, never emitted, so a model folded at the same `now` agrees
    /// without an expiry-equalization pass. Tiered namespaces are skipped
    /// — their post-images live partly on the device, and the tiered DST's
    /// phase oracles own them — and the skip count is returned so a caller
    /// cannot mistake a skipped namespace for an empty one.
    pub fn fold_live_entries(
        &self,
        now: Nanos,
        emit: impl FnMut(ExecScope, &[u8], &[u8], Option<u64>),
    ) -> usize {
        fold_live_entries(&mut self.shared.store.borrow_mut(), now, emit)
    }

    /// Pub/sub registry gauges `(owned channels, patterns, state bytes)` —
    /// the sim teardown oracle asserts all three return to zero once every
    /// subscriber unwound (M1-S15).
    pub fn pubsub_gauges(&self) -> (u64, u64, usize) {
        let ps = self.shared.pubsub.borrow();
        (ps.live_owned_channel_count(), ps.live_pattern_count(), ps.state_bytes())
    }

    /// Names this cell holds reserved for a subscription not yet confirmed
    /// (ADR-0218 D1): between two of its iterations, one whose delta a peer
    /// has not acknowledged. The simulator's engagement counter reads it.
    pub fn pubsub_reserved_names_for_sim(&self) -> usize {
        self.shared.pubsub.borrow().reserved_names()
    }

    /// How far this cell's delivery lists stand from its connections
    /// (ADR-0218 A2), read whole between two iterations: the lists whose
    /// number is not their uncounted members', each connection's names out of
    /// their list or reserved set, and the connections' members their
    /// contexts do not name. A member whose connection is gone counts as
    /// none: an uncounted member of its list, no connection's. 0 always.
    pub fn pubsub_receiver_drift_for_sim(&self) -> usize {
        let mut conns = self.shared.conns.borrow_mut();
        let registry = self.shared.pubsub.borrow();
        let counted = |key| conns.get_mut(key).is_some_and(|conn| conn.side() == Side::Counted);
        let mut drift = registry.drifted_lists(counted);
        let (mut received, mut reserved) = (0usize, 0usize);
        conns.for_each_keyed_mut(|key, conn| {
            let (drifted, confirmed, reserving) = conn.drifted_names(key, &registry);
            drift += drifted;
            received += confirmed;
            reserved += reserving;
        });
        let (listed, held) = registry.members(|key| conns.get_mut(key).is_some());
        drift + listed.abs_diff(received) + held.abs_diff(reserved)
    }

    /// `channel`'s delivery list between two iterations: its members, and how
    /// many of them no `PUBLISH` counts. The simulator's engagement counters
    /// read it.
    pub fn pubsub_list_for_sim(&self, channel: &[u8]) -> (usize, u32) {
        self.shared.pubsub.borrow().list(channel)
    }

    /// Sim plants: lowers the maintenance limits of `ns`'s store on this
    /// cell (the removal start, B, the caps) as a store test lowers them; a
    /// limit never rises past the shipped one (ADR-0223 D15). `false` when
    /// the namespace has no store here.
    #[cfg(all(feature = "test-support", feature = "doc"))]
    pub fn maint_limits_for_sim(&self, ns: NsId, limits: inf_store::MaintLimits) -> bool {
        let mut ks = self.shared.store.borrow_mut();
        let store = if ns.0 < inf_store::FIRST_NAMED_NS_ID {
            Some(ks.db_mut(ns.0 as usize))
        } else {
            ks.ns_store_mut(ns)
        };
        store.map(|mut store| store.maint_limits_for_test(limits)).is_some()
    }

    /// Drains active expiry at a frozen `now`, ignoring slice budgets,
    /// until the drain predicate holds (ADR-0008 A1 O3): every wheel has
    /// caught up and every sweep is idle or completed a pass that began at
    /// `now`. Sim accounting oracle only: equalizes active-vs-lazy expiry
    /// between the node (wheel slices ran) and the replay model (none
    /// did) before live-record counts are compared. Bounded by
    /// [`EXPIRY_DRAIN_SLICES_MAX`](inf_store::limits::EXPIRY_DRAIN_SLICES_MAX);
    /// a drain that never settles leaves the retained records to the oracle
    /// that reads them.
    pub fn drain_expiry(&self, now: Nanos) -> u64 {
        let mut ks = self.shared.store.borrow_mut();
        let mut reaped = 0;
        for _ in 0..inf_store::limits::EXPIRY_DRAIN_SLICES_MAX {
            // A slice spends a run of deaths as a tick's does (ADR-0223 D15).
            // A drain is no MAINTAIN tick and evicts nothing: its runs are
            // never counted cut.
            let mut run = ks.death_run();
            let stats = ks.expire_tick(now, ExpiryBudget::UNBOUNDED, &mut run);
            reaped += stats.reaped + stats.swept;
            if ks.expiry_settled(now) {
                break;
            }
        }
        reaped
    }

    /// The fork at the inline lane: a name the registry does not hold is a
    /// table command when the table holds it, and a table command runs on
    /// the pump, never inline or staged (ADR-0143 A1.5). Out of line, so a
    /// registry hit's path holds no instruction of it.
    #[cold]
    #[inline(never)]
    fn table_command(&self, name: &[u8]) -> bool {
        // command-predicate-allow: the fork, the inline lane's miss arm
        inf_wire::resolve_name(self.shared.table_index(), name).is_some()
    }

    fn token(class: TokenClass, key: ConnKey) -> CompletionToken {
        CompletionToken::new(class, key.slot, key.generation)
    }

    fn key_of(token: CompletionToken) -> ConnKey {
        ConnKey { slot: token.slot(), generation: token.generation() }
    }

    /// True when a well-formed command must run on the pump: at least one
    /// key is owned by another cell, or it is a keyspace-wide scatter
    /// command on a multi-cell node (M1-S02).
    fn needs_fabric(&self, argv: &ArgvRef<'_>) -> bool {
        let Some(meta) = lookup(argv.arg(0)) else { return self.table_command(argv.arg(0)) };
        if !arity_ok(meta, argv.len()) {
            return false;
        }
        // Pub/sub always defers to the pump (even single-cell, even under
        // route_local_only): registries and delivery are plane state, and
        // subscriber registration must reach the owner cell before the
        // confirmation frame is emitted (M1-S10).
        if pubsub::is_plane_pubsub(meta.id) {
            return true;
        }
        // INF.NS always dispatches on the pump: CREATE/DROP run
        // the DDL program (id allocation + catalog persist) even on a
        // 1-cell node; USE is a conn-state barrier there.
        if meta.id == CommandId::InfNs {
            return true;
        }
        // INF.CKPT/BGSAVE/LASTSAVE ride the pump (M2-S20): they speak to
        // the control handle (request epochs, the checkpoint board).
        if matches!(meta.id, CommandId::InfCkpt | CommandId::Bgsave | CommandId::Lastsave) {
            return true;
        }
        if self.shared.route_local_only {
            return false;
        }
        let sub = (argv.len() > 1).then(|| argv.arg(1));
        if self.shared.cells > 1 && is_scatter(meta.id, sub) {
            return true;
        }
        extract_keys(meta, argv).any(|key| !self.shared.router.is_local(key, self.shared.cell))
    }

    /// The plane's immediate close of `key` (`timeout`, the `CLIENT KILL`
    /// sweep): an active or flushing slot's one `Close` goes out. A slot
    /// already closing holds no descriptor, so nothing can close it twice.
    fn close_at_once(&mut self, cx: &mut LoopCx<'_>, key: ConnKey) {
        let fd = self
            .shared
            .with_conn(key, |conn| conn.close_at_once(self.shared.step_at(key)))
            .flatten();
        self.push_close(cx, key, fd);
    }

    /// The peer of `key` is gone (a receive or send error): the slot's one
    /// `Close` goes out, its `Peer` parser kept for the entries reaped
    /// before the error.
    fn peer_gone(&mut self, cx: &mut LoopCx<'_>, key: ConnKey) {
        // The plant: the close that cancels a connection's stream frees the
        // send buffer its connection has in flight, which the kernel may
        // still be reading; the pool's release in flight panics.
        #[cfg(inf_canary_reply_send_freed_on_cancel)]
        if let Some(Some(buf)) = self.shared.with_conn(key, |conn| {
            conn.link_mut().filter(|link| link.send_inflight()).and_then(|link| link.planted_send)
        }) {
            cx.pool.release(buf);
        }
        let takes = self.shared.inbox_takes.get();
        let fd = self
            .shared
            .with_conn(key, |conn| conn.peer_gone(self.shared.step_at(key), takes))
            .flatten();
        self.push_close(cx, key, fd);
    }

    /// Pushes the `Close` of the descriptor a transition to `Closing` gave.
    fn push_close(&self, cx: &mut LoopCx<'_>, key: ConnKey, fd: Option<RawFd>) {
        if let Some(fd) = fd {
            // Canary: the closing slot keeps a copy of its descriptor.
            #[cfg(inf_canary_closing_slot_sends)]
            self.shared.with_conn(key, |conn| conn.closing_fd = Some(fd));
            cx.push(IoOp::Close { fd, token: Self::token(TokenClass::Close, key) });
        }
    }

    /// Refuses an accepted socket (ADR-0123 D1): counted in
    /// `rejected_connections`, Redis's error frame sent on the reserved
    /// top slot with the fd in the token's generation, and closed on that
    /// send's completion — never a `Close` queued beside its `Send`, which
    /// io_uring may cancel. A dry send pool closes at once, silently.
    fn refuse_accept(&self, cx: &mut LoopCx<'_>, fd: RawFd) {
        let node = &self.shared.node;
        node.rejected_connections.set(node.rejected_connections.get() + 1);
        let frame = MAXCLIENTS_REFUSAL;
        match (u32::try_from(fd), cx.pool.try_lease(LeaseKind::Send)) {
            (Ok(generation), Some(buf)) if frame.len() <= cx.pool.buf_size() => {
                cx.pool.bytes_mut(buf)[..frame.len()].copy_from_slice(frame);
                cx.push(IoOp::Send {
                    fd,
                    buf,
                    len: frame.len() as u32,
                    token: CompletionToken::new(TokenClass::Send, CONN_SLOT_CAP, generation),
                });
            }
            (_, lease) => {
                if let Some(buf) = lease {
                    cx.pool.release(buf);
                }
                let refused = ConnKey { slot: CONN_SLOT_CAP, generation: 0 };
                cx.push(IoOp::Close { fd, token: Self::token(TokenClass::Close, refused) });
            }
        }
    }

    /// Closes an accepted socket without a frame (a stop drain), counted
    /// with the refusals.
    fn close_unadmitted(&self, cx: &mut LoopCx<'_>, fd: RawFd) {
        let node = &self.shared.node;
        node.rejected_connections.set(node.rejected_connections.get() + 1);
        let refused = ConnKey { slot: CONN_SLOT_CAP, generation: 0 };
        cx.push(IoOp::Close { fd, token: Self::token(TokenClass::Close, refused) });
    }

    /// Closes the fd a reserved-slot send named (see `refuse_accept`).
    fn close_refused(&self, cx: &mut LoopCx<'_>, token: CompletionToken) {
        // `refuse_accept` stored a non-negative fd (`u32::try_from` passed),
        // so the cast is exact.
        let fd = token.generation() as RawFd;
        let refused = ConnKey { slot: CONN_SLOT_CAP, generation: 0 };
        cx.push(IoOp::Close { fd, token: Self::token(TokenClass::Close, refused) });
    }
}

impl<O: PlaneObserver + 'static, F: SegmentFs + Clone + 'static> Drop for ServerPlane<O, F> {
    /// The cell stops here: the census is marked `Stopping` before the
    /// plane's fields drop, so every container of its `Shared` drops after
    /// the mark (at the plane's last `Rc` or at the last future in the
    /// loop's executor that holds one). The cell's loop marks it too, in its
    /// own `Drop`; the mark is idempotent, so the order between the two is
    /// no one's.
    fn drop(&mut self) {
        self.shared.census.mark_stopping();
    }
}

impl<O: PlaneObserver + 'static, F: SegmentFs + Clone + 'static> ServerPlane<O, F> {
    /// The namespace a fresh connection starts in (M4.5-S40,
    /// `--conn-default-ns`): resolved by name against the catalog at
    /// accept time. An unknown name or a topic becomes a fail-closed
    /// connection state; only inspection and explicit namespace recovery
    /// commands run until `SELECT` or `INF.NS USE`. One `RefCell` borrow
    /// per accept.
    fn conn_default_ns(&self) -> ConnNamespace {
        let name = self.shared.node.conn_default_ns.borrow();
        let Some(name) = name.as_deref() else { return ConnNamespace::Default };
        let store = self.shared.store.borrow();
        resolve_conn_default(store.ns_get(name).map(|spec| (spec.id, spec.mode)))
    }
}

fn resolve_conn_default(spec: Option<(NsId, NsMode)>) -> ConnNamespace {
    match spec {
        Some((_, NsMode::Topic)) | None => ConnNamespace::RequiredUnavailable,
        Some((id, NsMode::Memory | NsMode::Durable)) => ConnNamespace::Named(id),
    }
}

#[cfg(test)]
mod conn_default_tests {
    use super::{ConnNamespace, NsId, NsMode, resolve_conn_default};

    #[test]
    fn configured_default_resolves_named_modes_and_refuses_missing_or_topic() {
        let id = NsId(42);
        assert_eq!(resolve_conn_default(None), ConnNamespace::RequiredUnavailable);
        assert_eq!(
            resolve_conn_default(Some((id, NsMode::Topic))),
            ConnNamespace::RequiredUnavailable
        );
        assert_eq!(resolve_conn_default(Some((id, NsMode::Memory))), ConnNamespace::Named(id));
        assert_eq!(resolve_conn_default(Some((id, NsMode::Durable))), ConnNamespace::Named(id));
    }
}

#[cfg(test)]
#[path = "move_tests.rs"]
mod move_tests;

#[cfg(test)]
#[path = "reply_outcome_tests.rs"]
mod reply_outcome_tests;

#[cfg(test)]
#[path = "close_tests.rs"]
mod close_tests;

#[cfg(test)]
#[path = "stop_tests.rs"]
mod stop_tests;

// A bench drives the rig through its handle (`BenchRig`), so the rig builds
// with `test-support`; what only tests reach in it stays `cfg(test)`.
#[cfg(any(test, feature = "test-support"))]
#[cfg_attr(not(test), allow(dead_code, reason = "a bench reaches the rig through its handle"))]
#[path = "wire_rig.rs"]
mod wire_rig;
#[cfg(all(feature = "doc", feature = "test-support"))]
pub use wire_rig::{BenchRig, RigObserver};

#[cfg(test)]
#[path = "capacity_tests.rs"]
mod capacity_tests;

#[cfg(test)]
#[path = "recv_arm_tests.rs"]
mod recv_arm_tests;

#[cfg(test)]
#[path = "window_tests.rs"]
mod window_tests;

#[cfg(test)]
#[path = "push_order_tests.rs"]
mod push_order_tests;

#[cfg(test)]
#[path = "numsub_tests.rs"]
mod numsub_tests;

#[cfg(all(test, feature = "doc"))]
#[path = "stream_thread_tests.rs"]
mod stream_thread_tests;
