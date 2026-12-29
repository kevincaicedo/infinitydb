//! M4-S26 — the plane's tiered half: per-namespace flush pipelines, the
//! cell's cold-read custody engine, the sealed-file fd table, the three
//! MAINTAIN drivers (demote → flush → release, compaction, extent
//! reclaim), the retirement walk that hands every retired or dropped tier
//! file to the control thread's worker (ADR-0156 D1–D4), and the
//! disk-admission cadence (ADR-0063 D2).
//!
//! Ownership: one [`TierCell`] per durable cell, inside the plane's `Shared`
//! (L1 — no cross-cell state): a durable cell holds one whether or not a
//! tiered namespace exists (`ServerPlane::enable_durable`), and a cell that is
//! not durable holds `None`.
//!
//! Lifetimes (ADR-0148 D2, D3): the cell holds one tiered namespace owner
//! a grant position, at most 64, each named by its position and id. The
//! owner is installed in the step that applies its `CREATE` (the origin
//! after the catalog writer's answer, a peer's leg, the boot), only where
//! the node's directory names the grant Declared; a `DROP` apply moves it
//! to Draining, where it stays, holding its round, its pinned files and
//! its compaction chain, until every child owner has ended; only then is
//! the position Vacant and this cell's receipt for the id published, which
//! the writer needs from every cell before it grants the position again.
//!
//! Drive shape (M4.5-S31, ADR-0084; the groups and the turn of ADR-0178
//! D3 and ADR-0155 D4): the flush/seal legs ride the **reactor drive**.
//! In every MAINTAIN each namespace's round first advances on the
//! completions REAP recorded, then the cell's one turn runs: the **plan
//! pass** stages one round on the cell — the first namespace after the
//! last planned one, in id order, that is idle with work at its cursor
//! — and the **issue pass** offers each ready namespace's next
//! **group** (the longest run of its unsent ops within
//! [`inf_log::limits::TIER_GROUP_BYTES_MAX`] device bytes and
//! [`inf_log::limits::TIER_GROUP_OPS_MAX`] ops, whole writes) to the
//! device budget at its exact size; only a granted group reaches the
//! driver, and a refused one makes its namespace the holder, which ends
//! the pass for the tier class and is visited first next turn. Barriers
//! are their own group, offered once every write is done; a round's
//! effects (`advance_flushed`, seal catalog commits, gap crossings)
//! apply at its last barrier completion, never at submission. REAP only
//! records completions ([`TierCell::on_flush_completion`]); MAINTAIN
//! advances the state machine — single-writer state, deterministic
//! under DST. Cold reads are fully async from day one: intents queue on
//! [`ColdReads`], drain once per reactor iteration into
//! `IoOp::TierRead`, and complete through the custody table, each
//! window planned below its file's [`ReadableLen`].

use std::cell::Cell;
use std::num::NonZeroUsize;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;

use inf_alloc::AlignedPool;
use inf_foundation::LogHistogram;
use inf_foundation::bounded::CapCensus;
use inf_foundation::grants::{
    DirectoryCursor, GrantDirectory, GrantOrder, GrantPos, GrantSlot, POSITIONS, ReceiptWriter,
    RetireBoard,
};
use inf_foundation::time::Nanos;
use inf_log::blob::ExtentId;
use inf_log::flush::PendingSealView;
use inf_log::fs::{SegmentDir, SegmentFile, SegmentFs};
use inf_log::limits::{TIER_GROUP_BYTES_MAX, TIER_GROUP_OPS_MAX};
use inf_log::{
    NsId, OpState, TierBarrier, TierDrive, TierFileMeta, TierFlush, TierFlushConfig,
    TierFlushError, TierOp,
};
use inf_runtime::{
    ColdReadConfig, ColdReads, CompletionToken, IoOp, Issue, LifetimeId, PinKey, TierFileId,
    TokenClass, WaitList, WaitNodes, WriteBarrier,
};
use inf_store::{CompactionWork, Keyspace, LandingOwed, LogicalAddr, TierSpec, TieredTable};

use crate::ckpt::{DiskNeed, RETRY_BACKOFF_SLICES};
use crate::control::RetireWake;
use crate::durable::ack_class::AckClasses;
use crate::durable::extents::{Attached, DirSyncOut};
use crate::limits::{TIER_ISSUE_OPS_PER_TURN, TIER_PLANS_PER_TURN};
use crate::tier_retire::{CellPart, TransportPhase};

mod marks;
mod retire_list;
mod round;
mod walk;

pub(crate) use marks::EpochMarks;
use retire_list::{RetireList, RetiringFile};
use round::{FlushRound, RoundPhase, unsent};
pub use walk::TierQuiescence;

/// `errno` values the completion handler classifies (ADR-0084 D4).
const ENOSPC: i32 = 28;
const EIO: i32 = 5;
/// No descriptor is left to this process: what a refused attach tells.
const EMFILE: i32 = 24;

/// Whether a write's `errno` says its device or its quota has no room: the
/// one class the admission latch reads (ADR-0063 D4).
fn storage_exhausted(errno: i32) -> bool {
    inf_log::is_storage_exhausted(&std::io::Error::from_raw_os_error(errno))
}

/// Cold-read pool window: 4 tier frames (16 KiB) per buffer — covers a
/// typical record in one read; oversized records stage through chunked
/// continuation windows (the S08 `cold_hardened` shape).
pub(crate) const COLD_POOL_BUF: usize = 4 * inf_log::TIER_FRAME_BYTES;

// The window maximum fits one driver op, so `ColdReads::with_config`'s pool
// width check holds for this pool by construction (ADR-0167 D1).
const _: () = assert!(
    COLD_POOL_BUF as u64 <= inf_foundation::limits::DRIVER_OP_BYTES_MAX,
    "a cold-read pool buffer is one driver op"
);

/// The most driver ops one flush round can carry (the ADR-0084 D3
/// token op-index bound) — the tier-flush class's ops slice for the
/// device budget (ADR-0178 D2).
pub(crate) const TIER_ROUND_MAX_OPS: u64 = 256;

// A group is at most the tier class's declared slice on both axes
// (ADR-0178 T1), so no tier offer is above the class cap: on the byte
// axis the declared slice is `TIER_GROUP_BYTES_MAX` itself (one const,
// read by the durable cell's class slices); on the ops axis this
// assertion ties the group to the round's op bound.
const _: () =
    assert!(TIER_GROUP_OPS_MAX as u64 <= TIER_ROUND_MAX_OPS, "a group fits the ops slice");
// The plan permit is one value per MAINTAIN: the count the type carries.
const _: () = assert!(TIER_PLANS_PER_TURN == 1, "one plan permit per turn");

/// The device budget's answer to "may this group of `bytes` device bytes
/// and `ops` ops issue now?" (ADR-0178 D1's [`Issue`]). Every group is
/// offered at its exact size, so nothing is settled afterwards. Generic,
/// not `dyn`: one monomorphized closure per plane. `None` = no durable
/// plane (the MemFs test tier) — always `Now`, nothing metered.
pub(crate) trait FlushAdmission {
    fn admit(&mut self, bytes: u64, ops: u64) -> Issue;
}

/// Extent-reclaim candidates examined per MAINTAIN slice (ADR-0061 D5
/// — reclaim is a background sweep, never a burst).
const EXTENT_RECLAIM_PER_SLICE: usize = 8;

/// One tiered namespace's plane-side state.
pub(crate) struct TierNs<F: SegmentFs> {
    pub ns: NsId,
    pub flush: TierFlush<F>,
    /// Open handles of sealed files, ascending by id — cold reads reuse
    /// the creation-mode fd (ADR-0054: one fd, one mode) instead of
    /// reopening; retirement closes them after the pin drain.
    files: Vec<(u32, F::File)>,
    /// The retiring owners (ADR-0156 D1): the files a covering swap retired,
    /// and a dropped namespace's pinned catalog files, each with its handle,
    /// kept to a terminal answer; private to the walk, the commit's push
    /// and a result's consumption, and read by no MANIFEST, live set or cold
    /// plan (they left `sealed` and `files` at the commit). The walk passes
    /// an owner a cold read is pinned on
    /// (§3.3 — a file with in-flight cold reads is never deleted).
    retiring: RetireList<F::File>,
    /// This owner's files out as retirement jobs, its residue's included:
    /// offered, in the worker's hand, or with their results unconsumed. A
    /// Draining owner's terminal step waits for zero.
    jobs_out: u32,
    /// The bytes this owner's retired files out as jobs charge, until their
    /// terminal results are consumed (ADR-0156 D1).
    out_bytes: u64,
    /// `TIER-IO-MODE` (ADR-0054), consumed at construction — extent
    /// reads open in the same mode the writes used.
    pub io_mode: inf_log::TierIoMode,
    /// Writers parked on tail-allocation stalls. Woken on **head
    /// advancement** (the release leg) — never on flush confirmation
    /// (the recorded 0xA4C01D07 class: flush-keyed wakes wedge when
    /// confirmation lands but no page released) — plus every MAINTAIN
    /// visit of the namespace while non-empty, whatever its flush leg
    /// returned, so the typed timeout always fires.
    pub stall_waiters: WaitList<()>,
    /// The extent-reclaim marks, one per ack class, and the reclaim epoch
    /// they yield: ADR-0061 D5's gate input, capped (ADR-0163 D2).
    epoch_marks: EpochMarks,
    /// One compaction read chain in flight at a time (bounded).
    pub compact_inflight: bool,
    /// The token every [`LifetimeHold`] clones: a blob `GET`'s extent
    /// reader holds one across its awaits, and a Draining owner's terminal
    /// step waits until no clone is left (ADR-0148 D3).
    holds: Rc<()>,
    /// The highest commit-ledger ticket of a blob `SET`'s extent barrier
    /// this namespace registered, 0 for none: the ledger holds the extent's
    /// handle until that barrier is synced, and a Draining owner's terminal
    /// step waits until the ledger has settled through it (ADR-0148 D3).
    extent_fence: Cell<u64>,
    /// Namespace directory (teardown unlink root).
    pub dir: PathBuf,
    /// `cold/`'s handle, from the attach to the owner's end (ADR-0261 D4): a
    /// create's and a directory sync's descriptor.
    #[allow(dead_code, reason = "held for its descriptor, which the attach's syncs name")]
    cold: SegmentDir<F::File>,
    /// The grant position the namespace holds (ADR-0148 D2), which is its
    /// completion-token lane (ADR-0084 D3): the lane is reused only by the
    /// position's next grant, whose round sequence continues this one's.
    pos: GrantPos,
    /// Round-identity generation for the lane (wrapping; stale
    /// completions mismatch and are counted, never applied).
    round_seq: u32,
    /// The one in-flight flush round's bookkeeping (ADR-0084 D2 — the
    /// explicit per-namespace bound; the staged intents live in
    /// [`TierFlush`]).
    round: Option<FlushRound>,
}

/// Cell-scope reactor-drive flush observables (ADR-0084 D6 — the
/// collapse must be visible from INFO), the turn's counters among them
/// (ADR-0178 D5).
#[derive(Default)]
pub(crate) struct TierFlushStats {
    pub rounds: u64,
    pub write_retries: u64,
    pub stale_completions: u64,
    pub round_us: LogHistogram,
    /// Groups the device budget refused (`NotThisSlice`) — the tier-flush
    /// face of `io_budget_deferrals_tier_flush`, per offer.
    pub groups_deferred: u64,
    /// The longest wait of one ready group from the moment it became
    /// ready to its grant, the pending one included, on the injected
    /// clock in microseconds (the fair turn's progress bound, `n × T_c`).
    pub group_wait_us_max: u64,
    /// Refusal episodes: a namespace's group refused while it was not
    /// already the holder.
    pub turn_waits: u64,
    /// Turns in which two or more namespaces held a ready group.
    pub turn_contended: u64,
    /// Turns a namespace idle with work at its cursor was passed over
    /// because the cell's one plan went to another, per namespace.
    pub plan_waits: u64,
    /// Plans the pass made — a span, a gap or a refusal — one per turn at
    /// most.
    pub rounds_planned: u64,
    /// Plans refused because a namespace's file ids are spent: its flush
    /// stops for the lifetime, and each turn that would plan it again
    /// counts one.
    pub file_ids_exhausted: u64,
}

