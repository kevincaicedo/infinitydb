//! Mesh, doorbells, and credit flow control (M0-S09).
//!
//! Topology: one SPSC ring per **directed** cell pair — N×(N−1) rings for N
//! cells — plus one single-writer doorbell flag per directed pair. Each cell
//! owns a [`CellFabric`] handle holding the producers toward every peer and
//! the consumers from every peer; the handle moves to the cell's thread and
//! is never shared (L1).
//!
//! ## Credit protocol (deadlock-free under one condition on the user)
//!
//! - A **data op** (`Read`/`Write`/`Apply`; each op nested in a `Batch`
//!   counts individually) consumes one credit toward its destination at
//!   [`CellFabric::send`] time. No credits ⇒ `Err(SendError::NoCredit)` and
//!   the caller backpressures the *originating connection* (the server stops
//!   re-arming its recv — pressure goes to TCP, never into unbounded queues).
//! - Every data op is answered by exactly one `Reply`; draining the reply at
//!   the origin returns its credit.
//! - **Replies are always sendable**: each directed ring is sized
//!   `≥ 2 × (data_credits + progress_credits)`
//!   ([`MeshConfig::has_reply_headroom`], the relation's one statement, which
//!   [`Mesh::new`] asserts), so even with both directions saturated (D data
//!   frames and P progress requests from us, and the D + P replies owed to
//!   the peer's outstanding ops) the ring cannot be full of unsendable
//!   traffic, and [`CellFabric::drain`] never has to block to make room.
//!
//! So a reply sent in the drain pass that read its op never waits. A reply
//! the user defers past that drain closes no wait-for cycle only under one
//! condition (ADR-0192 D1): it waits only on its own cell's local resources,
//! each released by that cell's loop or clock with no fabric op on the path,
//! or on data ops sent from credits no deferrable op can hold, each answered
//! in the drain pass that reads it; and no task holds such a local resource
//! while it waits on a general credit or on the reply to a general op.
//!
//! Producer-side frame counts are bounded: per destination, in-flight op
//! frames ≤ `data_credits + progress_credits` (each frame consumes ≥ 1 credit
//! of its lane) and staged replies ≤ the peer's outstanding ops ≤ the same
//! sum. Bytes are not: a pack over the inline capacity spills to a heap
//! allocation of its own size, counted in [`FabricStats::spilled_frames`],
//! which no gate reads.
//!
//! ## Doorbells
//!
//! One `AtomicBool` per directed pair. The producer rings it (`Release`)
//! after publishing frames at FABRIC-OUT; the consumer takes it (`Acquire`
//! swap) at FABRIC-IN. Single writer per side, no contended RMW storms. Cells
//! poll doorbells each loop iteration; a producer also wakes a parked
//! consumer, through the park flags and the wake callback
//! [`CellFabric::set_wakeups`] installs.
//!
//! ## Validation notes (Linux box)
//!
//! The 10⁷-op DST deadlock battery (all-to-all saturation, ring-full storms,
//! "no progress stall > 10 ms simulated") belongs to the simulator (M0-S20);
//! the threaded smoke test here is the dev-tier stand-in. `perf c2c`
//! false-sharing attribution for ring/doorbell lines is Linux-only.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use inf_foundation::CellId;
use inf_foundation::limits::{GATE_KEY_GENERATION_BITS, GATE_KEY_INDEX_BITS};

use crate::codec::{Op, Outcome, ProgressToken, StreamAction, StreamId, StreamResult, encode};
use crate::limits::{DEFAULT_RING_CAPACITY, PROGRESS_CREDITS_PER_RING};
use crate::msg::{FabricMsg, FabricToken};
use crate::ring::{Consumer, Producer, ring};

/// The largest sequence [`CellFabric::next_token`] mints: every bit below a
/// gate key's tag, the sequence's top bit (ADR-0177 D4: `tag:1 |
/// generation:23 | index:24`).
const HANDOFF_SEQ_MAX: u64 = (1 << (GATE_KEY_INDEX_BITS + GATE_KEY_GENERATION_BITS)) - 1;

const _: () = assert!(
    HANDOFF_SEQ_MAX.trailing_ones() + 1 == FabricToken::MAX_SEQ.trailing_ones(),
    "the tag is the sequence's top bit"
);

