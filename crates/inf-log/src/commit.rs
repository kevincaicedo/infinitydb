//! Group commit (M2-S05/S06, ADR-0013): the cell-local policy engine and
//! fsync ledger behind the reactor's LOG step. One frame write per
//! iteration (L3), one fdatasync covering every durability class due that
//! iteration (§8.2 group commit), and a durability watermark that advances
//! **only** on fsync completions (L2) — the value `always` acks gate on
//! (L6, via `Lsn::to_u64` → `WatermarkGate`).
//!
//! [`GroupCommit`] never names the driver, ops, or sockets — it decides
//! *what is due* and accounts for *what completed*; the plane (a test
//! harness today, `inf-server`'s cell from M2-S08) translates decisions
//! into `IoOp::LogWrite`/`IoOp::Fdatasync` and routes completions back.
//! Choreography per iteration:
//!
//! ```text
//! EXECUTE   stage(effect) → note_staged(class)         (always ⇒ its frame owes a barrier)
//! on_timer  owe_through_now(SyncAsker::Tick)           (injected timers, L7)
//! LOG       staging.can_seal()?
//!             ├─ frame_plan(..) → Wait(hold)? hold the frame; else Seal(plan)
//!             ├─ rotor.begin_frame_deferred → (slot, seal?)
//!             ├─ seal? → register_seal_fsync(handoff) → IoOp::Fdatasync
//!             ├─ lease = staging.seal(slot.first_record_lsn())
//!             ├─ note_frame_queued(end, lease, plan, now) → (id, barrier)
//!             │    └─ LogWrite{barrier}: a linked one's fsync_token
//!             └─ rotor.commit_frame_queued(slot)
//!           else standalone_fsync_due()? → register_standalone_fsync()
//! REAP      LogWritten → note_frame_written(id) → lease, barrier;
//!                        staging.release(lease)
//!           Synced     → on_fsync_complete → Some(end) ⇒ gate.advance(end)
//! ```
//!
//! **K frames in flight (M4.5-S35, ADR-0087).** The staging ring may hold
//! up to K sealed frames awaiting `LogWritten`, and completions arrive in
//! any order. The ledger therefore keeps a bounded FIFO of queued frames
//! and advances `written_up_to` over the **completion-ordered prefix**
//! (ADR-0087 D2) — a later frame landing first advances nothing. The LOG
//! step asks [`GroupCommit::frame_plan`] which barrier the next frame may
//! carry (ADR-0087 D3): write-through under the prefix rule, a linked
//! fdatasync only when every earlier write has completed (`IO_LINK`
//! orders the sync after *this* frame's write alone), and — when a sync
//! is due but neither is admissible because frames are still in flight
//! below — the frame **waits** rather than accumulating behind
//! barrier-less frames (a livelock under load). At K = 1 the wait is
//! unreachable and every decision is the pre-S35 one.
//!
//! ## Coverage rules (ADR-0013 D2/D3 — each is load-bearing)
//!
//! - A **linked** fsync covers its frame's exclusive end: the kernel orders
//!   it after the write (`IOSQE_IO_LINK`; fallback tiers sync after the
//!   write completes).
//! - A **seal** fsync covers the sealed segment's exclusive end: rotation
//!   happens only while no write is in flight (the staging lease serializes
//!   writes), so the segment is complete at registration — asserted here.
//!   One with no byte in it adds none: its barrier covers what the ledger's
//!   tail does.
//! - A **standalone** fsync (everysec tick with no frame) covers
//!   `written_up_to` at *submission* — never `queued_up_to`: an fdatasync
//!   races writes still in flight and may not include them.
//!
//! Completions may arrive out of order across fds (seal fsync on the old
//! segment vs linked fsync on the new); ledger entries are
//! submission-ordered with monotone coverage, and the watermark advances to
//! the covers value of the longest **done prefix**. Every covers value is a
//! `Coverage`: an end with a byte of the log right below it, or nothing. The
//! watermark is what a frame's stamp attests, and a stamp of a segment's start
//! would attest bytes that are not there (ADR-0243 D6).
//!
//! **The due is a coverage target (ADR-0199).** What a barrier owes is a
//! byte offset, `through_bytes`: every queued byte below it is owed coverage. A
//! due exists while that offset is above the coverage tail (the newest
//! unfolded entry's covers value, else the durable bytes) or while the frame
//! that seals the staged records owes a barrier, a fact that exists only
//! beside a staged record. Nothing stores "due", so no event has to clear
//! it: the registration whose coverage reaches the target discharges it,
//! and a tick over a ledger whose every queued byte is already under an
//! entry in flight owes nothing (that entry is its barrier).
//!
//! **Write-through frames** (M4.5-S34, ADR-0086 D5): on a pre-zeroed
//! `O_DIRECT` segment an `always`-due frame is written `RWF_DSYNC` and is
//! durable at its own `LogWritten`. The frame's queueing registers a
//! [`SyncReason::WriteThrough`] ticket and the plane completes it from the
//! write's completion — the same ledger, the same done-prefix rule, so a
//! FUA frame completing ahead of an earlier FLUSH-class entry advances
//! nothing until that entry lands. Write-through tickets do **not** count
//! toward the sync-pipeline bound (ADR-0022 D3 re-scoped): they never
//! queue on the device's flush unit.
//!
//! **The prefix rule (load-bearing).** A FUA write persists *its own
//! bytes*; an fdatasync persists the whole file. A write-through ticket
//! may therefore claim coverage up to its frame's end **only if the frame
//! extends the durable prefix** — every byte below its base is already
//! durable or covered by a pending FLUSH-class entry ahead of it in the
//! ledger. An `everysec`-only frame written with no barrier breaks that
//! prefix; the next `always`-due frame then takes the linked fdatasync,
//! which covers the gap. Found by the m2-durable sweep on the first
//! `Direct` run (seed 0xd5ee00a7: an acked DEL replayed as its
//! predecessor because the plain frame before it was lost to the cut).
//!
//! **The ledger's classes.** Every entry's reason belongs to one
//! [`LedgerClass`], and each class holds at most its budget unfolded
//! (`crate::limits`): boot 7, the rotation's seal 1, prealloc barriers 2
//! and zero-fill barriers 2, extent 16 (the extent-seal window, below, is
//! that class's count), write-through 16 and discretionary 2 — 46 in all,
//! the ledger's cap, so the ledger is never full on its own. A class is
//! read before its entry exists: a rotation whose previous seal has not
//! folded holds its frame ([`Hold::SealUnfolded`]: the seal holds the old
//! segment's file and covers its end, so it can neither coalesce nor go
//! plain), a write-through or discretionary barrier at its budget leaves
//! the due to accumulate (`Plain`, not due), and MAINTAIN skips a prealloc
//! or zero-fill barrier at its budget. A registration past its class's
//! budget is a fail-stop: the plan skipped its check.
//!
//! **The reorder window (ADR-0087 D2).** The staging ring bounds
//! *unwritten* frames at K, but a frame that landed behind an earlier one
//! still in flight stays in the queue until the prefix reaches it — and
//! its released buffer lets the next frame in. One wedged plain write at
//! the front with barrier-less frames landing behind it would therefore
//! grow the queue without bound (costing memory, then a linear completion
//! search, and eventually the cell). The queue is a capped deque of
//! [`REORDER_WINDOW_FRAMES`](crate::limits::REORDER_WINDOW_FRAMES) entries
//! and [`GroupCommit::frame_plan`] asks the deque's own admission: while
//! it is full the plan answers [`Hold::ReorderWindow`], so the next frame
//! holds until the front lands (≤ one write latency — the same bound the
//! barrier hold carries), the staging builder absorbs the hold, and the
//! staging backpressure (admission parking, M4.5-S27) takes over from
//! there. Each entry carries its frame's flight until `LogWritten` — the
//! staging lease, the submit time and the barrier the write settles — so
//! the plane keeps no second table; frames are found by ordinal
//! arithmetic, never a scan.
//!
//! **The extent-seal window (ADR-0163 D2, ADR-0061 D3).** A blob extent's
//! barrier holds the extent's open file until the barrier folds, so the
//! ledger's extent class is bounded by a capped deque of
//! [`EXTENT_SEAL_WINDOW_ENTRIES`](crate::limits::EXTENT_SEAL_WINDOW_ENTRIES)
//! entries, one per extent barrier registered and not folded, in ledger
//! order. [`GroupCommit::register_extent`] reserves a unit before the
//! extent exists and publishes the ledger entry and the window entry in
//! one step; the fold frees the unit; MAINTAIN issues each entry's
//! fdatasync once ([`GroupCommit::issue_extent_syncs`]). Who waits for a
//! unit, and in what order, is the plane's.

use core::fmt;
use std::os::fd::RawFd;
use std::rc::Rc;

use inf_foundation::LogHistogram;
use inf_foundation::bounded::{CapCensus, CappedDeque, Reserve, Reserved};
use inf_foundation::limits::DEQUE_BACKING_BYTES_MAX;
use inf_foundation::time::Nanos;

use crate::fs::{SegmentDir, SegmentFile};
use crate::limits::{
    EXTENT_SEAL_WINDOW, EXTENT_SEAL_WINDOW_ENTRIES, FRAME_QUEUE, FSYNC_LEDGER,
    FSYNC_LEDGER_ENTRIES, LEDGER_BOOT_ENTRIES, LEDGER_DISCRETIONARY_ENTRIES,
    LEDGER_PREALLOC_ENTRIES, LEDGER_SEAL_ENTRIES, LEDGER_ZERO_FILL_ENTRIES, REORDER_WINDOW_FRAMES,
    WRITE_THROUGH_WINDOW_ENTRIES,
};
use crate::lsn::Lsn;
use crate::segment::SealHandoff;
use crate::staging::{FrameLease, MAX_FRAMES_IN_FLIGHT};
use coverage::Coverage;

/// Durability class of a staged effect's namespace (§8.2). `memory`
/// namespaces never reach the log, so they have no representation here —
/// zero cost by construction (M2-S09).
#[derive(Copy, Clone, PartialEq, Eq, Debug)]
pub enum FsyncClass {
    /// Ack on apply; group commit each loop; fsync on the 1 s timer tick
    /// (and on segment seal). A power loss can lose about the last second of
    /// acked writes on a disk that keeps up: the tick's flush waits for the
    /// log writes in flight and for every flush the cell already has out, so
    /// slow flushes add to that second (ADR-0263 D1).
    Everysec,
    /// Ack **after** fsync: the response future gates on the watermark.
    Always,
}

/// Why an fsync was submitted (observability + tests).
#[derive(Copy, Clone, PartialEq, Eq, Debug)]
pub enum SyncReason {
    /// Chained behind this iteration's frame write.
    Linked,
    /// Deferred segment seal (ADR-0013 D4).
    Seal,
    /// everysec tick with dirty bytes and no frame this iteration.
    Standalone,
    /// Issued at an fsync-completion CQE under the bounded sync pipeline
    /// (M2.5-S07): covers accumulated written dues immediately instead of
    /// waiting for the next LOG step, keeping the device's flush queue
    /// primed. Only fires when a slot remains reserved for the LOG step's
    /// linked sync (`flush_bound ≥ 2`).
    Completion,
    /// A boot barrier: a driver-ridden fdatasync on a boot directory handle,
    /// a replayed segment no stamp attests or the active segment,
    /// registered at the head of the ledger so the done-prefix rule fences
    /// every durable ack behind what the boot read being durable; these
    /// barriers do not hold boot-ready.
    BootBarrier,
    /// Prealloc-metadata barrier (M2.5-S01): the deferred next-segment
    /// prealloc's log-dir fdatasync, registered **coverage-neutral** at
    /// the ledger tail (a dir sync promises no log-data coverage) so acks
    /// into the new segment are fenced behind its directory entry being
    /// durable — without a blocking sync_dir on the reactor.
    PreallocBarrier,
    /// Blob-extent seal barrier (M4-S17/S26, ADR-0061 D3): the extent's
    /// fdatasync registered **before** the referencing frame's linked
    /// fsync — the done-prefix watermark rule then fences the ack
    /// mechanically; `on_fsync_error`'s freeze covers the failure half.
    ExtentSeal,
    /// A write-through (FUA-class) frame (M4.5-S34, ADR-0086 D5): the
    /// frame's own `RWF_DSYNC` write is the barrier; the ticket completes
    /// at `LogWritten`. Does not occupy a sync-pipeline slot.
    WriteThrough,
    /// Zero-fill barrier (ADR-0086 D4): the fdatasync that commits a
    /// pre-zeroed next segment's extent metadata before any frame lands
    /// in it. Coverage-neutral like the prealloc dir barrier.
    ZeroFill,
}

/// The fsync ledger's entry classes: every [`SyncReason`] belongs to one,
/// and each class holds at most its [`budget`](Self::budget) of entries
/// unfolded. The rotation's three reasons — its seal, the next segment's
/// prealloc barrier and its zero-fill barrier — are three classes,
/// budgets 1, 2 and 2, five in all: each paces on its own (the seal holds
/// its frame, the other two skip a MAINTAIN tick).
#[derive(Copy, Clone, PartialEq, Eq, Debug)]
pub enum LedgerClass {
    /// The boot's barriers: its directories', the un-attested segments' and
    /// the active segment's, all registered before the first frame.
    Boot,
    /// A rotation's seal: one unfolded at a time.
    Seal,
    /// The next segment's directory barrier.
    Prealloc,
    /// The next segment's zero-fill barrier.
    ZeroFill,
    /// Blob-extent barriers: the extent-seal window is the class's count.
    Extent,
    /// Write-through frame tickets.
    WriteThrough,
    /// Linked, standalone and completion syncs: the barriers the plane
    /// may defer while the due accumulates.
    Discretionary,
}

impl LedgerClass {
    /// Every class, each once.
    pub const ALL: [LedgerClass; 7] = [
        LedgerClass::Boot,
        LedgerClass::Seal,
        LedgerClass::Prealloc,
        LedgerClass::ZeroFill,
        LedgerClass::Extent,
        LedgerClass::WriteThrough,
        LedgerClass::Discretionary,
    ];

    /// The class of an entry registered for `reason`: one exhaustive
    /// match, so a reason with no class does not compile.
    #[must_use]
    pub const fn of(reason: SyncReason) -> LedgerClass {
        match reason {
            SyncReason::BootBarrier => LedgerClass::Boot,
            SyncReason::Seal => LedgerClass::Seal,
            SyncReason::PreallocBarrier => LedgerClass::Prealloc,
            SyncReason::ZeroFill => LedgerClass::ZeroFill,
            SyncReason::ExtentSeal => LedgerClass::Extent,
            SyncReason::WriteThrough => LedgerClass::WriteThrough,
            SyncReason::Linked | SyncReason::Standalone | SyncReason::Completion => {
                LedgerClass::Discretionary
            }
        }
    }

    /// The entries the class may hold unfolded (`crate::limits`).
    #[must_use]
    pub const fn budget(self) -> u32 {
        match self {
            LedgerClass::Boot => LEDGER_BOOT_ENTRIES,
            LedgerClass::Seal => LEDGER_SEAL_ENTRIES,
            LedgerClass::Prealloc => LEDGER_PREALLOC_ENTRIES,
            LedgerClass::ZeroFill => LEDGER_ZERO_FILL_ENTRIES,
            LedgerClass::Extent => EXTENT_SEAL_WINDOW_ENTRIES,
            LedgerClass::WriteThrough => WRITE_THROUGH_WINDOW_ENTRIES,
            LedgerClass::Discretionary => LEDGER_DISCRETIONARY_ENTRIES,
        }
    }

    /// The class's place among the ledger's counts. The extent class has
    /// none: the extent-seal window mirrors its entries in ledger order and
    /// is its one count (a second would be a second fact).
    const fn counted(self) -> Option<usize> {
        match self {
            LedgerClass::Boot => Some(0),
            LedgerClass::Seal => Some(1),
            LedgerClass::Prealloc => Some(2),
            LedgerClass::ZeroFill => Some(3),
            LedgerClass::WriteThrough => Some(4),
            LedgerClass::Discretionary => Some(5),
            LedgerClass::Extent => None,
        }
    }
}

/// The classes the ledger counts itself: every class but the extent class.
const COUNTED_CLASSES: usize = 6;

// The class budgets are the ledger's cap, so a ledger whose every class is
// within its budget is within its cap: a full ledger is no crossing of its
// own.
const _: () = {
    let mut sum = 0;
    let mut i = 0;
    while i < LedgerClass::ALL.len() {
        sum += LedgerClass::ALL[i].budget();
        i += 1;
    }
    assert!(sum == FSYNC_LEDGER_ENTRIES, "the ledger's class budgets sum to its cap");
};

/// Ledger key for one submitted fsync. The plane maps tickets onto
/// completion tokens (`inf-log` never names the token type).
#[derive(Copy, Clone, PartialEq, Eq, Hash, Debug)]
pub struct FsyncTicket(u64);

impl FsyncTicket {
    /// Raw value for the plane's token packing.
    #[must_use]
    pub fn as_u64(self) -> u64 {
        self.0
    }

    /// Rebuild from the plane's token unpacking.
    #[must_use]
    pub fn from_u64(raw: u64) -> FsyncTicket {
        FsyncTicket(raw)
    }
}

/// One extent barrier the extent-seal window holds: the ledger ticket of the
/// extent's fdatasync and the descriptor that fdatasync targets (`None` on
/// an in-memory tier, which no driver runs).
#[derive(Copy, Clone, PartialEq, Eq, Debug)]
pub struct ExtentSync {
    pub ticket: FsyncTicket,
    pub fd: Option<RawFd>,
}

// The window's one allocation fits a deque's backing bound, so its
// construction never refuses on its layout.
const _: () = assert!(
    EXTENT_SEAL_WINDOW_ENTRIES as usize * core::mem::size_of::<ExtentSync>()
        <= DEQUE_BACKING_BYTES_MAX,
    "the extent-seal window fits one deque allocation"
);

/// What [`GroupCommit::register_extent`] did with one blob extent.
#[must_use = "a registration's effect ran, or no effect ran: the caller says which reply follows"]
pub enum ExtentRegistration<T, E> {
    /// The window had a unit: the effect made the extent, and the ledger
    /// entry holding its file and the window entry published in one step.
    Registered(FsyncTicket, T),
    /// The window is full: no effect ran and nothing changed but the
    /// window row's crossings.
    Full,
    /// The window had a unit and the effect refused: the unit is restored
    /// and nothing was registered.
    Refused(E),
}

/// Ordinal of a queued frame (ADR-0087 D2): returned by
/// [`GroupCommit::note_frame_queued`], presented back at
/// [`GroupCommit::note_frame_written`]. Equals the plane's write-token
/// sequence so a `LogWritten` completion maps to its frame without a
/// lookup table.
#[derive(Copy, Clone, PartialEq, Eq, Hash, Debug)]
pub struct FrameId(pub u64);

/// The next frame's plan (ADR-0087 D3): the barrier it may be sealed with,
/// or the instruction to hold it and why. Decided by
/// [`GroupCommit::frame_plan`] before the seal, so a frame is never sealed
/// into a barrier it cannot have, and the plane counts a hold by its reason
/// without asking again. Every sealing path takes the [`SealPlan`] alone,
/// so a waiting frame cannot reach one (ADR-0197 D1).
#[derive(Copy, Clone, PartialEq, Eq, Debug)]
pub enum FramePlan {
    /// Seal the frame with this barrier.
    Seal(SealPlan),
    /// Hold the frame for the reason given.
    Wait(Hold),
}