/// A tier file's readable length: the data bytes below which a cold-read
/// window may be planned. Made
/// only by a sealed file's length, a staged seal's confirmed prefix, or
/// the active file's confirmable length (ADR-0056 D5) — never by a
/// staged length, which moves at stage time while its frames are still
/// unwritten or in flight.
#[derive(Copy, Clone, Debug)]
pub(crate) struct ReadableLen(u64);

impl ReadableLen {
    /// A sealed file: its whole data length, footer-terminated.
    fn sealed(meta: &TierFileMeta) -> ReadableLen {
        ReadableLen(meta.data_len)
    }

    /// A file whose seal is staged: the prefix its last completed barrier
    /// covered.
    fn confirmed(seal: &PendingSealView) -> ReadableLen {
        ReadableLen(seal.confirmed_len)
    }

    /// The active file: the last full frame boundary its barriers
    /// covered; `None` with no active file.
    fn active<F: SegmentFs>(flush: &TierFlush<F>) -> Option<ReadableLen> {
        // A planted canary: the active file's window planned from its
        // staged length, the rule this type exists to refuse (the cold
        // read below the confirmable length while a round is held must
        // go red).
        if cfg!(inf_canary_cold_window_staged_len) {
            return flush.active().map(|(_, _, data_len, _, _)| ReadableLen(data_len));
        }
        flush.active_confirmable_len().map(ReadableLen)
    }

    fn bytes(self) -> u64 {
        self.0
    }
}

/// The pin key of `ns`'s file `file`: the one place a namespace id becomes a
/// lifetime (ids are never reused, ADR-0148 D4).
pub(crate) fn pin_key(ns: NsId, file: u32) -> PinKey {
    PinKey::new(LifetimeId::new(ns.0), TierFileId::new(file))
}

impl<F: SegmentFs> TierNs<F> {
    /// The pin key of this namespace's tier file `id`: a read's plan pins it
    /// and the retirement walk asks for it.
    pub(crate) fn pin_key(&self, id: u32) -> PinKey {
        pin_key(self.ns, id)
    }

    /// Cold-read window plan for `addr`: `(fd, pin key, disk offset, frame
    /// count skip)` — the caller turns it into a `ColdReads::enqueue`.
    /// Returns `None` when the address is not inside any catalogued
    /// file's readable range (a displaced-then-retired address raced the
    /// lookup; the caller re-resolves — never an error).
    pub fn plan_cold_read(
        &self,
        addr: LogicalAddr,
        len: usize,
    ) -> Option<(std::os::fd::RawFd, PinKey, u64, u64, usize)> {
        self.plan_cold_window(addr, len, false)
    }

    /// [`plan_cold_read`](Self::plan_cold_read) for a caller that needs
    /// only the record's first `len` bytes (`SCAN`'s key resolution): the
    /// window is the frames that cover them, not the whole pool buffer —
    /// a quarter of the bytes per key, and windows of neighbouring
    /// records overlap or touch, so the cold drain merges them (ADR-0055
    /// D4; review of 2026-08-30, F-L17-13).
    pub fn plan_cold_prefix(
        &self,
        addr: LogicalAddr,
        len: usize,
    ) -> Option<(std::os::fd::RawFd, PinKey, u64, u64, usize)> {
        self.plan_cold_window(addr, len, true)
    }

    fn plan_cold_window(
        &self,
        addr: LogicalAddr,
        len: usize,
        prefix: bool,
    ) -> Option<(std::os::fd::RawFd, PinKey, u64, u64, usize)> {
        let raw = addr.to_raw();
        let locate =
            |base: u64, readable: ReadableLen| raw >= base && raw < base + readable.bytes();
        // Sealed catalog first (ascending by base; linear scan, once per cold
        // miss and once per cold slot of a `SCAN` page). The file count is not
        // a small constant: with no `DISK-BUDGET`, the default, nothing bounds
        // it at write, and a manifest that names more than 2²⁰ files of one
        // namespace is refused at decode.
        for meta in self.flush.sealed() {
            let readable = ReadableLen::sealed(meta);
            if locate(meta.base.to_raw(), readable) {
                let handle = self.files.iter().find(|(id, _)| *id == meta.id)?;
                let fd = handle.1.raw_fd()?;
                return Some(Self::window(
                    fd,
                    self.pin_key(meta.id),
                    meta.base.to_raw(),
                    readable,
                    raw,
                    len,
                    prefix,
                ));
            }
        }
        // Files whose seal is staged but not completion-committed
        // (M4.5-S31): the confirmed prefix stays servable through the
        // held handle — the window is clamped to it (frames past it may
        // still be in flight).
        for pending in self.flush.pending_seals() {
            let readable = ReadableLen::confirmed(&pending);
            if locate(pending.base.to_raw(), readable) {
                let fd = pending.fd?;
                return Some(Self::window(
                    fd,
                    self.pin_key(pending.id),
                    pending.base.to_raw(),
                    readable,
                    raw,
                    len,
                    prefix,
                ));
            }
        }
        // The active file: located and windowed by its readable length,
        // never by the staged one, so a window never reaches frames a
        // held round has not written.
        let (id, base, _, _, _) = self.flush.active()?;
        let readable = ReadableLen::active(&self.flush)?;
        if locate(base.to_raw(), readable) {
            let fd = self.flush.active_raw_fd()?;
            return Some(Self::window(
                fd,
                self.pin_key(id),
                base.to_raw(),
                readable,
                raw,
                len,
                prefix,
            ));
        }
        None
    }

    fn window(
        fd: std::os::fd::RawFd,
        key: PinKey,
        base: u64,
        readable: ReadableLen,
        raw: u64,
        len: usize,
        prefix: bool,
    ) -> (std::os::fd::RawFd, PinKey, u64, u64, usize) {
        let (first, span, skip) = inf_log::tier_frame_span(raw - base, len.max(1));
        let file_frames = readable.bytes().div_ceil(inf_log::TIER_FRAME_DATA as u64);
        let pool_frames = (COLD_POOL_BUF / inf_log::TIER_FRAME_BYTES) as u64;
        let want = if prefix { pool_frames.min(u64::from(span)) } else { pool_frames };
        let window_frames = want.min(file_frames - first);
        debug_assert!(window_frames > 0, "cold window inside the file's readable range");
        (fd, key, inf_log::tier_frame_offset(first), window_frames, skip)
    }

    /// Whether this namespace's round holds a group it may offer.
    fn has_ready_group(&self) -> bool {
        self.round.as_ref().is_some_and(|r| r.has_ready_group(&self.flush))
    }

    /// The namespace's grant position.
    pub(crate) fn pos(&self) -> GrantPos {
        self.pos
    }

    /// Records a blob `SET`'s extent barrier, registered in the commit
    /// ledger under `ticket`: the namespace's terminal step waits for it.
    pub fn note_extent_barrier(&self, ticket: u64) {
        self.extent_fence.set(self.extent_fence.get().max(ticket));
    }

    /// The completion-token lane: the grant position's index, below 64.
    fn lane(&self) -> u32 {
        // A position's index is below `POSITIONS` (64), so it fits.
        self.pos.index() as u32
    }
}

/// The cell's one turn (ADR-0178 D3's tier row, D4): which namespace
/// plans, and which offers next. Ids, never indices, so a drop repairs
/// nothing: a dropped `served_last` or `planned_last` is passed in the
/// order (the next visit or plan goes to the first id above it), and a
/// dropped holder releases the turn (`holder` ← none at the drop), so
/// the next pass starts after the namespace served last.
#[derive(Default)]
struct TierTurn {
    /// The namespace whose group the budget refused last: it ends the
    /// pass for the tier class and is visited first on the next (ADR-0178
    /// T3). Cleared by its grant, or by its drop.
    holder: Option<NsId>,
    /// The namespace whose group was granted last: the next issue pass
    /// starts after it when there is no holder.
    served_last: Option<NsId>,
    /// The namespace that planned last: the next plan goes to the first
    /// idle namespace with work after it, in id order, wrapping (ADR-0178
    /// T13).
    planned_last: Option<NsId>,
}

/// One MAINTAIN's permit to plan: made once per turn, consumed by the
/// one planning call, so the cell plans at most
/// [`TIER_PLANS_PER_TURN`] rounds a turn whatever its namespace count.
pub(crate) struct PlanPermit(());

/// A run of one round's unsent ops the device budget granted (ADR-0178
/// T2): made only by a `Now` answer to an offer of its exact size,
/// consumed by the emit, which pushes exactly these ops.
pub(crate) struct GrantedGroup {
    first: usize,
    end: usize,
    ops: usize,
}

/// A candidate group: the longest run of unsent ops from the round's
/// cursor inside the phase's range that fits the group bounds and the
/// turn's remaining descriptor visits; `visits` is what building it
/// cost — its ops, and the first unsent op that did not fit.
struct Group {
    first: usize,
    end: usize,
    ops: usize,
    bytes: u64,
    visits: usize,
}

/// The cell's tiered plane state. Constructed by `enable_durable` (a
/// tiered namespace is a configuration of `MODE durable` — ADR-0062
/// D1); populated lazily as tiered namespaces materialize.
pub(crate) struct TierCell<F: SegmentFs> {
    fs: F,
    cell: u32,
    shard_dir: PathBuf,
    /// One tiered namespace owner a grant position (ADR-0148 D2, D3):
    /// Vacant, Live or Draining, at most 64 owners on the cell.
    positions: [Position<F>; POSITIONS],
    /// The Live positions, ascending by namespace id: the turn's order,
    /// inline (no allocation of its own).
    live: GrantOrder,
    /// The node's grant directory, this cell's receipts and its tier-file
    /// transport; `None` on a cell with no catalog writer, which installs
    /// no tiered owner and so needs no transport.
    grants: Option<CellGrants<F::File>>,
    /// The cell's retirement counters (`INFO`, cell scope).
    retire_stats: TierRetireStats,
    /// The retirement walk's pending positions (ADR-0156 D4), bit `p` for
    /// position `p`: Draining, or Live with a retiring owner or a held
    /// residue. Set by the commit, the drop, a failed create and a consumed
    /// `Retry`; cleared only by the walk.
    pending: u64,
    /// The position the walk's next turn starts at or after, cyclic.
    head: usize,
    /// The retirement timer role's owner (ADR-0154 A1), `None` on a cell
    /// with no durable plane, and the latest due a consumed `Retry` set
    /// (`retry_due_last`): the role's callback compares it with the turn.
    retire_timer: Option<inf_runtime::TimerOwner>,
    retry_due_last: Nanos,
    /// A consumed `Retry` asks the role to arm at `retry_due_last`.
    arm_wanted: bool,
    /// Owners and residues the last turn of the walk examined, where a pin
    /// or a due is read, apart from the charge.
    #[cfg(test)]
    examined: u32,
    /// The canary's dropped owners, parked aside with their positions and
    /// receipts already returned.
    #[cfg(inf_canary_grant_return_at_drop)]
    parked: Vec<Box<TierNs<F>>>,
    /// Installs and drops that met a position its grant says cannot be
    /// there: zero while a position is granted again only after every
    /// cell's receipt, and a cell's store holds a tiered table iff its
    /// position is Live with that id.
    position_conflicts: u64,
    /// The custody engine (ADR-0055): one per cell, built at the first
    /// tiered materialization, sized from that namespace's
    /// `COLD-READ-QD` (CreateOnly). A later namespace with a different
    /// value keeps the standing engine — recorded in the ledger; the
    /// M4 harness/soak shape is one tiered namespace per node.
    pub cold: Option<ColdReads>,
    /// Split service histograms (ADR-0064 D3): command service time in
    /// µs on the loop clock, tagged by resolution lane. Worst cell
    /// binds; percentiles never merge across cells.
    pub ram_hit_us: LogHistogram,
    pub cold_us: LogHistogram,
    /// Reactor-drive flush observables (ADR-0084 D6).
    pub(crate) flush_stats: TierFlushStats,
    /// The cell's turn: one per cell, the two cell-wide orders.
    turn: TierTurn,
    /// The namespace the last MAINTAIN pass of each task class paced first:
    /// the next pass of that class starts at it, by id (ADR-0177 D2's
    /// progress rule for a paced namespace). A pass that paces none leaves
    /// it; a dropped one hands the start to the first id above it.
    compact_paced: Option<NsId>,
    /// The last MAINTAIN pass moved a head by a whole slice, so more may be due.
    releasing: bool,
    shadow_paced: Option<NsId>,
    /// The cell's cap census: each namespace's reclaim marks register
    /// their row on it.
    census: Rc<CapCensus>,
    /// The cell's wait nodes: each namespace's stall list takes them at its
    /// install (ADR-0177 D5).
    nodes: WaitNodes,
    /// Bytes of tier files and extents that an unlink gave back in this life,
    /// a dropped namespace's among them (ADR-0236 A2.2).
    given: u64,
}