/// Mesh tuning. `ring_capacity` is per directed pair and must be a power of
/// two with reply headroom over `data_credits` and `progress_credits`: the
/// relation is [`MeshConfig::has_reply_headroom`], its one statement.
#[derive(Copy, Clone, Debug)]
pub struct MeshConfig {
    pub ring_capacity: usize,
    pub data_credits: u32,
    /// Progress requests (a stream's Next or Cancel) in flight per directed
    /// pair, apart from the data credits: a data op never spends one
    /// (ADR-0212 D3). At least [`PROGRESS_CREDITS_PER_RING`].
    pub progress_credits: u32,
}

/// The default mesh's data credits: half its ring less its progress
/// credits, derived from the two `limits` rows (ADR-0212 D3; 511).
const DEFAULT_DATA_CREDITS: u32 = {
    let half = DEFAULT_RING_CAPACITY / 2;
    assert!(half <= u32::MAX as usize, "the default ring's half fits a credit count");
    half as u32 - PROGRESS_CREDITS_PER_RING
};

impl MeshConfig {
    /// The ring relation that makes [`CellFabric::reply`] infallible: at
    /// least [`PROGRESS_CREDITS_PER_RING`] progress credits, and each
    /// directed ring holds at least `2 × (data_credits + progress_credits)`
    /// slots, so the peer's replies to every outstanding op and progress
    /// request fit beside this side's own frames. Written as a floor
    /// division over a sum widened to `u64`, equal to the doubled rule for
    /// every integer triple, with no product and no sum to overflow
    /// (`u32::MAX` credits included). [`Mesh::new`] asserts it; a checker of
    /// a mesh reads this function and keeps no copy, so a change to the
    /// relation is one edit here (ADR-0192 D5, ADR-0212 D3).
    #[must_use]
    pub const fn has_reply_headroom(self) -> bool {
        if self.progress_credits < PROGRESS_CREDITS_PER_RING {
            return false;
        }
        let owed = self.data_credits as u64 + self.progress_credits as u64;
        (self.ring_capacity / 2) as u64 >= owed
    }
}

impl Default for MeshConfig {
    fn default() -> MeshConfig {
        MeshConfig {
            ring_capacity: DEFAULT_RING_CAPACITY,
            data_credits: DEFAULT_DATA_CREDITS,
            progress_credits: PROGRESS_CREDITS_PER_RING,
        }
    }
}

/// Why a send was refused.
#[derive(Copy, Clone, PartialEq, Eq, Debug)]
pub enum SendError {
    /// Destination credit budget exhausted: `needed > available`. Caller
    /// must backpressure the originating connection and retry after replies
    /// drain. Never queue unboundedly around this.
    NoCredit { needed: u32, available: u32 },
}

/// Every progress credit toward a stream's producer is out (ADR-0212 D3):
/// the step's intent stays in its stream's entry until a `StreamResult`
/// returns one. Its own type, so a data send cannot be refused for it.
#[derive(Copy, Clone, PartialEq, Eq, Debug)]
pub struct NoProgressCredit;

impl core::fmt::Display for SendError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            SendError::NoCredit { needed, available } => {
                write!(f, "fabric credits exhausted (need {needed}, have {available})")
            }
        }
    }
}

impl std::error::Error for SendError {}

/// Single-writer doorbell flag for one directed pair.
#[derive(Debug, Default)]
struct Doorbell(AtomicBool);

impl Doorbell {
    /// Producer side: announce published frames.
    #[inline]
    fn ring(&self) {
        self.0.store(true, Ordering::Release);
    }

    /// Consumer side: consume the signal.
    #[inline]
    fn take(&self) -> bool {
        self.0.swap(false, Ordering::Acquire)
    }

    /// Consumer side: peek without consuming.
    #[inline]
    fn pending(&self) -> bool {
        self.0.load(Ordering::Acquire)
    }
}