/// The barrier a sealed frame carries.
#[derive(Copy, Clone, PartialEq, Eq, Debug)]
pub enum SealPlan {
    /// Seal and write with no barrier (no sync due, or the FLUSH slot is
    /// busy, or the barrier's class is at its budget, and the due
    /// accumulates into the next group commit).
    Plain,
    /// Seal and write `RWF_DSYNC`: the queueing registers the write-through
    /// ticket the frame's `LogWritten` completes.
    WriteThrough,
    /// Seal and chain an fdatasync: the queueing registers it, covering the
    /// frame's end.
    LinkedFsync,
}

/// Why the next frame holds. Each wait ends on a completion, never on
/// time alone, and the plane counts each reason in its own counter.
#[derive(Copy, Clone, PartialEq, Eq, Debug)]
pub enum Hold {
    /// The frame queue is full (ADR-0087 D2): its front write is late and
    /// the frames that landed behind it fill the queue. Ends when the
    /// front lands.
    ReorderWindow,
    /// A sync is due, write-through is not admissible, and frames are
    /// still in flight below this one (ADR-0087 D3). Ends when the
    /// pipeline drains (≤ one write latency).
    Barrier,
    /// The frame needs a rotation and the previous rotation's seal has not
    /// folded: the rotation class registers one seal at a time. Ends at
    /// the seal's fold.
    SealUnfolded,
}

/// The ticket a frame's `LogWritten` settles: a linked sync's clock
/// rebases there (ADR-0083 D4: its fdatasync starts only after the
/// write), a write-through ticket completes there (ADR-0086 D5: the write
/// is the barrier).
#[derive(Copy, Clone, PartialEq, Eq, Debug)]
pub enum FrameBarrier {
    None,
    Linked(FsyncTicket),
    WriteThrough(FsyncTicket),
}

/// What [`GroupCommit::note_frame_written`] hands back: the frame's staging
/// lease to release (the `StableBytes` custody point), its submit time (the
/// write-stall sample) and the barrier its write settles.
#[derive(Debug)]
#[must_use = "a written frame's lease returns to staging and its barrier is settled"]
pub struct WrittenFrame {
    pub lease: FrameLease,
    pub submitted_at: Nanos,
    pub barrier: FrameBarrier,
}

/// What [`GroupCommit::note_frame_queued`] answers: the frame's id and the
/// barrier its plan registered with it, which the frame's `LogWritten`
/// hands back to settle (ADR-0197 D2).
#[derive(Copy, Clone, PartialEq, Eq, Debug)]
#[must_use = "a queued frame's write carries its barrier"]
pub struct FrameQueued {
    pub id: FrameId,
    pub barrier: FrameBarrier,
}

/// A barrier owed, by its values ([`GroupCommit::due`], ADR-0199 D1): what
/// a stop that cannot drain prints for the ledger's term.
#[derive(Copy, Clone, PartialEq, Eq, Debug)]
pub struct Due {
    /// The target: every queued ledger byte below it is owed coverage.
    pub through_bytes: u64,
    /// The coverage tail: the newest unfolded entry's covers bytes, else
    /// the durable bytes.
    pub covered_bytes: u64,
    /// The frame that seals the staged records owes a barrier.
    pub frame_owes: bool,
}

/// The barrier class of a sealable plan that carries one, before its
/// ticket exists: the reason its ledger entry takes and the variant the
/// ticket rides in.
#[derive(Copy, Clone)]
enum FrameSync {
    Linked,
    WriteThrough,
}

impl FrameSync {
    fn reason(self) -> SyncReason {
        match self {
            FrameSync::Linked => SyncReason::Linked,
            FrameSync::WriteThrough => SyncReason::WriteThrough,
        }
    }

    fn barrier(self, ticket: FsyncTicket) -> FrameBarrier {
        match self {
            FrameSync::Linked => FrameBarrier::Linked(ticket),
            FrameSync::WriteThrough => FrameBarrier::WriteThrough(ticket),
        }
    }
}

/// Cumulative commit counters (cell-local, no atomics — L1). The frozen
/// S21 counter set grows from these names.
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq)]
pub struct CommitStats {
    /// Frames handed to the driver — the `log_writes_per_iter` numerator
    /// (tripwire: exactly one per LOG step that sealed).
    pub frames_queued: u64,
    pub frame_bytes_queued: u64,
    pub fsyncs_linked: u64,
    pub fsyncs_seal: u64,
    pub fsyncs_standalone: u64,
    /// Completion-CQE-issued syncs under the bounded pipeline (M2.5-S07).
    pub fsyncs_completion: u64,
    /// Boot-metadata barriers registered at enable-time (M2.5-S01).
    pub fsyncs_boot_barrier: u64,
    /// Deferred-prealloc dir barriers (M2.5-S01).
    pub fsyncs_prealloc_barrier: u64,
    /// Write-through (FUA-class) frame tickets (M4.5-S34, ADR-0086 D5) —
    /// the `fsyncs_fua` observable.
    pub fsyncs_write_through: u64,
    /// Zero-fill barriers (ADR-0086 D4) — one per pre-zeroed segment.
    pub fsyncs_zero_fill: u64,
    pub fsyncs_completed: u64,
    /// everysec ticks that found nothing dirty (proves idle ticks are free).
    pub idle_ticks: u64,
    /// everysec ticks over a dirty ledger whose every queued byte is already
    /// under the coverage tail, with nothing staged: an entry in flight is
    /// the tick's barrier (ADR-0199 D2.2). Per cell.
    pub covered_ticks: u64,
    /// Syncs the stop and a checkpoint's footer asked for, each by the tick's
    /// rule; the tick's own are its idle, its covered and its dues.
    pub stop_syncs_asked: u64,
    pub footer_syncs_asked: u64,
}

/// A file handle the ledger keeps alive until its fsync completes.
enum HeldHandle<File> {
    None,
    /// Deferred-seal write handle: dropped when the covering sync
    /// completes — seal durability and handle drop coincide (ADR-0013 D4).
    Seal(SealHandoff<File>),
    /// An un-attested segment under its boot barrier: the fd its fdatasync
    /// targets stays open until its `Synced` arrives.
    Barrier(File),
    /// The directory of a boot or prealloc barrier, open until its sync's
    /// `Synced` arrives.
    Dir(SegmentDir<File>),
    /// Sealed blob extent's file handle (ADR-0061 D3): held open until
    /// the barrier's `Synced` — the token was constructed deferred, so
    /// this fdatasync is the extent's durability act.
    Extent(File),
}

/// One frame handed to the driver and not yet part of the written prefix
/// (ADR-0087 D2). `end_bytes` is the frame's exclusive end in ledger-byte
/// space.
struct QueuedFrame {
    id: FrameId,
    end: Lsn,
    end_bytes: u64,
    flight: Flight,
}

/// Whether a queued frame's write has landed. Until it has, the entry
/// holds the frame's staging lease (the sealed bytes the driver reads must
/// not move), its submit time and the barrier its completion settles.
enum Flight {
    Unwritten { lease: FrameLease, submitted_at: Nanos, barrier: FrameBarrier },
    Written,
}

// The frame queue's one allocation fits a deque's backing bound.
const _: () = assert!(
    REORDER_WINDOW_FRAMES as usize * core::mem::size_of::<QueuedFrame>() <= DEQUE_BACKING_BYTES_MAX,
    "the frame queue fits one deque allocation"
);

struct PendingFsync<File> {
    ticket: u64,
    covers: Coverage,
    submitted_at: Nanos,
    reason: SyncReason,
    done: bool,
    /// A failed fsync freezes the watermark at the previous entry forever
    /// (§8.4 — the cell is fail-stopping; nothing past it may be claimed).
    failed: bool,
    held: HeldHandle<File>,
}

/// Who asks [`GroupCommit::owe_through_now`]: one rule, three callers, each
/// counted apart (ADR-0221 D2).
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum SyncAsker {
    /// The everysec timer, plane-armed on the injected timer set (L7).
    Tick,
    /// The stop's final sync (ADR-0199 D3).
    Stop,
    /// A checkpoint's footer: its swap waits for what is staged by then.
    Footer,
}

/// What a barrier owes (ADR-0199 D1): every queued ledger byte below
/// `through_bytes`, and whatever the staged records' frame owes. A due is this
/// against the coverage tail ([`GroupCommit::sync_due`]); every combination
/// of the two fields is legal, and nothing here says "due" for a clearer to
/// forget.
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq)]
struct Owed {
    /// Ledger bytes, lifetime-cumulative like `queued_bytes` and never above
    /// it: raised by a tick over a dirty ledger to every byte queued, and to
    /// a queued frame's end by a due that stands once the frame's own
    /// barrier registered.
    through_bytes: u64,
    unqueued: unqueued::Unqueued,
}

/// What a barrier covers: an exclusive end in the log, and the ledger bytes
/// below it. The fields are private to this module and `extended_to` is their
/// one writer, so no barrier's kind moves the watermark by a rule of its own.
mod coverage {
    use crate::lsn::{Lsn, SegmentId};

    /// An end with a byte of the log right below it in its segment, or
    /// nothing. The watermark takes no other value, and a frame's stamp is the
    /// watermark at its seal: a boot that finds its data ending below a stamp
    /// reads a loss of covered bytes and refuses, so a stamp of a segment's
    /// start would refuse an honest cut of the first frame behind it
    /// (ADR-0243 D6).
    #[derive(Copy, Clone, Debug, PartialEq, Eq)]
    pub(super) struct Coverage {
        up_to: Lsn,
        bytes: u64,
    }

    impl Coverage {
        /// No byte: LSN 0, which a stamp carries for "none attested".
        pub(super) const NOTHING: Coverage =
            Coverage { up_to: Lsn { segment: SegmentId(0), offset: 0 }, bytes: 0 };

        /// The coverage of a barrier over the log up to `end`, `bytes` into
        /// the ledger, behind one that covers `self`. At a segment's start no
        /// byte of that segment stands below `end`, so the barrier covers what
        /// `self` does.
        pub(super) fn extended_to(self, end: Lsn, bytes: u64) -> Coverage {
            // Canaries: a segment's start is taken for the end of a byte.
            let planted = cfg!(any(inf_canary_seal_covers_empty, inf_canary_boot_floor_at_cursor));
            if end.offset == 0 && !planted {
                debug_assert_eq!(bytes, self.bytes, "an empty segment holds no queued byte");
                return self;
            }
            Coverage { up_to: end, bytes }
        }

        pub(super) fn up_to(self) -> Lsn {
            self.up_to
        }

        pub(super) fn bytes(self) -> u64 {
            self.bytes
        }
    }
}

/// The records staged since the last frame queued, in one byte: an
/// `everysec` record, an `always` record, and the owing a due sets over a
/// staged `everysec` record. The frame that seals them owes a barrier while
/// an `always` record or that owing is among them. The field is private to
/// this module, so the owing exists only beside a staged record: staging
/// sets the record's own fact, a due sets the owing only over a staged
/// `everysec` record, and the one call that queues the frame clears all
/// three. Staging a record is one OR, the cost of the store it replaced.
mod unqueued {
    const EVERYSEC: u8 = 1 << 0;
    const ALWAYS: u8 = 1 << 1;
    const FRAME_OWES: u8 = 1 << 2;

    #[derive(Copy, Clone, Debug, Default, PartialEq, Eq)]
    pub(super) struct Unqueued(u8);

    impl Unqueued {
        /// An `everysec` record staged: it rides the tick.
        pub(super) fn stage_everysec(&mut self) {
            self.0 |= EVERYSEC;
        }

        /// An `always` record staged: its acknowledgment waits on the
        /// barrier of the frame that carries it, so that frame owes one
        /// ([`frame_owes`](Self::frame_owes) reads this fact).
        pub(super) fn stage_always(&mut self) {
            self.0 |= ALWAYS;
        }

        /// A due exists over the staged records: their frame owes its
        /// barrier when an `everysec` record is among them.
        pub(super) fn owe_frame(&mut self) {
            if self.0 & EVERYSEC != 0 {
                self.0 |= FRAME_OWES;
            }
        }

        /// The frame that absorbs every staged record was queued: all three
        /// facts go with it, and the queueing reads the due over what it
        /// took.
        pub(super) fn take(&mut self) -> Unqueued {
            let taken = *self;
            self.0 = 0;
            taken
        }

        /// A record is staged.
        pub(super) fn any(self) -> bool {
            self.0 != 0
        }

        /// An `everysec` record is staged.
        pub(super) fn everysec(self) -> bool {
            self.0 & EVERYSEC != 0
        }

        /// An `always` record is staged.
        pub(super) fn always(self) -> bool {
            self.0 & ALWAYS != 0
        }

        /// The frame that seals the staged records owes a barrier: an
        /// `always` record is staged, or a due owes it over a staged
        /// `everysec` record.
        pub(super) fn frame_owes(self) -> bool {
            self.0 & (ALWAYS | FRAME_OWES) != 0
        }
    }
}

/// The group-commit engine of one cell. Single-threaded by design (L1);
/// time is injected (`now` parameters — L7); generic over the segment-file
/// tier only to hold [`SealHandoff`]s until their sync completes.
pub struct GroupCommit<File> {
    /// What a barrier owes; [`sync_due`](Self::sync_due) compares it with
    /// the coverage tail.
    owed: Owed,
    /// The coverage tail, what the newest unfolded entry covers, else what is
    /// durable: written only by `push_pending`, read by `coverage_tail()`,
    /// which checks it against the ledger's back in debug builds. Covers
    /// values are monotone and the fold leaves the folded entry's value in
    /// `durable`, so the stored value is the derived one.
    tail: Coverage,
    /// Exclusive end of the last queued frame carrying `always` records:
    /// an `always` record is still owed while it is above the coverage
    /// tail.
    always_queued_up_to: Option<Lsn>,
    /// FLUSH-class durability syncs allowed in flight at once (ADR-0022
    /// D3): 1 = the shipped discipline; 2 = the measured two-in-flight
    /// arm (M2.5-S07; never more — a queue is the batch=1.0 disease
    /// reborn). Write-through tickets never count (ADR-0086 D5).
    flush_bound: usize,
    /// FLUSH-class entries registered and not yet completed or failed —
    /// `syncs_in_flight()` in O(1), maintained at push / complete / error
    /// (the scan it replaces is the debug oracle).
    flush_in_flight: usize,
    /// Unfolded entries of each class the ledger counts itself (every
    /// class but the extent class, whose window counts it): raised at
    /// registration, lowered at the fold.
    unfolded: [u8; COUNTED_CLASSES],
    queued_up_to: Option<Lsn>,
    queued_bytes: u64,
    /// Frames queued and not yet part of the written prefix, in queue
    /// order (ADR-0087 D2): the unwritten ones plus those that landed
    /// ahead of an earlier one still in flight. A capped deque whose own
    /// admission `frame_plan` asks; ids are consecutive ordinals, so a
    /// frame's index is `id − front.id` (O(1) completion routing, never a
    /// scan).
    queued: CappedDeque<QueuedFrame, Reserve>,
    /// Queued frames without their `LogWritten` yet — bounded by the
    /// staging ring's in-flight slots (`MAX_FRAMES_IN_FLIGHT`).
    unwritten: u8,
    next_frame_id: u64,
    /// Exclusive end of the completion-ordered written prefix: every
    /// frame below it has its `LogWritten`. What an fdatasync can cover.
    written_up_to: Option<Lsn>,
    written_bytes: u64,
    /// What the longest done prefix covers: the watermark. `None` until the
    /// first fold.
    durable: Option<Coverage>,
    /// The ledger: every registered barrier until it folds into the done
    /// prefix, in submission order, at most `FSYNC_LEDGER_ENTRIES`.
    pending: CappedDeque<PendingFsync<File>, Reserve>,
    next_ticket: u64,
    /// The extent-seal window (ADR-0163 D2): one entry per extent barrier
    /// in `pending`, in ledger order, published with the barrier and
    /// popped at its fold. Its unit is reserved before the extent exists.
    extent_window: CappedDeque<ExtentSync, Reserve>,
    /// Window entries, at the back, whose fdatasync MAINTAIN has not issued.
    extent_unsent: usize,
    /// Every durability barrier's latency (all classes) — `fsync_latency_*`.
    fsync_hist_us: LogHistogram,
    /// Write-through frames only (ADR-0086 D5/D7) — `fua_latency_*`, the
    /// `barrier_class_degraded` tripwire's input.
    write_through_hist_us: LogHistogram,
    stats: CommitStats,
}

impl<File> fmt::Debug for GroupCommit<File> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("GroupCommit")
            .field("owed", &self.owed)
            .field("tail", &self.tail)
            .field("queued_up_to", &self.queued_up_to)
            .field("written_up_to", &self.written_up_to)
            .field("durable", &self.durable)
            .field("pending_fsyncs", &self.pending.len())
            .field("stats", &self.stats)
            .finish()
    }
}

impl<File: SegmentFile> GroupCommit<File> {
    /// The ledger's one allocation fits a deque's backing bound for every
    /// file type it is built with: evaluated when the constructor is, at
    /// compile time.
    const LEDGER_FITS: () = assert!(
        FSYNC_LEDGER_ENTRIES as usize * core::mem::size_of::<PendingFsync<File>>()
            <= DEQUE_BACKING_BYTES_MAX,
        "the fsync ledger fits one deque allocation"
    );

    /// The ledger of one cell, its three capped holders rows of `census`.
    #[must_use]
    pub fn new(census: &Rc<CapCensus>) -> GroupCommit<File> {
        GroupCommit::with_flush_bound(1, census)
    }

    /// `bound` FLUSH-class durability syncs may be in flight at once
    /// (ADR-0022 D3; the two-in-flight arm is M2.5-S07's measured shape,
    /// reachable by construction here — `--sync-pipeline` retired,
    /// ADR-0087 D5). The extent-seal window, the frame queue and the
    /// ledger are rows of `census`: one allocation each of
    /// `EXTENT_SEAL_WINDOW_ENTRIES`, `REORDER_WINDOW_FRAMES` and
    /// `FSYNC_LEDGER_ENTRIES` entries, never grown.
    ///
    /// # Panics
    /// Outside `1..=2` — the pipeline is bounded by construction, never a
    /// queue. A holder's backing refused by the allocator is the allocation
    /// fail-stop every allocation of this constructor takes; each layout is
    /// a const assertion, and the census refuses only a cap name declared
    /// with a second value or fill, which any test's first boot shows.
    #[must_use]
    pub fn with_flush_bound(bound: usize, census: &Rc<CapCensus>) -> GroupCommit<File> {
        assert!((1..=2).contains(&bound), "FLUSH-class bound is 1 or 2, never a queue");
        let () = Self::LEDGER_FITS;
        let extent_window = CappedDeque::new(EXTENT_SEAL_WINDOW, census)
            .unwrap_or_else(|refused| panic!("the extent-seal window refused: {refused}"));
        let queued = CappedDeque::new(FRAME_QUEUE, census)
            .unwrap_or_else(|refused| panic!("the frame queue refused: {refused}"));
        let pending = CappedDeque::new(FSYNC_LEDGER, census)
            .unwrap_or_else(|refused| panic!("the fsync ledger refused: {refused}"));
        GroupCommit {
            owed: Owed::default(),
            tail: Coverage::NOTHING,
            always_queued_up_to: None,
            flush_bound: bound,
            flush_in_flight: 0,
            unfolded: [0; COUNTED_CLASSES],
            queued_up_to: None,
            queued_bytes: 0,
            queued,
            unwritten: 0,
            next_frame_id: 0,
            written_up_to: None,
            written_bytes: 0,
            durable: None,
            pending,
            next_ticket: 0,
            extent_window,
            extent_unsent: 0,
            fsync_hist_us: LogHistogram::new(),
            write_through_hist_us: LogHistogram::new(),
            stats: CommitStats::default(),
        }
    }