/// One grant position on this cell (ADR-0148 D3).
enum Position<F: SegmentFs> {
    /// No owner: the round sequence its lane's next owner starts above, so
    /// a stale completion of an earlier owner stays unroutable.
    Vacant { round_seq: u32 },
    /// The namespace's owner, serving.
    Live(Box<TierNs<F>>),
    /// A dropped namespace's owner, held until every child owner has
    /// ended: no plan, group or cold plan from the drop on. `release` is
    /// the drop's catalog epoch, before which no file of it is unlinked
    /// (ADR-0189 D9).
    Draining { ns: Box<TierNs<F>>, release: u64, phase: DrainPhase },
}

// The position table is local owner state (ADR-0148 D4's measured term),
// at most 2 KiB a cell for every shipped file system: each position holds
// its owner by `Box`, so its size is independent of `F`.
const POSITION_TABLE_BYTES_MAX: usize = 2_048;
const _: () = assert!(
    size_of::<[Position<inf_log::fs::StdSegmentFs>; POSITIONS]>() <= POSITION_TABLE_BYTES_MAX,
    "the position table is 2 KiB at most"
);
const _: () = assert!(
    size_of::<[Position<inf_log::fs::sim::SimDisk>; POSITIONS]>() <= POSITION_TABLE_BYTES_MAX,
    "the position table is 2 KiB at most"
);
const _: () = assert!(
    size_of::<[Position<inf_log::fs::mem::MemFs>; POSITIONS]>() <= POSITION_TABLE_BYTES_MAX,
    "the position table is 2 KiB at most"
);

/// The position table's bytes on a cell over the real file system (the
/// boot test reports it beside the reserved bill).
pub(crate) const fn position_table_bytes() -> usize {
    size_of::<[Position<inf_log::fs::StdSegmentFs>; POSITIONS]>()
}

/// How far a dropped namespace's owner has drained.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
enum DrainPhase {
    /// Its flush round is out: every sent op's completion is awaited,
    /// since the driver may still touch the round's windows (ADR-0084 D3).
    Round,
    /// No round is out: its files are closed and unlinked one at a time.
    Files,
}

/// This cell's half of the node's tiered grants (ADR-0148 D2–D4): the
/// directory it installs from, its receipts, its pass's place, and the
/// tier-file transport that retires its owners' files (ADR-0156 D2–D3).
/// A cell installs a tiered owner only through its grants, so a cell that
/// can install one holds its transport, by type.
pub(crate) struct CellGrants<J> {
    directory: Arc<GrantDirectory>,
    receipts: ReceiptWriter,
    cursor: DirectoryCursor,
    /// The cell's job positions, request producer, result consumer and both
    /// ring backings.
    part: CellPart<J>,
    /// The node's retirement board: its bell and the cell's `closing`.
    board: Arc<RetireBoard>,
    /// The control thread's wake, which the bell's ring sends.
    wake: RetireWake,
    /// A standalone test cell grants through its directory's one writer.
    #[cfg(test)]
    writer: Option<inf_foundation::grants::DirectoryWriter>,
}

impl<J> CellGrants<J> {
    /// The node's directory, this cell's receipt writer and its part.
    pub(crate) fn new(
        directory: Arc<GrantDirectory>,
        receipts: ReceiptWriter,
        part: CellPart<J>,
        board: Arc<RetireBoard>,
        wake: RetireWake,
    ) -> CellGrants<J> {
        CellGrants {
            directory,
            receipts,
            cursor: DirectoryCursor::default(),
            part,
            board,
            wake,
            #[cfg(test)]
            writer: None,
        }
    }

    /// The cell's transport part.
    #[cfg(any(test, feature = "test-support"))]
    pub(crate) fn part_mut(&mut self) -> &mut CellPart<J> {
        &mut self.part
    }

    /// One step of the transport's stop (ADR-0156 D3): the ready results
    /// first, then the stop's row the part stands at.
    pub(crate) fn stop_step(&mut self) -> TransportPhase {
        self.part.stop_step(&self.board, &self.wake)
    }
}

/// The cell's tier-file retirement counters (ADR-0156 D3), cell scope.
#[derive(Default, Debug, Clone, Copy)]
pub(crate) struct TierRetireStats {
    /// Files whose `Unlinked` or `AlreadyAbsent` the cell consumed.
    pub(crate) files_retired: u64,
    /// `Retry` results consumed, by errno class.
    pub(crate) errors_transient: u64,
    pub(crate) errors_operator: u64,
    /// Results whose identity no owner held (zero by design).
    pub(crate) stale: u64,
}

/// A refusal for want of a descriptor names the limit and the need: no other
/// line says what a tiered namespace holds open.
fn no_descriptor_told(err: std::io::Error) -> std::io::Error {
    if err.raw_os_error() != Some(EMFILE) {
        return err;
    }
    let need = "a tiered namespace holds one on each cell, and three while it is created or the \
                node starts";
    std::io::Error::new(err.kind(), format!("{err}: raise the open-file limit (ulimit -n): {need}"))
}

/// The directories of a namespace to be attached, made and open.
pub(crate) struct NsDirs<F: SegmentFs> {
    shard: SegmentDir<F::File>,
    ns: SegmentDir<F::File>,
    cold: SegmentDir<F::File>,
}

impl<F: SegmentFs> NsDirs<F> {
    /// The handles it is: every field is one, so a directory more moves it.
    pub(crate) const HANDLES: usize = size_of::<Self>() / size_of::<SegmentDir<F::File>>();
}

/// A child owner's hold on a tiered namespace's lifetime (ADR-0148 D3): a
/// clone of a token the owner holds, so its drop borrows nothing. A blob
/// `GET`'s extent reader carries one across its awaits; a dropped
/// namespace's owner is not freed, nor its receipt published, while any is
/// outstanding.
pub(crate) struct LifetimeHold(#[allow(dead_code, reason = "held for its drop")] Rc<()>);

impl LifetimeHold {
    /// A hold of the owner whose token is `owner`.
    pub(crate) fn of(owner: &Rc<()>) -> LifetimeHold {
        LifetimeHold(Rc::clone(owner))
    }
}

/// Why a cell refused to install a tiered namespace's owner (ADR-0148 D2).
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub(crate) enum InstallRefused {
    /// The directory names no Declared grant for the namespace, or the
    /// cell has no catalog writer: unreachable on a well-formed leg, since
    /// the writer publishes the grant before the epoch the origin awaits.
    NotDeclared,
    /// The grant's position holds an owner on this cell: unreachable while
    /// a position is granted again only after every cell's receipt.
    Occupied,
}

/// The reason in an operator's words, for the boot error that names it.
impl core::fmt::Display for InstallRefused {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str(match self {
            InstallRefused::NotDeclared => "the grant directory names no declared grant for it",
            InstallRefused::Occupied => "its grant's position already holds an owner on this cell",
        })
    }
}

/// An admitted install: the position the directory names Declared for
/// the namespace, Vacant on this cell, and the round sequence it carries.
/// Consumed by the install in the same step (ADR-0148 D2: no admission is
/// carried across a suspension).
#[must_use = "an admitted install is consumed in its step"]
pub(crate) struct InstallPermit {
    pos: GrantPos,
    ns: NsId,
    round_seq: u32,
}

/// Which scan of a table a read chain feeds: the two share the chain, by turns.
#[derive(Copy, Clone, PartialEq, Eq, Debug)]
pub(crate) enum TierScan {
    /// Copy-forward (ADR-0059 D2).
    Copy,
    /// The measure (ADR-0058 A1.4).
    Measure,
}

/// One compaction cold-read chain for the plane to issue
/// (`ReadClass::Maintain`; ADR-0059 D2 — chunks feed the `scan`'s own apply
/// back through the exact cursor).
#[derive(Copy, Clone, Debug)]
pub(crate) struct CompactRead {
    /// The owner's grant position: the chain's end resolves by it and the id.
    pub pos: GrantPos,
    pub ns: NsId,
    pub scan: TierScan,
    pub file_id: u32,
    pub addr: LogicalAddr,
    pub len: u64,
}

/// One MAINTAIN pass's room in a task class (ADR-0177 D2): the class's free
/// slots, read once a pass. A read is taken only by spending a slot of it,
/// so the read's spawn meets a slot in the same step; a namespace with work
/// the room cannot serve is paced: counted on `waits` (the cell's
/// `tier_maint_task_waits`, a statistic) and left for a later pass.
pub(crate) struct TaskRoom<'a> {
    left: u32,
    /// Namespaces this pass paced: the pass reads it to name its first.
    paced: u32,
    waits: &'a Cell<u64>,
}

impl<'a> TaskRoom<'a> {
    /// A room of `left` slots, its paces counted on `waits`.
    pub(crate) fn new(left: u32, waits: &'a Cell<u64>) -> TaskRoom<'a> {
        TaskRoom { left, paced: 0, waits }
    }

    /// The slots still free this pass.
    pub(crate) fn left(&self) -> u32 {
        self.left
    }

    /// `n` reads taken, each a slot of the room: never more than are left.
    pub(crate) fn spend(&mut self, n: u32) {
        debug_assert!(n <= self.left, "a read taken past its room: {n} of {}", self.left);
        self.left = self.left.saturating_sub(n);
    }

    /// A namespace with work this pass leaves for a later one: counted, the
    /// count saturating.
    pub(crate) fn pace(&mut self) {
        self.paced += 1;
        self.waits.set(self.waits.get().saturating_add(1));
    }
}

/// What one MAINTAIN pass of the namespaces' drivers returns to the plane:
/// the budget units to charge, every compaction read it took (those taken
/// before a fatal error too: the plane spawns them, and the fail-stop is
/// the durable plane's flag) and the fatal error that ended it.
pub(crate) struct TierPass {
    pub units: u32,
    pub reads: Vec<CompactRead>,
    pub fatal: Option<TierFlushError>,
}

/// The `compact` class's crossing at one namespace with work (ADR-0177 D2):
/// the read is taken only by spending a slot of the pass's room, and marked
/// in flight with it; with no slot left the namespace is paced and nothing
/// is marked, so no namespace waits on a chain no task runs.
fn take_compact(
    room: &mut TaskRoom<'_>,
    inflight: &mut bool,
    read: CompactRead,
) -> Option<CompactRead> {
    // Canary: the read is taken and marked first, then the room asked, its
    // answer ignored.
    if cfg!(inf_canary_compact_take_before_permit) {
        *inflight = true;
        if room.left() > 0 {
            room.spend(1);
        }
        return Some(read);
    }
    if room.left() == 0 {
        room.pace();
        return None;
    }
    room.spend(1);
    *inflight = true;
    Some(read)
}

impl<F: SegmentFs> TierNs<F> {
    /// The namespace's tier-file disk bytes (ADR-0063 D2, ADR-0156 D1): the
    /// pipeline's files and its failed create's residue, its retiring
    /// owners and its files out as jobs, each counted until its terminal
    /// result is consumed. Disk admission and compaction pressure both read
    /// it, so a file that left the live set still holds its bytes until it
    /// is gone.
    pub fn tier_file_bytes(&self) -> inf_store::TierFileBytes {
        let unlinking = self.retiring.bytes() + self.out_bytes;
        inf_store::TierFileBytes { used: self.flush.disk_bytes() + unlinking, unlinking }
    }