/// Bytes after which an open pack seals into a ring slot (also the rough
/// per-slot spill size — one heap allocation amortized over the whole pack
/// instead of one per >62 B frame, M0-R1).
const PACK_SEAL_BYTES: usize = 2048;
/// Frames after which an open pack seals (bounds frames-per-slot so a
/// bounded drain overshoots its frame budget by at most one chunk's worth).
const PACK_SEAL_FRAMES: u32 = 64;
/// Slots consumed per `consume_batch` call inside `drain` — small, so the
/// frame budget is re-checked between chunks.
const DRAIN_SLOT_CHUNK: usize = 8;
/// Frames one [`CellFabric::drain`] can return past its budget (504). The
/// budget is read between chunks; a chunk begun `r` frames under it takes
/// at most `min(r, DRAIN_SLOT_CHUNK)` slots of at most [`PACK_SEAL_FRAMES`]
/// frames each, so it passes the budget by at most `min(r, 8) × 64 − r`,
/// largest at `r = 8`: eight slots of 64, 8 × 63. A room kept one entry a
/// drained frame holds the budget plus this, or it grows under legal load.
pub const DRAIN_FRAMES_PAST_BUDGET_MAX: usize = DRAIN_SLOT_CHUNK * (PACK_SEAL_FRAMES as usize - 1);
const _: () = assert!(DRAIN_SLOT_CHUNK > 0 && PACK_SEAL_FRAMES > 0, "a chunk drains a frame");

/// Per-destination outbound state.
struct Outbound {
    producer: Producer<FabricMsg>,
    doorbell: Arc<Doorbell>,
    /// Sealed slots awaiting `flush` (FABRIC-OUT publication).
    staged: Vec<FabricMsg>,
    /// Remaining data credits toward this destination.
    credits: u32,
    /// Remaining progress credits toward this destination (ADR-0212 D3).
    progress: u32,
    /// Open pack: concatenated encoded frames (each self-delimiting via the
    /// codec header) that will seal into ONE ring slot. This is the M0-R1
    /// frame-packing remediation: per-op slots and per-op spill allocations
    /// were a top cross-cell cost (`.artifacts/m0/2026-06-12-linux-devbox/`).
    pack: Vec<u8>,
    /// Frames currently in the open pack.
    pack_frames: u32,
}

impl Outbound {
    /// The credit a drained answer returns to this side's budget toward its
    /// sender: a `Reply` its data credit, a `StreamResult` its progress
    /// credit, exactly one each (ADR-0212 D4); every other op none.
    fn return_credit(&mut self, op: &Op<'_>) {
        match op {
            Op::Reply { .. } => self.credits += 1,
            Op::StreamResult { .. } => self.progress += 1,
            Op::Read { .. }
            | Op::Write { .. }
            | Op::Apply { .. }
            | Op::ApplyNs { .. }
            | Op::Batch { .. }
            | Op::AdoptConn { .. }
            | Op::StreamStep { .. }
            | Op::IdxLeg { .. }
            | Op::QueryOp { .. } => {}
        }
    }

    /// Seals the open pack into one staged ring slot. Returns whether the
    /// sealed slot heap-spilled (one allocation for the whole pack).
    fn seal(&mut self) -> bool {
        if self.pack.is_empty() {
            return false;
        }
        let msg = FabricMsg::from_frame(&self.pack);
        let spilled = msg.is_spilled();
        self.staged.push(msg);
        self.pack.clear();
        self.pack_frames = 0;
        spilled
    }

    /// Seals when the open pack hits its byte or frame cap.
    fn seal_if_full(&mut self) -> bool {
        if self.pack.len() >= PACK_SEAL_BYTES || self.pack_frames >= PACK_SEAL_FRAMES {
            self.seal()
        } else {
            false
        }
    }
}

/// Per-source inbound state.
struct Inbound {
    consumer: Consumer<FabricMsg>,
    doorbell: Arc<Doorbell>,
    /// Consecutive budget-exhausted drains that ended before reaching this
    /// peer while its doorbell was rung (F-L12-02 fairness oracle; reset
    /// on every visit). Bounded by `peers − 1` under the rotating cursor.
    skip_streak: u32,
}

/// Always-on fabric counters. Snapshot via [`CellFabric::stats`]. Outside this
/// crate only the simulator and tests read them: `drain_skip_streak_max` in the
/// drain-fairness oracle, `orphan_replies` in the orphan leg. No tripwire reads
/// the spill count.
#[derive(Copy, Clone, Debug, Default)]
pub struct FabricStats {
    /// Frames published across all flushes.
    pub msgs_published: u64,
    /// Flush calls that published at least one frame.
    pub publish_batches: u64,
    /// Frames that exceeded [`crate::INLINE_MSG_CAP`] and heap-spilled.
    pub spilled_frames: u64,
    /// Frames drained whose bytes failed to decode (intra-process corruption
    /// — debug-asserted; counted instead of crashing in release).
    pub decode_errors: u64,
    /// Stale replies drained for tokens nobody waits on (counted, not fatal).
    pub orphan_replies: u64,
    /// Longest run of consecutive budget-exhausted drains during which one
    /// peer with a rung doorbell went unvisited (F-L12-02). The rotating
    /// cursor bounds it by `peers − 1`; the DST asserts that bound.
    pub drain_skip_streak_max: u32,
}