    // ---- EXECUTE / timer inputs --------------------------------------------

    /// A durable effect was staged. `Always` traffic makes the frame that
    /// carries it owe a barrier (the ack gates on it); `Everysec` records
    /// ride the timer — the fast path pays one OR here.
    pub fn note_staged(&mut self, class: FsyncClass) {
        match class {
            FsyncClass::Always => self.owed.unqueued.stage_always(),
            FsyncClass::Everysec => self.owed.unqueued.stage_everysec(),
        }
    }

    /// An `everysec` record is staged and no frame holds it yet: what the
    /// plane's mark of its oldest uncovered one is set from (ADR-0263 D3).
    #[must_use]
    pub fn everysec_unqueued(&self) -> bool {
        self.owed.unqueued.everysec()
    }

    /// Owes a barrier over all there is now, for `asker` (ADR-0199 D2.2,
    /// ADR-0221 D2). What is promised is every byte queued and every record
    /// staged before the call: a held frame (fill, group hold, extent
    /// barrier) leaves the byte counters clean while acked records wait in
    /// the builder, so a staged record is dirty. A clean ledger (nothing
    /// dirty, nothing staged) is idle and free. A dirty one owes every queued
    /// byte; one whose every queued byte is already under the coverage tail,
    /// with nothing staged, owes nothing (the entry in flight is its barrier)
    /// and is counted covered.
    pub fn owe_through_now(&mut self, asker: SyncAsker) {
        let of_the_tick = match asker {
            SyncAsker::Tick => true,
            SyncAsker::Stop => {
                self.stats.stop_syncs_asked += 1;
                false
            }
            SyncAsker::Footer => {
                self.stats.footer_syncs_asked += 1;
                false
            }
        };
        if self.queued_bytes == self.durable_bytes() && !self.owed.unqueued.any() {
            self.stats.idle_ticks += u64::from(of_the_tick);
            return;
        }
        self.owed.through_bytes = self.queued_bytes;
        // Canary: the footer's sync owes what is queued, not the builder.
        if cfg!(not(inf_canary_ckpt_footer_owes_no_frame)) || !matches!(asker, SyncAsker::Footer) {
            self.owed.unqueued.owe_frame();
        }
        if !self.sync_due() {
            // Counted before the plant strands the due, so the stop's reach
            // reads the shape and the liveness oracle reads the red.
            self.stats.covered_ticks += u64::from(of_the_tick);
            // Canary: a covered tick owes one byte past the queue, the
            // stranded due only a later frame clears.
            #[cfg(inf_canary_due_outlives_coverage)]
            {
                self.owed.through_bytes = self.queued_bytes + 1;
            }
        }
    }

    // ---- LOG-step decisions ------------------------------------------------

    /// Registered FLUSH-class fsyncs not yet completed. While the pipeline
    /// is full, new dues accumulate instead of issuing — **group commit is
    /// a bounded number of durability fsyncs in flight per cell** (§8.2:
    /// batch = what arrives during the sync window; the S22 campaign
    /// measured the per-iteration-fsync shape at ratio 16.7 / 106k w/s on
    /// a 5 ms-fsync device vs ratio ≥ 500 expected — the batch=1.0
    /// disease expressed at the device tier; ADR-0022 D3 fixed the bound
    /// at 1, M2.5-S07 evaluates 2). Write-through tickets are excluded
    /// (ADR-0086 D5): they never queue on the flush unit.
    fn syncs_in_flight(&self) -> usize {
        debug_assert_eq!(
            self.flush_in_flight,
            self.pending
                .iter()
                .filter(|p| !p.done && !p.failed && p.reason != SyncReason::WriteThrough)
                .count(),
            "flush_in_flight tracks the ledger"
        );
        self.flush_in_flight
    }

    /// Is a barrier owed right now (ADR-0199 D1)? While the frame that seals
    /// the staged records owes one, or the target is above the coverage
    /// tail: no due outlives the barrier that covers it.
    #[must_use]
    pub fn sync_due(&self) -> bool {
        self.due_over(self.owed.unqueued)
    }

    /// The due by its values while one exists, `None` exactly when
    /// [`sync_due`](Self::sync_due) is false: the target, the coverage tail
    /// and the frame's owing. A cold read for a stop's diagnostic
    /// (ADR-0199 D3); no LOG-step decision reads it.
    #[must_use]
    pub fn due(&self) -> Option<Due> {
        self.sync_due().then(|| Due {
            through_bytes: self.owed.through_bytes,
            covered_bytes: self.coverage_tail().bytes(),
            frame_owes: self.owed.unqueued.frame_owes(),
        })
    }

    /// The due over the staged facts `unqueued`: the one comparison every
    /// reader makes, `sync_due()` over the facts staged now and the
    /// queueing over the facts it took.
    fn due_over(&self, unqueued: unqueued::Unqueued) -> bool {
        // The target is assigned from `queued_bytes` or a queued frame's end,
        // which becomes it. The plant owes one byte past the queue on purpose.
        #[cfg(not(inf_canary_due_outlives_coverage))]
        debug_assert!(self.owed.through_bytes <= self.queued_bytes, "the target is queued");
        // Canary: the target read as covered while any entry is unfolded, the
        // over-discharge a weaker fix makes.
        #[cfg(inf_canary_due_covered_by_any_entry)]
        if !self.pending.is_empty() {
            return unqueued.frame_owes();
        }
        unqueued.frame_owes() || self.owed.through_bytes > self.coverage_tail().bytes()
    }

    /// True when no queued frame is still awaiting `LogWritten` — the
    /// written prefix has caught up with everything queued.
    #[must_use]
    pub fn drained(&self) -> bool {
        self.written_bytes == self.queued_bytes
    }

    /// Unfolded entries `class` holds now, at most its budget.
    #[must_use]
    pub fn class_unfolded(&self, class: LedgerClass) -> u32 {
        match class.counted() {
            Some(slot) => u32::from(self.unfolded[slot]),
            // The window mirrors the extent class's entries in ledger
            // order: it is the class's one count. A deque's length is at
            // most its `u32` cap.
            None => u32::try_from(self.extent_window.len()).unwrap_or(u32::MAX),
        }
    }

    /// Whether `class` admits one more entry now: what every plan of a
    /// class's barrier reads before the entry exists.
    #[must_use]
    pub fn class_has_room(&self, class: LedgerClass) -> bool {
        self.class_unfolded(class) < class.budget()
    }

    /// Unfolded write-through tickets — the `write_through_entries` gauge.
    #[must_use]
    pub fn write_through_entries(&self) -> usize {
        self.class_unfolded(LedgerClass::WriteThrough) as usize
    }

    /// Should this iteration's frame write chain an fdatasync (the
    /// FLUSH-class barrier, bounded by the FLUSH pipeline and the
    /// discretionary class)? A linked fdatasync is ordered after *its own*
    /// write only (`IO_LINK`), so it may claim coverage up to its frame's
    /// end only when every earlier write has completed — `drained()`
    /// (ADR-0087 D3; at K = 1 implied by `can_seal`). Call before the seal.
    #[must_use]
    pub fn frame_fsync_due(&self) -> bool {
        self.sync_due()
            && self.drained()
            && self.syncs_in_flight() < self.flush_bound
            && self.class_has_room(LedgerClass::Discretionary)
    }

    /// Should the next frame be written write-through (ADR-0086 D5)?
    /// Unbounded by the FLUSH pipeline — the staging ring's
    /// `frames_in_flight` is the bound; the caller has already established
    /// the segment is pre-zeroed `O_DIRECT` and the frame is inside
    /// `fua_max_frame_bytes`. **The prefix rule:** true only when every
    /// byte below the frame's base (`queued_bytes`, the next base) is
    /// durable or covered by a pending entry — a FUA write covers itself,
    /// never the un-barriered frames before it; earlier write-through
    /// tickets still in flight count as coverage, which is what lets a
    /// pure-`always` cell pipeline K deep. Call before the seal.
    #[must_use]
    pub fn write_through_due(&self) -> bool {
        self.sync_due() && self.coverage_tail().bytes() == self.queued_bytes
    }

    /// The barrier the next frame may carry, or the hold and its reason
    /// (ADR-0087 D3), given whether the rotor allows write-through for it
    /// and whether a rotation's seal fdatasync will be registered ahead of
    /// it (`seal_ahead`: the seal covers every queued byte, so the frame
    /// extends the durable prefix by construction — and its fdatasync is
    /// FLUSH-class, so it takes a pipeline slot; the LOG step decides
    /// before rotating, so the ledger cannot show the entry yet and the
    /// slot arm counts it here). The barrier hold keeps a due from
    /// starving behind barrier-less frames: sealing with no barrier while
    /// writes are in flight below would let every later frame find the
    /// same shape. The FLUSH-slot arm keeps group-commit batching exact
    /// (the due accumulates while the pipeline is drained but the slot is
    /// busy), and a barrier class at its budget accumulates the due the
    /// same way.
    #[must_use]
    pub fn frame_plan(&mut self, write_through_ok: bool, seal_ahead: bool) -> FramePlan {
        // The queue's own admission (ADR-0087 D2) comes before any barrier
        // question: a frame sealed now could not be queued, whatever
        // barrier it carried.
        if !self.queue_admits() {
            return FramePlan::Wait(Hold::ReorderWindow);
        }
        // The rotation class registers one seal at a time, whatever
        // barrier the frame would carry: the rotation waits for the
        // previous seal's fold.
        if seal_ahead && !self.class_has_room(LedgerClass::Seal) {
            return FramePlan::Wait(Hold::SealUnfolded);
        }
        if !self.sync_due() {
            return FramePlan::Seal(SealPlan::Plain);
        }
        if write_through_ok
            && (seal_ahead || self.write_through_due())
            && self.class_has_room(LedgerClass::WriteThrough)
        {
            return FramePlan::Seal(SealPlan::WriteThrough);
        }
        if !self.drained() {
            return FramePlan::Wait(Hold::Barrier);
        }
        if self.syncs_in_flight() + usize::from(seal_ahead) < self.flush_bound
            && self.class_has_room(LedgerClass::Discretionary)
        {
            return FramePlan::Seal(SealPlan::LinkedFsync);
        }
        FramePlan::Seal(SealPlan::Plain)
    }

    /// Asks the frame queue's own admission. A slot reserved here is
    /// dropped unused (the frame queues in the same LOG step, with no
    /// suspension between). A refusal is not a pure read: the reserve
    /// answers `Full` and counts the queue's pacing crossing on its census
    /// row, each time it refuses.
    fn queue_admits(&mut self) -> bool {
        matches!(self.queued.reserve(), Reserved::Slot(_))
    }

    /// Is a standalone fdatasync due (sync owed, FLUSH slot free, the
    /// discretionary class not at its budget, no frame to chain to, dirty
    /// *written* bytes not already covered by a pending sync)?
    #[must_use]
    pub fn standalone_fsync_due(&self) -> bool {
        self.sync_due()
            && self.syncs_in_flight() < self.flush_bound
            && self.class_has_room(LedgerClass::Discretionary)
            && self.written_bytes > self.durable_bytes()
            && self.pending.back().is_none_or(|p| p.covers.bytes() < self.written_bytes)
    }

    /// May an fsync-completion CQE issue the deferred sync right now
    /// (M2.5-S07)? Fires only under the two-in-flight pipeline and only
    /// while a slot stays reserved for the LOG step's linked sync — at
    /// bound 1 it is never true, preserving the ADR-0022 D3 discipline
    /// byte-for-byte. Requires full discharge: every owed `always` record
    /// must already sit in a written frame the sync will cover, or the
    /// due stays for the LOG step's linked sync. The discretionary class
    /// at its budget leaves the due for a later barrier.
    #[must_use]
    pub fn completion_fsync_due(&self) -> bool {
        self.sync_due()
            && self.flush_bound > 1
            && self.syncs_in_flight() < self.flush_bound - 1
            && self.class_has_room(LedgerClass::Discretionary)
            && self.written_bytes > self.durable_bytes()
            && self.always_discharged_at_written()
            && self.pending.back().is_none_or(|p| p.covers.bytes() < self.written_bytes)
    }

    /// A standalone, completion-issued or seal registration was entered
    /// with a due `outstanding` before it (ADR-0199 D2.3): the frame that
    /// seals the staged records owes the barrier, since records in the
    /// builder sit outside any coverage. The bytes need nothing here: a
    /// registration covering less than the target (a queued frame still in
    /// flight outside a standalone's written coverage) leaves the due owed,
    /// and the next LOG step drains and covers it, a linked sync on the next
    /// frame or another standalone once the write lands, one write latency
    /// and never a spin (`standalone_fsync_due` needs new written bytes).
    fn settle_after(&mut self, outstanding: bool) {
        if outstanding {
            self.owed.unqueued.owe_frame();
        }
    }

    /// An `always` record is still owed: one is staged, or the last frame
    /// carrying one ends above the coverage tail.
    fn always_owed(&self) -> bool {
        self.owed.unqueued.always()
            || self.always_queued_up_to.is_some_and(|end| end > self.coverage_tail().up_to())
    }

    /// Every owed `always` record sits in a written frame — a standalone
    /// covering `written_up_to` fully discharges the due.
    fn always_discharged_at_written(&self) -> bool {
        if !self.always_owed() {
            return true;
        }
        !self.owed.unqueued.always()
            && self
                .always_queued_up_to
                .is_some_and(|end| self.written_up_to.is_some_and(|written| end <= written))
    }

    // ---- LOG-step registrations (submission order = ledger order) ----------

    /// A deferred seal leaves the rotor: register its fdatasync. Covers the
    /// sealed segment's exclusive end — sound because rotation is a
    /// pipeline drain point (ADR-0087 D4; asserted: everything queued has
    /// completed, so the sync runs with every write into the segment in
    /// the file). A life that resumed in an empty segment and rotates off it at
    /// its first frame (ADR-0086 D4) seals no byte: the barrier covers what
    /// the tail does. The plan held the rotation until the previous seal
    /// folded, so this is the rotation class's one seal.
    pub fn register_seal_fsync(&mut self, handoff: SealHandoff<File>, now: Nanos) -> FsyncTicket {
        assert!(self.drained(), "deferred seal with a frame write in flight — rotation drains");
        let end = Lsn::new(handoff.segment(), handoff.end_offset());
        let covers = self.coverage_tail().extended_to(end, self.queued_bytes);
        self.stats.fsyncs_seal += 1;
        let outstanding = self.sync_due();
        let ticket = self.push_pending(covers, now, SyncReason::Seal, HeldHandle::Seal(handoff));
        self.settle_after(outstanding);
        ticket
    }

    /// Registers one boot barrier on a file: a driver-ridden fdatasync of an
    /// un-attested segment (`held = Some`) or of the active segment
    /// (`held = None`, the rotor owns it). `covers` is at or
    /// below everything a future frame or sync will cover, so the
    /// done-prefix rule fences every durable ack behind the barriers. The
    /// watermark takes it at this entry's own fold, so only the last of the
    /// boot's entries may cover a byte (ADR-0243 D2). No byte of this life
    /// is promised by it.
    ///
    /// # Panics
    /// If any frame was queued or any fsync completed first — barriers
    /// belong at the head of the ledger, before durable traffic exists.
    pub fn register_boot_barrier(
        &mut self,
        covers: Lsn,
        held: Option<File>,
        now: Nanos,
    ) -> FsyncTicket {
        self.register_boot(covers, held.map_or(HeldHandle::None, HeldHandle::Barrier), now)
    }

    /// As [`Self::register_boot_barrier`], of a boot directory's sync.
    ///
    /// # Panics
    /// As [`Self::register_boot_barrier`].
    pub fn register_boot_dir_barrier(
        &mut self,
        covers: Lsn,
        dir: SegmentDir<File>,
        now: Nanos,
    ) -> FsyncTicket {
        self.register_boot(covers, HeldHandle::Dir(dir), now)
    }

    fn register_boot(&mut self, covers: Lsn, held: HeldHandle<File>, now: Nanos) -> FsyncTicket {
        assert_eq!(self.stats.frames_queued, 0, "boot barriers register before any frame");
        assert!(self.durable.is_none(), "boot barriers register before any completion");
        self.stats.fsyncs_boot_barrier += 1;
        let covers = self.coverage_tail().extended_to(covers, 0);
        self.push_pending(covers, now, SyncReason::BootBarrier, held)
    }

    /// The sync under boot entry `ticket` returned and the entry goes on
    /// with a further segment: its handle closes, the entry stays unfolded.
    ///
    /// # Panics
    /// On a ticket the ledger has folded or never minted.
    pub fn release_boot_handle(&mut self, ticket: FsyncTicket) {
        *self.boot_handle_mut(ticket) = HeldHandle::None;
    }

    /// Boot entry `ticket` syncs `segment` next: the ledger holds the file
    /// until that sync's `Synced`.
    ///
    /// # Panics
    /// As [`Self::release_boot_handle`].
    pub fn hold_boot_segment(&mut self, ticket: FsyncTicket, segment: File) {
        *self.boot_handle_mut(ticket) = HeldHandle::Barrier(segment);
    }

    fn boot_handle_mut(&mut self, ticket: FsyncTicket) -> &mut HeldHandle<File> {
        let entry = self.pending_mut(ticket).expect("a boot entry that goes on is unfolded");
        debug_assert_eq!(entry.reason, SyncReason::BootBarrier, "only a boot entry goes on");
        debug_assert!(!entry.done, "a completed entry does not go on");
        &mut entry.held
    }

    /// Register one deferred-prealloc metadata barrier (M2.5-S01): a
    /// driver-ridden sync of the log directory making the new
    /// segment's directory entry durable. **Coverage-neutral**: it enters
    /// the ledger at the current coverage tail (a dir sync promises no
    /// log-data coverage), so it fences later acks by ledger order
    /// without ever advancing the watermark past real data syncs. The
    /// caller read [`LedgerClass::Prealloc`]'s room before it created the
    /// file.
    pub fn register_prealloc_barrier(&mut self, dir: SegmentDir<File>, now: Nanos) -> FsyncTicket {
        self.stats.fsyncs_prealloc_barrier += 1;
        let covers = self.coverage_tail();
        self.push_pending(covers, now, SyncReason::PreallocBarrier, HeldHandle::Dir(dir))
    }

    /// Registers one blob extent's fdatasync as a coverage-neutral ledger
    /// barrier through the extent-seal window (ADR-0061 D3, ADR-0163 D2).
    /// A window unit is reserved before `effect` runs, so a full window
    /// runs no effect: no extent id, no file. `effect` makes the extent and
    /// hands back its open file, which the ledger holds until the
    /// barrier's `Synced`; then the ledger entry and the window entry
    /// publish in one step, and a refused effect restores the unit. Call
    /// **before** staging the referencing record, so the barrier's ledger
    /// position precedes the frame's linked fsync and the done-prefix rule
    /// fences the referencing ack behind extent durability. The effect
    /// cannot reach the ledger (it is borrowed here), so the coverage tail
    /// and the ticket read before it are the ones the entry takes.
    pub fn register_extent<T, E>(
        &mut self,
        now: Nanos,
        effect: impl FnOnce() -> Result<(File, T), E>,
    ) -> ExtentRegistration<T, E> {
        let covers = self.coverage_tail();
        let ticket = self.next_ticket();
        let Reserved::Slot(unit) = self.extent_window.reserve() else {
            return ExtentRegistration::Full;
        };
        let (extent, made) = match effect() {
            Ok(made) => made,
            Err(refused) => return ExtentRegistration::Refused(refused),
        };
        unit.publish(ExtentSync { ticket, fd: extent.raw_fd() });
        self.extent_unsent += 1;
        let minted =
            self.push_pending(covers, now, SyncReason::ExtentSeal, HeldHandle::Extent(extent));
        debug_assert_eq!(minted, ticket, "the window entry names the ticket the ledger minted");
        ExtentRegistration::Registered(ticket, made)
    }