    /// The swap's commit for this owner (ADR-0059 D3): every sealed file
    /// `ids` names (ascending) leaves `sealed` and `files` in one pass each
    /// and joins `behind` of the retirement list with its handle, eligible
    /// at once. Returns the owners it pushed.
    fn commit_retiring(&mut self, ids: &[u32]) -> usize {
        let TierNs { flush, files, retiring, jobs_out, .. } = self;
        retiring.reserve(ids.len(), *jobs_out as usize);
        let mut handles = files.extract_if(.., |(id, _)| ids.binary_search(id).is_ok());
        let mut next = handles.next();
        let mut pushed = 0;
        flush.detach_retiring(ids, |meta| {
            while next.as_ref().is_some_and(|(id, _)| *id < meta.id) {
                // Unreachable: a sealed file's handle names a catalog file.
                debug_assert!(false, "a retired handle with no catalog file");
                next = handles.next();
            }
            let handle = match next.take() {
                Some((id, handle)) if id == meta.id => {
                    next = handles.next();
                    Some(handle)
                }
                other => {
                    next = other;
                    None
                }
            };
            // Canary `inf_canary_commit_retirement_forgets`: the commit takes
            // the file out of the catalog and drops its owner, so nothing
            // ever unlinks it.
            if cfg!(inf_canary_commit_retirement_forgets) {
                return;
            }
            let bytes = meta.disk_bytes();
            retiring.push(RetiringFile { meta, handle, due: Nanos(0), bytes });
            pushed += 1;
        });
        debug_assert!(next.is_none(), "every retired handle met its file");
        pushed
    }
}

/// The Live owner at `pos`, if the position holds one.
fn live_at<F: SegmentFs>(
    positions: &[Position<F>; POSITIONS],
    pos: GrantPos,
) -> Option<&TierNs<F>> {
    match &positions[pos.index()] {
        Position::Live(t) => Some(t),
        Position::Vacant { .. } | Position::Draining { .. } => None,
    }
}

/// [`live_at`], mutably.
fn live_at_mut<F: SegmentFs>(
    positions: &mut [Position<F>; POSITIONS],
    pos: GrantPos,
) -> Option<&mut TierNs<F>> {
    match &mut positions[pos.index()] {
        Position::Live(t) => Some(t),
        Position::Vacant { .. } | Position::Draining { .. } => None,
    }
}

/// The id of the Live owner at `pos`; `u32::MAX`, above every id, when the
/// position holds none (the Live order names only Live positions).
fn live_id<F: SegmentFs>(positions: &[Position<F>; POSITIONS], pos: GrantPos) -> u32 {
    live_at(positions, pos).map_or(u32::MAX, |t| t.ns.0)
}

impl<F: SegmentFs> TierCell<F> {
    /// The Live owner of `ns`: at most 64 compares.
    pub fn ns(&self, ns: NsId) -> Option<&TierNs<F>> {
        self.live().find(|t| t.ns == ns)
    }

    /// The Live owners, ascending by namespace id.
    pub fn live(&self) -> impl Iterator<Item = &TierNs<F>> {
        self.live.iter().filter_map(|&pos| live_at(&self.positions, pos))
    }

    /// Live owners on the cell.
    pub fn live_count(&self) -> usize {
        self.live.len()
    }

    /// The commit of checkpoint `ckpt_id` asks its seals (ADR-0247 D3):
    /// in each Live namespace its walk covered, every tier file that holds
    /// an address below the walk's watermark is sealed before the unit
    /// names it. The active file is marked and takes no append; its
    /// namespace's next round seals it, admitted as every tier round is
    /// (ADR-0155 D4). Answers the seals asked. At most 64 namespaces.
    pub fn request_commit_seal(&mut self, ks: &Keyspace, ckpt_id: u64) -> u32 {
        let mut asked = 0u32;
        for at in 0..self.live.len() {
            let Some(&pos) = self.live.get(at) else { continue };
            let Some(t) = live_at_mut(&mut self.positions, pos) else { continue };
            let Some(table) = ks.tiered_store(t.ns) else { continue };
            asked += table.request_commit_seal(&mut t.flush, ckpt_id);
        }
        asked
    }

    /// The seals the last commit's request still waits for, over the Live
    /// namespaces: zero once each one's barrier is done. The swap's gate
    /// reads it; a namespace dropped since took its seals with it.
    pub fn commit_seals_owed(&self) -> u32 {
        self.live().map(|t| t.flush.commit_seals_owed()).sum()
    }

    /// The errno the device refused an owed seal's round with, until that
    /// round's writes land: the first Live namespace's that has one.
    pub fn commit_seal_refused(&self) -> Option<i32> {
        let owed = self.live().filter(|t| t.flush.commit_seals_owed() > 0);
        owed.filter_map(|t| t.round.as_ref()).find_map(|round| round.refused)
    }

    /// Every owner the cell holds, Live and Draining.
    fn owners(&self) -> impl Iterator<Item = &TierNs<F>> {
        self.positions.iter().filter_map(|position| match position {
            Position::Live(t) | Position::Draining { ns: t, .. } => Some(&**t),
            Position::Vacant { .. } => None,
        })
    }

    /// Positions holding an owner, Live or Draining (`tier_ns_positions`).
    pub(crate) fn positions_held(&self) -> u64 {
        self.owners().count() as u64
    }

    /// Installs and drops that met their position in a state its grant
    /// rules out (`tier_position_conflicts`).
    pub(crate) fn position_conflicts(&self) -> u64 {
        self.position_conflicts
    }

    /// Opens a blob extent of a Live namespace for reading in its
    /// creation I/O mode (M4-S26 blob reads; the open is metadata-cheap
    /// and the returned reader owns the fd across the chunked reads),
    /// with the [`LifetimeHold`] the reader's holder keeps
    /// beside it: a drop meanwhile holds the namespace's owner until the
    /// hold is dropped (ADR-0148 D3).
    ///
    /// # Errors
    /// Open/probe failures — the command layer answers typed.
    pub fn open_extent_reader(
        &self,
        ns: NsId,
        extent_id: u64,
    ) -> std::io::Result<(inf_log::blob::ExtentReader<F::File>, LifetimeHold)> {
        let t = self.ns(ns).ok_or_else(|| std::io::Error::other("namespace dropped"))?;
        let reader = inf_log::blob::open_extent(&self.fs, &t.dir, ExtentId(extent_id), t.io_mode)?;
        Ok((reader, LifetimeHold::of(&t.holds)))
    }

    /// The owning cell index (extent headers carry it).
    pub fn cell_index(&self) -> u32 {
        self.cell
    }

    /// The injected filesystem seam (extent creation on the write path).
    pub fn fs(&self) -> &F {
        &self.fs
    }

    /// The Live owner of `ns`, mutably.
    pub fn ns_mut(&mut self, ns: NsId) -> Option<&mut TierNs<F>> {
        let positions = &self.positions;
        let pos = self.live.iter().copied().find(|&pos| live_id(positions, pos) == ns.0)?;
        live_at_mut(&mut self.positions, pos)
    }

    /// The index at which the rotation of the Live order (ascending by id)
    /// begins for the first id above `after`, wrapping; 0 with no
    /// namespace, no `after`, or none above it.
    fn rotation_start(&self, after: Option<NsId>) -> usize {
        let n = self.live.len();
        if n == 0 {
            return 0;
        }
        let positions = &self.positions;
        after.map_or(0, |after| {
            self.live.partition_point(|&pos| live_id(positions, pos) <= after.0) % n
        })
    }

    /// The Live order's index of the first id at or above `id`, wrapping.
    fn rotation_at(&self, id: NsId) -> usize {
        let n = self.live.len();
        if n == 0 {
            return 0;
        }
        let positions = &self.positions;
        self.live.partition_point(|&pos| live_id(positions, pos) < id.0) % n
    }

    /// The directory pass (ADR-0148 D3), each MAINTAIN: only when the
    /// directory's generation moved since the cell's last pass, every
    /// Vacant position the directory names `Retiring(id)` gets this cell's
    /// receipt for `id`, unless it holds one: a namespace whose `CREATE`
    /// never reached this cell left nothing on it. One shared load with no
    /// change, at most 64 slot loads on one.
    pub fn directory_pass(&mut self) {
        let Some(CellGrants { directory, receipts, cursor, .. }) = self.grants.as_mut() else {
            return;
        };
        let positions = &self.positions;
        directory.scan(cursor, |pos, slot| {
            if let GrantSlot::Retiring(id) = slot
                && matches!(positions[pos.index()], Position::Vacant { .. })
                && receipts.receipt(pos) != id
            {
                receipts.publish(pos, id);
            }
        });
    }

    /// The drop of `ns` on this cell (ADR-0148 D3), in the step that
    /// applies it to the store: its owner moves Live → Draining(Round) with
    /// `release`, the drop's catalog epoch, and is held until every child
    /// owner ends. Its stalled writers are woken, to find no Live
    /// namespace; a dropped holder releases the turn, so the next pass
    /// starts after the namespace served last. `false`, counted, when no
    /// Live owner names `ns` (the store and the table disagree: a store
    /// holds a tiered table iff its position is Live with that id).
    pub fn drain(&mut self, ns: NsId, release: u64) -> bool {
        let positions = &self.positions;
        let Some(at) = self.live.iter().position(|&pos| live_id(positions, pos) == ns.0) else {
            self.position_conflicts += 1;
            return false;
        };
        let Some(pos) = self.live.remove(at) else {
            self.position_conflicts += 1;
            return false;
        };
        // In place until its round's memory, which the kernel may still read,
        // has its next owner: what this frame owned, a panic would free.
        let Position::Live(owner) = &mut self.positions[pos.index()] else {
            self.position_conflicts += 1;
            return false;
        };
        if !owner.stall_waiters.is_idle() {
            owner.stall_waiters.wake_all(());
        }
        // The list's one reservation for the catalog (ADR-0156 D2): a pinned
        // catalog file moves onto it, a retried one comes back to it, and
        // neither reallocates.
        let catalog = owner.flush.catalog_len();
        let out = owner.jobs_out as usize;
        owner.retiring.reserve(catalog, out);
        self.pending |= 1 << pos.index();
        if cfg!(inf_canary_drop_closes_handles) {
            close_at_drop(owner);
        }
        if self.turn.holder == Some(ns) {
            self.turn.holder = None;
        }
        let slot = &mut self.positions[pos.index()];
        match std::mem::replace(slot, Position::Vacant { round_seq: 0 }) {
            #[cfg(inf_canary_grant_return_at_drop)]
            Position::Live(owner) => {
                let _ = release;
                self.park_at_drop(pos, owner);
            }
            #[cfg(not(inf_canary_grant_return_at_drop))]
            Position::Live(ns) => {
                *slot = Position::Draining { ns, release, phase: DrainPhase::Round };
            }
            other @ (Position::Vacant { .. } | Position::Draining { .. }) => *slot = other,
        }
        true
    }