/// One cell's handle on the mesh: producers toward every peer, consumers
/// from every peer, credits, doorbells. Moves to its cell thread; all
/// methods take `&mut self` (single-owner, L1).
pub struct CellFabric {
    cell: CellId,
    cells: u16,
    next_seq: u64,
    config: MeshConfig,
    /// Indexed by destination cell id; `None` at `self.cell`.
    out: Vec<Option<Outbound>>,
    /// Indexed by source cell id; `None` at `self.cell`.
    inn: Vec<Option<Inbound>>,
    /// Source index the next `drain` starts at: one past the peer a
    /// budget-exhausted drain stopped in, so a hot low-numbered peer cannot
    /// starve the rest (F-L12-02).
    next_source: usize,
    /// Per-cell parked flags (single-writer, set by each cell's park
    /// handshake) — read at flush to decide a doorbell wakeup (M0-R1).
    park_flags: Option<Arc<Vec<AtomicBool>>>,
    /// Wakes a parked peer's reactor. `dyn` is fine: invoked only on the
    /// ring-toward-parked-peer cold path.
    peer_wake: Option<Box<dyn Fn(CellId) + Send>>,
    stats: FabricStats,
}

/// Mesh constructor: builds the N×(N−1) ring/doorbell graph and hands each
/// cell its [`CellFabric`].
#[derive(Debug)]
pub struct Mesh;

impl Mesh {
    /// Builds the full mesh for `cells` cells. Element `i` of the returned
    /// vec belongs to cell `i` (move it to that cell's thread).
    ///
    /// # Panics
    /// Panics if `cells == 0`, if `ring_capacity` is not a power of two, or
    /// if [`MeshConfig::has_reply_headroom`] does not hold (the
    /// deadlock-freedom proof depends on it).
    // The mesh has no retained whole — construction hands each cell its
    // handle and disappears (frozen shape, interfaces-m0.md §4).
    #[allow(clippy::new_ret_no_self)]
    pub fn new(cells: u16, config: MeshConfig) -> Vec<CellFabric> {
        assert!(cells > 0, "mesh needs at least one cell");
        assert!(config.data_credits > 0, "data_credits must be non-zero");
        assert!(
            config.has_reply_headroom(),
            "ring {} < 2 × (data {} + progress {} credits) — replies must always have headroom",
            config.ring_capacity,
            config.data_credits,
            config.progress_credits,
        );
        let n = usize::from(cells);
        let mut fabrics: Vec<CellFabric> = (0..cells)
            .map(|id| CellFabric {
                cell: CellId(id),
                cells,
                next_seq: 0,
                config,
                out: (0..n).map(|_| None).collect(),
                inn: (0..n).map(|_| None).collect(),
                next_source: 0,
                park_flags: None,
                peer_wake: None,
                stats: FabricStats::default(),
            })
            .collect();
        for from in 0..n {
            for to in 0..n {
                if from == to {
                    continue;
                }
                let (producer, consumer) = ring::<FabricMsg>(config.ring_capacity);
                let doorbell = Arc::new(Doorbell::default());
                fabrics[from].out[to] = Some(Outbound {
                    producer,
                    doorbell: Arc::clone(&doorbell),
                    staged: Vec::new(),
                    credits: config.data_credits,
                    progress: config.progress_credits,
                    pack: Vec::with_capacity(PACK_SEAL_BYTES),
                    pack_frames: 0,
                });
                fabrics[to].inn[from] = Some(Inbound { consumer, doorbell, skip_streak: 0 });
            }
        }
        fabrics
    }
}

impl CellFabric {
    /// The cell this handle belongs to.
    #[inline]
    pub fn cell(&self) -> CellId {
        self.cell
    }

    /// Number of cells in the mesh.
    #[inline]
    pub fn cells(&self) -> u16 {
        self.cells
    }

    /// The data credits the mesh gives each directed pair: the most data ops
    /// toward one peer that are sent and not yet answered.
    #[inline]
    pub fn data_credits(&self) -> u32 {
        self.config.data_credits
    }