    /// Whether every ledger entry up to `ticket` has settled: the FIFO's
    /// front, the oldest entry not yet folded, is above it, or the ledger
    /// is empty. Entries fold in ticket order, and an extent barrier's
    /// handle is released at its fold, so a `true` says every such handle
    /// at or below `ticket` is closed. O(1).
    #[must_use]
    pub fn settled_through(&self, ticket: u64) -> bool {
        self.pending.front().is_none_or(|entry| entry.ticket > ticket)
    }

    /// Hands each window entry whose fdatasync is not issued yet to
    /// `issue`, oldest first, once: MAINTAIN's driver ops for the extent
    /// barriers, at most the window's `EXTENT_SEAL_WINDOW_ENTRIES` a tick.
    pub fn issue_extent_syncs(&mut self, mut issue: impl FnMut(ExtentSync)) {
        debug_assert!(self.extent_unsent <= self.extent_window.len(), "unsent entries are held");
        let issued = self.extent_window.len().saturating_sub(self.extent_unsent);
        for sync in self.extent_window.iter().skip(issued) {
            issue(*sync);
        }
        self.extent_unsent = 0;
    }

    /// Extent barriers the window holds: registered and not yet folded, at
    /// most `EXTENT_SEAL_WINDOW_ENTRIES`.
    #[must_use]
    pub fn extent_window_len(&self) -> usize {
        self.extent_window.len()
    }

    /// The ticket the next registration mints: tickets are consecutive
    /// ordinals, the ledger's one minting rule.
    fn next_ticket(&self) -> FsyncTicket {
        FsyncTicket(self.next_ticket + 1)
    }

    /// The fold reached an extent barrier: its window entry, the front one
    /// (one window entry per unfolded extent barrier, in ledger order),
    /// leaves and its unit is free. The unit returns at the fold, never at
    /// the completion: a done entry behind an undone one stays in the
    /// ledger, so only the fold bounds the ledger's extent class.
    fn fold_extent(&mut self, ticket: FsyncTicket) {
        let front = self.extent_window.pop_front();
        debug_assert_eq!(
            front.map(|sync| sync.ticket),
            Some(ticket),
            "the window mirrors the ledger's extent barriers in order"
        );
        debug_assert!(
            self.extent_unsent <= self.extent_window.len(),
            "a folded barrier was issued"
        );
    }

    /// Register one zero-fill barrier (ADR-0086 D4): the fdatasync on a
    /// pre-zeroed next segment's fd that commits its extent metadata.
    /// **Coverage-neutral** like the prealloc dir barrier — it enters at
    /// the current coverage tail and can never advance the watermark past
    /// a real data sync. The rotor keeps the fd open (the segment becomes
    /// active later), so nothing is held here. The caller read
    /// [`LedgerClass::ZeroFill`]'s room before it took the barrier.
    pub fn register_zero_fill_barrier(&mut self, now: Nanos) -> FsyncTicket {
        self.stats.fsyncs_zero_fill += 1;
        let covers = self.coverage_tail();
        self.push_pending(covers, now, SyncReason::ZeroFill, HeldHandle::None)
    }

    /// The ledger's current coverage tail — what a coverage-neutral
    /// barrier registers at, and what the due compares its target with.
    fn coverage_tail(&self) -> Coverage {
        debug_assert_eq!(
            self.tail,
            self.coverage_tail_derived(),
            "the stored tail is the ledger's"
        );
        self.tail
    }

    /// The tail from the ledger itself: what the newest unfolded entry covers,
    /// else what is durable.
    fn coverage_tail_derived(&self) -> Coverage {
        let durable = || self.durable.unwrap_or(Coverage::NOTHING);
        self.pending.back().map_or_else(durable, |newest| newest.covers)
    }

    /// The ledger bytes below the watermark.
    fn durable_bytes(&self) -> u64 {
        self.durable.map_or(0, Coverage::bytes)
    }

    /// This iteration's frame was handed to the driver (`LogWrite` at the
    /// slot's base) with the barrier its plan chose (ADR-0197 D2). `end` is
    /// the frame's exclusive end LSN (the successor's base — padding
    /// included on aligned segments); `lease` is the sealed frame's staging
    /// lease, which the queue entry holds until
    /// [`note_frame_written`](Self::note_frame_written) hands it back;
    /// `plan` is what [`frame_plan`](Self::frame_plan) answered in the same
    /// LOG step; `now` is the write's submit time. The barrier's ledger entry
    /// covers the frame's own end and is registered before the queue entry
    /// is published, once, with the flight whole: no barrier is registered
    /// apart from its frame, and a frame takes its barrier once. Returns the
    /// frame's id and its barrier.
    ///
    /// # Panics
    /// If more than `MAX_FRAMES_IN_FLIGHT` frames are queued unwritten (the
    /// staging ring bounds this), the frame queue is full (the plan answered
    /// `Wait(Hold::ReorderWindow)`), a linked plan finds an earlier write in
    /// flight, or a write-through plan's frame does not extend the durable
    /// prefix: each is a plan the LOG step did not make in the same step.
    pub fn note_frame_queued(
        &mut self,
        end: Lsn,
        lease: FrameLease,
        plan: SealPlan,
        now: Nanos,
    ) -> FrameQueued {
        // Release assert (M2.5-S13): out-of-order queue breaks the LSN↔seq
        // FIFO the ack gate and reader rely on. Per-batch, free.
        assert!(self.queued_up_to.is_none_or(|q| q < end), "frames queue in append order");
        // Unwritten frames: what the staging ring holds in flight. The
        // whole queue is the capped deque's below: frames that landed
        // ahead of an earlier one still in flight stay queued until the
        // prefix reaches them.
        assert!(
            self.unwritten < MAX_FRAMES_IN_FLIGHT,
            "more frames in flight than the ring can hold"
        );
        let frame_len = lease.frame_len();
        let end_bytes = self.queued_bytes + u64::from(frame_len);
        // Every check of the ledger runs before either publication; only
        // the queue's `Full` arm follows, a fail-stop `frame_plan`'s
        // admission keeps unreachable.
        let barrier = self.frame_barrier(plan, end, end_bytes, now);
        let id = FrameId(self.next_frame_id + 1);
        let Reserved::Slot(slot) = self.queued.reserve() else {
            panic!("frame queued into a full reorder window");
        };
        slot.publish(QueuedFrame {
            id,
            end,
            end_bytes,
            flight: Flight::Unwritten { lease, submitted_at: now, barrier },
        });
        self.queued_up_to = Some(end);
        self.queued_bytes = end_bytes;
        self.next_frame_id = id.0;
        self.unwritten += 1;
        self.stats.frames_queued += 1;
        self.stats.frame_bytes_queued += u64::from(frame_len);
        // The seal drains the whole staging builder, so every record
        // staged before this LOG step now rides this frame, and the frame's
        // owing goes with them. The due is read once, over the facts taken,
        // after the frame's own barrier registered (ADR-0199 D2.3): a frame
        // with no barrier registered nothing, so a due standing now stood
        // when the queueing began and extends over the frame; a frame with a
        // barrier is covered to its end by its own entry, so its due is
        // discharged either way.
        let taken = self.owed.unqueued.take();
        if taken.always() {
            self.always_queued_up_to = Some(end);
        }
        if self.due_over(taken) {
            self.owed.through_bytes = end_bytes;
        }
        FrameQueued { id, barrier }
    }

    /// The barrier `plan` gives the frame ending at `end`: its precondition
    /// read before anything moves, then its ledger entry, covering the
    /// frame's own end. The frame absorbs every staged record, so its
    /// barrier covers the whole due (group commit). The two
    /// preconditions are claims about the plan: `frame_plan` answers a
    /// linked fdatasync only when `drained()` and write-through only under
    /// the prefix rule, in the same LOG step as the queueing.
    fn frame_barrier(
        &mut self,
        plan: SealPlan,
        end: Lsn,
        end_bytes: u64,
        now: Nanos,
    ) -> FrameBarrier {
        let sync = match plan {
            SealPlan::Plain => return FrameBarrier::None,
            SealPlan::LinkedFsync => {
                // Release assert (ADR-0087 D3): the chain's fdatasync is
                // ordered after this frame's write only; an earlier write
                // still in flight would sit outside the sync's coverage.
                assert!(self.drained(), "linked fsync with earlier frame writes still in flight");
                self.stats.fsyncs_linked += 1;
                FrameSync::Linked
            }
            SealPlan::WriteThrough => {
                // Release assert: the prefix rule (module docs). The frame's
                // base is `queued_bytes`; a FUA ticket that claims bytes it
                // did not write acks them before they are durable.
                // Per-frame, free.
                assert_eq!(
                    self.coverage_tail().bytes(),
                    self.queued_bytes,
                    "write-through frame must extend the durable prefix"
                );
                self.stats.fsyncs_write_through += 1;
                FrameSync::WriteThrough
            }
        };
        let covers = self.coverage_tail().extended_to(end, end_bytes);
        sync.barrier(self.push_pending(covers, now, sync.reason(), HeldHandle::None))
    }

    /// An everysec-owed fdatasync with no frame to chain to. Covers what
    /// has *completed writing* — an fdatasync races in-flight writes.
    ///
    /// # Panics
    /// If nothing was ever written — callers check
    /// [`standalone_fsync_due`](Self::standalone_fsync_due).
    pub fn register_standalone_fsync(&mut self, now: Nanos) -> FsyncTicket {
        let end = self.written_up_to.expect("standalone fsync with nothing written");
        let covers = self.coverage_tail().extended_to(end, self.written_bytes);
        // The due survives unless its target is inside the covered range and
        // no staged record is owed (ADR-0199 D2.3, D2.4).
        let outstanding = self.sync_due();
        self.stats.fsyncs_standalone += 1;
        let ticket = self.push_pending(covers, now, SyncReason::Standalone, HeldHandle::None);
        self.settle_after(outstanding);
        ticket
    }

    /// The completion-CQE-issued sync (M2.5-S07): covers what has
    /// completed writing, exactly like a standalone — callers check
    /// [`completion_fsync_due`](Self::completion_fsync_due), which
    /// guarantees full discharge of the always due.
    ///
    /// # Panics
    /// If nothing was ever written.
    pub fn register_completion_fsync(&mut self, now: Nanos) -> FsyncTicket {
        let end = self.written_up_to.expect("completion fsync with nothing written");
        let covers = self.coverage_tail().extended_to(end, self.written_bytes);
        debug_assert!(self.always_discharged_at_written());
        let outstanding = self.sync_due();
        self.stats.fsyncs_completion += 1;
        let ticket = self.push_pending(covers, now, SyncReason::Completion, HeldHandle::None);
        self.settle_after(outstanding);
        ticket
    }

    /// An entry of `class` was registered: its count rises (the extent
    /// class's window rose with its publish).
    fn class_raised(&mut self, class: LedgerClass) {
        // Canary: the rotation's seals are left out of their class's
        // count, here and at the fold, so the plan and the class assertion
        // both pass and the rotations run unpaced.
        #[cfg(inf_canary_ledger_rotation_unpaced)]
        if class == LedgerClass::Seal {
            return;
        }
        if let Some(slot) = class.counted() {
            self.unfolded[slot] += 1;
        }
    }

    /// An entry of `class` folded: its count falls (the extent class's
    /// window pops at the same fold).
    fn class_folded(&mut self, class: LedgerClass) {
        #[cfg(inf_canary_ledger_rotation_unpaced)]
        if class == LedgerClass::Seal {
            return;
        }
        if let Some(slot) = class.counted() {
            debug_assert!(self.unfolded[slot] > 0, "a class count fell below its entries");
            self.unfolded[slot] -= 1;
        }
    }

    fn push_pending(
        &mut self,
        covers: Coverage,
        now: Nanos,
        reason: SyncReason,
        held: HeldHandle<File>,
    ) -> FsyncTicket {
        // Release assert (M2.5-S13): *the* watermark-honesty invariant — a
        // non-monotone entry lets the done-prefix advance the watermark
        // past unfsynced data. Per-batch, free.
        assert!(
            self.pending.back().is_none_or(|p| p.covers.up_to() <= covers.up_to()),
            "fsync coverage must be monotone in submission order"
        );
        // Release assert: the LOG step's own barriers enter only through a
        // slot `frame_plan` / `*_fsync_due` found free — a seal registered
        // between the plan and this call is counted by the plan. Seals,
        // zero-fill, boot and extent barriers are not discretionary and
        // bypass the FLUSH bound by design; their classes bound them.
        if matches!(reason, SyncReason::Linked | SyncReason::Standalone | SyncReason::Completion) {
            assert!(
                self.flush_in_flight < self.flush_bound,
                "FLUSH-class barrier into a full pipeline"
            );
        }
        let class = LedgerClass::of(reason);
        self.class_raised(class);
        // Release assert: a class the ledger counts holds at most its budget
        // unfolded. The plan read the class's room in the same step with no
        // suspension, so an entry past it is a plan that skipped its check.
        // Per-batch, free; the budgets sum to the ledger's cap. The extent
        // class is its window, whose own admission bounds it before the
        // extent exists (`register_extent`), so a second check here would
        // hide the window's crossing from the census and the disk that
        // judge it.
        assert!(
            class.counted().is_none() || self.class_unfolded(class) <= class.budget(),
            "a ledger class past its budget"
        );
        if reason != SyncReason::WriteThrough {
            self.flush_in_flight += 1;
        }
        let ticket = self.next_ticket();
        self.next_ticket = ticket.0;
        let Reserved::Slot(slot) = self.pending.reserve() else {
            // Every class is within its budget and the budgets sum to the
            // cap, so the ledger has room.
            panic!("a ledger entry past the ledger's cap");
        };
        self.tail = covers;
        slot.publish(PendingFsync {
            ticket: ticket.0,
            covers,
            submitted_at: now,
            reason,
            done: false,
            failed: false,
            held,
        });
        // The plant leaves the seals out of their count on purpose.
        #[cfg(not(inf_canary_ledger_rotation_unpaced))]
        debug_assert!(
            LedgerClass::ALL.iter().all(|&class| {
                let entries =
                    self.pending.iter().filter(|p| LedgerClass::of(p.reason) == class).count();
                self.class_unfolded(class) as usize == entries
            }),
            "every class count tracks the ledger"
        );
        ticket
    }

    // ---- REAP completions --------------------------------------------------

    /// Frame `id`'s `LogWritten` arrived: its bytes reached the file (NOT
    /// durable unless the frame was write-through — release the staging
    /// lease, never ack from here). Hands back the lease, the submit time
    /// and the barrier the write settles, and advances the written prefix
    /// over every leading frame now written (ADR-0087 D2); a later frame
    /// completing first advances nothing.
    ///
    /// # Panics
    /// On an unknown or already-written id — completions are exactly-once.
    pub fn note_frame_written(&mut self, id: FrameId) -> WrittenFrame {
        // Ids are consecutive ordinals and the queue pops only at the
        // front, so the frame's index is its distance from the front —
        // O(1) whatever the queue holds (ADR-0087 D2).
        let front = self.queued.front().expect("LogWritten with nothing queued").id;
        let index = id.0.checked_sub(front.0).expect("LogWritten for a frame already written");
        let frame = usize::try_from(index)
            .ok()
            .and_then(|index| self.queued.get_mut(index))
            .expect("LogWritten for a frame that was not queued");
        debug_assert_eq!(frame.id, id, "queue ordinals are consecutive");
        let Flight::Unwritten { lease, submitted_at, barrier } =
            core::mem::replace(&mut frame.flight, Flight::Written)
        else {
            panic!("frame written twice");
        };
        self.unwritten = self.unwritten.checked_sub(1).expect("LogWritten with no unwritten frame");
        while let Some(front) = self.queued.front() {
            if !matches!(front.flight, Flight::Written) {
                break;
            }
            self.written_up_to = Some(front.end);
            self.written_bytes = front.end_bytes;
            let _written = self.queued.pop_front(); // read above; `Written` holds no lease
        }
        WrittenFrame { lease, submitted_at, barrier }
    }

    /// Frames queued and not yet known written (`0..=frames_in_flight`) —
    /// the in-flight count, not the queue's length (the queue also holds
    /// written frames waiting behind an unwritten earlier one).
    #[must_use]
    pub fn frames_unwritten(&self) -> usize {
        usize::from(self.unwritten)
    }

    /// Frames queued and not yet part of the written prefix: the
    /// unwritten ones plus those that landed ahead of an earlier one.
    #[must_use]
    pub fn frames_behind_prefix(&self) -> usize {
        self.queued.len()
    }

    /// The ledger entry for `ticket`, by ordinal arithmetic: tickets are
    /// consecutive and `pending` pops only at the front, so an entry's
    /// index is its distance from the front's ticket (O(1), never a
    /// scan — the `queued` FIFO's ADR-0087 D2 rule). `None` for a ticket
    /// already folded into the durable prefix or never minted.
    fn pending_mut(&mut self, ticket: FsyncTicket) -> Option<&mut PendingFsync<File>> {
        let front = self.pending.front()?.ticket;
        let index = usize::try_from(ticket.0.checked_sub(front)?).ok()?;
        let entry = self.pending.get_mut(index)?;
        debug_assert_eq!(entry.ticket, ticket.0, "ticket ordinals are consecutive");
        Some(entry)
    }

    /// Canary: a barrier sent over the written prefix is credited with the
    /// prefix written at its end, so a frame that landed while it was in
    /// flight is taken for covered.
    #[cfg(inf_canary_sync_covers_late_writes)]
    fn credit_late_writes(&mut self, ticket: FsyncTicket) {
        let (Some(written), bytes) = (self.written_up_to, self.written_bytes) else { return };
        let later = self.pending.iter().find(|entry| entry.ticket > ticket.0);
        let bound =
            later.map_or((written, bytes), |entry| (entry.covers.up_to(), entry.covers.bytes()));
        let credited = bound.min((written, bytes));
        let Some(entry) = self.pending_mut(ticket) else { return };
        if matches!(
            entry.reason,
            SyncReason::Linked | SyncReason::Standalone | SyncReason::Completion
        ) {
            entry.covers = entry.covers.extended_to(credited.0, credited.1);
        }
    }

    /// Rebase a pending linked fsync's latency clock to `now` — its
    /// covering write just completed (M4.5-S27, ADR-0083 D4). A linked
    /// fdatasync is an `IO_LINK` chain: the sync SQE starts only after
    /// the write, but the ticket registered at the LOG step, so without
    /// this the histogram absorbs the write's full duration (under
    /// writeback throttling, seconds — the ADR-0081 D6 artefact).
    /// No-ops on a ticket already completed or failed (a short-write
    /// resubmission chain may complete its sync out of band).
    pub fn rebase_clock(&mut self, ticket: FsyncTicket, now: Nanos) {
        if let Some(entry) = self.pending_mut(ticket)
            && !entry.done
            && !entry.failed
        {
            debug_assert_eq!(entry.reason, SyncReason::Linked, "only linked syncs rebase");
            entry.submitted_at = now;
        }
    }