    /// The canary's drop: the position and this cell's receipt returned at
    /// once, the owner parked aside until its round's sent ops end, its
    /// handles open meanwhile.
    #[cfg(inf_canary_grant_return_at_drop)]
    fn park_at_drop(&mut self, pos: GrantPos, owner: Box<TierNs<F>>) {
        self.positions[pos.index()] = Position::Vacant { round_seq: owner.round_seq };
        if let Some(grants) = &self.grants {
            grants.receipts.publish(pos, owner.ns.0);
        }
        self.parked.push(owner);
    }

    /// A compaction chain's end (ADR-0148 D3): resolved by position and id,
    /// Live or Draining, so a dropped namespace's terminal step sees its
    /// chain back.
    pub fn chain_back(&mut self, pos: GrantPos, ns: NsId) {
        match &mut self.positions[pos.index()] {
            Position::Live(t) | Position::Draining { ns: t, .. } if t.ns == ns => {
                t.compact_inflight = false;
            }
            Position::Live(_) | Position::Draining { .. } | Position::Vacant { .. } => {}
        }
    }
}

impl<F: SegmentFs> TierCell<F> {
    /// What the checkpoint's trigger reads of the cell's tiered tables (ADR-0236
    /// A2.1, A2.2): O(1) a table.
    pub(crate) fn disk_need(&self, ks: &Keyspace) -> DiskNeed {
        let mut need = DiskNeed { given: self.given, ..DiskNeed::default() };
        for t in self.live() {
            let Some(table) = ks.tiered_store(t.ns) else { continue };
            need.copied += table.write_accounting().compaction_bytes;
            need.emptied += table.emptied_net_bytes();
            need.files = need.files.max(t.flush.sealed().len());
            let both = |of: LandingOwed| need.owed.map_or(of, |owed| owed.with(of));
            need.owed = table.landing_owed().map(both).or(need.owed);
            // Canary: the first table answers for the cell.
            if cfg!(inf_canary_pressure_reads_one_table) {
                break;
            }
        }
        need
    }

    /// The swap's commit (ADR-0059 D3 phases 2–3): every Live owner's files
    /// the checkpoint retired leave its live set, its catalog and its
    /// handles in one pass each and join its retirement list, eligible at
    /// once; a position that gains an owner is pending for the walk.
    pub fn commit_retirement(&mut self, ks: &mut Keyspace) {
        for &pos in self.live.iter() {
            let Some(t) = live_at_mut(&mut self.positions, pos) else { continue };
            let Some(table) = ks.tiered_store_mut(t.ns) else { continue };
            let mut ids = table.commit_retirement();
            if ids.is_empty() {
                continue;
            }
            ids.sort_unstable();
            if t.commit_retiring(&ids) > 0 {
                self.pending |= 1 << pos.index();
            }
        }
    }
}

impl<F: SegmentFs + Clone> TierCell<F> {
    /// The cell's tiered plane with every position Vacant; `grants` is the
    /// node's directory and this cell's receipts, `None` on a cell with no
    /// catalog writer; `nodes` the cell's wait nodes.
    pub fn new(
        fs: F,
        cell: u32,
        shard_dir: PathBuf,
        census: Rc<CapCensus>,
        nodes: WaitNodes,
        grants: Option<CellGrants<F::File>>,
    ) -> TierCell<F> {
        TierCell {
            fs,
            cell,
            shard_dir,
            positions: core::array::from_fn(|_| Position::Vacant { round_seq: 0 }),
            live: GrantOrder::default(),
            grants,
            retire_stats: TierRetireStats::default(),
            pending: 0,
            head: 0,
            retire_timer: None,
            retry_due_last: Nanos(0),
            arm_wanted: false,
            #[cfg(test)]
            examined: 0,
            #[cfg(inf_canary_grant_return_at_drop)]
            parked: Vec::new(),
            position_conflicts: 0,
            cold: None,
            ram_hit_us: LogHistogram::new(),
            cold_us: LogHistogram::new(),
            flush_stats: TierFlushStats::default(),
            turn: TierTurn::default(),
            compact_paced: None,
            releasing: false,
            shadow_paced: None,
            census,
            nodes,
            given: 0,
        }
    }

    /// Admits the install of tiered namespace `ns`'s owner (ADR-0148 D2):
    /// the directory names it Declared at a position this cell holds
    /// Vacant. Moves nothing; the caller applies the store's `ns_create`
    /// next and [`install`](Self::install) last, in one nonsuspending step.
    ///
    /// # Errors
    /// [`InstallRefused`], counted when the position holds an owner.
    pub fn admit_install(&mut self, ns: NsId) -> Result<InstallPermit, InstallRefused> {
        let grants = self.grants.as_ref().ok_or(InstallRefused::NotDeclared)?;
        let pos = grants.directory.find_declared(ns.0).ok_or(InstallRefused::NotDeclared)?;
        match &self.positions[pos.index()] {
            Position::Vacant { round_seq } => Ok(InstallPermit { pos, ns, round_seq: *round_seq }),
            Position::Live(_) | Position::Draining { .. } => {
                self.position_conflicts += 1;
                Err(InstallRefused::Occupied)
            }
        }
    }

    /// Makes the directories of the namespace `permit` admitted and opens the
    /// three its attach syncs (ADR-0261 D4): the shard's, which names `ns-N`,
    /// `ns-N`, which names `cold`, and `cold/`. Both are made here once, before
    /// the owner: a refusal leaves at most an empty directory, which the next
    /// attach of the id finds.
    ///
    /// # Errors
    /// A directory that cannot be made, or no descriptor for one.
    pub(crate) fn make_dirs(&self, permit: &InstallPermit) -> std::io::Result<NsDirs<F>> {
        let ns_dir = self.ns_dir(permit.ns);
        let cold = ns_dir.join("cold");
        self.fs.create_dir_all(&cold)?;
        let open = |dir: &Path| self.fs.open_dir(dir).map_err(no_descriptor_told);
        Ok(NsDirs { shard: open(&self.shard_dir)?, ns: open(&ns_dir)?, cold: open(&cold)? })
    }

    fn ns_dir(&self, ns: NsId) -> PathBuf {
        self.shard_dir.join(format!("ns-{}", ns.0))
    }

    /// Installs the owner `permit` admitted: its pipeline on the position's
    /// lane, its round sequence carried. Returns the syncs its directories are
    /// owed, the durable cell's to push.
    pub(crate) fn install(
        &mut self,
        permit: InstallPermit,
        spec: &TierSpec,
        dirs: NsDirs<F>,
    ) -> Attached<F::File> {
        let (owner, owed) = self.build(&permit, spec, dirs);
        self.place(owner);
        owed
    }

    /// Places `owner` at its position, Vacant since its admission in this
    /// step, and in the Live order.
    fn place(&mut self, owner: Box<TierNs<F>>) {
        let (pos, id) = (owner.pos, owner.ns.0);
        let slot = &mut self.positions[pos.index()];
        if !matches!(slot, Position::Vacant { .. }) {
            // Unreachable: the admission found it Vacant and nothing ran
            // between. Counted; the store holds a table with no owner,
            // which MAINTAIN's check reports.
            debug_assert!(false, "an admitted position held an owner at its install");
            self.position_conflicts += 1;
            return;
        }
        *slot = Position::Live(owner);
        let positions = &self.positions;
        let at = self.live.partition_point(|&p| live_id(positions, p) < id);
        let placed = self.live.insert(at, pos);
        debug_assert!(placed, "at most POSITIONS owners are Live, each at its own position");
    }

    /// Builds the pipeline of the owner `permit` admitted: the cold-read
    /// engine at the cell's first install, then the namespace's flush
    /// pipeline in its position's slot of the cell's fixed table, boxed once
    /// here (its one allocation).
    fn build(
        &mut self,
        permit: &InstallPermit,
        spec: &TierSpec,
        dirs: NsDirs<F>,
    ) -> (Box<TierNs<F>>, Attached<F::File>) {
        let ns = permit.ns;
        if self.cold.is_none() {
            let qd = usize::from(spec.cold_read_qd);
            let pool = AlignedPool::new(qd, COLD_POOL_BUF);
            self.cold = Some(ColdReads::with_config(
                pool,
                ColdReadConfig { qd_cap: qd, overflow_cap: 4 * qd, ..ColdReadConfig::default() },
                &self.census,
            ));
        }
        let dir = self.ns_dir(ns);
        let mut flush = TierFlush::new(
            self.fs.clone(),
            TierFlushConfig {
                shard_dir: dir.clone(),
                cell: self.cell,
                ns,
                mode: spec.tier_io_mode,
                file_capacity: inf_log::flush::TIER_FILE_CAPACITY_DEFAULT,
                slice_bytes: spec.maintain_slice_bytes,
                record_len_max: spec.record_len_max().bytes(),
            },
            0,
            &self.census,
        );
        // The plane's filesystems are fd-backed (StdSegmentFs, SimDisk):
        // flush I/O rides the driver (M4.5-S31, ADR-0084 D1).
        flush.set_drive(TierDrive::Reactor);
        // The marks' one allocation, sized here and never grown. A refusal
        // is the allocation fail-stop each growth of this constructor takes;
        // their layout is a const assertion, and the census refuses only a
        // cap name declared with a second value, which a test's first boot
        // shows.
        let epoch_marks = EpochMarks::new(&self.census)
            .unwrap_or_else(|refused| panic!("tiered namespace reclaim marks refused: {refused}"));
        let holds = Rc::new(());
        let NsDirs { shard, ns: ns_dir, cold } = dirs;
        // Canary: the attach's syncs hold another owner's token.
        let held = if cfg!(inf_canary_dir_sync_no_hold) { &Rc::new(()) } else { &holds };
        let owed = Attached {
            pos: permit.pos,
            shard,
            ns: ns_dir,
            out: DirSyncOut { ns, cold: cold.dir_fd(), hold: LifetimeHold::of(held) },
        };
        let owner = Box::new(TierNs {
            ns,
            flush,
            files: Vec::new(),
            retiring: RetireList::default(),
            jobs_out: 0,
            out_bytes: 0,
            io_mode: spec.tier_io_mode,
            stall_waiters: WaitList::unit(&self.nodes),
            epoch_marks,
            compact_inflight: false,
            holds,
            extent_fence: Cell::new(0),
            dir,
            cold,
            pos: permit.pos,
            round_seq: permit.round_seq,
            round: None,
        });
        (owner, owed)
    }

    /// Installs a recovered namespace's owner at the position `permit`
    /// admitted (boot, ADR-0057 D6, ADR-0148 D5): the recovered pipeline and
    /// the boot-opened handles, before the cell serves.
    pub(crate) fn install_recovered(
        &mut self,
        permit: InstallPermit,
        spec: &TierSpec,
        dirs: NsDirs<F>,
        flush: TierFlush<F>,
        files: Vec<(u32, F::File)>,
    ) -> Attached<F::File> {
        let (mut owner, owed) = self.build(&permit, spec, dirs);
        owner.flush = flush;
        // Recovery built the pipeline on the seam (boot, pre-serving);
        // its flush work from here rides the driver (ADR-0084 D1).
        owner.flush.set_drive(TierDrive::Reactor);
        owner.files = files;
        // A boot whose create fails refuses before any install (the demote
        // step's typed refusal), so a recovered pipeline owns no residue.
        debug_assert!(
            matches!(owner.flush.residue(), inf_log::flush::ResidueState::Empty),
            "a recovered pipeline holds no failed create's file"
        );
        self.place(owner);
        owed
    }