    /// Mints the next reply-routing token (origin = this cell): the accept
    /// hand-off's. A fabric gate mints its own keys with the sequence's top
    /// bit set (ADR-0177 D4), so these stay below it.
    #[inline]
    pub fn next_token(&mut self) -> FabricToken {
        let token = FabricToken::new(self.cell, self.next_seq);
        // Wrap below the gate key's tag bit: uniqueness is required among
        // in-flight ops only (≤ the ring capacities), so a wrapped sequence
        // never collides with a live one, and never reads as a gate key.
        self.next_seq = (self.next_seq + 1) & HANDOFF_SEQ_MAX;
        token
    }

    /// Credits a data op costs: one per point op, one per op nested in a
    /// batch (`Batch` headers are free — they collapse into one ring slot).
    fn credit_cost(op: &Op<'_>) -> u32 {
        match op {
            Op::Batch { ops } => ops.len() as u32,
            Op::Reply { .. } | Op::StreamStep { .. } | Op::StreamResult { .. } => 0,
            Op::Read { .. }
            | Op::Write { .. }
            | Op::Apply { .. }
            | Op::ApplyNs { .. }
            | Op::AdoptConn { .. }
            | Op::IdxLeg { .. }
            | Op::QueryOp { .. } => 1,
        }
    }

    /// Remaining data credits toward `to` — the server's backpressure probe
    /// (out of credits ⇒ don't re-arm the originating connection's recv).
    pub fn credits(&self, to: CellId) -> u32 {
        self.outbound(to).credits
    }

    /// Stages a **data op** toward `to`, consuming its credits. The frame
    /// rides the next [`Self::flush`] (FABRIC-OUT).
    ///
    /// # Errors
    /// [`SendError::NoCredit`] when the destination budget cannot cover the
    /// op. Nothing is staged; the caller backpressures and retries later.
    ///
    /// # Panics
    /// Panics on `Op::Reply` (use [`Self::reply`] — replies are credit-free),
    /// on `Op::StreamStep` and `Op::StreamResult` (the progress lane's,
    /// [`Self::stream_step`] and [`Self::stream_result`]) and on `to ==
    /// self.cell()` (local ops never ride the fabric).
    pub fn send(&mut self, to: CellId, op: &Op<'_>) -> Result<(), SendError> {
        assert!(
            !matches!(op, Op::Reply { .. }),
            "Op::Reply goes through CellFabric::reply (reserved headroom)"
        );
        assert!(
            !matches!(op, Op::StreamStep { .. } | Op::StreamResult { .. }),
            "a progress op goes through the progress lane, never a data credit"
        );
        let cost = Self::credit_cost(op);
        let sealed_spill = {
            let outbound = self.outbound_mut(to);
            if outbound.credits < cost {
                return Err(SendError::NoCredit { needed: cost, available: outbound.credits });
            }
            outbound.credits -= cost;
            encode(op, &mut outbound.pack);
            outbound.pack_frames += 1;
            outbound.seal_if_full()
        };
        if sealed_spill {
            self.stats.spilled_frames += 1;
        }
        Ok(())
    }

    /// Stages a stream's Next or Cancel toward its producer `to`, spending
    /// one progress credit, never a data credit (ADR-0212 D3, D4); its
    /// `StreamResult` returns the credit when this side drains it.
    ///
    /// # Errors
    /// [`NoProgressCredit`] when every progress credit toward
    /// `to` is out; nothing is staged, and the intent waits in its stream's
    /// entry for the fair cursor's next turn.
    pub fn stream_step(
        &mut self,
        to: CellId,
        progress: ProgressToken,
        stream: StreamId,
        sequence: u64,
        action: StreamAction,
    ) -> Result<(), NoProgressCredit> {
        let sealed_spill = {
            let outbound = self.outbound_mut(to);
            if outbound.progress == 0 {
                return Err(NoProgressCredit);
            }
            outbound.progress -= 1;
            let op = Op::StreamStep { progress, stream, sequence, action };
            encode(&op, &mut outbound.pack);
            outbound.pack_frames += 1;
            outbound.seal_if_full()
        };
        if sealed_spill {
            self.stats.spilled_frames += 1;
        }
        Ok(())
    }