    /// An fsync's `Synced` arrived. Returns the new watermark — the
    /// exclusive end of the durable range — when the done-prefix advanced;
    /// the plane feeds it to `WatermarkGate::advance(end.to_u64())` (S06).
    /// Each entry the fold passes leaves its class.
    ///
    /// # Panics
    /// On an unknown or already-completed ticket — completions are
    /// exactly-once by the driver contract.
    pub fn on_fsync_complete(&mut self, ticket: FsyncTicket, now: Nanos) -> Option<Lsn> {
        #[cfg(inf_canary_sync_covers_late_writes)]
        self.credit_late_writes(ticket);
        let entry = self.pending_mut(ticket).expect("fsync completion for an unknown ticket");
        assert!(!entry.done, "fsync ticket completed twice");
        assert!(!entry.failed, "fsync ticket completed after erroring");
        entry.done = true;
        let reason = entry.reason;
        // Seal durability and write-handle drop coincide (ADR-0013 D4);
        // boot-barrier dir handles close the same way (M2.5-S01).
        entry.held = HeldHandle::None;
        let elapsed = now.saturating_sub(entry.submitted_at);
        self.fsync_hist_us.record(elapsed.as_micros());
        if reason == SyncReason::WriteThrough {
            self.write_through_hist_us.record(elapsed.as_micros());
        } else {
            self.flush_in_flight -= 1;
        }
        self.stats.fsyncs_completed += 1;

        let before = self.watermark();
        while let Some(front) = self.pending.front() {
            if !front.done || front.failed {
                break;
            }
            self.durable = Some(front.covers);
            let (reason, folded) = (front.reason, FsyncTicket(front.ticket));
            let _synced = self.pending.pop_front(); // read above; `done` dropped its handle
            self.class_folded(LedgerClass::of(reason));
            if reason == SyncReason::ExtentSeal {
                self.fold_extent(folded);
            }
        }
        self.watermark().filter(|&end| before != Some(end))
    }

    /// An fsync failed (`Error` on its token — including `ECANCELED` from a
    /// failed linked write). The watermark freezes at the previous entry
    /// forever; the caller fail-stops the cell (§8.4 fsyncgate rule — this
    /// method exists so the freeze is observable in tests and the error
    /// path can name what was lost, never so the caller can continue).
    // fsync-fail-stop-allow: freezes the watermark so the loss is observable and nameable; every
    // caller fail-stops the cell next (§8.4) — this never resumes a commit
    pub fn on_fsync_error(&mut self, ticket: FsyncTicket) -> SyncReason {
        let entry = self.pending_mut(ticket).expect("fsync error for an unknown ticket");
        assert!(!entry.done, "fsync ticket errored after completing");
        assert!(!entry.failed, "fsync ticket errored twice");
        entry.failed = true;
        let reason = entry.reason;
        if reason != SyncReason::WriteThrough {
            self.flush_in_flight -= 1;
        }
        reason
    }

    // ---- Observability (S21 counter-set vocabulary) -------------------------

    /// The durability watermark: exclusive end of the fsync-covered range.
    /// `None` until the first fsync completes.
    #[must_use]
    pub fn watermark(&self) -> Option<Lsn> {
        self.durable.map(Coverage::up_to)
    }

    /// Exclusive end of everything handed to the driver — with
    /// [`watermark`](Self::watermark), the `watermark_lag_lsn` input.
    #[must_use]
    pub fn queued_up_to(&self) -> Option<Lsn> {
        self.queued_up_to
    }

    /// True while any extent-seal barrier (ADR-0061 D3) still awaits its
    /// `Synced`. `seal_log` holds the next frame behind it: that frame
    /// may carry the referencing record, and the frame's durability must
    /// never precede the extent's — record durable ⇒ extent durable, the
    /// D9 "reverse assert" at reactor tier. The ledger barrier alone
    /// fences only the *ack* (done-prefix); the device is free to
    /// complete the frame's linked fsync before the extent's fdatasync,
    /// and a cut in that window replays a dangling reference (caught by
    /// the `m4-tiered` DST audit, seeds 0x5eed000c/0x5eed003a). A scan
    /// of the ledger, at most `FSYNC_LEDGER_ENTRIES` entries: the extent
    /// class's count holds unfolded entries, and a completed one behind
    /// an earlier undone entry no longer holds the frame.
    #[must_use]
    pub fn extent_barrier_pending(&self) -> bool {
        self.pending.iter().any(|p| p.reason == SyncReason::ExtentSeal && !p.done)
    }

    /// Frame bytes queued but not yet fsync-covered (`pending_log_bytes`).
    #[must_use]
    pub fn pending_log_bytes(&self) -> u64 {
        self.queued_bytes - self.durable_bytes()
    }

    /// Submitted fsyncs whose completion has not arrived.
    #[must_use]
    pub fn pending_fsyncs(&self) -> usize {
        self.pending.iter().filter(|p| !p.done).count()
    }

    /// Ledger entries not yet folded into the durable prefix — in flight
    /// or completed behind an earlier one still in flight.
    #[must_use]
    pub fn pending_entries(&self) -> usize {
        self.pending.len()
    }

    /// Does an unfolded ledger entry cover up to a point in `lo..hi`?
    /// The plane's ack map coalesces written frames across which no
    /// such point lies (F-L01-03): a later barrier covers both or neither.
    #[must_use]
    pub fn pending_covers_within(&self, lo: Lsn, hi: Lsn) -> bool {
        self.pending.iter().any(|p| (lo..hi).contains(&p.covers.up_to()))
    }

    /// Exclusive end of the written prefix — every queued frame below it
    /// has its `LogWritten` (ADR-0087 D2). `None` until the first lands.
    #[must_use]
    pub fn written_up_to(&self) -> Option<Lsn> {
        self.written_up_to
    }

    /// Durability-barrier completion latency, microseconds, all classes
    /// (`fsync_latency_hist`).
    #[must_use]
    pub fn fsync_latency_hist(&self) -> &LogHistogram {
        &self.fsync_hist_us
    }

    /// Write-through (FUA-class) frame latency, microseconds (ADR-0086
    /// D5) — submission → `LogWritten`, the barrier the client waits on.
    #[must_use]
    pub fn write_through_latency_hist(&self) -> &LogHistogram {
        &self.write_through_hist_us
    }

    /// Write-through tickets whose completion has not arrived
    /// (`0..=frames_in_flight`).
    #[must_use]
    pub fn write_through_in_flight(&self) -> usize {
        self.pending.iter().filter(|p| !p.done && p.reason == SyncReason::WriteThrough).count()
    }