    /// The MAINTAIN drivers for one namespace, bounded per slice: the
    /// demote seal, the round's advance on its completions (no offer:
    /// the turn makes those, [`TierCell::turn`]), the release, the stall
    /// wake, the admission cadence, extent reclaim and compaction; its
    /// retired files are the retirement walk's. Returns `(budget units used, compaction
    /// read to issue)` — the caller charges Maintenance and spawns the
    /// read chain (it owns the executor; this module owns no
    /// `Rc<Shared>`), the read taken by spending a slot of `room`.
    /// `durable` is the cell's durable plane, read in this step for the
    /// extent-reclaim marks: its staged seq, its watermark and the ack
    /// class of a seq (ADR-0061 D5).
    pub fn maintain_ns(
        &mut self,
        ks: &mut Keyspace,
        at: usize,
        durable: Option<&impl AckClasses>,
        transition_idle: bool,
        now_us: u64,
        room: &mut TaskRoom<'_>,
    ) -> Result<(u32, Option<CompactRead>), TierFlushError> {
        let stats = &mut self.flush_stats;
        let Some(&pos) = self.live.get(at) else { return Ok((0, None)) };
        let Some(t) = live_at_mut(&mut self.positions, pos) else { return Ok((0, None)) };
        let Some(table) = ks.tiered_store_mut(t.ns) else {
            // A Live owner always has its table (checked in MAINTAIN).
            return Ok((0, None));
        };
        let mut units = 0u32;

        // Aborted-transition reconciliation (M4-S26): with no checkpoint
        // streaming and no swap pending, a pinned walk means the
        // checkpoint aborted mid-walk (release debt would otherwise
        // never drain), and stamped retirement candidates lost their
        // covering swap — re-offer them (ADR-0059 D3 abort leg).
        if transition_idle {
            if table.space().walk_watermark().is_some() {
                table.end_ckpt_walk();
            }
            table.abort_retirement();
        }

        // ---- demote leg: seal → flush → release (§3.1 slice order).
        // The flush half rides the reactor drive (M4.5-S31, ADR-0084):
        // advance the in-flight round on the completions REAP recorded
        // and apply its effects at the last barrier CQE — the reactor
        // never waits on the device here. Staging and issuing are the
        // turn's, after every namespace was visited.
        let sealed = if table.demote_due() { table.seal_slice() } else { 0 };
        let advanced = advance_round(table, t, stats, now_us);
        // Canary: the head waits for the round in flight, so on a device that stands still it
        // stays below what the budget holds back.
        let waits = cfg!(inf_canary_held_head_waits_for_the_round) && t.flush.round_active();
        let released = if waits { 0 } else { table.release_if_due(t.tier_file_bytes().used) };
        // Canary: an idle cell parks between two slices.
        self.releasing |=
            released >= table.demotion().slice_bytes && !cfg!(inf_canary_release_waits_out_a_park);
        if (sealed | released) > 0 {
            units += 1 + ((sealed + released) / 4096) as u32;
        }
        // Head advanced ⇒ ring space may have freed: wake stalled
        // writers. Also wake while any are parked so the typed timeout
        // is always reachable (bounded: waiters re-check, then repark),
        // whatever the flush leg returned — a fatal barrier stops the
        // cell after this visit, never before the wake.
        if released > 0 || !t.stall_waiters.is_idle() {
            t.stall_waiters.wake_all(());
        }
        advanced?;

        // ---- admission cadence (ADR-0063 D2): both usage halves are
        // fresh exactly here (post-flush).
        table.refresh_disk_admission(t.tier_file_bytes());

        // ---- extent reclaim epoch (ADR-0061 D5): a mark drains once
        // the fsync watermark covers its seq.
        if let Some(durable) = durable {
            t.epoch_marks.tick(table.wal_epoch(), durable);
        }
        units += reclaim_extents(&self.fs, table, t, &mut self.given);

        // ---- compaction (ADR-0059): one read chain in flight; the
        // caller spawns it with `ReadClass::Maintain`, under a permit of
        // the `compact` class, whose slot `room` holds (ADR-0177 D2). The
        // work is read with or without room: a paced namespace keeps the
        // store's candidate, the state it holds between two chains.
        let mut compact = None;
        if !t.compact_inflight {
            let pressure = table.compaction_pressure(t.tier_file_bytes().used);
            let slice = table.compaction_config().slice_bytes;
            let work = match table.compaction_work(&t.flush, pressure, slice) {
                CompactionWork::Read { file_id, addr, len } => {
                    Some((TierScan::Copy, file_id, addr, len))
                }
                CompactionWork::Measure { file_id, addr, len } => {
                    Some((TierScan::Measure, file_id, addr, len))
                }
                CompactionWork::Idle => None,
            };
            if let Some((scan, file_id, addr, len)) = work {
                let read = CompactRead { pos: t.pos, ns: t.ns, scan, file_id, addr, len };
                compact = take_compact(room, &mut t.compact_inflight, read);
            }
        }
        Ok((units, compact))
    }

    /// One MAINTAIN pass of the namespaces' drivers ([`maintain_ns`] each),
    /// from the Live namespace the last pass first paced, by id, wrapping:
    /// a paced namespace is served before those after it. The fatal error
    /// of a tier fsync (ADR-0056 D4) ends the pass; another error ends its
    /// namespace's visit only.
    ///
    /// [`maintain_ns`]: Self::maintain_ns
    pub fn maintain_pass(
        &mut self,
        ks: &mut Keyspace,
        durable: Option<&impl AckClasses>,
        transition_idle: bool,
        now_us: u64,
        room: &mut TaskRoom<'_>,
    ) -> TierPass {
        let n = self.live.len();
        let start = self.compact_paced.map_or(0, |id| self.rotation_at(id));
        let mut pass = TierPass { units: 0, reads: Vec::new(), fatal: None };
        self.releasing = false;
        let mut first_paced = None;
        for i in 0..n {
            let at = (start + i) % n;
            let paced = room.paced;
            match self.maintain_ns(ks, at, durable, transition_idle, now_us, room) {
                Ok((used, read)) => {
                    pass.units += used;
                    pass.reads.extend(read);
                }
                Err(err) if err.is_fatal() => {
                    pass.fatal = Some(err);
                    break;
                }
                Err(_) => {}
            }
            if first_paced.is_none() && room.paced > paced {
                first_paced = Some(NsId(live_id(&self.positions, self.live[at])));
            }
        }
        if first_paced.is_some() {
            self.compact_paced = first_paced;
        }
        pass
    }

    /// One MAINTAIN pass of the shadow reconciler's reads (ADR-0093 D4):
    /// each Live table hands at most [`inf_store::SHADOW_READS_IN_FLIGHT`]
    /// and the room's slots, from the namespace the last pass first paced,
    /// by id, wrapping. A table the room cut short with a read still owed
    /// is paced.
    pub fn shadow_pass(
        &mut self,
        ks: &mut Keyspace,
        room: &mut TaskRoom<'_>,
    ) -> Vec<(NsId, inf_store::ShadowRead)> {
        let n = self.live.len();
        let start = self.shadow_paced.map_or(0, |id| self.rotation_at(id));
        let mut reads = Vec::new();
        let mut first_paced = None;
        for i in 0..n {
            let ns = NsId(live_id(&self.positions, self.live[(start + i) % n]));
            let Some(table) = ks.tiered_store_mut(ns) else { continue };
            let max = inf_store::SHADOW_READS_IN_FLIGHT.min(room.left() as usize);
            let taken = table.shadow_work(max);
            // At most `max`, itself at most the room's `u32` slots.
            room.spend(taken.len() as u32);
            // Below the table's own bound the stop was the room's.
            if (room.left() as usize) < inf_store::SHADOW_READS_IN_FLIGHT
                && table.shadow_read_owed()
            {
                room.pace();
                first_paced = first_paced.or(Some(ns));
            }
            reads.extend(taken.into_iter().map(|read| (ns, read)));
        }
        if first_paced.is_some() {
            self.shadow_paced = first_paced;
        }
        reads
    }

    /// The cell's turn, once per MAINTAIN after every namespace's advance:
    /// the plan pass under this turn's one permit, then the issue pass.
    /// Returns the record bytes the plan staged (the unit-charge basis).
    /// A fatal plan error (an unaddressable write position, ADR-0167 D4)
    /// returns before the issue pass; a refused file creation is returned
    /// after it, the namespace retrying at its next turn in the order.
    ///
    /// # Errors
    /// The plan pass's: file-creation I/O (not fatal) or an unaddressable
    /// position (fatal).
    pub fn turn(
        &mut self,
        ks: &mut Keyspace,
        now_us: u64,
        ops: &mut Vec<IoOp>,
        admission: &mut impl FlushAdmission,
    ) -> Result<u64, TierFlushError> {
        let permit = PlanPermit(());
        let (staged, planned) = self.plan_pass(ks, now_us, permit);
        if let Err(err) = &planned
            && err.is_fatal()
        {
            return planned.map(|()| staged);
        }
        self.issue_pass(now_us, ops, admission);
        planned.map(|()| staged)
    }

    /// The plan pass (ADR-0178 T13): the first namespace after `planned_last`, in
    /// id order, wrapping, that is idle with work at its cursor stages
    /// its round — the cell's one preparation this turn, which consumes
    /// the permit; every other idle namespace with work is counted
    /// passed over. An effects-only round (a gap at a file boundary)
    /// applies now; a refused creation that staged nothing leaves the
    /// namespace idle, the permit spent.
    fn plan_pass(
        &mut self,
        ks: &mut Keyspace,
        now_us: u64,
        permit: PlanPermit,
    ) -> (u64, Result<(), TierFlushError>) {
        let PlanPermit(()) = permit;
        let n = self.live.len();
        let start = self.rotation_start(self.turn.planned_last);
        let stats = &mut self.flush_stats;
        let mut planned = false;
        let mut staged = 0u64;
        let mut result = Ok(());
        for i in 0..n {
            let pos = self.live[(start + i) % n];
            let Some(t) = live_at_mut(&mut self.positions, pos) else { continue };
            if t.round.is_some() {
                continue;
            }
            let Some(table) = ks.tiered_store_mut(t.ns) else { continue };
            if !table.flush_pending(&t.flush) {
                continue;
            }
            // A planted canary: the cell's flush wedges after its first round.
            if cfg!(inf_canary_tier_flush_wedges) && stats.rounds_planned >= 1 {
                continue;
            }
            // A planted canary: every idle namespace with work plans in
            // this same turn — the one-plan rule the permit carries
            // (the eight-namespace leg's per-iteration count must read
            // two or more).
            if planned && !cfg!(inf_canary_tier_plan_every_namespace) {
                stats.plan_waits += 1;
                continue;
            }
            planned = true;
            self.turn.planned_last = Some(t.ns);
            stats.rounds_planned += 1;
            // The plan parses every position, reserves its windows and
            // creates its file before it stages anything (ADR-0155 D2,
            // ADR-0167 A1): a refusal leaves no round behind.
            let outcome = table.stage_flush_round(&mut t.flush);
            // A create that failed at or after `create_tier` holds its file in
            // the residue slot, whether the plan was refused or sealed a
            // commit's marked file alone: the walk offers it.
            if matches!(t.flush.residue(), inf_log::flush::ResidueState::Held(_)) {
                self.pending |= 1 << pos.index();
            }
            match outcome {
                Ok(bytes) => staged = bytes,
                Err(err) => {
                    debug_assert!(!t.flush.round_active(), "a refused plan staged nothing");
                    if matches!(err, TierFlushError::FileIdsExhausted { .. }) {
                        stats.file_ids_exhausted += 1;
                    }
                    if err.is_fatal() {
                        return (staged, Err(err));
                    }
                    result = Err(err);
                    continue;
                }
            }
            if t.flush.round_op_count() == 0 {
                // Effects-only round (a gap at a file boundary): nothing to
                // wait on — the crossing applies now, as the seam drive did.
                let (_, sealed) = table.complete_flush_round(&mut t.flush);
                t.files.extend(sealed);
                stats.rounds += 1;
            } else {
                open_round(t, now_us);
            }
        }
        (staged, result)
    }