    /// Stages a producer's answer to a step toward its consumer `to`.
    /// Infallible, as [`Self::reply`] is: it rides the ring headroom the
    /// relation reserves for the peer's progress requests, never a credit.
    pub fn stream_result(
        &mut self,
        to: CellId,
        progress: ProgressToken,
        stream: StreamId,
        sequence: u64,
        result: StreamResult<'_>,
    ) {
        let sealed_spill = {
            let outbound = self.outbound_mut(to);
            let op = Op::StreamResult { progress, stream, sequence, result };
            encode(&op, &mut outbound.pack);
            outbound.pack_frames += 1;
            outbound.seal_if_full()
        };
        if sealed_spill {
            self.stats.spilled_frames += 1;
        }
    }

    /// Progress credits free toward `to` (ADR-0212 D3).
    #[must_use]
    pub fn progress_available(&self, to: CellId) -> u32 {
        self.outbound(to).progress
    }

    /// Stages a reply toward `to`. Infallible by design: replies consume the
    /// reserved ring headroom (`ring_capacity − data_credits`), never data
    /// credits — this is what breaks the wait-for cycle. Replies ride the
    /// same per-destination pack as data ops, in send order (the origin's
    /// delivery-time RTT bookkeeping depends on reply FIFO per pair).
    pub fn reply(&mut self, to: CellId, token: FabricToken, outcome: &Outcome<'_>) {
        let sealed_spill = {
            let outbound = self.outbound_mut(to);
            encode(&Op::Reply { token, outcome: *outcome }, &mut outbound.pack);
            outbound.pack_frames += 1;
            outbound.seal_if_full()
        };
        if sealed_spill {
            self.stats.spilled_frames += 1;
        }
    }

    /// FABRIC-OUT: publishes every staged frame that fits its ring (one
    /// `Release` store per non-empty destination) and rings doorbells.
    /// Returns frames published. Frames that didn't fit stay staged — by the
    /// sizing invariant that only happens transiently while the peer drains.
    pub fn flush(&mut self) -> usize {
        let mut published_total = 0;
        let mut seal_spills = 0;
        for (to, slot) in self.out.iter_mut().enumerate() {
            let Some(outbound) = slot.as_mut() else { continue };
            if outbound.seal() {
                seal_spills += 1;
            }
            if outbound.staged.is_empty() {
                continue;
            }
            let mut pending = core::mem::take(&mut outbound.staged);
            let mut it = pending.drain(..);
            let published = outbound.producer.publish_batch(it.by_ref());
            outbound.staged = it.collect(); // unpublished remainder, in order
            if published > 0 {
                outbound.doorbell.ring();
                published_total += published;
                self.stats.msgs_published += published as u64;
                // Doorbell wakeups (M0-R1): if the peer is parked (or about
                // to park), kick its reactor. The SeqCst fence pairs with
                // the peer's park handshake (flag store → fence → doorbell
                // check) so either we see its parked flag or it sees our
                // doorbell — a missed wake degrades to the park timeout,
                // never a hang.
                if let (Some(flags), Some(wake)) = (&self.park_flags, &self.peer_wake) {
                    std::sync::atomic::fence(Ordering::SeqCst);
                    if flags[to].load(Ordering::Relaxed) {
                        wake(CellId(to as u16));
                    }
                }
            }
        }
        self.stats.spilled_frames += seal_spills;
        if published_total > 0 {
            self.stats.publish_batches += 1;
        }
        published_total
    }

    /// Wires doorbell wakeups (M0-R1): `park_flags[i]` is set by cell `i`'s
    /// park handshake; `wake(i)` must end cell `i`'s kernel park (e.g. a
    /// `LoopWaker` eventfd write). Cold path — invoked only when a doorbell
    /// rings toward a parked peer.
    pub fn set_wakeups(
        &mut self,
        park_flags: Arc<Vec<AtomicBool>>,
        wake: impl Fn(CellId) + Send + 'static,
    ) {
        self.park_flags = Some(park_flags);
        self.peer_wake = Some(Box::new(wake));
    }