    #[must_use]
    pub fn stats(&self) -> CommitStats {
        self.stats
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fs::SegmentFs;
    use crate::fs::mem::MemFile;
    use crate::lsn::SegmentId;

    /// The sealable plans, as `frame_plan` answers them.
    const PLAIN: FramePlan = FramePlan::Seal(SealPlan::Plain);
    const WRITE_THROUGH: FramePlan = FramePlan::Seal(SealPlan::WriteThrough);
    const LINKED: FramePlan = FramePlan::Seal(SealPlan::LinkedFsync);

    fn lsn(seg: u32, off: u32) -> Lsn {
        Lsn::new(SegmentId(seg), off)
    }

    fn commit() -> GroupCommit<MemFile> {
        GroupCommit::new(&census())
    }

    /// A cell's census, its serve mark taken: the ledger's window row lives
    /// on it.
    fn census() -> Rc<CapCensus> {
        let (census, serve_mark) = CapCensus::new(inf_foundation::CellId(0));
        serve_mark.take();
        census
    }

    /// Queues a frame of `len` bytes ending at `end` with the barrier
    /// `plan` chose: the plane's `note_frame_queued` with a lease no ring
    /// sealed.
    fn queue(gc: &mut GroupCommit<MemFile>, end: Lsn, len: u32, plan: SealPlan) -> FrameQueued {
        gc.note_frame_queued(end, FrameLease::for_test(len), plan, Nanos::ZERO)
    }

    /// Queues a barrier-less frame; its id.
    fn plain(gc: &mut GroupCommit<MemFile>, end: Lsn, len: u32) -> FrameId {
        queue(gc, end, len, SealPlan::Plain).id
    }

    /// Queues a frame with a linked fdatasync; its ticket.
    fn linked(gc: &mut GroupCommit<MemFile>, end: Lsn, len: u32) -> FsyncTicket {
        ticket(queue(gc, end, len, SealPlan::LinkedFsync))
    }

    /// Queues a write-through frame; its ticket.
    fn through(gc: &mut GroupCommit<MemFile>, end: Lsn, len: u32) -> FsyncTicket {
        ticket(queue(gc, end, len, SealPlan::WriteThrough))
    }

    /// The ticket a frame queued with a barrier carries.
    fn ticket(queued: FrameQueued) -> FsyncTicket {
        match queued.barrier {
            FrameBarrier::Linked(ticket) | FrameBarrier::WriteThrough(ticket) => ticket,
            FrameBarrier::None => panic!("a plain frame carries no ticket"),
        }
    }

    /// Frame `id` landed: the plane's `note_frame_written`, its lease and
    /// barrier dropped (the ledger's tests settle tickets themselves).
    fn write(gc: &mut GroupCommit<MemFile>, id: FrameId) -> FrameBarrier {
        gc.note_frame_written(id).barrier
    }

    /// One late plain write at the front with barrier-less frames landing
    /// behind it (the `m2-mode-transition` seed `0x7a4e01cb` shape): the
    /// queue grows past `MAX_FRAMES_IN_FLIGHT` while the in-flight count
    /// never exceeds the ring's K — the ledger keeps them — **up to the
    /// reorder window**, where the plan holds the next frame (ADR-0087
    /// D2 as amended) whether or not a sync is due. The front landing
    /// advances the prefix past all of them at once and reopens the
    /// window.
    #[test]
    fn late_front_write_fills_the_reorder_window_then_the_plan_waits() {
        let mut gc = commit();
        let window = REORDER_WINDOW_FRAMES;
        assert!(window > u32::from(MAX_FRAMES_IN_FLIGHT), "the window admits a full pipeline");
        let mut ids = Vec::new();
        for i in 1..=window {
            gc.note_staged(FsyncClass::Everysec);
            assert_eq!(gc.frame_plan(false, false), PLAIN, "frame {i}");
            ids.push(plain(&mut gc, lsn(0, i * 64), 64));
            // Every frame but the first lands at once: ≤ 2 in flight.
            if i > 1 {
                write(&mut gc, ids[i as usize - 1]);
            }
            assert!(gc.frames_unwritten() <= 1);
            assert_eq!(gc.frames_behind_prefix(), i as usize);
            assert_eq!(gc.written_up_to, None, "the prefix waits for the front");
        }
        // The window is full: no barrier question is asked — plain,
        // write-through-eligible, or sync-due frames all wait.
        let reorder = FramePlan::Wait(Hold::ReorderWindow);
        assert_eq!(gc.frame_plan(false, false), reorder);
        gc.note_staged(FsyncClass::Always);
        assert_eq!(gc.frame_plan(true, false), reorder);
        assert_eq!(gc.frame_plan(true, true), reorder, "even ahead of a seal");
        // The front lands: the prefix jumps past every frame, the window
        // reopens, and the due barrier is planned as before.
        write(&mut gc, ids[0]);
        assert_eq!(gc.frames_behind_prefix(), 0);
        assert_eq!(gc.frames_unwritten(), 0);
        assert_eq!(gc.written_up_to, Some(lsn(0, window * 64)));
        assert_eq!(gc.frame_plan(false, false), LINKED);
    }

    /// ADR-0013 D3 as amended: a standalone issued while a barrier-less
    /// frame is still in flight covers the written prefix only — and the
    /// due **survives** it, so the in-flight frame is covered within the
    /// tick (a linked sync on the next frame, or another standalone once
    /// it lands) instead of waiting for the next tick.
    #[test]
    fn everysec_due_survives_a_standalone_that_leaves_a_frame_in_flight() {
        let mut gc = commit();
        gc.note_staged(FsyncClass::Everysec);
        let a = plain(&mut gc, lsn(0, 64), 64);
        gc.note_staged(FsyncClass::Everysec);
        let b = plain(&mut gc, lsn(0, 128), 64);
        write(&mut gc, a);
        // The tick fires with B in flight: the standalone covers A only.
        gc.owe_through_now(SyncAsker::Tick);
        assert!(gc.standalone_fsync_due());
        let t1 = gc.register_standalone_fsync(Nanos::ZERO);
        assert!(gc.sync_due(), "B's bytes are queued outside the coverage — the due stays");
        assert!(!gc.standalone_fsync_due(), "nothing new written: no second standalone yet");
        assert_eq!(
            gc.frame_plan(false, false),
            FramePlan::Wait(Hold::Barrier),
            "a next frame drains first"
        );
        assert_eq!(gc.on_fsync_complete(t1, Nanos::ZERO), Some(lsn(0, 64)));
        // B lands: the due is still owed and now coverable.
        write(&mut gc, b);
        assert!(gc.standalone_fsync_due());
        let t2 = gc.register_standalone_fsync(Nanos::ZERO);
        assert!(!gc.sync_due(), "everything queued is inside the coverage");
        assert_eq!(gc.on_fsync_complete(t2, Nanos::ZERO), Some(lsn(0, 128)));
        assert_eq!(gc.frame_plan(false, false), PLAIN);
    }

    /// Queueing into a full window is a plane bug, release-asserted.
    #[test]
    #[should_panic(expected = "full reorder window")]
    fn queueing_into_a_full_reorder_window_panics() {
        let mut gc = commit();
        let window = REORDER_WINDOW_FRAMES;
        let mut ids = Vec::new();
        for i in 1..=window {
            ids.push(plain(&mut gc, lsn(0, i * 64), 64));
            if i > 1 {
                write(&mut gc, ids[i as usize - 1]);
            }
        }
        plain(&mut gc, lsn(0, (window + 1) * 64), 64);
    }

    /// Completion routing is ordinal arithmetic: the window's last frame
    /// is found without a scan, an already-popped id is refused.
    #[test]
    #[should_panic(expected = "already written")]
    fn written_for_a_popped_frame_panics() {
        let mut gc = commit();
        let a = plain(&mut gc, lsn(0, 64), 64);
        let _b = plain(&mut gc, lsn(0, 128), 64);
        write(&mut gc, a);
        write(&mut gc, a);
    }

    /// One call queues a frame with the barrier its plan chose (ADR-0197
    /// D2): per sealable arm, the barrier the call returns is the one its
    /// ledger entry carries, at the reason and the coverage of the frame's
    /// own end, and the one the frame's `LogWritten` hands back. A plain
    /// frame registers nothing.
    #[test]
    fn each_sealable_plan_queues_its_frame_with_its_barrier() {
        for (plan, reason) in [
            (SealPlan::Plain, None),
            (SealPlan::LinkedFsync, Some(SyncReason::Linked)),
            (SealPlan::WriteThrough, Some(SyncReason::WriteThrough)),
        ] {
            let mut gc = commit();
            gc.note_staged(FsyncClass::Always);
            let queued = queue(&mut gc, lsn(0, 4096), 4096, plan);
            match (queued.barrier, reason) {
                (FrameBarrier::None, None) => {
                    assert_eq!(gc.pending_entries(), 0, "{plan:?}: no ledger entry");
                    assert!(gc.sync_due(), "{plan:?}: the due accumulates");
                }
                (
                    FrameBarrier::Linked(ticket) | FrameBarrier::WriteThrough(ticket),
                    Some(reason),
                ) => {
                    let entry = gc.pending.back().expect("the barrier's ledger entry");
                    assert_eq!(entry.ticket, ticket.0, "{plan:?}: the entry is the barrier's");
                    assert_eq!(entry.reason, reason, "{plan:?}");
                    assert_eq!(entry.covers.up_to(), lsn(0, 4096), "{plan:?}: the frame's own end");
                    assert_eq!(entry.covers.bytes(), 4096, "{plan:?}: the frame's end bytes");
                    assert!(!gc.sync_due(), "{plan:?}: the barrier discharges the due");
                }
                (barrier, reason) => panic!("{plan:?} answered {barrier:?} for {reason:?}"),
            }
            assert_eq!(write(&mut gc, queued.id), queued.barrier, "{plan:?}: handed back");
        }
    }

    /// A frame takes its barrier once, so a write-through frame's ticket
    /// completes at its own write and the watermark reaches the frame's
    /// end.
    #[test]
    fn a_write_through_frame_completes_at_its_write() {
        let mut gc = commit();
        gc.note_staged(FsyncClass::Always);
        let queued = queue(&mut gc, lsn(0, 4096), 4096, SealPlan::WriteThrough);
        let FrameBarrier::WriteThrough(ticket) = write(&mut gc, queued.id) else {
            panic!("a write-through frame hands back its write-through ticket");
        };
        assert_eq!(gc.on_fsync_complete(ticket, Nanos::ZERO), Some(lsn(0, 4096)));
        assert_eq!(gc.watermark(), Some(lsn(0, 4096)));
    }

    /// A linked plan over a frame still in flight: the chain's fdatasync
    /// would not cover the earlier write, a plan not made in this LOG step.
    #[test]
    #[should_panic(expected = "linked fsync with earlier frame writes still in flight")]
    fn a_linked_plan_over_a_frame_in_flight_panics() {
        let mut gc = commit();
        plain(&mut gc, lsn(0, 4096), 4096);
        gc.note_staged(FsyncClass::Always);
        linked(&mut gc, lsn(0, 8192), 4096);
    }

    /// A write-through plan past the coverage tail: the frame's base is not
    /// durable or covered, so its ticket would claim bytes it did not write.
    #[test]
    #[should_panic(expected = "write-through frame must extend the durable prefix")]
    fn a_write_through_plan_past_the_coverage_tail_panics() {
        let mut gc = commit();
        let front = plain(&mut gc, lsn(0, 4096), 4096);
        write(&mut gc, front);
        gc.note_staged(FsyncClass::Always);
        through(&mut gc, lsn(0, 8192), 4096);
    }

    /// `LogWritten` for the oldest frame still unwritten — the K = 1
    /// completion order every pre-S35 test assumed. Ids are ordinals
    /// from 1, so the oldest unwritten one is derivable from the counters.
    fn write_oldest(gc: &mut GroupCommit<MemFile>) {
        let oldest = gc.stats().frames_queued - gc.frames_unwritten() as u64 + 1;
        write(gc, FrameId(oldest));
    }

    #[test]
    fn always_traffic_makes_the_frame_sync() {
        let mut gc = commit();
        assert!(!gc.frame_fsync_due());
        gc.note_staged(FsyncClass::Everysec);
        assert!(!gc.frame_fsync_due(), "everysec records ride the timer, not per-frame syncs");
        gc.note_staged(FsyncClass::Always);
        assert!(gc.frame_fsync_due());
        linked(&mut gc, lsn(0, 100), 100);
        assert!(!gc.frame_fsync_due(), "one linked sync covers everything due this iteration");
    }

    #[test]
    fn watermark_advances_only_on_completion_and_by_done_prefix() {
        // Two linked syncs in flight: the measured bound-2 arm (at bound 1
        // the second registration is refused — batch 43).
        let mut gc: GroupCommit<MemFile> = GroupCommit::with_flush_bound(2, &census());
        let t1 = linked(&mut gc, lsn(0, 100), 100);
        write_oldest(&mut gc);
        gc.note_staged(FsyncClass::Always);
        let t2 = linked(&mut gc, lsn(0, 200), 100);
        write_oldest(&mut gc);
        assert_eq!(gc.watermark(), None);
        // Out-of-order completion: t2 first — no advance (t1 still pending).
        assert_eq!(gc.on_fsync_complete(t2, Nanos::from_micros(50)), None);
        assert_eq!(gc.watermark(), None);
        // t1 completes: the prefix drains through both entries.
        assert_eq!(gc.on_fsync_complete(t1, Nanos::from_micros(80)), Some(lsn(0, 200)));
        assert_eq!(gc.watermark(), Some(lsn(0, 200)));
        assert_eq!(gc.pending_log_bytes(), 0);
        assert_eq!(gc.fsync_latency_hist().count(), 2);
    }

    #[test]
    fn linked_fsync_latency_rebases_at_write_completion() {
        // ADR-0083 D4 (resolves ADR-0081 D6): a linked fdatasync's SQE
        // starts only after its covering write completes (IO_LINK), so
        // its latency clock must start at `LogWritten` — measured from
        // registration it absorbs the write's full duration, which is
        // exactly how the finding's 8.39 s "fsync p99" sample was made
        // (a multi-second throttled write ahead of a millisecond sync).
        let mut gc = commit();
        gc.note_staged(FsyncClass::Always);
        let t = linked(&mut gc, lsn(0, 100), 100);
        // The covering write stalls 5 s in writeback throttling, then
        // completes; the device services the sync itself in 2 ms.
        gc.rebase_clock(t, Nanos::from_secs(5));
        write_oldest(&mut gc);
        gc.on_fsync_complete(t, Nanos::from_secs(5) + Nanos::from_millis(2));
        let p50 = gc.fsync_latency_hist().percentile(50.0);
        assert!(p50 >= 1_000, "the 2 ms sync is in the histogram: p50={p50}µs");
        assert!(p50 < 100_000, "sync service time recorded, never the 5 s chain: p50={p50}µs");
    }

    #[test]
    fn rebase_clock_ignores_completed_and_failed_tickets() {
        // A short-write resubmission chain can complete (or fail) its
        // sync before the rebasing call lands — the rebase must no-op.
        let mut gc = commit();
        gc.note_staged(FsyncClass::Always);
        let t = linked(&mut gc, lsn(0, 100), 100);
        write_oldest(&mut gc);
        gc.on_fsync_complete(t, Nanos::from_millis(3));
        gc.rebase_clock(t, Nanos::from_secs(9));
        assert_eq!(gc.fsync_latency_hist().count(), 1, "completed ticket stays completed");
    }

    /// F-L01-01 (review of 2026-08-30): the tick's promise is every
    /// record staged before it. A record acked at apply and still in the
    /// staging builder (a held frame — fill, group hold, extent barrier)
    /// leaves the ledger byte-clean, and the tick must not count itself
    /// idle over it: the held frame carries the barrier when it seals.
    #[test]
    fn everysec_tick_is_not_idle_while_records_are_staged() {
        let mut gc = commit();
        gc.note_staged(FsyncClass::Everysec);
        gc.owe_through_now(SyncAsker::Tick);
        assert_eq!(gc.stats().idle_ticks, 0, "a tick over staged records is not idle");
        assert_eq!(gc.stats().covered_ticks, 0, "a staged record is owed: the tick is not covered");
        assert!(gc.sync_due(), "the staged record's due survives the tick");
        assert!(!gc.standalone_fsync_due(), "nothing written: the frame carries it");
        assert_eq!(gc.frame_plan(false, false), LINKED);
        let queued = queue(&mut gc, lsn(0, 64), 64, SealPlan::LinkedFsync);
        let (a, t) = (queued.id, ticket(queued));
        write(&mut gc, a);
        assert_eq!(gc.on_fsync_complete(t, Nanos::ZERO), Some(lsn(0, 64)));
        // The seal drained the builder: a clean tick is idle again.
        gc.owe_through_now(SyncAsker::Tick);
        assert_eq!(gc.stats().idle_ticks, 1);
        assert!(!gc.sync_due());
    }

    /// ADR-0199 D2.2: a tick, or the stop's final-sync request (the same
    /// rule), over a standalone fdatasync that already covers every queued
    /// byte owes nothing. A due kept for it would outlive the standalone on
    /// a quiet cell, where no frame comes to carry it, and a graceful stop's
    /// `quiescent()` would never hold.
    #[test]
    fn a_tick_over_a_covering_standalone_owes_nothing() {
        let mut gc = commit();
        plain(&mut gc, lsn(0, 100), 100);
        write_oldest(&mut gc);
        gc.owe_through_now(SyncAsker::Tick);
        let t = gc.register_standalone_fsync(Nanos::ZERO);
        assert!(!gc.sync_due(), "the standalone discharged the tick's due");
        gc.owe_through_now(SyncAsker::Tick);
        assert_eq!(gc.stats().covered_ticks, 1);
        assert!(!gc.sync_due(), "a due with nothing to cover outlives every barrier");
        gc.on_fsync_complete(t, Nanos::ZERO);
        assert_eq!(gc.pending_log_bytes(), 0, "everything queued is durable");
        assert_eq!(gc.pending_fsyncs(), 0);
        assert!(gc.drained());
        assert!(!gc.standalone_fsync_due(), "nothing written past the watermark");
        gc.owe_through_now(SyncAsker::Tick);
        assert!(!gc.sync_due(), "a clean tick owes nothing");
        assert_eq!(gc.stats().idle_ticks, 1);
    }

    /// The tick, the stop and a footer ask by one rule and are counted apart:
    /// over a clean ledger and over a covered one, the stop's and the footer's
    /// asks move neither of the tick's counts.
    #[test]
    fn each_asker_is_counted_apart() {
        let mut gc = commit();
        gc.owe_through_now(SyncAsker::Stop);
        gc.owe_through_now(SyncAsker::Footer);
        assert_eq!(gc.stats().idle_ticks, 0, "an idle tick that was none");
        gc.owe_through_now(SyncAsker::Tick);
        assert_eq!(gc.stats().idle_ticks, 1);
        plain(&mut gc, lsn(0, 100), 100);
        write_oldest(&mut gc);
        gc.owe_through_now(SyncAsker::Tick);
        let t = gc.register_standalone_fsync(Nanos::ZERO);
        gc.owe_through_now(SyncAsker::Stop);
        gc.owe_through_now(SyncAsker::Footer);
        assert_eq!(gc.stats().covered_ticks, 0, "a covered tick that was none");
        gc.owe_through_now(SyncAsker::Tick);
        assert_eq!(gc.stats().covered_ticks, 1);
        assert_eq!((gc.stats().stop_syncs_asked, gc.stats().footer_syncs_asked), (2, 2));
        gc.on_fsync_complete(t, Nanos::ZERO);
    }

    /// ADR-0199 D2.2: the same over a frame's own linked fdatasync.
    #[test]
    fn a_tick_over_a_covering_linked_sync_owes_nothing() {
        let mut gc = commit();
        gc.note_staged(FsyncClass::Everysec);
        gc.owe_through_now(SyncAsker::Tick);
        assert_eq!(gc.frame_plan(false, false), LINKED);
        let queued = queue(&mut gc, lsn(0, 64), 64, SealPlan::LinkedFsync);
        let (a, t) = (queued.id, ticket(queued));
        assert!(!gc.sync_due(), "the linked sync discharged the due");
        gc.owe_through_now(SyncAsker::Tick);
        assert_eq!(gc.stats().covered_ticks, 1);
        write(&mut gc, a);
        assert_eq!(gc.on_fsync_complete(t, Nanos::ZERO), Some(lsn(0, 64)));
        assert_eq!(gc.pending_log_bytes(), 0, "everything queued is durable");
        assert!(!gc.standalone_fsync_due(), "nothing written past the watermark");
        assert!(!gc.sync_due(), "a due with nothing to cover outlives every barrier");
    }

    /// ADR-0199 D2.2: the same over a write-through ticket in flight.
    #[test]
    fn a_tick_over_a_covering_write_through_ticket_owes_nothing() {
        let mut gc = commit();
        gc.note_staged(FsyncClass::Always);
        let queued = queue(&mut gc, lsn(0, 4096), 4096, SealPlan::WriteThrough);
        assert!(!gc.sync_due(), "the write-through ticket discharged the due");
        gc.owe_through_now(SyncAsker::Tick);
        assert_eq!(gc.stats().covered_ticks, 1);
        let FrameBarrier::WriteThrough(t) = write(&mut gc, queued.id) else {
            panic!("a write-through frame carries its ticket");
        };
        assert_eq!(gc.on_fsync_complete(t, Nanos::ZERO), Some(lsn(0, 4096)));
        assert_eq!(gc.pending_log_bytes(), 0, "everything queued is durable");
        assert!(!gc.sync_due(), "a due with nothing to cover outlives every barrier");
    }

    /// `due()` names a due exactly while `sync_due()` holds, by its values:
    /// a staged `always` record's owing, a tick's target over bytes no entry
    /// covers, a standalone that covers them, and a tick's owing over a
    /// staged `everysec` record.
    #[test]
    fn due_names_the_target_the_tail_and_the_owing_exactly_while_owed() {
        let mut gc = commit();
        let named = |gc: &GroupCommit<MemFile>| {
            assert_eq!(gc.due().is_some(), gc.sync_due(), "due() is the due");
            gc.due()
        };
        assert_eq!(named(&gc), None, "nothing owed at birth");
        gc.note_staged(FsyncClass::Always);
        let owing = Due { through_bytes: 0, covered_bytes: 0, frame_owes: true };
        assert_eq!(named(&gc), Some(owing), "an always record's frame owes");
        // A plain frame (the FLUSH slot busy at its plan) takes the record
        // and the due extends over it.
        let id = plain(&mut gc, lsn(0, 100), 100);
        let extended = Due { through_bytes: 100, covered_bytes: 0, frame_owes: false };
        assert_eq!(named(&gc), Some(extended), "the due extends over the plain frame");
        write(&mut gc, id);
        let standalone = gc.register_standalone_fsync(Nanos::ZERO);
        assert_eq!(named(&gc), None, "the standalone covers the target");
        gc.note_staged(FsyncClass::Everysec);
        gc.owe_through_now(SyncAsker::Tick);
        let staged = Due { through_bytes: 100, covered_bytes: 100, frame_owes: true };
        assert_eq!(named(&gc), Some(staged), "the tick owes the staged record's frame");
        gc.on_fsync_complete(standalone, Nanos::ZERO);
        assert_eq!(named(&gc), Some(staged), "a completion changes neither value");
        let queued = queue(&mut gc, lsn(0, 164), 64, SealPlan::LinkedFsync);
        let (id, carried) = (queued.id, ticket(queued));
        assert_eq!(named(&gc), None, "the frame's linked sync covers its end");
        write(&mut gc, id);
        assert_eq!(gc.on_fsync_complete(carried, Nanos::ZERO), Some(lsn(0, 164)));
        assert_eq!(named(&gc), None, "nothing owed once it completes");
    }

    #[test]
    fn everysec_tick_is_free_when_clean_and_dedupes_against_pending() {
        let mut gc = commit();
        gc.owe_through_now(SyncAsker::Tick);
        assert!(!gc.standalone_fsync_due(), "nothing dirty: idle tick");
        assert_eq!(gc.stats().idle_ticks, 1);

        plain(&mut gc, lsn(0, 100), 100);
        write_oldest(&mut gc);
        gc.owe_through_now(SyncAsker::Tick);
        assert_eq!(gc.stats().covered_ticks, 0, "no entry covers the written frame yet");
        assert!(gc.standalone_fsync_due());
        let t = gc.register_standalone_fsync(Nanos::ZERO);
        assert!(!gc.sync_due(), "the standalone covers the tick's due");
        gc.owe_through_now(SyncAsker::Tick);
        assert!(!gc.standalone_fsync_due(), "pending sync already covers written bytes");
        assert_eq!(gc.stats().covered_ticks, 1, "the pending standalone covers every queued byte");
        assert!(!gc.sync_due(), "a tick over a covering standalone owes nothing");
        gc.on_fsync_complete(t, Nanos::ZERO);
        gc.owe_through_now(SyncAsker::Tick);
        assert!(!gc.standalone_fsync_due(), "clean again");
        assert!(!gc.sync_due(), "clean again: nothing owed");
        assert_eq!(gc.stats().idle_ticks, 2);
    }

    #[test]
    fn standalone_covers_written_not_queued() {
        let mut gc = commit();
        plain(&mut gc, lsn(0, 100), 100);
        write_oldest(&mut gc);
        // A second frame is queued but its write has not completed.
        plain(&mut gc, lsn(0, 220), 120);
        gc.owe_through_now(SyncAsker::Tick);
        assert!(gc.standalone_fsync_due());
        let t = gc.register_standalone_fsync(Nanos::ZERO);
        // The sync may not include the in-flight write: covers stops there.
        assert_eq!(gc.on_fsync_complete(t, Nanos::ZERO), Some(lsn(0, 100)));
        assert_eq!(gc.pending_log_bytes(), 120);
    }

    #[test]
    fn pipeline_bound_two_allows_a_second_linked_sync_and_no_more() {
        // M2.5-S07: at bound 2 the LOG step may link a second sync while
        // the first flushes; a third due accumulates (bounded, never a
        // queue). Completions drain in done-prefix order as ever.
        let mut gc: GroupCommit<MemFile> = GroupCommit::with_flush_bound(2, &census());
        gc.note_staged(FsyncClass::Always);
        let t1 = linked(&mut gc, lsn(0, 100), 100);
        write_oldest(&mut gc);
        gc.note_staged(FsyncClass::Always);
        assert!(gc.frame_fsync_due(), "second slot free at bound 2");
        let t2 = linked(&mut gc, lsn(0, 200), 100);
        write_oldest(&mut gc);
        gc.note_staged(FsyncClass::Always);
        assert!(!gc.frame_fsync_due(), "third due accumulates — bounded at 2");
        plain(&mut gc, lsn(0, 300), 100);
        write_oldest(&mut gc);
        assert_eq!(gc.on_fsync_complete(t1, Nanos::from_micros(10)), Some(lsn(0, 100)));
        assert!(gc.frame_fsync_due(), "slot freed at completion");
        assert_eq!(gc.on_fsync_complete(t2, Nanos::from_micros(20)), Some(lsn(0, 200)));
    }

    #[test]
    fn completion_issue_fires_only_with_a_reserved_linked_slot() {
        // M2.5-S07 sync-at-CQE: at bound 1 the completion path never
        // issues (the ADR-0022 D3 discipline byte-for-byte); at bound 2
        // it fires when the pipeline drained AND the covering standalone
        // fully discharges the always due (every owed record written).
        let mut gc1 = commit();
        gc1.note_staged(FsyncClass::Always);
        let t = linked(&mut gc1, lsn(0, 100), 100);
        write_oldest(&mut gc1);
        gc1.note_staged(FsyncClass::Always);
        plain(&mut gc1, lsn(0, 200), 100);
        write_oldest(&mut gc1);
        gc1.on_fsync_complete(t, Nanos::from_micros(10));
        assert!(!gc1.completion_fsync_due(), "bound 1 never completion-issues");

        let mut gc2: GroupCommit<MemFile> = GroupCommit::with_flush_bound(2, &census());
        gc2.note_staged(FsyncClass::Always);
        let t1 = linked(&mut gc2, lsn(0, 100), 100);
        write_oldest(&mut gc2);
        // Dues accumulate while the pipeline is at 1-in-flight; the frame
        // carrying them is written, so the due is fully dischargeable.
        gc2.note_staged(FsyncClass::Always);
        plain(&mut gc2, lsn(0, 200), 100);
        write_oldest(&mut gc2);
        assert!(!gc2.completion_fsync_due(), "linked slot reserved while one is in flight");
        gc2.on_fsync_complete(t1, Nanos::from_micros(10));
        assert!(gc2.completion_fsync_due(), "pipeline drained: issue at the CQE");
        let c = gc2.register_completion_fsync(Nanos::from_micros(11));
        assert_eq!(gc2.stats().fsyncs_completion, 1);
        assert!(!gc2.frame_fsync_due(), "due discharged — no spurious extra sync");
        assert_eq!(gc2.on_fsync_complete(c, Nanos::from_micros(30)), Some(lsn(0, 200)));

        // An always record still in the staging ring (no frame queued
        // yet) blocks completion-issue: the standalone could not cover it.
        gc2.note_staged(FsyncClass::Always);
        assert!(!gc2.completion_fsync_due(), "unqueued always record: wait for the LOG link");
    }

    #[test]
    fn boot_barriers_fence_acks_by_ledger_order() {
        // M2.5-S01: boot-metadata barriers sit at the head of the ledger,
        // so the done-prefix rule keeps the watermark (and with it every
        // gated ack) behind them even when a data sync completes first —
        // durable honesty without a blocking boot fsync.
        let mut gc = commit();
        let b1 = gc.register_boot_barrier(lsn(0, 0), None, Nanos::ZERO);
        let b2 = gc.register_boot_barrier(lsn(0, 0), None, Nanos::ZERO);
        assert_eq!(gc.stats().fsyncs_boot_barrier, 2);
        assert!(!gc.frame_fsync_due(), "barriers count as in-flight syncs");

        gc.note_staged(FsyncClass::Always);
        plain(&mut gc, lsn(0, 100), 100);
        write_oldest(&mut gc);
        gc.owe_through_now(SyncAsker::Tick);
        assert!(!gc.standalone_fsync_due(), "dues accumulate behind the barriers");

        // Barriers drain: the deferred data sync may now issue.
        assert_eq!(gc.on_fsync_complete(b1, Nanos::from_micros(10)), Some(lsn(0, 0)));
        gc.on_fsync_complete(b2, Nanos::from_micros(12));
        assert!(gc.standalone_fsync_due(), "deferred due issues once barriers complete");
        let t = gc.register_standalone_fsync(Nanos::ZERO);
        assert_eq!(gc.on_fsync_complete(t, Nanos::from_micros(40)), Some(lsn(0, 100)));
        assert_eq!(gc.watermark(), Some(lsn(0, 100)));
    }

    #[test]
    fn boot_barrier_completion_never_covers_data() {
        // A barrier completing out of order must not advance the
        // watermark past unfsynced frames — its covers is the boot floor.
        let mut gc = commit();
        let b = gc.register_boot_barrier(lsn(0, 0), None, Nanos::ZERO);
        plain(&mut gc, lsn(0, 100), 100);
        write_oldest(&mut gc);
        gc.owe_through_now(SyncAsker::Tick);
        assert!(!gc.standalone_fsync_due(), "barrier in flight: due accumulates");
        assert_eq!(gc.on_fsync_complete(b, Nanos::from_micros(5)), Some(lsn(0, 0)));
        assert_eq!(gc.watermark(), Some(lsn(0, 0)), "frame bytes stay uncovered");
        assert_eq!(gc.pending_log_bytes(), 100);
    }

    #[test]
    fn prealloc_barrier_is_coverage_neutral() {
        // M2.5-S01: the deferred-prealloc dir barrier enters at the
        // coverage tail — completing it advances nothing on its own, and
        // a data sync registered after it is fenced behind it.
        let fs = crate::fs::mem::MemFs::new();
        fs.create_dir_all(std::path::Path::new("log")).expect("mem dir");
        let mut gc = commit();
        let dir = fs.open_dir(std::path::Path::new("log")).expect("mem dir handle");
        let t1 = linked(&mut gc, lsn(0, 100), 100);
        write_oldest(&mut gc);
        let p = gc.register_prealloc_barrier(dir, Nanos::ZERO);
        assert_eq!(gc.stats().fsyncs_prealloc_barrier, 1);

        assert_eq!(gc.on_fsync_complete(t1, Nanos::from_micros(20)), Some(lsn(0, 100)));
        // The barrier completing adds no coverage (same covers value).
        assert_eq!(gc.on_fsync_complete(p, Nanos::from_micros(30)), None);
        assert_eq!(gc.watermark(), Some(lsn(0, 100)));

        // A later data sync behind an incomplete barrier stays fenced.
        let dir2 = fs.open_dir(std::path::Path::new("log")).expect("mem dir handle");
        let p2 = gc.register_prealloc_barrier(dir2, Nanos::ZERO);
        gc.note_staged(FsyncClass::Always);
        plain(&mut gc, lsn(1, 80), 80);
        assert!(!gc.frame_fsync_due(), "barrier counts as in-flight");
        write_oldest(&mut gc);
        gc.owe_through_now(SyncAsker::Tick);
        assert!(!gc.standalone_fsync_due());
        gc.on_fsync_complete(p2, Nanos::from_micros(40));
        assert!(gc.standalone_fsync_due());
        let t2 = gc.register_standalone_fsync(Nanos::ZERO);
        assert_eq!(gc.on_fsync_complete(t2, Nanos::from_micros(60)), Some(lsn(1, 80)));
    }

    #[test]
    fn dues_accumulate_behind_the_in_flight_sync() {
        // §8.2 group commit, one durability fsync in flight per cell
        // (M2-S22): always traffic arriving while a sync is outstanding
        // must NOT issue another — it batches behind it, and the sync
        // issued at completion covers everything queued since. The
        // per-iteration-fsync shape measured ratio 16.7 / 106k w/s on a
        // 5 ms-fsync device; this test pins the discipline that fixes it.
        let mut gc = commit();
        gc.note_staged(FsyncClass::Always);
        assert!(gc.frame_fsync_due());
        let t1 = linked(&mut gc, lsn(0, 100), 100);
        write_oldest(&mut gc);

        // Ten more always-frames arrive while t1 is still in flight:
        // due stays owed but never issues.
        for i in 1..=10u32 {
            gc.note_staged(FsyncClass::Always);
            assert!(!gc.frame_fsync_due(), "no second sync while one is in flight");
            assert_eq!(gc.frame_plan(false, false), PLAIN, "the frame still flows");
            plain(&mut gc, lsn(0, 100 + i * 100), 100);
            assert!(!gc.standalone_fsync_due(), "no standalone either");
            write_oldest(&mut gc);
        }

        // t1 completes: the owed sync issues NOW and covers all ten
        // accumulated frames in one fdatasync — the batch.
        gc.on_fsync_complete(t1, Nanos::from_micros(5_000));
        assert!(gc.frame_fsync_due(), "deferred due issues at completion");
        let t2 = linked(&mut gc, lsn(0, 1200), 100);
        write_oldest(&mut gc);
        assert_eq!(
            gc.on_fsync_complete(t2, Nanos::from_micros(10_000)),
            Some(lsn(0, 1200)),
            "one sync covers the whole accumulated batch"
        );
        assert_eq!(gc.stats().fsyncs_linked, 2, "12 frames, 2 fsyncs — not 12");
    }

    #[test]
    fn write_through_completes_at_log_written_and_skips_the_pipeline_bound() {
        // ADR-0086 D5: a write-through ticket is a ledger entry like any
        // other (done-prefix, monotone coverage) but does not occupy a
        // sync-pipeline slot — a seal FLUSH in flight never defers it.
        let mut gc = commit();
        let fs = crate::fs::mem::MemFs::new();
        fs.create_dir_all(std::path::Path::new("log")).expect("mem dir");
        let dir = fs.open_dir(std::path::Path::new("log")).expect("mem dir handle");
        let barrier = gc.register_prealloc_barrier(dir, Nanos::ZERO);
        gc.note_staged(FsyncClass::Always);
        assert!(!gc.frame_fsync_due(), "the FLUSH class is bounded behind the barrier");
        assert!(gc.write_through_due(), "the write-through class is not");
        assert_eq!(gc.frame_plan(true, false), WRITE_THROUGH);
        let t = through(&mut gc, lsn(0, 4096), 4096);
        assert_eq!(gc.stats().fsyncs_write_through, 1);
        assert!(!gc.frame_fsync_due(), "the due is discharged");
        write_oldest(&mut gc);
        // The FUA frame lands first: nothing advances past the barrier.
        assert_eq!(gc.on_fsync_complete(t, Nanos::from_micros(300)), None);
        assert_eq!(gc.watermark(), None);
        assert_eq!(gc.on_fsync_complete(barrier, Nanos::from_micros(900)), Some(lsn(0, 4096)));
        assert_eq!(gc.write_through_latency_hist().count(), 1);
        assert_eq!(gc.fsync_latency_hist().count(), 2, "all-class histogram sees both");
    }

    #[test]
    fn recycled_segment_frames_are_fenced_behind_the_rename_barrier() {
        // ADR-0090 D3 as amended: the rename's dir barrier registers in
        // the MAINTAIN slice that renamed (coverage-neutral, at the
        // ledger's tail); every write-through ticket of the renamed
        // segment's frames enters behind it, so a FUA frame completing
        // first advances nothing — the ack waits for the directory entry
        // that makes the segment findable after a power cut.
        let mut gc = commit();
        let fs = crate::fs::mem::MemFs::new();
        fs.create_dir_all(std::path::Path::new("log")).expect("mem dir");
        // The active segment's last frame, durable.
        gc.note_staged(FsyncClass::Always);
        let t0 = through(&mut gc, lsn(2, 4096), 4096);
        write_oldest(&mut gc);
        assert_eq!(gc.on_fsync_complete(t0, Nanos::from_micros(300)), Some(lsn(2, 4096)));
        // MAINTAIN: seg-1 renamed to seg-3, barrier registered.
        let dir = fs.open_dir(std::path::Path::new("log")).expect("mem dir handle");
        let rename_barrier = gc.register_prealloc_barrier(dir, Nanos::ZERO);
        // LOG: rotation onto seg-3, its first frame write-through.
        gc.note_staged(FsyncClass::Always);
        assert_eq!(gc.frame_plan(true, false), WRITE_THROUGH);
        let t1 = through(&mut gc, lsn(3, 4096), 4096);
        write_oldest(&mut gc);
        // The FUA frame lands before the directory barrier: no ack.
        assert_eq!(gc.on_fsync_complete(t1, Nanos::from_micros(600)), None);
        assert_eq!(gc.watermark(), Some(lsn(2, 4096)), "nothing of seg-3 is acknowledged");
        // The barrier lands: the prefix reaches the frame, the ack may go.
        assert_eq!(
            gc.on_fsync_complete(rename_barrier, Nanos::from_micros(900)),
            Some(lsn(3, 4096))
        );
        assert_eq!(gc.watermark(), Some(lsn(3, 4096)));
    }

    #[test]
    fn write_through_in_flight_does_not_block_a_flush_class_sync() {
        // The bound counts FLUSH-class entries only: with a write-through
        // ticket outstanding, a standalone everysec sync may still issue.
        let mut gc = commit();
        gc.note_staged(FsyncClass::Always);
        let t = through(&mut gc, lsn(0, 4096), 4096);
        assert_eq!(gc.write_through_in_flight(), 1);
        write_oldest(&mut gc);
        gc.owe_through_now(SyncAsker::Tick);
        // Everything written is already promised by the write-through
        // ticket (covers == written): the tick is deduped, not blocked.
        assert!(!gc.standalone_fsync_due());
        gc.on_fsync_complete(t, Nanos::from_micros(300));
        assert_eq!(gc.write_through_in_flight(), 0);
    }

    #[test]
    fn write_through_requires_the_durable_prefix() {
        // The prefix rule (ADR-0086 D5, found by the sweep): an everysec-
        // only frame written with no barrier sits un-covered; the next
        // always frame must take the FLUSH-class linked fsync (which
        // covers the gap), never a write-through that would claim it.
        let mut gc = commit();
        gc.note_staged(FsyncClass::Everysec);
        assert!(!gc.write_through_due(), "no sync due");
        plain(&mut gc, lsn(0, 4096), 4096);
        write_oldest(&mut gc);
        gc.note_staged(FsyncClass::Always);
        assert!(!gc.write_through_due(), "un-covered bytes below the frame: FLUSH class");
        assert!(gc.frame_fsync_due());
        assert_eq!(gc.frame_plan(true, false), LINKED);
        let t = linked(&mut gc, lsn(0, 8192), 4096);
        write_oldest(&mut gc);
        assert_eq!(gc.on_fsync_complete(t, Nanos::from_micros(900)), Some(lsn(0, 8192)));
        // Durable prefix restored: the next always frame is write-through.
        gc.note_staged(FsyncClass::Always);
        assert!(gc.write_through_due());
        let w = through(&mut gc, lsn(0, 12288), 4096);
        write_oldest(&mut gc);
        assert_eq!(gc.on_fsync_complete(w, Nanos::from_micros(300)), Some(lsn(0, 12288)));
        // A pending FLUSH entry covering the gap also satisfies the rule.
        gc.note_staged(FsyncClass::Everysec);
        plain(&mut gc, lsn(0, 16384), 4096);
        write_oldest(&mut gc);
        gc.owe_through_now(SyncAsker::Tick);
        assert!(gc.standalone_fsync_due());
        let s = gc.register_standalone_fsync(Nanos::ZERO);
        gc.note_staged(FsyncClass::Always);
        assert!(gc.write_through_due(), "the standalone in flight covers the gap");
        let w2 = through(&mut gc, lsn(0, 20480), 4096);
        write_oldest(&mut gc);
        assert_eq!(gc.on_fsync_complete(w2, Nanos::from_micros(300)), None, "prefix holds");
        assert_eq!(gc.on_fsync_complete(s, Nanos::from_micros(900)), Some(lsn(0, 20480)));
    }

    #[test]
    fn k_write_through_frames_in_flight_ack_only_on_the_prefix() {
        // ADR-0087 D3/D7: every frame of a pure-always run on a pre-zeroed
        // Direct segment goes write-through while its predecessors are
        // still in flight (their pending tickets are the coverage the
        // prefix rule asks for); a later frame landing first advances
        // nothing; the prefix drains as its predecessors land.
        let mut gc = commit();
        let mut tickets = Vec::new();
        let mut ids = Vec::new();
        for i in 1..=3u32 {
            gc.note_staged(FsyncClass::Always);
            assert_eq!(gc.frame_plan(true, false), WRITE_THROUGH, "frame {i}");
            let queued = queue(&mut gc, lsn(0, i * 4096), 4096, SealPlan::WriteThrough);
            ids.push(queued.id);
            tickets.push(ticket(queued));
        }
        assert_eq!(gc.write_through_in_flight(), 3);
        assert_eq!(gc.frames_unwritten(), 3);
        // Frame 3 lands first: written prefix and watermark stay put.
        write(&mut gc, ids[2]);
        assert_eq!(gc.on_fsync_complete(tickets[2], Nanos::from_micros(300)), None);
        assert_eq!(gc.watermark(), None);
        assert!(!gc.drained());
        // Frame 1 lands: the prefix advances to frame 1's end only.
        write(&mut gc, ids[0]);
        assert_eq!(gc.on_fsync_complete(tickets[0], Nanos::from_micros(310)), Some(lsn(0, 4096)));
        // Frame 2 lands: the done prefix runs through frame 3.
        write(&mut gc, ids[1]);
        assert_eq!(gc.on_fsync_complete(tickets[1], Nanos::from_micros(320)), Some(lsn(0, 12288)));
        assert!(gc.drained());
        assert_eq!(gc.stats().fsyncs_write_through, 3, "K frames, K barriers");
    }

    /// Batch 44 (ADR-0087 D2 third amendment): behind a wedged FLUSH-class
    /// front the ledger mints at most `WRITE_THROUGH_WINDOW_ENTRIES`
    /// write-through tickets; the next due frame seals `Plain` and its due
    /// accumulates until the front folds. Pre-fix every frame took a
    /// ticket — `pending` grew by one per frame for the whole wedge.
    #[test]
    fn write_through_tickets_behind_a_wedged_front_are_bounded() {
        let fs = crate::fs::mem::MemFs::new();
        fs.create_dir_all(std::path::Path::new("log")).expect("mem dir");
        let mut gc = commit();
        // The wedged front: a coverage-neutral dir barrier that never lands.
        let dir = fs.open_dir(std::path::Path::new("log")).expect("mem dir handle");
        let wedge = gc.register_prealloc_barrier(dir, Nanos::ZERO);
        let window = WRITE_THROUGH_WINDOW_ENTRIES;
        let mut tickets = Vec::new();
        for i in 1..=window {
            gc.note_staged(FsyncClass::Always);
            assert_eq!(gc.frame_plan(true, false), WRITE_THROUGH, "frame {i}");
            tickets.push(through(&mut gc, lsn(0, i * 4096), 4096));
            write_oldest(&mut gc);
            assert_eq!(gc.on_fsync_complete(tickets[i as usize - 1], Nanos::from_micros(40)), None);
        }
        assert!(!gc.class_has_room(LedgerClass::WriteThrough));
        assert_eq!(gc.write_through_entries(), WRITE_THROUGH_WINDOW_ENTRIES as usize);
        // The window is full: due frames flow plain, the ledger stays bounded.
        for i in window + 1..=3 * window {
            gc.note_staged(FsyncClass::Always);
            assert_eq!(gc.frame_plan(true, false), PLAIN, "frame {i}");
            plain(&mut gc, lsn(0, i * 4096), 4096);
            write_oldest(&mut gc);
            assert!(gc.sync_due(), "the due accumulates behind the front");
            assert_eq!(gc.pending_entries(), WRITE_THROUGH_WINDOW_ENTRIES as usize + 1);
        }
        // The front folds: the prefix runs through every ticket, the
        // window reopens, and the uncovered plain frames take a linked
        // sync (the prefix rule), never a write-through.
        assert_eq!(gc.on_fsync_complete(wedge, Nanos::from_millis(5)), Some(lsn(0, window * 4096)));
        assert_eq!(gc.write_through_entries(), 0);
        assert!(!gc.write_through_due(), "plain frames below: FLUSH class covers the gap");
        assert_eq!(gc.frame_plan(true, false), LINKED);
        let t = linked(&mut gc, lsn(0, (3 * window + 1) * 4096), 4096);
        write_oldest(&mut gc);
        assert_eq!(
            gc.on_fsync_complete(t, Nanos::from_micros(900)),
            Some(lsn(0, (3 * window + 1) * 4096))
        );
        assert!(gc.drained());
    }

    /// Registering past the write-through class's budget is a plan that
    /// skipped its check: the class assertion stops it.
    #[test]
    #[should_panic(expected = "a ledger class past its budget")]
    fn write_through_into_a_full_window_panics() {
        let fs = crate::fs::mem::MemFs::new();
        fs.create_dir_all(std::path::Path::new("log")).expect("mem dir");
        let mut gc = commit();
        let dir = fs.open_dir(std::path::Path::new("log")).expect("mem dir handle");
        let _wedge = gc.register_prealloc_barrier(dir, Nanos::ZERO);
        let window = WRITE_THROUGH_WINDOW_ENTRIES;
        for i in 1..=window + 1 {
            gc.note_staged(FsyncClass::Always);
            let t = through(&mut gc, lsn(0, i * 4096), 4096);
            write_oldest(&mut gc);
            gc.on_fsync_complete(t, Nanos::from_micros(40));
        }
    }

    #[test]
    fn written_prefix_is_completion_ordered() {
        // ADR-0087 D2: `written_up_to` is what an fdatasync can cover —
        // the longest run of queued frames whose writes have completed.
        let mut gc = commit();
        let a = plain(&mut gc, lsn(0, 100), 100);
        let b = plain(&mut gc, lsn(0, 250), 150);
        let c = plain(&mut gc, lsn(0, 300), 50);
        write(&mut gc, c);
        write(&mut gc, b);
        gc.owe_through_now(SyncAsker::Tick);
        assert!(!gc.standalone_fsync_due(), "nothing is written as a prefix yet");
        write(&mut gc, a);
        assert!(gc.standalone_fsync_due());
        let t = gc.register_standalone_fsync(Nanos::ZERO);
        assert_eq!(gc.on_fsync_complete(t, Nanos::from_micros(900)), Some(lsn(0, 300)));
        assert_eq!(gc.pending_log_bytes(), 0);
    }

    #[test]
    fn a_due_frame_waits_behind_in_flight_plain_frames_then_links() {
        // ADR-0087 D3: a linked fdatasync is ordered after its own write
        // only, so while earlier barrier-less frames are in flight the due
        // frame is held (`Wait`), never sealed with no barrier (that would
        // starve the due under load). Once the pipeline drains it links.
        let mut gc = commit();
        gc.note_staged(FsyncClass::Everysec);
        assert_eq!(gc.frame_plan(false, false), PLAIN);
        let plain_frame = plain(&mut gc, lsn(0, 4096), 4096);
        gc.note_staged(FsyncClass::Always);
        assert_eq!(
            gc.frame_plan(false, false),
            FramePlan::Wait(Hold::Barrier),
            "plain frame in flight below"
        );
        assert!(!gc.frame_fsync_due());
        write(&mut gc, plain_frame);
        assert_eq!(gc.frame_plan(false, false), LINKED, "drained: link");
        let t = linked(&mut gc, lsn(0, 8192), 4096);
        write_oldest(&mut gc);
        assert_eq!(gc.on_fsync_complete(t, Nanos::from_micros(900)), Some(lsn(0, 8192)));
    }

    #[test]
    fn write_through_is_never_held_and_a_seal_ahead_restores_the_prefix() {
        // A write-through-capable frame is not held behind in-flight
        // plain frames when the prefix holds; and the first frame after a
        // rotation that follows plain frames may go write-through because
        // the seal fdatasync registered ahead of it covers them.
        let mut gc = commit();
        gc.note_staged(FsyncClass::Everysec);
        let plain_frame = plain(&mut gc, lsn(0, 4096), 4096);
        gc.note_staged(FsyncClass::Always);
        assert_eq!(
            gc.frame_plan(true, false),
            FramePlan::Wait(Hold::Barrier),
            "prefix broken, not drained"
        );
        assert_eq!(gc.frame_plan(true, true), WRITE_THROUGH, "a seal ahead covers it");
        write(&mut gc, plain_frame);
        assert_eq!(gc.frame_plan(true, false), LINKED, "drained, prefix broken");
    }

    #[test]
    fn rotation_seal_and_linked_sync_respect_the_flush_bound() {
        // F-L01-05 (batch 43): the seal fdatasync a rotation registers
        // ahead of the frame takes the FLUSH slot — at bound 1 the frame
        // seals plain and its due accumulates behind the seal (§8.2),
        // never a second FLUSH-class barrier in the same iteration.
        let mut gc = commit();
        let a = plain(&mut gc, lsn(0, 4096), 4096);
        write(&mut gc, a);
        gc.owe_through_now(SyncAsker::Tick);
        let t = gc.register_standalone_fsync(Nanos::ZERO);
        assert_eq!(gc.on_fsync_complete(t, Nanos::from_micros(500)), Some(lsn(0, 4096)));
        assert_eq!(gc.syncs_in_flight(), 0, "the ledger is empty");
        gc.note_staged(FsyncClass::Always);
        assert_eq!(gc.frame_plan(false, false), LINKED, "no seal: the slot is free");
        assert_eq!(gc.frame_plan(false, true), PLAIN, "the seal takes the only slot");
        // Write-through does not queue on the flush unit: a seal ahead
        // still lets a FUA-capable frame go write-through.
        assert_eq!(gc.frame_plan(true, true), WRITE_THROUGH);
        // Bound 2 keeps one slot for the frame behind the seal.
        let mut gc2: GroupCommit<MemFile> = GroupCommit::with_flush_bound(2, &census());
        gc2.note_staged(FsyncClass::Always);
        assert_eq!(gc2.frame_plan(false, true), LINKED);
    }

    #[test]
    fn a_discretionary_barrier_never_enters_a_full_pipeline() {
        // The registration asserts what `frame_plan` decided: a linked
        // sync registered behind a seal at bound 1 is the F-L01-05 shape.
        let mut gc = commit();
        let a = plain(&mut gc, lsn(0, 4096), 4096);
        write(&mut gc, a);
        gc.note_staged(FsyncClass::Always);
        let file = mem_file(&crate::fs::mem::MemFs::new(), "log/seg");
        let handoff = crate::segment::SealHandoff::for_test(SegmentId(0), file, 4096);
        let _seal = gc.register_seal_fsync(handoff, Nanos::ZERO);
        let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            linked(&mut gc, lsn(1, 512), 512)
        }));
        assert!(outcome.is_err(), "a second FLUSH-class barrier at bound 1 is refused");
    }

    /// A file's open handle, made at its first ask.
    fn mem_file(fs: &crate::fs::mem::MemFs, name: &str) -> MemFile {
        let path = std::path::Path::new(name);
        fs.create_dir_all(path.parent().expect("a directory")).expect("mem dir");
        fs.create_meta(path).or_else(|_| fs.open_write(path)).expect("mem handle")
    }

    /// An extent's open handle, as the blob writer hands it to the ledger.
    fn extent_file(fs: &crate::fs::mem::MemFs) -> MemFile {
        mem_file(fs, "cold/extent")
    }

    /// Registers one extent through the window; `ran` records whether the
    /// effect was run.
    fn register(
        gc: &mut GroupCommit<MemFile>,
        fs: &crate::fs::mem::MemFs,
        ran: &mut bool,
    ) -> ExtentRegistration<(), ()> {
        gc.register_extent(Nanos::ZERO, || {
            *ran = true;
            Ok((extent_file(fs), ()))
        })
    }

    /// Seventeen blob writes in one iteration: sixteen register an extent
    /// barrier each, and the seventeenth finds the window full before any
    /// effect — no extent, no file, the ledger unchanged — so at most
    /// sixteen extent files are held open (before the window, a
    /// seventeenth was held). The window's census row reads its cap and one
    /// crossing.
    #[test]
    fn seventeen_blob_writes_register_sixteen_extent_barriers() {
        let fs = crate::fs::mem::MemFs::new();
        let census = census();
        let mut gc: GroupCommit<MemFile> = GroupCommit::new(&census);
        for i in 0..16 {
            let mut ran = false;
            let registered = register(&mut gc, &fs, &mut ran);
            assert!(matches!(registered, ExtentRegistration::Registered(..)), "write {i}");
            assert!(ran);
        }
        let mut ran = false;
        assert!(matches!(register(&mut gc, &fs, &mut ran), ExtentRegistration::Full));
        assert!(!ran, "a full window runs no effect");
        assert_eq!(gc.pending_entries(), 16, "extent barriers unfolded");
        assert_eq!(gc.extent_window_len(), 16);
        let row = census.row("extent-window").expect("the window's row");
        assert_eq!((row.high_water, row.crossings), (16, 1));
    }

    /// A refused effect (the create, the write or the store failed) gives
    /// its unit back and registers nothing.
    #[test]
    fn a_refused_effect_restores_its_unit() {
        let fs = crate::fs::mem::MemFs::new();
        let mut gc = commit();
        let refused: ExtentRegistration<(), &str> =
            gc.register_extent(Nanos::ZERO, || Err("the store refused the reference"));
        assert!(matches!(refused, ExtentRegistration::Refused("the store refused the reference")));
        assert_eq!((gc.pending_entries(), gc.extent_window_len()), (0, 0));
        let mut ran = false;
        assert!(matches!(register(&mut gc, &fs, &mut ran), ExtentRegistration::Registered(..)));
        assert_eq!((gc.pending_entries(), gc.extent_window_len()), (1, 1));
    }

    /// Units return at the fold, never at a completion: a done barrier
    /// behind an undone one keeps its unit until the front folds, and the
    /// fold frees every unit it passes, in ledger order.
    #[test]
    fn window_units_return_at_the_fold_in_ledger_order() {
        let fs = crate::fs::mem::MemFs::new();
        let mut gc = commit();
        let mut tickets = Vec::new();
        for _ in 0..3 {
            let mut ran = false;
            match register(&mut gc, &fs, &mut ran) {
                ExtentRegistration::Registered(ticket, ()) => tickets.push(ticket),
                ExtentRegistration::Full | ExtentRegistration::Refused(()) => {
                    panic!("an empty window registers")
                }
            }
        }
        // MAINTAIN issues the three fdatasyncs; they complete out of order.
        gc.issue_extent_syncs(|_| {});
        gc.on_fsync_complete(tickets[1], Nanos::from_micros(5));
        assert_eq!(gc.extent_window_len(), 3, "a done barrier behind an undone one holds its unit");
        gc.on_fsync_complete(tickets[0], Nanos::from_micros(6));
        assert_eq!(gc.extent_window_len(), 1, "the fold frees both units");
        gc.on_fsync_complete(tickets[2], Nanos::from_micros(7));
        assert_eq!((gc.extent_window_len(), gc.pending_entries()), (0, 0));
    }

    /// MAINTAIN issues each extent barrier's fdatasync once: the entries
    /// registered since the last issue, oldest first.
    #[test]
    fn each_extent_sync_is_issued_once() {
        let fs = crate::fs::mem::MemFs::new();
        let mut gc = commit();
        let mut registered = Vec::new();
        for _ in 0..2 {
            let mut ran = false;
            if let ExtentRegistration::Registered(ticket, ()) = register(&mut gc, &fs, &mut ran) {
                registered.push(ticket);
            }
        }
        let mut issued = Vec::new();
        gc.issue_extent_syncs(|sync| issued.push(sync.ticket));
        assert_eq!(issued, registered);
        let mut ran = false;
        let ExtentRegistration::Registered(third, ()) = register(&mut gc, &fs, &mut ran) else {
            panic!("the window has room");
        };
        issued.clear();
        gc.issue_extent_syncs(|sync| issued.push(sync.ticket));
        assert_eq!(issued, vec![third], "only the unsent suffix");
        issued.clear();
        gc.issue_extent_syncs(|sync| issued.push(sync.ticket));
        assert!(issued.is_empty(), "nothing is issued twice");
    }

    #[test]
    fn zero_fill_barrier_is_coverage_neutral() {
        // ADR-0086 D4: the zero-fill fdatasync enters at the coverage tail
        // and fences later data syncs without advancing anything itself.
        let mut gc = commit();
        let t1 = linked(&mut gc, lsn(0, 100), 100);
        write_oldest(&mut gc);
        let z = gc.register_zero_fill_barrier(Nanos::ZERO);
        assert_eq!(gc.stats().fsyncs_zero_fill, 1);
        assert_eq!(gc.on_fsync_complete(t1, Nanos::from_micros(20)), Some(lsn(0, 100)));
        assert_eq!(gc.on_fsync_complete(z, Nanos::from_micros(30)), None);
        assert_eq!(gc.watermark(), Some(lsn(0, 100)));
    }

    #[test]
    fn failed_fsync_freezes_the_watermark() {
        let mut gc: GroupCommit<MemFile> = GroupCommit::with_flush_bound(2, &census());
        let t1 = linked(&mut gc, lsn(0, 100), 100);
        write_oldest(&mut gc);
        gc.note_staged(FsyncClass::Always);
        let t2 = linked(&mut gc, lsn(0, 200), 100);
        write_oldest(&mut gc);
        assert_eq!(gc.on_fsync_error(t1), SyncReason::Linked);
        // t2 completing can never advance past the failed t1.
        assert_eq!(gc.on_fsync_complete(t2, Nanos::ZERO), None);
        assert_eq!(gc.watermark(), None);
    }

    /// A directory handle for a barrier the tests register by hand.
    fn dir_handle(fs: &crate::fs::mem::MemFs) -> SegmentDir<MemFile> {
        fs.create_dir_all(std::path::Path::new("log")).expect("mem dir");
        fs.open_dir(std::path::Path::new("log")).expect("mem handle")
    }

    /// The rotation class registers one seal at a time: while a seal is
    /// unfolded the frame that needs the next rotation holds, whatever
    /// barrier it would carry, and a frame that does not rotate is planned
    /// as before. The seal's fold reopens the rotation.
    #[test]
    fn a_rotation_holds_until_the_previous_seal_folds() {
        let fs = crate::fs::mem::MemFs::new();
        let mut gc = commit();
        let a = plain(&mut gc, lsn(0, 4096), 4096);
        write(&mut gc, a);
        let handoff = SealHandoff::for_test(SegmentId(0), mem_file(&fs, "log/seg"), 4096);
        let seal = gc.register_seal_fsync(handoff, Nanos::ZERO);
        assert_eq!(gc.class_unfolded(LedgerClass::Seal), 1);
        let held = FramePlan::Wait(Hold::SealUnfolded);
        assert_eq!(gc.frame_plan(false, true), held, "no due: the rotation still holds");
        gc.note_staged(FsyncClass::Always);
        assert_eq!(gc.frame_plan(true, true), held, "write-through cannot carry it past");
        assert_eq!(gc.frame_plan(false, true), held);
        assert_eq!(gc.frame_plan(true, false), WRITE_THROUGH, "no rotation, no hold");
        assert_eq!(gc.frame_plan(false, false), PLAIN, "the seal takes the slot");
        // The seal completes and folds: its class is empty, the rotation goes.
        assert_eq!(gc.on_fsync_complete(seal, Nanos::from_micros(500)), Some(lsn(0, 4096)));
        assert_eq!(gc.class_unfolded(LedgerClass::Seal), 0);
        assert_eq!(gc.frame_plan(true, true), WRITE_THROUGH);
        assert_eq!(gc.frame_plan(false, true), PLAIN, "the new seal takes the slot");
    }

    /// A seal that completes behind an undone earlier entry is unfolded:
    /// the rotation waits for the fold, never for the completion alone.
    #[test]
    fn a_completed_seal_behind_an_undone_entry_still_holds_the_rotation() {
        let fs = crate::fs::mem::MemFs::new();
        let mut gc: GroupCommit<MemFile> = GroupCommit::with_flush_bound(2, &census());
        let front = gc.register_prealloc_barrier(dir_handle(&fs), Nanos::ZERO);
        let handoff = SealHandoff::for_test(SegmentId(0), mem_file(&fs, "log/seg"), 0);
        let seal = gc.register_seal_fsync(handoff, Nanos::ZERO);
        assert_eq!(gc.on_fsync_complete(seal, Nanos::ZERO), None, "behind the prealloc");
        assert_eq!(gc.frame_plan(false, true), FramePlan::Wait(Hold::SealUnfolded));
        assert_eq!(gc.on_fsync_complete(front, Nanos::ZERO), Some(lsn(0, 0)));
        assert_ne!(gc.frame_plan(false, true), FramePlan::Wait(Hold::SealUnfolded));
    }

    /// A barrier over a segment that holds no byte covers what was covered
    /// before it, whatever registers it: a life that resumed in the empty
    /// segment 3 behind data that ends at 2:0x7000 seals it empty at its first
    /// frame, and the frames behind stamp 2:0x7000 until the first of them is
    /// covered. A segment with bytes is covered to its end, and the boot's
    /// barrier over an empty log to nothing.
    #[test]
    fn a_barrier_over_an_empty_segment_moves_no_watermark() {
        let fs = crate::fs::mem::MemFs::new();
        let mut gc = commit();
        let boot = gc.register_boot_barrier(lsn(2, 0x7000), None, Nanos::ZERO);
        assert_eq!(gc.on_fsync_complete(boot, Nanos::ZERO), Some(lsn(2, 0x7000)));
        let empty = SealHandoff::for_test(SegmentId(3), mem_file(&fs, "log/seg"), 0);
        let seal = gc.register_seal_fsync(empty, Nanos::ZERO);
        gc.note_staged(FsyncClass::Always);
        assert_eq!(gc.frame_plan(true, false), WRITE_THROUGH, "the empty seal breaks no prefix");
        let first = queue(&mut gc, lsn(4, 4096), 4096, SealPlan::WriteThrough);
        assert_eq!(gc.on_fsync_complete(seal, Nanos::ZERO), None, "the watermark stands");
        assert_eq!(gc.watermark(), Some(lsn(2, 0x7000)), "the next frame's stamp");
        write(&mut gc, first.id);
        assert_eq!(gc.on_fsync_complete(ticket(first), Nanos::ZERO), Some(lsn(4, 4096)));
        let full = SealHandoff::for_test(SegmentId(4), mem_file(&fs, "log/seg"), 4096);
        let seal = gc.register_seal_fsync(full, Nanos::ZERO);
        assert_eq!(gc.on_fsync_complete(seal, Nanos::ZERO), None);
        assert_eq!(gc.watermark(), Some(lsn(4, 4096)), "a segment with bytes, to its end");

        let mut gc = commit();
        let boot = gc.register_boot_barrier(lsn(5, 0), None, Nanos::ZERO);
        assert_eq!(gc.on_fsync_complete(boot, Nanos::ZERO), Some(lsn(0, 0)), "an empty log's boot");
    }

    /// A seal registered while another is unfolded is a plan that skipped
    /// its check: the class assertion stops it before the entry exists.
    #[test]
    #[should_panic(expected = "a ledger class past its budget")]
    fn a_seal_registered_past_its_class_budget_panics() {
        let fs = crate::fs::mem::MemFs::new();
        let mut gc = commit();
        let first = SealHandoff::for_test(SegmentId(0), mem_file(&fs, "log/seg"), 0);
        let _seal = gc.register_seal_fsync(first, Nanos::ZERO);
        let second = SealHandoff::for_test(SegmentId(1), mem_file(&fs, "log/seg"), 0);
        let _past = gc.register_seal_fsync(second, Nanos::ZERO);
    }

    /// Every class at its budget at once, through the registrations the
    /// plane makes, behind one undone boot barrier at a FLUSH bound of 2:
    /// 7 boot, 1 seal, 2 prealloc, 2 zero-fill, 16 extent, 16
    /// write-through and 2 discretionary entries, 46 in all — the ledger's
    /// cap, which then admits no more. The discretionary edge: the first
    /// and second linked syncs are planned, the third is refused (`Plain`,
    /// and no standalone is due).
    #[test]
    fn every_class_fills_to_its_budget_and_the_ledger_holds_them_all() {
        let fs = crate::fs::mem::MemFs::new();
        let mut gc: GroupCommit<MemFile> = GroupCommit::with_flush_bound(2, &census());
        let floor = lsn(0, 0);
        let front = gc.register_boot_dir_barrier(floor, dir_handle(&fs), Nanos::ZERO);
        for _ in 1..LEDGER_BOOT_ENTRIES {
            let boot = gc.register_boot_dir_barrier(floor, dir_handle(&fs), Nanos::ZERO);
            assert_eq!(gc.on_fsync_complete(boot, Nanos::ZERO), None, "behind the front");
        }
        let handoff = SealHandoff::for_test(SegmentId(0), mem_file(&fs, "log/seg"), 0);
        let seal = gc.register_seal_fsync(handoff, Nanos::ZERO);
        assert_eq!(gc.on_fsync_complete(seal, Nanos::ZERO), None);
        for _ in 0..LEDGER_PREALLOC_ENTRIES {
            let prealloc = gc.register_prealloc_barrier(dir_handle(&fs), Nanos::ZERO);
            assert_eq!(gc.on_fsync_complete(prealloc, Nanos::ZERO), None);
        }
        for _ in 0..LEDGER_ZERO_FILL_ENTRIES {
            let zero_fill = gc.register_zero_fill_barrier(Nanos::ZERO);
            assert_eq!(gc.on_fsync_complete(zero_fill, Nanos::ZERO), None);
        }
        for _ in 0..EXTENT_SEAL_WINDOW_ENTRIES {
            let mut ran = false;
            let ExtentRegistration::Registered(extent, ()) = register(&mut gc, &fs, &mut ran)
            else {
                panic!("the extent window refused below its cap");
            };
            assert_eq!(gc.on_fsync_complete(extent, Nanos::ZERO), None);
        }
        gc.issue_extent_syncs(|_| {});
        let mut end = 0;
        for _ in 0..WRITE_THROUGH_WINDOW_ENTRIES {
            gc.note_staged(FsyncClass::Always);
            assert_eq!(gc.frame_plan(true, false), WRITE_THROUGH);
            end += 4096;
            let queued = queue(&mut gc, lsn(0, end), 4096, SealPlan::WriteThrough);
            let (id, ticket) = (queued.id, ticket(queued));
            assert_eq!(write(&mut gc, id), FrameBarrier::WriteThrough(ticket));
            assert_eq!(gc.on_fsync_complete(ticket, Nanos::ZERO), None);
        }
        for linked in 1..=LEDGER_DISCRETIONARY_ENTRIES {
            gc.note_staged(FsyncClass::Always);
            assert_eq!(gc.frame_plan(false, false), LINKED, "linked {linked}");
            end += 4096;
            let queued = queue(&mut gc, lsn(0, end), 4096, SealPlan::LinkedFsync);
            let (id, ticket) = (queued.id, ticket(queued));
            assert_eq!(write(&mut gc, id), FrameBarrier::Linked(ticket));
            assert_eq!(gc.on_fsync_complete(ticket, Nanos::ZERO), None);
        }
        for class in LedgerClass::ALL {
            assert_eq!(gc.class_unfolded(class), class.budget(), "{class:?} at its budget");
        }
        assert_eq!(gc.pending_entries(), FSYNC_LEDGER_ENTRIES as usize);
        // The third discretionary barrier is refused: the due accumulates.
        gc.note_staged(FsyncClass::Always);
        assert_eq!(gc.frame_plan(false, false), PLAIN, "the third linked sync");
        assert!(!gc.standalone_fsync_due(), "nor a standalone");
        assert!(!matches!(gc.pending.reserve(), Reserved::Slot(_)), "the ledger holds its cap");
        // The front folds: every class empties at once.
        assert!(gc.on_fsync_complete(front, Nanos::ZERO).is_some());
        assert_eq!(gc.pending_entries(), 0);
        for class in LedgerClass::ALL {
            assert_eq!(gc.class_unfolded(class), 0, "{class:?} folded");
        }
    }

    /// The ledger's cap admits the classes' budgets together: a holder of
    /// its `Cap` takes the 45th and the 46th entry (the budgets' sum, every
    /// class at its budget) and refuses the 47th. Under the cap-minus-one
    /// plant it refuses the 46th, by this test's own token.
    #[test]
    fn the_ledger_cap_admits_every_class_at_its_budget() {
        let plans: u32 = LedgerClass::ALL.iter().map(|class| class.budget()).sum();
        assert_eq!(plans, FSYNC_LEDGER_ENTRIES);
        let census = census();
        let mut ledger = CappedDeque::<u8, Reserve>::new(FSYNC_LEDGER, &census).expect("built");
        for entry in 1..=plans {
            let Reserved::Slot(slot) = ledger.reserve() else {
                panic!(
                    "ledger-edge-short: the ledger refused entry {entry} of the budgets' {plans}"
                );
            };
            slot.publish(0);
        }
        assert!(matches!(ledger.reserve(), Reserved::Full), "the 47th entry is refused");
    }

    /// Every reason has a class in `ALL`, and the classes' order is the
    /// counted slots' (the extent class alone has none).
    #[test]
    fn every_reason_maps_to_one_listed_class() {
        let reasons = [
            SyncReason::Linked,
            SyncReason::Seal,
            SyncReason::Standalone,
            SyncReason::Completion,
            SyncReason::BootBarrier,
            SyncReason::PreallocBarrier,
            SyncReason::ExtentSeal,
            SyncReason::WriteThrough,
            SyncReason::ZeroFill,
        ];
        for reason in reasons {
            assert!(LedgerClass::ALL.contains(&LedgerClass::of(reason)), "{reason:?}");
        }
        let counted: Vec<usize> =
            LedgerClass::ALL.iter().filter_map(|class| class.counted()).collect();
        assert_eq!(counted, (0..COUNTED_CLASSES).collect::<Vec<_>>());
    }
}