    /// The issue pass (ADR-0178 T3): from the holder, else after the
    /// namespace served last, in id order, wrapping, each namespace with
    /// a ready group offers its next group at its exact device size; a
    /// grant pushes it and the visit moves on, a refusal makes its
    /// namespace the holder and ends the pass. Rotations repeat while a
    /// group was issued and the turn's descriptor visits last; the pass
    /// ends where they are spent (`TIER_ISSUE_OPS_PER_TURN`'s crossing).
    fn issue_pass(
        &mut self,
        now_us: u64,
        ops: &mut Vec<IoOp>,
        admission: &mut impl FlushAdmission,
    ) {
        let n = self.live.len();
        if n == 0 {
            return;
        }
        let mut start = match self.turn.holder {
            Some(holder) => self.rotation_at(holder),
            None => self.rotation_start(self.turn.served_last),
        };
        // A planted canary: the visit starts at index 0 and continues
        // past a refusal — the index-order visit the turn replaces (the
        // fair-turn oracle's wait bound must go red).
        if cfg!(inf_canary_tier_turn_index_order) {
            start = 0;
        }
        self.note_ready_groups(now_us);
        let mut visits_left = TIER_ISSUE_OPS_PER_TURN;
        loop {
            let mut issued = false;
            for i in 0..n {
                let Some(left) = NonZeroUsize::new(visits_left) else {
                    return; // the turn's visits are spent: the pass ends
                };
                let pos = self.live[(start + i) % n];
                let Some(t) = live_at_mut(&mut self.positions, pos) else { continue };
                match visit_namespace(
                    &mut self.flush_stats,
                    &mut self.turn,
                    t,
                    left,
                    now_us,
                    ops,
                    admission,
                ) {
                    Visit::Idle => {}
                    Visit::Issued { visits } => {
                        visits_left -= visits;
                        issued = true;
                    }
                    Visit::Refused { visits } if cfg!(inf_canary_tier_turn_index_order) => {
                        visits_left -= visits;
                    }
                    Visit::Refused { .. } => return,
                }
            }
            if !issued {
                return;
            }
        }
    }

    /// Reads every ready group's wait into the gauge (the pending ones
    /// included) and counts the turn as contended when two or more
    /// namespaces hold one.
    fn note_ready_groups(&mut self, now_us: u64) {
        let mut ready = 0u32;
        let mut wait_max = self.flush_stats.group_wait_us_max;
        for &pos in self.live.iter() {
            let Some(t) = live_at(&self.positions, pos) else { continue };
            if !t.has_ready_group() {
                continue;
            }
            ready += 1;
            if let Some(since) = t.round.as_ref().and_then(|r| r.ready_since_us) {
                wait_max = wait_max.max(now_us.saturating_sub(since));
            }
        }
        self.flush_stats.group_wait_us_max = wait_max;
        if ready >= 2 {
            self.flush_stats.turn_contended += 1;
        }
    }

    /// Whether a retirement result waits while a job is out, or the
    /// transport's stop can step without waiting: the parking loop's final
    /// check (ADR-0156 D3's result wake and the lane release's wake).
    pub(crate) fn retire_wake_pending(&mut self) -> bool {
        self.grants.as_mut().is_some_and(|grants| grants.part.wake_pending())
    }

    /// The cell's grants, which hold its transport part.
    #[cfg(any(test, feature = "test-support"))]
    pub(crate) fn grants_mut(&mut self) -> Option<&mut CellGrants<F::File>> {
        self.grants.as_mut()
    }

    /// One step of the transport's stop (ADR-0156 D3): the ready results
    /// consumed, then the stop's row; `Retired` on a cell with no transport.
    pub(crate) fn transport_stop_step(&mut self, now: Nanos) -> TransportPhase {
        self.consume_results(now);
        self.grants.as_mut().map_or(TransportPhase::Retired, CellGrants::stop_step)
    }

    /// REAP entry (M4.5-S31): records one tier-flush completion into its
    /// round — a counter update only, no store borrow, no effect
    /// application (MAINTAIN advances the machine — L7-deterministic
    /// single-writer state). Stale tokens (superseded round, dropped
    /// lane) are counted and ignored, never applied.
    pub fn on_flush_completion(&mut self, token: CompletionToken, errno: Option<i32>) {
        let lane = token.slot() >> 8;
        let index = (token.slot() & 0xFF) as usize;
        let t = match self.positions.get_mut(lane as usize) {
            Some(Position::Live(t) | Position::Draining { ns: t, .. }) => t,
            Some(Position::Vacant { .. }) | None => {
                self.flush_stats.stale_completions += 1;
                return;
            }
        };
        let write_count = t.flush.round_write_count();
        let Some(round) = &mut t.round else {
            self.flush_stats.stale_completions += 1;
            return;
        };
        let sent = t.flush.round_op_state(index) == Some(OpState::Sent);
        if round.round_seq != token.generation() || !sent {
            self.flush_stats.stale_completions += 1;
            return;
        }
        round.pending -= 1;
        let is_barrier = index >= write_count;
        debug_assert_eq!(
            is_barrier,
            token.class() == TokenClass::TierFlushSync,
            "op kind and token class agree"
        );
        // Deterministic error stand-ins at the completion boundary
        // (ADR-0084 D4 — the ADR-0020 `DURABLE_FSYNC_EIO` shape; the
        // seam sites keep the same points for the component matrix).
        let errno = errno.or_else(|| {
            if is_barrier {
                inf_foundation::fault::fire(inf_log::fault::TIER_FSYNC_ERR).then_some(EIO)
            } else {
                inf_foundation::fault::fire(inf_log::fault::TIER_WRITE_NOSPACE).then_some(ENOSPC)
            }
        });
        let completed = t.flush.complete_op(index, errno.is_some());
        debug_assert!(completed, "a sent op completes");
        match errno {
            None => {}
            Some(e) if is_barrier => round.fatal = Some(e),
            // A lack of room dominates: it must reach the admission latch.
            Some(e) if storage_exhausted(e) || round.write_error.is_none() => {
                round.write_error = Some(e);
            }
            Some(_) => {}
        }
    }

    /// The cell's tier window pools, live and draining: the capacity
    /// reserved at their builds and the bytes of the windows written at
    /// least once (`tier_window_capacity_bytes`, `tier_window_written_bytes`).
    pub(crate) fn window_bytes(&self) -> (u64, u64) {
        self.owners().map(|t| &t.flush).fold((0, 0), |(capacity, written), flush| {
            (capacity + flush.window_capacity_bytes(), written + flush.window_written_bytes())
        })
    }

    /// Whether a head follows its flush slice by slice (ADR-0053 D1): the cell does not
    /// park between two, or an idle one lets go of ten slices a second.
    pub(crate) fn releases_on(&self) -> bool {
        self.releasing && !self.live.is_empty()
    }

    /// Reactor-drive flush rounds currently in flight, Live and Draining
    /// owners alike (INFO gauge).
    pub(crate) fn flush_rounds_inflight(&self) -> u64 {
        self.owners().filter(|t| t.round.is_some()).count() as u64
    }
}

/// How one namespace's visit in the issue pass ended: no ready group, so
/// no offer; its group granted and pushed; or its group refused. The
/// visits a group cost come back with it, so the pass charges what the
/// walk read.
enum Visit {
    Idle,
    Issued { visits: usize },
    Refused { visits: usize },
}

/// One namespace's visit in the issue pass: its next group, if its round
/// holds one, offered at its exact size and emitted on a grant. The
/// round and the group come from one borrow, so a visit of a namespace
/// with no round is `Idle` by construction, never a claim on the caller.
fn visit_namespace<F: SegmentFs>(
    stats: &mut TierFlushStats,
    turn: &mut TierTurn,
    t: &mut TierNs<F>,
    visits_left: NonZeroUsize,
    now_us: u64,
    ops: &mut Vec<IoOp>,
    admission: &mut impl FlushAdmission,
) -> Visit {
    let lane = t.lane();
    let Some(round) = t.round.as_mut() else { return Visit::Idle };
    let Some(group) = next_group(&t.flush, round, visits_left) else { return Visit::Idle };
    // A planted canary: a retry group reaches the driver with no
    // offer — the grant every emit needs (the accounting oracle's
    // equality must go red on the retry arm).
    let granted = if cfg!(inf_canary_tier_retry_ungranted) && round.refused.is_some() {
        Some(GrantedGroup { first: group.first, end: group.end, ops: group.ops })
    } else {
        offer_group(admission, &group)
    };
    let Some(granted) = granted else {
        stats.groups_deferred += 1;
        if turn.holder != Some(t.ns) {
            stats.turn_waits += 1;
        }
        turn.holder = Some(t.ns);
        return Visit::Refused { visits: group.visits };
    };
    if let Some(since) = round.ready_since_us {
        stats.group_wait_us_max = stats.group_wait_us_max.max(now_us.saturating_sub(since));
    }
    emit_group(&mut t.flush, round, lane, granted, ops);
    round.ready_since_us = round.has_ready_group(&t.flush).then_some(now_us);
    turn.holder = None;
    turn.served_last = Some(t.ns);
    Visit::Issued { visits: group.visits }
}

/// The extent-reclaim leg of one namespace's MAINTAIN (ADR-0061 D5,
/// ADR-0096 D2/D4): at most [`EXTENT_RECLAIM_PER_SLICE`] candidates, each
/// unlinked, quarantined or deferred by its origin. Returns the units, and adds
/// the bytes that left the disk to `given`.
fn reclaim_extents<F: SegmentFs>(
    fs: &F,
    table: &mut TieredTable,
    t: &TierNs<F>,
    given: &mut u64,
) -> u32 {
    /// How one candidate's disposal ended (drives the store ack).
    enum Disposal {
        Unlinked,
        Quarantined,
    }
    // Nothing of the queue moves ahead of the boot's barriers: a replayed
    // death, an orphan and a quarantined file wait for the same receipt.
    let Some(durable_epoch) = t.epoch_marks.durable_epoch() else { return 0 };
    let mut units = 0;
    let reclaim = table.extent_reclaim_work(durable_epoch, EXTENT_RECLAIM_PER_SLICE);
    for candidate in reclaim {
        units += 1;
        let extent_id = candidate.extent_id;
        let id = ExtentId(extent_id);
        #[allow(
            clippy::disallowed_methods,
            reason = "unlink: `BootDurable`, by the reclaim epoch: the killing record is durable"
        )]
        let outcome = match candidate.origin {
            // Refcount-proven death: the count is the proof
            // (ADR-0061 D5) — unlink as always.
            inf_store::ReclaimOrigin::Death => {
                inf_log::blob::unlink_extent_file(fs, &t.dir, id).map(|()| Disposal::Unlinked)
            }
            // Boot orphan (ADR-0096 D2): probe the header first. A
            // file that is not a well-formed extent of this id is
            // garbage nothing can reference — unlink. A verifying
            // header quarantines by rename: the bytes survive the
            // life, and a later boot delivers the second verdict.
            inf_store::ReclaimOrigin::BootOrphan => {
                let path = t.dir.join("cold").join(inf_log::extent_file_name(id));
                match inf_log::probe_extent_file(fs, &path) {
                    Ok(header) if header.extent_id == id => {
                        inf_log::blob::quarantine_extent_file(fs, &t.dir, id)
                            .map(|()| Disposal::Quarantined)
                    }
                    Ok(_) => inf_log::blob::unlink_extent_file(fs, &t.dir, id)
                        .map(|()| Disposal::Unlinked),
                    Err(e) if e.kind() == std::io::ErrorKind::InvalidData => {
                        inf_log::blob::unlink_extent_file(fs, &t.dir, id)
                            .map(|()| Disposal::Unlinked)
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                        Ok(Disposal::Unlinked) // already gone — the goal state
                    }
                    Err(e) => Err(e),
                }
            }
            // Second verdict (ADR-0096 D4): still unreferenced after
            // a full boot cycle — unlink the quarantine twin.
            inf_store::ReclaimOrigin::Quarantined => {
                inf_log::blob::unlink_quarantined_file(fs, &t.dir, id).map(|()| Disposal::Unlinked)
            }
        };
        match outcome {
            Ok(Disposal::Unlinked) => *given += table.extent_reclaim_done(extent_id),
            Ok(Disposal::Quarantined) => table.extent_reclaim_quarantined(extent_id),
            // Non-fatal by contract (ADR-0061 D5): counted,
            // re-offered with its origin intact, boot-sweep
            // re-driven.
            Err(_) => table.extent_reclaim_deferred(extent_id),
        }
    }
    units
}