    /// FABRIC-IN: drains inbound frames up to a budget of `max`, decoding
    /// each and handing it to `f(from, op)`. `Op::Reply` frames return their
    /// credit to the `from` destination *before* `f` sees them. Returns
    /// frames drained.
    ///
    /// Round-robin across peers: each call starts at a rotating cursor and
    /// visits peers in index order from there; when the budget runs out the
    /// cursor moves one past the peer it stopped in, so every peer with
    /// frames is reached within `peers − 1` further calls no matter how hot
    /// its predecessors are (F-L12-02). A drain that finishes under budget
    /// leaves the cursor where it is — every peer was served in full.
    ///
    /// Slots are packed (M0-R1): one slot carries up to [`PACK_SEAL_FRAMES`]
    /// concatenated frames, decoded in send order. Slots are consumed in
    /// chunks of [`DRAIN_SLOT_CHUNK`] so the frame budget overshoots by at
    /// most one chunk's packing — bounded, like every step budget.
    ///
    /// Never blocks and never sends — this unconditional progress is half of
    /// the deadlock-freedom argument (see module docs).
    pub fn drain(&mut self, max: usize, mut f: impl FnMut(CellId, Op<'_>)) -> usize {
        let mut drained_total = 0;
        let peers = self.inn.len();
        let start = self.next_source;
        // Peers visited this call, as an offset count from `start`.
        let mut visited = 0;
        for offset in 0..peers {
            if drained_total >= max {
                break;
            }
            visited = offset + 1;
            let source = (start + offset) % peers;
            let Some(inbound) = self.inn[source].as_mut() else { continue };
            inbound.doorbell.take();
            inbound.skip_streak = 0;
            // Split borrows: credits live in `out[source]`, frames in
            // `inn[source]` — disjoint fields.
            let mut outbound = self.out[source].as_mut();
            let stats = &mut self.stats;
            while drained_total < max {
                let chunk = DRAIN_SLOT_CHUNK.min(max - drained_total);
                let mut frames = 0usize;
                let consumed = inbound.consumer.consume_batch(chunk, |msg| {
                    let mut bytes = msg.frame();
                    while !bytes.is_empty() {
                        match crate::codec::decode_prefix(bytes) {
                            Ok((op, used)) => {
                                if let Some(outbound) = outbound.as_deref_mut() {
                                    outbound.return_credit(&op);
                                }
                                f(CellId(source as u16), op);
                                frames += 1;
                                bytes = &bytes[used..];
                            }
                            Err(_) => {
                                debug_assert!(false, "fabric frame failed to decode in-process");
                                stats.decode_errors += 1;
                                break;
                            }
                        }
                    }
                });
                drained_total += frames;
                if consumed < chunk {
                    break;
                }
            }
        }
        // A caller may drain without a budget (`usize::MAX`): the bound
        // saturates there.
        debug_assert!(
            drained_total <= max.saturating_add(DRAIN_FRAMES_PAST_BUDGET_MAX),
            "a drain returns at most one chunk past its budget"
        );
        if drained_total >= max && visited < peers {
            // Budget-exhausted before every peer was reached: resume one
            // past the last visited peer next call, and score the skipped
            // peers that had frames waiting (their bells are still rung —
            // untouched, so `before_park` keeps vetoing the park).
            self.next_source = (start + visited) % peers;
            for offset in visited..peers {
                let source = (start + offset) % peers;
                let Some(inbound) = self.inn[source].as_mut() else { continue };
                if inbound.doorbell.pending() {
                    inbound.skip_streak += 1;
                    self.stats.drain_skip_streak_max =
                        self.stats.drain_skip_streak_max.max(inbound.skip_streak);
                } else {
                    inbound.skip_streak = 0;
                }
            }
        }
        drained_total
    }

    /// True if any peer has rung our doorbell since the last drain — the
    /// loop's cheap "is FABRIC-IN worth running" probe.
    pub fn doorbell_pending(&self) -> bool {
        self.inn.iter().flatten().any(|inbound| inbound.doorbell.pending())
    }

    /// Transport slots pending publication: sealed slots plus one for each
    /// destination with an open (non-empty) pack. Nonzero ⟺ unflushed bytes
    /// exist (tests + FABRIC-OUT accounting).
    pub fn staged_frames(&self) -> usize {
        self.out.iter().flatten().map(|o| o.staged.len() + usize::from(!o.pack.is_empty())).sum()
    }

    /// Outstanding (un-replied) data ops toward `to`: a count of ops,
    /// `outstanding ≤ data_credits` always. It bounds frames, not their bytes:
    /// a spilled frame is a heap allocation of its own size.
    pub fn outstanding(&self, to: CellId) -> u32 {
        self.config.data_credits - self.outbound(to).credits
    }

    /// Always-on counters snapshot.
    pub fn stats(&self) -> FabricStats {
        self.stats
    }

    /// Count an orphan reply (token no longer waited on — e.g. the waiter
    /// was cancelled). Called by the drain consumer; kept here so the
    /// tripwire set lives in one place.
    pub fn note_orphan_reply(&mut self) {
        self.stats.orphan_replies += 1;
    }

    fn outbound(&self, to: CellId) -> &Outbound {
        self.out[to.as_usize()]
            .as_ref()
            .unwrap_or_else(|| panic!("cell {} has no fabric route to {to}", self.cell))
    }

    fn outbound_mut(&mut self, to: CellId) -> &mut Outbound {
        let cell = self.cell;
        self.out[to.as_usize()]
            .as_mut()
            .unwrap_or_else(|| panic!("cell {cell} has no fabric route to {to}"))
    }
}

impl core::fmt::Debug for CellFabric {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(
            f,
            "CellFabric {{ cell: {}, cells: {}, staged: {}, stats: {:?} }}",
            self.cell,
            self.cells,
            self.staged_frames(),
            self.stats
        )
    }
}