/// The handle `files` holds for file `id`, taken out of it.
fn take_handle<File>(files: &mut Vec<(u32, File)>, id: u32) -> Option<File> {
    let at = files.iter().rposition(|(held, _)| *held == id)?;
    Some(files.remove(at).1)
}

/// The canary's drop: the owner's handles closed at its entry to Draining,
/// as a drop that discarded the owner closed them, whatever the cold reads
/// pinned on its files — its sealed files' at once, the pipeline's when no
/// round is out — each file's record kept for its unlink.
fn close_at_drop<F: SegmentFs>(t: &mut TierNs<F>) {
    t.files.clear();
    if t.round.is_none() {
        while let Some((meta, _closed)) = t.flush.pop_catalog_end() {
            let bytes = meta.disk_bytes();
            t.retiring.push(RetiringFile { meta, handle: None, due: Nanos(0), bytes });
        }
    }
}

/// Whether a Files-phase owner's every child owner has ended: no file in
/// its catalog or its retirement list, its residue slot empty, none out as
/// a job (every result consumed), its compaction chain back, no
/// extent reader's hold outstanding, and every blob `SET`'s extent barrier
/// it registered settled in the commit ledger (`settled(fence)`).
fn drained<F: SegmentFs>(t: &TierNs<F>, settled: impl Fn(u64) -> bool) -> bool {
    // Canary `inf_canary_receipt_jobs_out_ignored`: the terminal step
    // ignores the jobs out, so the receipt goes out with the worker holding
    // the owner's files.
    let files = t.flush.catalog_end_id().is_none()
        && t.retiring.is_empty()
        && matches!(t.flush.residue(), inf_log::flush::ResidueState::Empty)
        && (t.jobs_out == 0 || cfg!(inf_canary_receipt_jobs_out_ignored));
    let fence = t.extent_fence.get();
    let held = Rc::strong_count(&t.holds) > 1 || (fence != 0 && !settled(fence));
    // The canary: the terminal step ignores the extent readers' holds and
    // the extent fence.
    let held = held && !cfg!(inf_canary_lifetime_holds_ignored);
    files && !t.compact_inflight && !held
}

/// Advances one namespace's round on the completions REAP recorded
/// (M4.5-S31, ADR-0084 D2/D4), making no offer: completes a round whose
/// barriers all landed, escalates a barrier failure to the fatal class
/// (fsync failure is fail-stop, ADR-0056 D4), turns failed writes unsent
/// again byte-identical once every
/// sent op is terminal (the M4-S21 retained-batch retry — ENOSPC latches
/// admission first; the retry group is offered at the turn), or enters
/// the barrier phase once every write is done.
fn advance_round<F: SegmentFs>(
    table: &mut TieredTable,
    t: &mut TierNs<F>,
    stats: &mut TierFlushStats,
    now_us: u64,
) -> Result<(), TierFlushError> {
    let Some(round) = &mut t.round else { return Ok(()) };
    round.step_hold(now_us);
    if let Some(errno) = round.fatal {
        // A failed durability barrier freezes the watermark exactly
        // where the last good round left it (ADR-0056 D4).
        // fsync-fail-stop-allow: reactor-drive flush barrier: constructs and returns to
        // maintain_ns, which routes it to DurableCell::fail_stop (ADR-0084 D4)
        return Err(TierFlushError::Fsync {
            path: t.dir.join("cold"),
            source: std::io::Error::from_raw_os_error(errno),
        });
    }
    let (writes, op_count) = (t.flush.round_write_count(), t.flush.round_op_count());
    match round.phase() {
        RoundPhase::Writes => {
            if round.pending > 0 && !cfg!(inf_canary_tier_barrier_early) {
                return Ok(());
            }
            if round.pending == 0
                && let Some(errno) = round.write_error.take()
            {
                if storage_exhausted(errno) {
                    table.note_flush_device_full();
                }
                stats.write_retries += 1;
                let requeued = t.flush.retry_failed_writes();
                debug_assert!(requeued > 0, "a write error leaves a failed write");
                // The failed writes lie below the old cursor: the cursor
                // is placed from the round's start, at the first of them.
                round.place_cursor(0, &t.flush);
                // A commit waits for this round's seal and asks at each slice:
                // the retry takes the back-off of the swap's refused steps
                // (ADR-0221 D4). A flush no commit waits for is asked at every
                // pass (ADR-0063 D4).
                let waited_for = t.flush.commit_seals_owed() > 0;
                round.refuse(errno, if waited_for { RETRY_BACKOFF_SLICES } else { 0 }, now_us);
                return Ok(());
            }
            let state = |index| t.flush.round_op_state(index);
            let all_done = (0..writes).all(|index| state(index) == Some(OpState::Done));
            // A planted canary: the barrier group is offered once every
            // write is sent, done or not — the write-then-barrier order
            // ADR-0178 T4 keeps (the cut's boot must refuse a named file
            // with a frame the device never held).
            let all_sent = (0..writes).all(|index| state(index) != Some(OpState::Unsent));
            if all_done || (cfg!(inf_canary_tier_barrier_early) && all_sent) {
                round.enter_barriers(&t.flush);
                round.ready_since_us = Some(now_us);
                round.refused = None;
            }
            Ok(())
        }
        RoundPhase::Barriers => {
            let all_done = (writes..op_count)
                .all(|index| t.flush.round_op_state(index) == Some(OpState::Done));
            if round.pending > 0 || !all_done {
                return Ok(());
            }
            let round = t.round.take().expect("matched above");
            // The completion hands back each file it sealed, with the
            // creation-mode handle cold reads reuse (ADR-0054).
            let (_, sealed) = table.complete_flush_round(&mut t.flush);
            t.files.extend(sealed);
            stats.rounds += 1;
            stats.round_us.record(now_us.saturating_sub(round.staged_at_us));
            Ok(())
        }
    }
}

/// Opens the staged round: its plan parsed every write position and
/// reserved every window before the stage (ADR-0167 A1), so opening it
/// cannot fail and checks nothing. Nothing is pushed: the round's groups
/// are offered at the turn.
fn open_round<F: SegmentFs>(t: &mut TierNs<F>, now_us: u64) {
    t.round_seq = t.round_seq.wrapping_add(1);
    t.round = Some(FlushRound::new(t.round_seq, now_us));
}

/// Builds the round's next group: the longest run of unsent ops from the
/// cursor inside the phase's range with at most `TIER_GROUP_BYTES_MAX`
/// device bytes and `TIER_GROUP_OPS_MAX` ops, whole ops, within
/// `visits_left` descriptor visits; `None` when the phase holds no
/// unsent op (no ready group). A visit is an unsent op's descriptor read
/// — the group's ops and the first that did not fit, as
/// `TIER_ISSUE_OPS_PER_TURN` defines it; a sent, done or failed op between
/// two unsent ones costs one state read and no visit, and the cursor
/// rule keeps such runs out of the walk's start, so a turn's walk over a
/// namespace reads each of its round's states at most once (bounded by
/// `TIER_ROUND_MAX_OPS`). At least one visit is left, so the first unsent
/// op always starts the group: a single write fits one (the assertion in
/// `inf_log::limits`).
fn next_group<F: SegmentFs>(
    flush: &TierFlush<F>,
    round: &FlushRound,
    visits_left: NonZeroUsize,
) -> Option<Group> {
    let (writes, op_count) = (flush.round_write_count(), flush.round_op_count());
    let first = round.first_unsent(flush)?;
    let mut group = Group { first, end: first, ops: 0, bytes: 0, visits: 0 };
    for index in first..round.phase_range(writes, op_count).end {
        if !unsent(flush, index) {
            continue;
        }
        if group.visits == visits_left.get() {
            break;
        }
        group.visits += 1;
        let view = flush.round_op(index);
        let bytes = view.bytes().len() as u64;
        // A planted canary: the group is every unsent write — the one
        // burst the bounds exist to split (the attainable oracle must
        // read an offer above the class cap).
        let fits = cfg!(inf_canary_tier_group_whole_round)
            || (group.ops < TIER_GROUP_OPS_MAX && group.bytes + bytes <= TIER_GROUP_BYTES_MAX);
        if !fits {
            break;
        }
        group.end = index + 1;
        group.ops += 1;
        group.bytes += bytes;
    }
    debug_assert!(group.ops >= 1, "the first unsent op starts the group");
    Some(group)
}

/// Offers `group` to the budget at its exact size: a `Now` answer is the
/// one way a [`GrantedGroup`] is made (ADR-0178 T2).
fn offer_group(admission: &mut impl FlushAdmission, group: &Group) -> Option<GrantedGroup> {
    match admission.admit(group.bytes, group.ops as u64) {
        Issue::Now => Some(GrantedGroup { first: group.first, end: group.end, ops: group.ops }),
        Issue::NotThisSlice => None,
    }
}

/// Token slot of round op `index` on `lane` (ADR-0084 D3: `lane × 256 + op_index`).
/// The index is narrowed, never masked: `TierRound::admit_op` bounds it at
/// staging, and a wider index here would alias another op's completion.
fn round_slot(lane: u32, index: usize) -> u32 {
    let index = u8::try_from(index).expect("round op index is 8-bit (ADR-0084 D3)");
    (lane << 8) | u32::from(index)
}

/// Converts one granted group to driver ops: exactly the unsent ops in
/// its range, each marked sent. Windows stay pipeline-owned until
/// `finish_round` — the `StableBytes` custody argument lives in
/// `log_bytes::tier_round_bytes`.
fn emit_group<F: SegmentFs>(
    flush: &mut TierFlush<F>,
    round: &mut FlushRound,
    lane: u32,
    group: GrantedGroup,
    ops: &mut Vec<IoOp>,
) {
    let mut emitted = 0usize;
    for index in group.first..group.end {
        if !unsent(flush, index) {
            continue;
        }
        let view = flush.round_op(index);
        let slot = round_slot(lane, index);
        let token = |class| CompletionToken::new(class, slot, round.round_seq);
        ops.push(match view.op {
            // The position is the round plan's, parsed once (ADR-0167 A1).
            TierOp::Write { fd, offset, .. } => IoOp::LogWrite {
                fd,
                offset,
                data: crate::log_bytes::tier_round_bytes(&view),
                token: token(TokenClass::TierFlushWrite),
                barrier: WriteBarrier::None,
            },
            TierOp::Barrier(TierBarrier::File(fd)) => {
                IoOp::Fdatasync { fd, token: token(TokenClass::TierFlushSync) }
            }
            TierOp::Barrier(TierBarrier::Dir(fd)) => {
                IoOp::DirSync { fd, token: token(TokenClass::TierFlushSync) }
            }
        });
        let sent = flush.mark_op_sent(index);
        debug_assert!(sent, "an unsent op is sent once");
        round.pending += 1;
        emitted += 1;
    }
    debug_assert_eq!(emitted, group.ops, "the emit pushes exactly the granted group");
    round.place_cursor(group.end, flush);
}

#[cfg(test)]
#[path = "tier_cell_tests.rs"]
mod tier_cell_tests;