#[cfg(all(test, not(loom)))]
mod token_tests {
    use super::*;

    /// The per-cell sequence wraps below the gate key's tag bit instead of
    /// running into `FabricToken::new`'s assert, or into a gate's keys.
    #[test]
    fn next_token_wraps_below_the_gate_tag() {
        let mut cells = Mesh::new(
            2,
            MeshConfig {
                ring_capacity: 64,
                data_credits: 8,
                progress_credits: PROGRESS_CREDITS_PER_RING,
            },
        );
        let a = &mut cells[0];
        a.next_seq = HANDOFF_SEQ_MAX - 1;
        let t1 = a.next_token();
        let t2 = a.next_token();
        let t3 = a.next_token();
        assert_eq!(t1.seq(), HANDOFF_SEQ_MAX - 1);
        assert_eq!(t2.seq(), HANDOFF_SEQ_MAX);
        assert_eq!(t3.seq(), 0, "wrapped, not panicked");
        assert_eq!(t3.origin_cell(), CellId(0));
        assert_ne!(t2, t3);
    }

    /// The relation's one statement is the doubled rule over both credit
    /// kinds, at every triple around the boundary: the floor division
    /// neither admits an odd ring one slot short nor refuses the exact
    /// double, and a mesh with no progress credit fails whatever its ring.
    #[test]
    fn reply_headroom_is_twice_both_credits() {
        for ring_capacity in 0..=520usize {
            for data_credits in 0..=300u32 {
                for progress_credits in 0..=3u32 {
                    let config = MeshConfig { ring_capacity, data_credits, progress_credits };
                    let owed = data_credits as usize + progress_credits as usize;
                    let doubled = progress_credits >= 1 && ring_capacity >= 2 * owed;
                    assert_eq!(config.has_reply_headroom(), doubled, "{config:?}");
                }
            }
        }
        let widest = MeshConfig {
            ring_capacity: usize::MAX,
            data_credits: u32::MAX,
            progress_credits: u32::MAX,
        };
        assert!(widest.has_reply_headroom(), "no sum or product to overflow");
    }

    /// ADR-0150 A1's three checks (K23): the default's credits are derived,
    /// and a literal 512 at its 1,024 slots fails the relation; the
    /// boundary at 16 slots holds with 7 data credits and fails with 8.
    #[test]
    fn the_default_is_derived_and_the_boundary_moves_with_the_progress_term() {
        let default = MeshConfig::default();
        assert_eq!(default.ring_capacity, DEFAULT_RING_CAPACITY);
        assert_eq!(default.progress_credits, PROGRESS_CREDITS_PER_RING);
        assert_eq!(default.data_credits, 511, "OD-9's 511, from the two rows");
        assert!(default.has_reply_headroom());
        let literal = MeshConfig { data_credits: 512, ..default };
        assert!(!literal.has_reply_headroom(), "512 credits leave no progress headroom");
        let boundary = MeshConfig { ring_capacity: 16, data_credits: 7, progress_credits: 1 };
        assert!(boundary.has_reply_headroom(), "16 = 2 × (7 + 1), exactly");
        assert!(!MeshConfig { data_credits: 8, ..boundary }.has_reply_headroom());
    }
}
