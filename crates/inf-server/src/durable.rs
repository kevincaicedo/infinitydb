//! Per-cell durable-namespace machinery (M2-S08): the staging ring, the
//! segment rotor, the group-commit ledger, and the **seq-keyed ack gate**,
//! driven from the plane's EXECUTE/LOG/REAP/timer steps exactly per the
//! ADR-0013 D2 choreography (the `inf-log/tests/support` `DurablePlane` is
//! the reference implementation this productionizes).
//!
//! ## Why the ack gate is keyed by sequence number, not LSN
//!
//! An `always` response future must register its wait *at dispatch*, but a
//! record's LSN exists only after LOG seals the frame. Every staged record
//! therefore gets a monotone **durable seq** synchronously; frames are
//! FIFO, so seq order equals LSN order, and when the fsync watermark covers
//! a frame's exclusive-end LSN it covers every seq staged into it — the
//! gate advances to that frame's last seq. The S06 oracle ("no ack before
//! the watermark covers its LSN") holds structurally: `ack_gate` only
//! advances from `GroupCommit::on_fsync_complete`, which only fires on
//! `Synced` completions (ADR-0013 D3).

use core::num::NonZeroU32;
use std::path::PathBuf;
use std::rc::Rc;

use inf_alloc::AlignedBox;
use inf_foundation::bounded::{CapCensus, CappedDeque, Lossy, Reserve, Reserved};
use inf_foundation::limits::DEQUE_BACKING_BYTES_MAX;
use inf_foundation::time::Nanos;
use inf_foundation::{DirFd, FileOffset};
use inf_log::fs::SegmentFs;
use inf_log::{
    Due, FRAME_ALIGN, FillSource, FrameBarrier, FrameBuilder, FrameId, FramePlan, FsyncClass,
    FsyncTicket, GroupCommit, Hold, IdxSidecarMeta, LedgerClass, LogGeometry, Lsn, MutationEffect,
    NsId, RecordView, SealPlan, SealedDisposal, SegmentRotor, StagingRing, SyncAsker,
    ZERO_FILL_SLICE_BYTES, build_recycle_sentinel,
};
use inf_runtime::lines::{self, LINE_LATE};
use inf_runtime::{
    Cancelled, ClassCounters, ClassSlice, CompletionToken, DeviceBudget, DeviceModel, IoClass,
    IoOp, Issue, LoopCx, OwnerPhase, SealPace, TimerArm, TimerOwner, TokenClass, WaitList,
    WaitNodes, WatermarkGate, WatermarkSeat, WriteBarrier,
};
use inf_store::{CheckpointImage, IndexId, Keyspace, WallAnchor};

use crate::plane::DurableTimers;

use crate::ckpt::{
    CkptCell, CkptPhase, CkptStats, MAX_TRUNC_PER_SLICE_ADAPTIVE, MAX_UNLINKS_PER_SLICE,
    ManifestCell, ManifestStats, SCAN_CHUNK_ENTRIES, ckpt_token,
};
use crate::io_properties::IoProvenance;
use crate::log_bytes;

pub(crate) mod ack_class;
mod admission;
pub(crate) mod boot;
mod ckpt;
mod everysec_age;
mod extent_window;
pub(crate) mod extents;
#[cfg(inf_canary_stage_past_footer)]
mod past_footer;

pub(crate) use admission::{LOG_SPACE_ERROR, LogAdmission};
pub(crate) use ckpt::{DurableThrough, ImageEnd};
use everysec_age::EverysecAge;
pub(crate) use everysec_age::EverysecMark;
pub(crate) use extent_window::{Arrival, ExtentTurn, ExtentWaiters};
use extents::Extents;

// ---- shared data definitions (behaviour lives in the child modules) ----------

/// One open hold episode of the fill or the group policy: the instant the
/// LOG step first held the frame, and the arm of the policy's timer owner
/// at the window's deadline, so a parked loop wakes to seal the held frame
/// (the callback is the wake; the LOG step seals). The issue that ends the
/// episode cancels the arm: `Removed`, or `NotArmed` once it was delivered.
/// No episode exists without its arm (ADR-0154 D4).
#[derive(Clone, Copy, Debug)]
struct HoldEpisode {
    since: Nanos,
    arm: TimerArm,
}

/// POSIX `EIO` (this crate carries no libc dep): the errno the
/// `durable_fsync_eio` fault point injects (M2-S17).
const EIO: i32 = 5;
/// POSIX `EINVAL`: the kernel's refusal of a direct write the filesystem
/// cannot take (ADR-0088 D3 as amended) — the checkpoint's in-band
/// downgrade signal, never a fault.
const EINVAL: i32 = 22;

/// Pinned retryable reply for staging backpressure the caller cannot
/// park on. After ADR-0083 D1 (M4.5-S27) the only emitter left is the
/// doc path's exact late admission — every parkable path paces instead.
#[cfg(feature = "doc")]
pub(crate) const STAGING_BUSY_ERROR: &str = "BUSY durable log staging is full, retry";

/// Typed non-retryable refusal for a write whose staged record can never
/// fit the staging domain (M4.5-S27, ADR-0083 D2) — the up-front bound
/// check `staging.rs` demands of admission: no drain can ever admit it,
/// so parking or client retry is a livelock, never backpressure.
pub(crate) const STAGING_OVERSIZED_ERROR: &str = "ERR write exceeds durable log staging capacity";

/// Durable-path configuration one cell receives from the node assembly.
/// Absent config means a memory-only cell: durable DDL is refused with a
/// documented error and none of this module's code runs (M2-S09's zero-cost
/// branch is `Option::is_none`).
#[derive(Clone, Debug)]
pub struct DurableConfig {
    /// Node data directory; cell `k` owns `<data_dir>/shard-k/`.
    pub data_dir: PathBuf,
    /// The staging ring's and the segment rotor's configuration, checked as
    /// one pair (ADR-0221 D3): a segment holds two of the largest frame the
    /// ring can seal, the pool wait's bound and a begin marker's block, so
    /// what is staged where the log runs out of space has a segment.
    pub geometry: LogGeometry,
    /// Fuzzy-checkpoint policy (M2-S10, ADR-0221 D11, D13).
    pub ckpt: inf_log::CkptConfig,
    /// Boot-recovery stepping (M2-S15).
    pub recover: RecoverConfig,
    /// FLUSH-class durability fsyncs allowed in flight per cell (ADR-0022
    /// D3): 1 = the shipped discipline; 2 = the M2.5-S07 measured arm
    /// (no flag since ADR-0087 D5 — tests and `inf-bench` arms construct
    /// it). Never more. Write-through frames (ADR-0086 D5) are bounded by
    /// the geometry's `frames_in_flight` instead.
    pub flush_bound: u8,
    /// The device's probed write-through p50 at 4 KiB (µs) from
    /// `io-properties.toml` (ADR-0086 D7) — the `barrier_class_degraded`
    /// tripwire's reference. 0 = unknown (tripwire disarmed; the FLUSH
    /// class needs none).
    pub fua_p50_us_probed: u64,
    /// M4.5-S36 (ADR-0178 D2; ADR-0088 D2b, D6): the cell's static share of the
    /// probed device model and the frame-seal pace. `Default` = absent
    /// model = unbudgeted, unpaced — the pre-S36 behaviour byte-for-byte.
    pub device: DeviceConfig,
    /// The frame-fill policy (ADR-0277). `Default` = off, one seal a LOG
    /// step; the product default is [`FillConfig::DESIGN_POINT`]
    /// (`infinityd --fill-window-us 1000`).
    pub fill: FillConfig,
    /// M4.5-S43 (ADR-0092): the FLUSH-class group hold — a measured arm,
    /// `Default` = off (`infinityd --flush-group-window-us 0`); a due
    /// frame on a packed segment waits, bounded, for the round it just
    /// acked. Never engages on the FUA class (write-through plans).
    pub group: GroupHoldConfig,
    /// The ack gate's wakes between two LOG steps (ADR-0177 A2.1): the node's is
    /// [`crate::limits::ACK_WAKES_PER_TURN`]; a test may lower it, and its type refuses 0.
    pub ack_wakes_per_turn: NonZeroU32,
}

/// The frame-fill policy (ADR-0277). A LOG step that seals whatever
/// arrived makes a frame a turn: on an aligned (`Direct`, v3) segment its
/// last block is mostly padding, and on a packed (v2) one each frame is a
/// write of its own, whose cost is not its bytes'. So a frame that
/// **nothing waits for** is held until it reaches its layout's target
/// on-device or `window` elapses since the LOG step first saw it; the
/// window is timer-armed, so an idle park never outlives it. A frame with
/// a barrier is never held: an `always` ack waits on it, and the arm that
/// held such frames was measured and `Rejected` (ADR-0277, Rejected).
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq)]
pub struct FillConfig {
    /// Hold bound since the first LOG step that saw the pending frame.
    /// `Nanos(0)` = policy off.
    pub window: Nanos,
    /// The on-device frame length (padded) at which a held frame seals on an
    /// aligned segment.
    pub aligned_target_bytes: u32,
    /// The same on a packed segment.
    pub packed_target_bytes: u32,
}

impl FillConfig {
    /// The accepted default (ADR-0277 D2).
    pub const DESIGN_POINT: FillConfig = FillConfig {
        window: Nanos::from_micros(1_000),
        aligned_target_bytes: 64 << 10,
        packed_target_bytes: 256 << 10,
    };

    /// One target on both layouts (`--fill-target-kib`).
    #[must_use]
    pub const fn at(window: Nanos, target_bytes: u32) -> FillConfig {
        FillConfig { window, aligned_target_bytes: target_bytes, packed_target_bytes: target_bytes }
    }

    /// The policy is engaged.
    #[must_use]
    pub const fn enabled(&self) -> bool {
        self.window.0 > 0
    }

    /// The target of frames laid out as `layout`.
    #[must_use]
    pub const fn target_bytes(&self, layout: inf_log::FrameLayout) -> u32 {
        match layout {
            inf_log::FrameLayout::Aligned => self.aligned_target_bytes,
            inf_log::FrameLayout::Packed => self.packed_target_bytes,
        }
    }

    /// The pure decision (unit-pinned; the LOG step adds the timer):
    /// hold the pending frame when the policy is on, its plan is `Plain`
    /// (no barrier to carry), nothing waits for it (`awaited`: a due that
    /// waits for the flush that is out plans `Plain` too), it is below its
    /// layout's target on-device, and — once the episode's clock `since` is
    /// running — the window has not elapsed. `since == None` is the
    /// episode's first sight: the hold starts now.
    #[must_use]
    pub fn decide(
        &self,
        plan: SealPlan,
        awaited: bool,
        layout: inf_log::FrameLayout,
        frame_len: u32,
        since: Option<Nanos>,
        now: Nanos,
    ) -> FillDecision {
        if !self.enabled() || awaited || plan != SealPlan::Plain {
            return FillDecision::Seal;
        }
        if layout.padded_len(frame_len) >= self.target_bytes(layout) {
            return FillDecision::Seal;
        }
        match since {
            Some(since) if now >= since + self.window => FillDecision::Seal,
            _ => FillDecision::Hold,
        }
    }
}

/// What the fill policy says about the pending frame this LOG step.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum FillDecision {
    Seal,
    Hold,
}

/// The FLUSH-class group hold (M4.5-S43, ADR-0092 D1). At K = 1 with
/// closed-loop clients the connections split into the set whose records
/// are in the in-flight frame and the set whose records arrived during
/// its flight; the LOG step seals the second set the instant the first
/// completes — before the first set's acks have reached the clients —
/// so every record waits two barrier windows and a cell frame carries
/// half its population (v6 tri-bench, FLUSH default, 4 cells, 32 conns:
/// client p50 6.17 ms ÷ in-band fdatasync p50 3.26 ms = 1.89; ≈ 3.7
/// records per frame of ≈ 8 outstanding). A due `LinkedFsync` frame on
/// a **packed** segment with a drained pipeline — or the standalone
/// fdatasync that would cover already-written plain frames — therefore
/// holds while the round is still re-arriving: `uncovered_records <
/// round_target`, where *uncovered* is every record assigned but not
/// yet covered by a completed barrier (`last_seq − acked_seq`: the plain
/// frames written while the FLUSH slot was busy plus the staging
/// buffer) and the target is the **population** the last barrier's
/// completion revealed — the records it acked plus the records assigned
/// during its flight (campaigns A and B, 2026-08-25, ADR-0092 D1
/// amended twice: the last frame's size never holds in the steady
/// state, and `LogWritten` sees 1–2-record plain frames because the
/// FLUSH slot's busy window seals arrivals at once and covers them with
/// the *next* barrier; a trickle of one never holds) — bounded by
/// `window`, timer-armed. Write-through plans are never held: ADR-0277 records an arm that
/// held them on the FUA class (p50 ÷ barrier 1.84–1.89), and
/// the FUA class stays byte-identical. Off by default until the
/// reference-box A/B (ADR-0092 D4).
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq)]
pub struct GroupHoldConfig {
    /// Hold bound since the first LOG step that saw the pending frame.
    /// `Nanos(0)` = policy off.
    pub window: Nanos,
}

impl GroupHoldConfig {
    /// The measured arm (ADR-0092 D4): 250 µs — ≤ 8 % of the four-cell
    /// FLUSH window the v6 rows read, ≥ 2 × the client round trip.
    pub const ARM: GroupHoldConfig = GroupHoldConfig { window: Nanos::from_micros(250) };
    /// A round smaller than this is a trickle, never a round to wait for.
    pub const MIN_GROUP: u64 = 2;

    /// The policy is engaged.
    #[must_use]
    pub const fn enabled(&self) -> bool {
        self.window.0 > 0
    }

    /// The pure decision (unit-pinned; the LOG step adds the timer):
    /// hold iff the policy is on, the barrier is FLUSH-class (`plan ==
    /// LinkedFsync` — the standalone fdatasync passes the same plan), the
    /// layout is packed, the round is a group (`round_target ≥
    /// MIN_GROUP`), the round has not re-arrived (`uncovered_records <
    /// round_target`), and the window has not elapsed since `since`
    /// (`None` = the episode's first sight). `round_target` is the
    /// population the last barrier's completion measured (ADR-0092 D1
    /// as amended by campaigns A and B).
    #[must_use]
    pub fn decide(
        &self,
        plan: SealPlan,
        layout: inf_log::FrameLayout,
        uncovered_records: u64,
        round_target: u64,
        since: Option<Nanos>,
        now: Nanos,
    ) -> GroupDecision {
        if !self.enabled() || layout != inf_log::FrameLayout::Packed {
            return GroupDecision::Seal;
        }
        if plan != SealPlan::LinkedFsync || round_target < Self::MIN_GROUP {
            return GroupDecision::Seal;
        }
        if uncovered_records >= round_target {
            return GroupDecision::Seal;
        }
        match since {
            Some(since) if now >= since + self.window => GroupDecision::Seal,
            _ => GroupDecision::Hold,
        }
    }
}

/// What the group hold says about the pending frame this LOG step.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum GroupDecision {
    Seal,
    Hold,
}

/// What holds a cell's stop drain (ADR-0199 D3): the first term of
/// [`DurableCell::quiescent`] that does not hold yet, in the drain's order.
/// Integers and flags only, so a stop's timeout message prints it whole.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum DrainHold {
    /// Records staged and not yet sealed into a frame.
    Staged { records: u32 },
    /// Sealed staging buffers a frame write has not released yet.
    LeasesOut { count: u8 },
    /// Queued frames still awaiting their `LogWritten`.
    FramesUnwritten { count: usize },
    /// Registered fsyncs not yet completed.
    FsyncsPending { count: usize },
    /// Extents in the making, and directories with a sync owed or in the
    /// driver (ADR-0261 D6).
    Extents { units: u32, syncs: u32 },
    /// A barrier is owed: the ledger's due by its values.
    BarrierOwed(Due),
    /// A checkpoint is in flight.
    CheckpointOpen,
    /// A MANIFEST transition is in flight.
    ManifestOpen,
}

/// The per-cell device budget inputs (ADR-0088 D6), computed once at
/// boot from the device model and the cell count (L1: static shares).
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq)]
pub struct DeviceConfig {
    /// The cell's share of the device model (`DeviceModel::share`).
    pub model_share: DeviceModel,
    /// The cell's share of the device's concurrent barrier rate
    /// (`write_ops_per_s_4k_qd4 / cells`) — the seal pacer's refill
    /// (ADR-0088 D2b). 0 = unpaced.
    pub seal_barriers_per_s: u64,
    /// M4.5-S42 (ADR-0091 D5): where the model came from — surfaced in
    /// `INFO persistence` so a row on an unprobed node is never mistaken
    /// for the product. `Default` = absent (the dev tier).
    pub provenance: IoProvenance,
}

/// Boot-recovery stepping policy (M2-S15). The default replays flat-out
/// in large MAINTAIN steps; the throttle exists so tests can hold a node
/// in its `-LOADING` window long enough to observe it (never a
/// production tuning knob — recovery throughput is a gate, not a dial).
#[derive(Copy, Clone, Debug)]
pub struct RecoverConfig {
    /// Max checkpoint/replay bytes one MAINTAIN recovery step consumes
    /// before yielding to the loop — bounds `-LOADING` reply latency
    /// during boot (one frame/section may overshoot).
    pub step_bytes: u64,
    /// Test-only pacing: cap recovery at roughly this rate against the
    /// injected loop clock (`None` = flat out).
    pub throttle_bytes_per_sec: Option<u64>,
    /// Boot-read prefetch (M2.5-S08; ADR-0109): recovery's segment,
    /// checkpoint and audit readers ride a per-file prefetch thread that
    /// pulls the next advised window into the page cache, so cold
    /// replay's device read overlaps apply. **Boot-scoped by type**: the
    /// wrapper lives inside [`Recovery`](crate::Recovery) and never
    /// reaches the serving plane (L17-02 of the 2026-08-30 review — the
    /// wrapper used to be the plane's filesystem for the node's life).
    /// Off by default: the DST and every in-memory tier never spawn a
    /// thread; `infinityd` turns it on for a single recovering cell (the
    /// S08 A/B's regime split — N parallel recovering cells already
    /// saturate the device).
    pub boot_prefetch: bool,
}

impl Default for RecoverConfig {
    fn default() -> RecoverConfig {
        // 8 MiB ≈ single-digit-ms steps at the ≥ 1 GB/s replay gate: the
        // loop keeps answering -LOADING while paying < 0.1% step overhead.
        RecoverConfig { step_bytes: 8 << 20, throttle_bytes_per_sec: None, boot_prefetch: false }
    }
}

/// Cumulative durable counters flushed into `NodeInfo` by MAINTAIN (the
/// S21 vocabulary, born cell-local — no atomics).
#[derive(Copy, Clone, Debug, Default)]
pub struct DurableStats {
    pub records_appended: u64,
    pub acks_gated: u64,
    /// LOG steps that left the ack gate owing a wake (ADR-0177 A2.2): a storm's turns past its
    /// first, and at most one stale step a storm. Cell scope.
    pub ack_wakes_deferred: u64,
    /// Durability fsync completions that covered a record: the group-formation histogram's
    /// samples, one a covering completion. Cell scope.
    pub fsync_groups: u64,
    pub pending_log_bytes: u64,
    pub last_durable_lsn: u64,
    pub watermark_lag_lsn: u64,
    pub fsyncs_completed: u64,
    /// M2-S22: cumulative frames queued (one per LOG writev — the
    /// `log_writes_per_iter` tripwire numerator) and the staging
    /// domain's resident bytes (the L5 attribution observable).
    pub frames_queued: u64,
    pub staging_resident_bytes: u64,
    /// MANIFEST swaps + truncation (M2-S11, ADR-0221 D15, D16).
    pub manifests_published: u64,
    pub manifests_aborted: u64,
    /// M2-S21: last-window rates + fsync latency percentiles (µs).
    pub fsyncs_per_sec: u64,
    pub acks_per_sec: u64,
    pub fsync_p50_us: u64,
    pub fsync_p99_us: u64,
    pub fsync_p999_us: u64,
    /// M2.5-S07 group formation: records newly covered per
    /// durability-fsync completion (distribution percentiles).
    pub fsync_group_p50: u64,
    pub fsync_group_p99: u64,
    /// M4.5-S27 (ADR-0083 D5): the staging drain's binding variable —
    /// frame-write submit → `LogWritten` latency (µs percentiles). Under
    /// kernel writeback throttling this is what starves the staging
    /// domain; fsync latency is the correlated symptom.
    pub write_stall_p50_us: u64,
    pub write_stall_p99_us: u64,
    pub write_stall_p999_us: u64,
    /// M4.5-S27: the configured per-buffer staging capacity (the
    /// admission bound; `staging_resident_bytes` = 2 × this).
    pub staging_capacity_bytes: u64,
    /// M4.5-S27: commands currently parked on the drain waitlist, and
    /// cumulative park episodes — pacing made visible (ADR-0083 D5).
    pub admission_parked: u64,
    pub admission_parked_total: u64,
    /// M4.5-S27: per-reason durability-fsync counts (the S29 named
    /// observability gap — `CommitStats` had them, nothing exported them).
    pub fsyncs_linked: u64,
    pub fsyncs_seal: u64,
    pub fsyncs_standalone: u64,
    pub fsyncs_completion: u64,
    pub segments_truncated: u64,
    /// 1 while a checkpoint is streaming (`rdb_bgsave_in_progress`).
    pub ckpt_in_progress: u64,
    /// On-disk segments the rotor tracks (sealed + active + prealloc'd
    /// next) — the reclamation-bound observable.
    pub log_segments_live: u64,
    /// M4.5-S34 (ADR-0086): 1 while the active segment writes
    /// write-through (FUA-class) frames for due syncs, 0 under FLUSH.
    pub barrier_class_fua: u64,
    /// The configured class (M4.5-S42 follow-up, `io_class_configured`):
    /// 1 = the rotor creates `Direct` segments — what the probe/flag
    /// decided, independent of the active segment's upgrade state.
    pub io_class_configured_fua: u64,
    /// Write-through frame tickets completed (`fsyncs_fua`).
    pub fsyncs_fua: u64,
    /// Write-through barrier latency percentiles (µs) — submission →
    /// `LogWritten`, the barrier an `always` client waits on.
    pub fua_p50_us: u64,
    pub fua_p99_us: u64,
    /// v3 alignment padding sealed so far (`log_padding_bytes`) and zero
    /// bytes written to pre-zero direct segments (`zero_fill_bytes`) —
    /// the two write-amplification disclosures of the direct class.
    pub log_padding_bytes: u64,
    pub zero_fill_bytes: u64,
    /// Rotations onto a not-yet-zeroed direct segment (FLUSH-class until
    /// the next upgrade) and class-upgrade rotations.
    pub rotations_unzeroed: u64,
    pub rotations_upgrade: u64,
    /// A packed tail reopened `Buffered` under a `Direct` rotor (ADR-0086
    /// D4 as amended): the FLUSH→FUA transition on an existing log.
    pub reopened_packed_tails: u64,
    /// Tripwire (ADR-0086 D7): 1 once three consecutive everysec windows
    /// measured a write-through p50 above 3× the probed value. The device
    /// is not delivering the class it was probed for — visible, never an
    /// automatic class flip.
    pub barrier_class_degraded: u64,
    /// M4.5-S35 (ADR-0087 D5): the configured pipeline depth and the most
    /// frames observed in flight at once — a gate run proves the pipeline
    /// filled by the second, not by the first.
    pub frames_in_flight: u64,
    pub frames_in_flight_max: u64,
    /// Wait episodes: a staged frame held behind in-flight writes because
    /// its due barrier was inadmissible (`Wait(Hold::Barrier)`, ADR-0087 D3),
    /// and a staged frame held for a rotation drain (ADR-0087 D4) — the
    /// two bounded waits the pipeline introduces, counted per episode
    /// (one per held frame, not per LOG step) so they are never invisible
    /// and never inflated by the loop's iteration rate.
    pub frame_waits_barrier: u64,
    pub frame_waits_rotation: u64,
    /// A staged frame held because the ledger's reorder window is full
    /// (ADR-0087 D2 as amended): the front write is late and
    /// `REORDER_WINDOW_FRAMES` frames landed behind it. Counted per
    /// episode like the other two; a non-zero value names a wedging
    /// device, never an engine regression.
    pub frame_waits_reorder: u64,
    /// Staged frames that found no segment and could make none, once per
    /// held frame. On a legal geometry every staged frame has a segment
    /// (ADR-0221 D3), so a non-zero value is a defect.
    pub frame_waits_space: u64,
    /// The fsync ledger's holds, cell scope, once per held frame whatever
    /// held it first: a staged frame held because it needs a rotation and
    /// the previous rotation's seal has not folded (the rotation class's
    /// seal budget), and one held because the ack map is full (derived
    /// never to occur). Beside them, MAINTAIN ticks that skipped a prealloc
    /// or zero-fill barrier at its class's budget (derived never to occur).
    pub frame_waits_ledger: u64,
    pub frame_waits_ack_map: u64,
    pub ledger_prealloc_deferrals: u64,
    /// The extent-seal window (ADR-0163 D2), cell scope: frames held for an
    /// outstanding extent barrier, per episode (the window closed at the
    /// hold); blob writers' park episodes; turns that found the window full,
    /// which `len + w ≤ 16` makes 0; and the writers parked and the turns
    /// out now.
    pub frame_waits_extent: u64,
    pub extent_parks: u64,
    pub turn_refused: u64,
    pub extent_parked: u64,
    pub extent_turns_out: u64,
    /// M4.5-S39a: frames held by the fill policy (per episode), and the
    /// policy in force (`fill_window_us` 0 = off).
    pub frame_waits_fill: u64,
    pub fill_window_us: u64,
    pub fill_target_bytes: u64,
    /// M4.5-S43 (ADR-0092): the FLUSH-class group hold — episodes, the
    /// window in force (0 = off) and the adaptive target (the records
    /// the last sealed frame carried).
    pub frame_waits_group: u64,
    pub flush_group_window_us: u64,
    pub frame_records_last: u64,
    /// The round target the hold waits for (the population the cell last
    /// measured at a frame's completion, ADR-0092 D1 as amended).
    pub group_round_target: u64,
    /// M4.5-S42 (ADR-0091 D5): the device model's provenance.
    pub io_provenance: IoProvenance,
    /// Instantaneous log quiescence gauges: frames sealed and awaiting
    /// `LogWritten`, and records staged but not yet sealed. Both zero ⇒
    /// every executed durable effect has reached the file — the DST's
    /// shadow-replay oracle waits on exactly this (ADR-0087 D7).
    pub frames_in_flight_now: u64,
    pub records_staged: u64,
    /// Everysec ticks the ledger counted idle (nothing dirty, nothing
    /// staged): the DST's tick-contract oracle (F-L01-01, batch 42).
    pub everysec_idle_ticks: u64,
    /// Everysec ticks the ledger counted covered, cell scope: every queued
    /// byte already under an entry in flight, nothing staged (ADR-0199
    /// D2.2). The DST reads it as the reach of a stop over such an entry.
    pub everysec_covered_ticks: u64,
    /// Frames queued and not yet fsync-covered in the ack map, and the
    /// ledger's unfolded entries: the map is bounded by the reorder
    /// window plus the entries plus one (F-L01-03, batch 42).
    pub frames_awaiting_watermark: u64,
    pub fsync_entries: u64,
    /// Batch 44: unfolded write-through tickets — bounded at the ledger's
    /// `WRITE_THROUGH_WINDOW_ENTRIES` (ADR-0087 D2 third amendment).
    pub write_through_entries: u64,
    /// Batch 43 (F-L01-04): `hold_open` = 1 while the LOG step is holding
    /// a frame or a standalone (an episode of `frame_waits_*`); the other
    /// two = 1 while the fill / group-hold episode clock is open. A clock
    /// is set by a hold and cleared by the issue, so an open clock is a
    /// hold — the DST's hold-episode oracle.
    pub hold_open: u64,
    pub fill_hold_open: u64,
    pub group_hold_open: u64,
    /// M4.5-S36 (ADR-0088 D7): the device budget's ledger — model
    /// presence, the cell's byte shares, per-class spent bytes/ops and
    /// deferrals (`IoClass::ALL` order) — and the seal pacer's wait
    /// episodes.
    pub io_budget_model_absent: u64,
    pub io_budget_write_bytes_per_s: u64,
    pub io_budget_read_bytes_per_s: u64,
    pub io_budget: [ClassCounters; IoClass::COUNT],
    pub frame_waits_pace: u64,
    /// On-disk log frame bytes (`CommitStats::frame_bytes_queued`,
    /// surfaced — header, trailer, v3 padding included), the checkpoint
    /// domain's bytes, and the derived trigger (ADR-0088 D4/D7).
    pub log_frame_bytes: u64,
    pub ckpt_bytes_total: u64,
    pub ckpt_bytes_last: u64,
    pub ckpt_padding_bytes: u64,
    pub manifest_bytes_total: u64,
    pub ckpt_interval_bytes: u64,
    pub ckpt_records_since_begin: u64,
    /// ADR-0088 D4 as amended: the cap's replay term this cell runs
    /// (probed read row ÷ cells, or the D4 constant) and the byte cap
    /// it derives (`replay_bytes_per_s × replay_budget_s`).
    pub ckpt_replay_bytes_per_s: u64,
    pub ckpt_cap_bytes: u64,
    /// 1 when checkpoint staging runs buffered (the probed `O_DIRECT`
    /// fallback, ADR-0088 D3 as amended).
    pub ckpt_io_mode_buffered: u64,
    pub ckpt_io_mode_downgrades: u64,
    /// ADR-0117: sections sealed for the section bound (the DST's
    /// engagement witness for the in-chain resume).
    pub ckpt_bound_splits: u64,
    /// ADR-0221 D3: MAINTAIN slices that found a checkpoint due and no
    /// place for its begin marker.
    pub ckpt_begins_unplaced: u64,
    /// The checkpoints that disk pressure began (ADR-0236 A2.3).
    pub ckpt_pressure: crate::ckpt::PressureStats,
    /// Footers pushed that asked for the log's sync (ADR-0221 D2), those of
    /// attempts that then ended among them.
    pub ckpt_end_syncs: u64,
    /// Footers pushed, where the canary asks for no sync.
    #[cfg(inf_canary_ckpt_footer_owes_no_sync)]
    pub ckpt_footers: u64,
    /// Effects the canary staged past the footer of the walk they ran under.
    #[cfg(inf_canary_stage_past_footer)]
    pub effects_past_footer: u64,
    /// From a footer's push to its image's end durable, summed over the same
    /// footers; an ended attempt's, to the next footer where that comes first.
    pub ckpt_end_sync_ns_sum: u64,
    /// Swaps the gate held, and their waits, from the first MAINTAIN that finds
    /// the named image uncovered to covered (ADR-0221 D6).
    pub ckpt_gate_waits: u64,
    pub ckpt_gate_wait_ns_max: u64,
    pub ckpt_gate_wait_ns_sum: u64,
    /// Images whose `.ick` directory's barrier failed (ADR-0221 D4).
    pub manifest_abandoned: u64,
    /// ADR-0221 D3: attempts that began at an ended attempt's marker.
    pub ckpt_marker_reuses: u64,
    /// ADR-0178 D5: the longest injected-time wait of one checkpoint
    /// block on this cell's device budget over the cell's life, a
    /// pending block's age included — cell scope.
    pub ckpt_block_wait_ns_max: u64,
    /// `ceil_milli((log_frame_bytes + ckpt_bytes_total +
    /// manifest_bytes_total) / append_bytes)` — cell scope, boot life;
    /// undefined (0, with `_undefined = 1`) until the first checkpoint
    /// publishes so a log-only ratio is never read as the figure.
    /// Zero-fill is excluded and reported beside (`zero_fill_bytes`).
    pub write_amp_milli_log_checkpoint: u64,
    pub write_amp_log_checkpoint_undefined: u64,
    /// M4.5-S39b (ADR-0090 D4 as amended): every byte this cell handed
    /// the host for its durable state — log frames + zero-fill +
    /// checkpoint + MANIFEST. **Not** device traffic: journal/metadata,
    /// rename and extent work, SSD garbage collection and NAND
    /// amplification are invisible here (the S39b row samples the block
    /// device's sectors-written beside it). Cell scope, boot life.
    pub accounted_host_write_bytes: u64,
    /// `ceil_milli(accounted_host_write_bytes / append_bytes)` — the
    /// figure segment recycling is measured by (zero-fill included, which
    /// `write_amp_milli_log_checkpoint` excludes by ADR-0088 D7); 0 with
    /// `write_amp_log_checkpoint_undefined = 1` until the first
    /// checkpoint publishes, by the same rule.
    pub write_amp_milli_accounted_host: u64,
    /// Segment recycling (ADR-0090 D1/D4): next segments produced by
    /// renaming a covered pre-zeroed sealed segment; preallocs that found
    /// the pool empty (each followed by a zero-fill); pooled files that
    /// could not be reused ready (rename failed or read sparse); disk
    /// held by the pool now (`pooled × segment_bytes`).
    pub segments_recycled: u64,
    pub recycle_misses: u64,
    pub recycle_fallbacks: u64,
    pub recycle_pool_bytes: u64,
    /// Covered candidates offered to a full pool (unlinked) — a nonzero
    /// count with misses beside it says truncation comes in bursts the
    /// bound cannot hold (ADR-0090 A5), not that the pool never fills.
    pub recycle_pool_full: u64,
    /// Recycle sentinels written (ADR-0090 A15) — one per recycled take.
    pub recycle_sentinels: u64,
    /// Rotations and preallocs (MAINTAIN + inline) this boot life — the
    /// denominators the S39b row and the `m2-recycle` oracle read
    /// `segments_recycled` against.
    pub segment_rotations: u64,
    pub segment_preallocs: u64,
    /// The two MAINTAIN-cadence facts the D9 row reads beside the waits:
    /// rotations that found no next segment (a blocking prealloc on the
    /// loop) and preallocs refused for space.
    pub segment_inline_preallocs: u64,
    pub segment_prealloc_failures: u64,
    /// The pool wait (ADR-0090 D9): waits begun, fed before the bound,
    /// expired into a fresh prealloc, and how deep into the active
    /// segment the latest-ending wait ran.
    pub recycle_waits_started: u64,
    pub recycle_waits_satisfied: u64,
    pub recycle_waits_expired: u64,
    pub recycle_wait_active_bytes_max: u64,
    /// The worst frame-write submit → `LogWritten` latency (µs) — the
    /// `m2-device-budget` foreground-bound oracle's input (ADR-0088 D8);
    /// percentiles under-read a bound violation rarer than 1/1000.
    pub write_stall_max_us: u64,
}

/// The holds a held frame was counted for: the fsync ledger's two and the
/// wait for a segment. Each counts once per held frame, whatever held the
/// frame first: a frame that needs a rotation may wait for its drain, then
/// for the previous seal's fold, in one episode, and the episode's first
/// reason would hide the seal's.
#[derive(Copy, Clone, Debug, Default)]
struct FrameHoldsCounted {
    seal: bool,
    ack_map: bool,
    space: bool,
}

/// One point of the ack map: a queued frame's exclusive end, the last
/// durable seq it carries, and the mark of the oldest `everysec` record it
/// stands for (`None` with none; ADR-0263 D3). When the fsync watermark
/// covers `end`, every seq up to `seq` is durable. A point merges into a
/// later written point only where no unfolded ledger entry covers up to it
/// (`coalesce_ack_map`), so a merge delays no ack: the payload may coalesce.
#[derive(Copy, Clone, PartialEq, Eq, Debug)]
struct AckPoint {
    end: Lsn,
    seq: u64,
    since: Option<Nanos>,
}

impl Lossy for AckPoint {}

// The ack map's one allocation fits a deque's backing bound, so its
// construction never refuses on its layout.
const _: () = assert!(
    crate::limits::ACK_MAP_ENTRIES as usize * core::mem::size_of::<AckPoint>()
        <= DEQUE_BACKING_BYTES_MAX,
    "the ack map fits one deque allocation"
);

/// What the durable plane takes from its cell's plane once, at its build: the
/// durable roles' timer owners (ADR-0154 D4) and the seat of the cell's one
/// ack gate (ADR-0177 D5). The plane keeps both until then.
pub(crate) struct DurableOwners {
    pub(crate) timers: DurableTimers,
    pub(crate) ack_seat: WatermarkSeat,
}

/// One cell's durable plane state (plane-owned; `inf-store` never sees it).
pub(crate) struct DurableCell<F: SegmentFs> {
    pub staging: StagingRing,
    pub rotor: SegmentRotor<F>,
    pub commit: GroupCommit<F::File>,
    /// Canary: the effects a walk's polls applied and did not stage.
    #[cfg(inf_canary_stage_past_footer)]
    past_footer: past_footer::PastFooter,
    /// Ack gate keyed by durable seq (see module docs).
    pub ack_gate: WatermarkGate,
    /// Wakes pump futures parked on staging backpressure (`StagingFull`)
    /// once the in-flight frame releases.
    pub drained: WaitList<()>,
    /// The extent-seal window's queue (ADR-0163 D2): who may reserve one of
    /// the ledger's extent units, in what order; opened and closed by the
    /// LOG step.
    pub extent_waiters: ExtentWaiters,
    /// The extents in the making and the directories' syncs (ADR-0261 D4).
    pub(crate) extents: Extents<F::File>,
    /// Fuzzy-checkpoint driver (M2-S10, ADR-0221 D10).
    pub ckpt: CkptCell<F>,
    /// MANIFEST + truncation driver (M2-S11, ADR-0221 D15, D16).
    pub manifest: ManifestCell<F>,
    /// The cell's zero window (ADR-0086 D4): `ZERO_FILL_SLICE_BYTES` (256
    /// KiB) of zeros, 4 KiB-aligned,
    /// never written — the source of every zero-fill `LogWrite`.
    /// Attributed to the log-staging domain.
    zero_window: AlignedBox,
    /// The recycle-sentinel window (ADR-0090 A15): one block, 4 KiB-
    /// aligned, rewritten from `sentinel_builder` just before each
    /// sentinel `LogWrite` is pushed and never while one is in flight
    /// (the rotor hands out one fill slice at a time).
    sentinel_window: AlignedBox,
    sentinel_builder: FrameBuilder,
    /// The zero-fill barrier's ticket while in flight: its `Synced` makes
    /// the next segment ready.
    zero_fill_ticket: Option<FsyncTicket>,
    /// The boot's barriers, and the receipt once they have all returned.
    boot: boot::BootBarriers,
    /// Tripwire state (ADR-0086 D7): the probed reference and the number
    /// of consecutive everysec windows over 3× it.
    fua_p50_us_probed: u64,
    fua_degraded_windows: u32,
    fua_tick_count_prev: u64,
    #[cfg(inf_canary_everysec_tick_owes_every_third)]
    everysec_ticks: u64,
    fua_tick_window_sum_us: u64,
    /// Frame-write submit → `LogWritten` latency (µs) — the staging
    /// drain's binding variable (ADR-0083 D5).
    write_stall_hist: inf_foundation::LogHistogram,
    /// Cumulative admission park episodes (local pump + fabric pump).
    parked_total: u64,
    /// The two bounded waits of the frame pipeline (ADR-0087 D3/D4),
    /// counted per episode: `frame_held` is true from the first LOG step
    /// that held the staged frame until it seals.
    frame_waits_barrier: u64,
    frame_waits_rotation: u64,
    frame_waits_reorder: u64,
    /// Frames held for a segment none could make.
    frame_waits_space: u64,
    /// Frames held for an unfolded seal (the rotation class) and for a full
    /// ack map, each once per held frame (`frame_holds_counted`); MAINTAIN
    /// ticks that skipped a prealloc or zero-fill barrier at its class's
    /// budget.
    frame_waits_ledger: u64,
    frame_waits_ack_map: u64,
    ledger_prealloc_deferrals: u64,
    frame_holds_counted: FrameHoldsCounted,
    /// Frames held for an outstanding extent barrier, per episode: the
    /// holds that closed the extent-seal window.
    frame_waits_extent: u64,
    frame_held: bool,
    /// The cell's durable timer owners (ADR-0154 D4): everysec, fill hold
    /// and group hold, one each, taken from the plane at the build.
    timers: DurableTimers,
    /// M4.5-S39a: the fill policy and the hold episode it is in, opened at
    /// the first hold decision and ended at the issue.
    fill: FillConfig,
    fill_episode: Option<HoldEpisode>,
    frame_waits_fill: u64,
    /// M4.5-S43 (ADR-0092): the FLUSH-class group hold, its episode, its
    /// episodes' count, and the adaptive target — the records the last
    /// sealed frame carried.
    group: GroupHoldConfig,
    group_episode: Option<HoldEpisode>,
    frame_waits_group: u64,
    last_frame_records: u32,
    /// The population the last barrier's completion measured: the records
    /// it acked plus the records assigned during its flight (ADR-0092 D1
    /// as amended by campaigns A and B).
    group_round_target: u64,
    /// M4.5-S42 (ADR-0091 D5): the device model's provenance.
    io_provenance: IoProvenance,
    /// M4.5-S36 (ADR-0178 D2): the cell's device budget — refilled at
    /// every MAINTAIN entry from the injected clock, consulted by the
    /// background issuing sites, charged by the foreground ones.
    budget: DeviceBudget,
    /// ADR-0088 D2b: the frame-seal pacer (a due frame behind in-flight
    /// frames seals only when the device's barrier rate allows).
    seal_pace: SealPace,
    /// Whether a write-through consumer (an `always` namespace) exists on
    /// the cell this tick — the zero-fill gate (ADR-0088 D5 amended).
    write_through_wanted: bool,
    /// Last durable seq assigned (0 = none; the gate starts at 0).
    last_seq: u64,
    /// Last seq the ack gate advanced to (group-formation bookkeeping).
    acked_seq: u64,
    /// Records newly covered per durability-fsync completion (M2.5-S07):
    /// the group-formation distribution the ≥ 0.8× gate reads.
    group_hist_records: inf_foundation::LogHistogram,
    /// The ack map: frames queued but not yet durable, one point each.
    /// Written points across which no ledger coverage point lies coalesce
    /// at every `LogWritten` ([`coalesce_ack_map`]), so the map holds at
    /// most the frames behind the written prefix, one point per unfolded
    /// ledger entry, and one more — never one per frame sealed behind a
    /// stalled barrier or between two ticks. A capped deque of
    /// `ACK_MAP_ENTRIES`, whose own admission the LOG step asks.
    ack_map: CappedDeque<AckPoint, Reserve>,
    /// The age of the oldest uncovered `everysec` record (ADR-0263 D3).
    everysec_age: EverysecAge,
    write_seq: u64,
    records_appended: u64,
    acks_gated: u64,
    /// The ack gate's wakes between two LOG steps, from the config (ADR-0177 A2.1).
    ack_wakes_per_turn: NonZeroU32,
    /// What of it the turn has left: refilled at the LOG step's head alone and drawn by both
    /// calls of [`DurableCell::wake_acks`], so the gate wakes at most the budget between two
    /// LOG steps however many syncs a turn reaps (ADR-0177 A2.2).
    ack_wakes_left: usize,
    /// LOG steps that left the gate owing a wake (`DurableStats::ack_wakes_deferred`).
    ack_wakes_deferred: u64,
    /// M2-S21 windowed rates: counters snapshotted at the everysec tick;
    /// the delta is "per second" against the injected clock.
    tick_fsyncs_prev: u64,
    tick_acks_prev: u64,
    fsyncs_last_sec: u64,
    acks_last_sec: u64,
    /// §8.4: a terminal log-I/O error freezes the cell's durable plane
    /// (checked before fail-stop so tests can observe the frozen state).
    pub failed: bool,
    /// A document was refused, `-BUSY`, for the bytes of the staged frame.
    pub frame_refused: bool,
    /// What the last admission let in, of a test build.
    pub allowance: admission::Allowance,
}

impl<F: SegmentFs> DurableCell<F> {
    /// # Panics
    /// The ack map's backing refused by the allocator is the allocation
    /// fail-stop every allocation of this constructor takes; its layout is
    /// a const assertion, and the census refuses only a cap name declared
    /// with a second value or fill, which any test's first boot shows. The
    /// staging and extent-seal wait lists take the cell's `nodes`, and the
    /// ack gate is built on the seat among its `owners`.
    pub(crate) fn new(
        cfg: &DurableConfig,
        rotor: SegmentRotor<F>,
        ckpt: CkptCell<F>,
        manifest: ManifestCell<F>,
        census: &Rc<CapCensus>,
        nodes: &WaitNodes,
        owners: DurableOwners,
    ) -> DurableCell<F> {
        let DurableOwners { timers, ack_seat } = owners;
        let (geometry, flush_bound, fua_p50_us_probed, device, fill, group) =
            (cfg.geometry, cfg.flush_bound, cfg.fua_p50_us_probed, cfg.device, cfg.fill, cfg.group);
        // ADR-0031 D5/D6: frames sealed here stamp the recovery-derived
        // log life (1 on fresh logs).
        let mut staging = StagingRing::new(geometry);
        staging.set_frame_epoch(rotor.resume_epoch());
        let ack_map = CappedDeque::new(crate::limits::ACK_MAP, census)
            .unwrap_or_else(|refused| panic!("the ack map refused: {refused}"));
        // ADR-0178 D2: each background class's declared slice — its cap
        // is never below one slice. The tier class's byte slice is the
        // group bound itself (ADR-0178 T1: one const, so a group can
        // never be above the class cap whatever `MAINTAIN-SLICE` says).
        let mut slices = [ClassSlice { bytes: 0, ops: 0 }; IoClass::COUNT];
        slices[IoClass::ZeroFill.index()] =
            ClassSlice { bytes: u64::from(ZERO_FILL_SLICE_BYTES), ops: 1 };
        slices[IoClass::TierFlush.index()] = ClassSlice {
            bytes: inf_log::limits::TIER_GROUP_BYTES_MAX,
            ops: crate::tier_cell::TIER_ROUND_MAX_OPS,
        };
        slices[IoClass::Checkpoint.index()] = ClassSlice {
            bytes: inf_log::ckpt::ick_align_up(ckpt.cfg.section_bytes as usize + 16) as u64,
            ops: 1,
        };
        slices[IoClass::ColdReadMaintain.index()] =
            ClassSlice { bytes: crate::tier_cell::COLD_POOL_BUF as u64, ops: 1 };
        let budget = DeviceBudget::new(device.model_share, slices, ckpt.cfg.alpha, Nanos(0));
        let seal_pace = SealPace::new(
            device.seal_barriers_per_s,
            u32::from(staging.frames_in_flight()),
            Nanos(0),
        );
        DurableCell {
            staging,
            rotor,
            commit: GroupCommit::with_flush_bound(usize::from(flush_bound), census),
            #[cfg(inf_canary_stage_past_footer)]
            past_footer: past_footer::PastFooter::default(),
            ack_gate: WatermarkGate::build(ack_seat),
            drained: WaitList::unit(nodes),
            extent_waiters: ExtentWaiters::new(nodes),
            extents: Extents::new(),
            ckpt,
            manifest,
            zero_window: AlignedBox::new(ZERO_FILL_SLICE_BYTES as usize),
            sentinel_window: AlignedBox::new(FRAME_ALIGN as usize),
            sentinel_builder: FrameBuilder::with_capacity(FRAME_ALIGN as usize),
            zero_fill_ticket: None,
            boot: boot::BootBarriers::default(),
            fua_p50_us_probed,
            fua_degraded_windows: 0,
            fua_tick_count_prev: 0,
            #[cfg(inf_canary_everysec_tick_owes_every_third)]
            everysec_ticks: 0,
            fua_tick_window_sum_us: 0,
            write_stall_hist: inf_foundation::LogHistogram::new(),
            parked_total: 0,
            frame_waits_barrier: 0,
            frame_waits_rotation: 0,
            frame_waits_reorder: 0,
            frame_waits_space: 0,
            frame_waits_ledger: 0,
            frame_waits_ack_map: 0,
            ledger_prealloc_deferrals: 0,
            frame_holds_counted: FrameHoldsCounted::default(),
            frame_waits_extent: 0,
            frame_held: false,
            timers,
            fill,
            fill_episode: None,
            frame_waits_fill: 0,
            group,
            group_episode: None,
            frame_waits_group: 0,
            last_frame_records: 0,
            group_round_target: 0,
            io_provenance: device.provenance,
            budget,
            seal_pace,
            write_through_wanted: true,
            last_seq: 0,
            acked_seq: 0,
            group_hist_records: inf_foundation::LogHistogram::new(),
            ack_map,
            everysec_age: EverysecAge::default(),
            write_seq: 0,
            records_appended: 0,
            acks_gated: 0,
            ack_wakes_per_turn: cfg.ack_wakes_per_turn,
            ack_wakes_left: cfg.ack_wakes_per_turn.get() as usize,
            ack_wakes_deferred: 0,
            tick_fsyncs_prev: 0,
            tick_acks_prev: 0,
            fsyncs_last_sec: 0,
            acks_last_sec: 0,
            failed: false,
            frame_refused: false,
            allowance: admission::Allowance::default(),
        }
    }

    /// Current aggregate append budget and the absolute single-record
    /// ceiling. Durable document handlers use both before committing an
    /// exact planned full image (ADR-0043 D8).
    #[cfg(feature = "doc")]
    pub fn staging_limits(&self) -> (usize, usize) {
        (self.staging.remaining_capacity() as usize, self.staging.max_record_len() as usize)
    }

    /// Stage one effect. [`Self::admit`] answered `Fits` to a conservative
    /// estimate, so refusal here is an invariant violation, not
    /// backpressure. Returns the record's durable seq.
    pub fn stage(&mut self, effect: &MutationEffect<'_>, class: FsyncClass) -> u64 {
        self.allowance.take(effect);
        // Canary: an effect applied under a walk is staged past its footer.
        #[cfg(inf_canary_stage_past_footer)]
        {
            self.stage_past_footer();
            if self.hold_past_footer(effect, class) {
                return self.last_seq;
            }
        }
        self.stage_now(effect, class)
    }

    /// [`Self::stage`]'s body.
    fn stage_now(&mut self, effect: &MutationEffect<'_>, class: FsyncClass) -> u64 {
        assert!(!self.failed, "staging into a failed durable cell");
        let _at = self.staging.stage(effect).expect("admission pre-checked by admit");
        self.commit.note_staged(class);
        self.records_appended += 1;
        self.last_seq += 1;
        self.last_seq
    }

    /// Stage one tiered-namespace effect through the table's accounting
    /// funnel (M4-S26): [`inf_store::TieredTable::stage_wal`] charges the
    /// namespace's `wal_bytes` and stamps the extent reclaim epoch —
    /// exactly what a bare [`stage`](Self::stage) would silently skip.
    /// Seq and commit-ledger bookkeeping match [`stage`](Self::stage).
    pub fn stage_tiered(
        &mut self,
        table: &mut inf_store::TieredTable,
        effect: &MutationEffect<'_>,
        class: FsyncClass,
    ) -> u64 {
        assert!(!self.failed, "staging into a failed durable cell");
        self.allowance.take(effect);
        let _at =
            table.stage_wal(&mut self.staging, effect).expect("admission pre-checked by admit");
        self.commit.note_staged(class);
        self.records_appended += 1;
        self.last_seq += 1;
        self.last_seq
    }

    /// True when no checkpoint is streaming and no MANIFEST swap is
    /// pending — the tiered MAINTAIN's reconciliation signal (M4-S26):
    /// in this state a still-pinned walk or a stamped-but-uncommitted
    /// retirement can only mean the transition aborted.
    pub fn ckpt_transition_idle(&self) -> bool {
        self.ckpt_transition().is_ok()
    }

    /// `Ok` when no checkpoint or MANIFEST transition is open, else the
    /// term that holds, the checkpoint first: the one definition the stop
    /// drain and the reconciliation signal both read, so a term added
    /// here reaches both.
    fn ckpt_transition(&self) -> Result<(), DrainHold> {
        if !matches!(self.ckpt.phase, CkptPhase::Idle) {
            return Err(DrainHold::CheckpointOpen);
        }
        if !self.manifest.idle() {
            return Err(DrainHold::ManifestOpen);
        }
        Ok(())
    }

    /// Registers one gated `always` ack (counter only; the reply's pending
    /// entry carries its seq, and the pump takes `ack_gate.wait_for(seq)` when
    /// the entry is its front).
    pub fn note_gated_ack(&mut self) {
        self.acks_gated += 1;
    }

    /// MAINTAIN slice: keep the next segment preallocated (rotation stays
    /// a pointer swap — S02). The prealloc is unsynced (M2.5-S01): its
    /// log-dir fdatasync rides the driver as a coverage-neutral ledger
    /// barrier instead of blocking the reactor behind the journal. Under
    /// `Direct` the next segment is then pre-zeroed through the driver,
    /// one slice per completion, and its zero-fill barrier registered
    /// coverage-neutral (ADR-0086 D4) — never a blocking write here.
    /// `write_through_wanted` is whether any `always` namespace exists on
    /// the cell (ADR-0088 D5 amended): pre-zeroing exists to make frames
    /// write-through eligible, so a cell with no write-through consumer
    /// skips it — the next segment is taken un-zeroed (`rotations_
    /// unzeroed`, FLUSH-class seal syncs, plain `O_DIRECT` frames), and
    /// the first `always` namespace created later restarts the fill and
    /// upgrades the class at the next rotation (ADR-0086 D4's machinery).
    /// The S36 row measured the second write at 35–50 % of the device's
    /// bytes on an `everysec`-only cell.
    pub fn maintain(&mut self, cx: &mut LoopCx<'_>, write_through_wanted: bool) {
        if self.failed {
            return;
        }
        // The poll behind a footer's push, when no write came first.
        #[cfg(inf_canary_stage_past_footer)]
        self.stage_past_footer();
        // ADR-0178 D2: one refill per MAINTAIN entry, injected clock.
        self.budget.refill(cx.now);
        // ADR-0178 D5: a pending checkpoint block ages on that clock even
        // in a slice that makes no offer.
        self.ckpt.block_wait.observed(cx.now);
        self.write_through_wanted = write_through_wanted;
        self.sync_boot_run(cx);
        // The rotation class's prealloc budget, read before the file
        // exists: at the budget the prealloc skips the tick.
        if self.rotor.next_ready().is_none() && !self.commit.class_has_room(LedgerClass::Prealloc) {
            self.ledger_prealloc_deferrals += 1;
            self.zero_fill(cx);
            return;
        }
        match self.rotor.maintain_deferred(cx.now.as_millis()) {
            Ok((_report, Some(barrier))) => {
                // Fd-less tiers (MemFs) have process-KILL physics — no
                // barrier needed (completed writes survive by construction).
                if let Some(fd) = barrier.dir.dir_fd() {
                    let ticket = self.commit.register_prealloc_barrier(barrier.dir, cx.now);
                    // ledger-class barrier (ADR-0088 D7)
                    self.budget.charge(IoClass::LogFrame, 0, 1);
                    cx.push(name_sync(fd, fsync_token(ticket)));
                }
            }
            Ok((_report, None)) => {}
            // A refusal for space is no error: the rotor reports it and
            // `admit` refuses from there on (ADR-0221 D3). Any other stops
            // the node, whether or not space is also refused: a cell that
            // ran on would be closed with nothing left to reopen it.
            Err(err) => self.fail_stop("segment maintain", &err.to_string()),
        }
        self.zero_fill(cx);
    }

    /// Drive the next segment's pre-zeroing (ADR-0086 D4): issue the next
    /// zero slice when none is in flight; register and issue the barrier
    /// once every zero byte landed.
    fn zero_fill(&mut self, cx: &mut LoopCx<'_>) {
        // ADR-0088 D5: the head-start bound says "no further"; the budget
        // says "not this slice" (ADR-0178 D1). The budget is offered the
        // slice bound *before* the slice is taken — `next_zero_slice`
        // marks it in flight, and a taken-but-unissued slice is a phantom
        // the rotation waits on forever — and the unissued remainder of
        // the bound is refunded against the same grant (ADR-0178 D2).
        let bound = u64::from(ZERO_FILL_SLICE_BYTES);
        if self.write_through_wanted && self.rotor.zero_fill_pending() {
            match self.budget.offer(IoClass::ZeroFill, bound, 1) {
                Issue::NotThisSlice => {}
                Issue::Now => {
                    let Some(slice) = self.rotor.next_zero_slice(ZERO_FILL_SLICE_BYTES) else {
                        self.budget.refund(IoClass::ZeroFill, bound, 1);
                        return;
                    };
                    self.budget.refund(IoClass::ZeroFill, bound - u64::from(slice.len), 0);
                    let data = match slice.source {
                        FillSource::Zeros => log_bytes::zero_window(&self.zero_window, slice.len),
                        // ADR-0090 A15: the recycled file's one-block sentinel,
                        // built for its old id and copied into the aligned window.
                        FillSource::RecycleSentinel { old } => {
                            let image = build_recycle_sentinel(
                                &mut self.sentinel_builder,
                                old,
                                self.rotor.segment_bytes(),
                            );
                            self.sentinel_window.bytes_mut().copy_from_slice(image);
                            log_bytes::zero_window(&self.sentinel_window, slice.len)
                        }
                    };
                    cx.push(IoOp::LogWrite {
                        fd: slice.fd,
                        // A `u32` segment cursor: always addressable (ADR-0167 D2).
                        offset: FileOffset::from_u32_bytes(slice.offset),
                        data,
                        token: CompletionToken::new(TokenClass::ZeroFillWrite, 0, 0),
                        barrier: WriteBarrier::None,
                    });
                }
            }
        }
        // The rotation class's zero-fill budget, read before the barrier
        // is taken: at the budget it skips the tick.
        if self.zero_fill_ticket.is_none()
            && self.rotor.zero_fill_barrier_owed()
            && !self.commit.class_has_room(LedgerClass::ZeroFill)
        {
            self.ledger_prealloc_deferrals += 1;
            return;
        }
        if self.zero_fill_ticket.is_none()
            && let Some(fd) = self.rotor.take_zero_fill_barrier()
        {
            let ticket = self.commit.register_zero_fill_barrier(cx.now);
            self.zero_fill_ticket = Some(ticket);
            self.budget.charge(IoClass::LogFrame, 0, 1); // ledger-class barrier (ADR-0088 D7)
            cx.push(IoOp::Fdatasync { fd, token: fsync_token(ticket) });
        }
    }

    /// REAP: a zero-fill slice's `LogWritten` — advance the rotor's
    /// cursor; the next slice issues at the next MAINTAIN.
    pub fn on_zero_fill_written(&mut self) {
        self.rotor.note_zero_slice_written();
    }

    /// The LOG step (ADR-0013 D2, ADR-0087 D3/D4): seal at most one frame
    /// into one positional write carrying the barrier the ledger's plan
    /// allows, or issue a standalone fdatasync for a frameless everysec
    /// tick. Beside the pacing and policy holds, a frame waits for
    /// correctness, each such hold ending at a completion:
    /// - one write latency, when it needs a rotation while frames are in
    ///   flight, when a sync is due that neither write-through nor a
    ///   linked fdatasync may carry yet, or when the ledger's frame queue
    ///   is full behind a late front write (ADR-0087 D2 as amended);
    /// - one seal fdatasync, when it needs a rotation while the previous
    ///   rotation's seal is unfolded (`Wait(Hold::SealUnfolded)`: the
    ///   rotation class holds one seal), until that seal folds;
    /// - while the ack map is full, a hold derived never to occur (the map
    ///   holds the frame queue, the ledger and one point), until a
    ///   completion retires a point.
    ///
    /// A frame held for an extent barrier closes the extent-seal window;
    /// the step that seals the frame, or finds nothing staged, opens it
    /// and hands out its free units (ADR-0163 D2).
    ///
    /// Ahead of all of it, the step refills the ack gate's wake count and
    /// wakes the next batch of covered acks, so a storm's waits past one
    /// batch leave a turn apart whatever the frame does, the `failed` cell's
    /// among them (ADR-0177 A2.2).
    pub fn seal_log(&mut self, cx: &mut LoopCx<'_>) {
        // Ahead of every hold: a held frame's `everysec` records are answered.
        if self.commit.everysec_unqueued() {
            self.everysec_age.note_unqueued(cx.now);
        }
        self.ack_wakes_left = self.ack_wakes_per_turn.get() as usize;
        // Canary: the LOG step wakes no batch, so the acks past a sync's
        // first batch stay queued.
        #[cfg(not(inf_canary_ack_wakes_log_batch_skipped))]
        self.wake_acks();
        self.ack_wakes_deferred += u64::from(self.ack_gate.owes());
        if self.failed {
            return;
        }
        if self.staging.can_seal() {
            if self.extent_hold() {
                return;
            }
            // ADR-0088 D2b: a second frame behind in-flight ones seals at
            // the device's barrier rate; a drained cell always seals.
            if !self.staging.drained() && !self.seal_pace.take(cx.now, self.frame_held) {
                self.frame_held = true;
                return;
            }
            let frame_len = self.staging.pending_frame_len();
            // Rotation is a drain point (ADR-0087 D4): the seal fdatasync
            // covers the old segment only once every write into it has
            // completed.
            let rotation_due = self.rotor.rotation_due(frame_len);
            if rotation_due && !self.staging.drained() {
                self.frame_waits_rotation += u64::from(!self.frame_held);
                self.frame_held = true;
                return;
            }
            // The ack map's own admission: the frame's point publishes in
            // this step, so a full map holds the frame (derived never to
            // occur: the map is at most the queue, the ledger and one).
            if !self.ack_map_admits() {
                self.frame_waits_ack_map += u64::from(!self.frame_holds_counted.ack_map);
                self.frame_holds_counted.ack_map = true;
                self.frame_held = true;
                return;
            }
            // Barrier plan before any state moves (ADR-0087 D3).
            let write_through_ok = self.rotor.next_frame_write_through_ok(frame_len);
            let plan = match self.commit.frame_plan(write_through_ok, rotation_due) {
                FramePlan::Seal(plan) => plan,
                FramePlan::Wait(hold) => {
                    // Counted first: the episode counters read whether the
                    // frame was already held.
                    self.count_hold(hold);
                    self.frame_held = true;
                    return;
                }
            };
            // M4.5-S39a: the fill policy — the last hold, after every
            // correctness hold above, on either layout (ADR-0277).
            if self.fill_holds(cx, plan, frame_len, rotation_due) {
                self.frame_waits_fill += u64::from(!self.frame_held);
                self.frame_held = true;
                return;
            }
            // M4.5-S43 (ADR-0092): the FLUSH-class group hold — after the
            // fill (which never holds a barrier frame), on packed
            // segments only, off unless the arm is on.
            if self.group_holds(cx, plan, rotation_due) {
                self.frame_held = true;
                return;
            }
            // The hold episode ends at the issue (`note_issued`), not
            // here: a reservation that waits below keeps the episode.
            let deferred = match self.rotor.begin_frame_deferred(frame_len, cx.now.as_millis()) {
                Ok(deferred) => deferred,
                Err(err) => match Unplaced::of(&err) {
                    Unplaced::NextFilling => return,
                    Unplaced::NoSpace => {
                        self.frame_waits_space += u64::from(!self.frame_holds_counted.space);
                        self.frame_holds_counted.space = true;
                        return;
                    }
                    Unplaced::Stop => self.fail_stop("frame reserve", &err.to_string()),
                },
            };
            let (slot, seal) = deferred;
            // The plan was made from the same rotor state the reservation
            // reports — a disagreement would seal a frame into a barrier
            // it cannot have.
            assert_eq!(seal.is_some(), rotation_due, "rotation plan matches the reservation");
            assert_eq!(slot.write_through_ok(), write_through_ok, "barrier plan matches the slot");
            if let Some(handoff) = seal {
                let fd = handoff.raw_fd().expect("std segment tier has fds");
                let ticket = self.commit.register_seal_fsync(handoff, cx.now);
                self.budget.charge(IoClass::LogFrame, 0, 1); // ledger-class barrier (ADR-0088 D7)
                cx.push(IoOp::Fdatasync { fd, token: fsync_token(ticket) });
            }
            self.queue_frame(cx, slot, plan);
            self.extent_waiters.hand_out(self.commit.extent_window_len());
            return;
        }
        if self.staging.is_empty() {
            self.extent_waiters.hand_out(self.commit.extent_window_len());
        }
        if self.commit.standalone_fsync_due() {
            // M4.5-S43 (ADR-0092 D1 as amended by campaign B): a barrier
            // completing with nothing pending would issue a standalone
            // fdatasync for the plain frames at once — the same round the
            // linked-fsync frame waits for, so it waits by the same rule.
            if self.group_holds(cx, SealPlan::LinkedFsync, false) {
                self.frame_held = true;
                return;
            }
            self.note_issued(cx);
            let ticket = self.commit.register_standalone_fsync(cx.now);
            let fd = self.rotor.active_raw_fd().expect("std segment tier has fds");
            self.budget.charge(IoClass::LogFrame, 0, 1); // ledger-class barrier (ADR-0088 D7)
            cx.push(IoOp::Fdatasync { fd, token: fsync_token(ticket) });
        }
    }

    /// Counts a frame the plan holds, one counter per reason, each read
    /// from the plan: the frame queue is full (ADR-0087 D2 — a device row),
    /// the due barrier is inadmissible behind in-flight writes (D3), or the
    /// rotation's previous seal has not folded. The first two count hold
    /// episodes; the seal's counts a held frame once, whatever held it
    /// first.
    fn count_hold(&mut self, hold: Hold) {
        match hold {
            Hold::ReorderWindow => self.frame_waits_reorder += u64::from(!self.frame_held),
            Hold::Barrier => self.frame_waits_barrier += u64::from(!self.frame_held),
            Hold::SealUnfolded => {
                self.frame_waits_ledger += u64::from(!self.frame_holds_counted.seal);
                self.frame_holds_counted.seal = true;
            }
        }
    }

    /// ADR-0061 D3: an extent-seal barrier awaiting its `Synced` holds the
    /// staged frame. The frame may carry the barrier's referencing record,
    /// and a durable record naming torn extent bytes replays as a dangling
    /// reference — the ledger barrier fences the ack, never the device
    /// order. The barrier's fdatasync rode a MAINTAIN push before this LOG
    /// step, so the hold is one device sync; the frame waits like the
    /// ENOSPC branch. The hold closes the extent-seal window (ADR-0163 D2):
    /// no blob writer registers another extent this frame would wait for
    /// until it has sealed, beyond the turns already out. One closing is
    /// one hold episode.
    fn extent_hold(&mut self) -> bool {
        // Canary: the frame waits for the extent's own barrier alone.
        let names_awaited =
            self.extents.names_awaited() && !cfg!(inf_canary_frame_before_attach_syncs);
        if !self.commit.extent_barrier_pending() && !names_awaited {
            return false;
        }
        // Canary: nothing closes the window.
        #[cfg(not(inf_canary_extent_window_handout_at_fold))]
        if self.extent_waiters.close() {
            self.frame_waits_extent += 1;
        }
        true
    }

    /// The LOG step issued what it was holding — a frame or a standalone
    /// fdatasync: the hold episode and both policy clocks end here, and
    /// only here (batch 43, F-L01-04: the standalone path left the group
    /// clock open, so the next episode's first sight read as elapsed and
    /// sealed at once; the fill and group episodes end at the issue, not
    /// at the decision — a reservation that waits keeps its episode, and
    /// a hold that follows it is the same episode, never a second one in
    /// `frame_waits_*`).
    ///
    /// Each episode's arm is cancelled here: `Removed`, or `NotArmed` once
    /// it was delivered, so no episode leaves a timer behind.
    fn note_issued(&mut self, cx: &mut LoopCx<'_>) {
        self.frame_held = false;
        self.frame_holds_counted = FrameHoldsCounted::default();
        let ended = [self.fill_episode.take(), self.group_episode.take()];
        let mut timers = cx.timers();
        for episode in ended.into_iter().flatten() {
            let cancelled = timers.cancel(&episode.arm);
            debug_assert!(
                matches!(cancelled, Cancelled::Removed | Cancelled::NotArmed),
                "an episode's issue cancels its own arm: {cancelled:?}"
            );
        }
    }

    /// Opens a hold episode of the policy whose owner is `owner`, arming
    /// it at `window` from now. A refused arm (`ClockRange`,
    /// `SequenceExhausted`) opens no episode, so the caller seals the frame:
    /// the policy's off arm, as if its window had elapsed.
    fn open_episode(cx: &mut LoopCx<'_>, owner: &TimerOwner, window: Nanos) -> Option<HoldEpisode> {
        let since = cx.now;
        let mut timers = cx.timers();
        debug_assert_eq!(timers.phase(owner), OwnerPhase::Idle, "an episode opens from Idle");
        let arm = timers.arm(owner, since.saturating_add(window)).ok()?;
        Some(HoldEpisode { since, arm })
    }

    /// M4.5-S39a: should the pending frame be held for fill? The pure
    /// decision is [`FillConfig::decide`]; this adds the episode (the
    /// instant the LOG step first held the frame) and, at its first hold,
    /// arms the fill owner at the deadline so a parked loop wakes to seal.
    /// Asked last, after every correctness hold, on a sealable plan: a
    /// waiting frame never gets here.
    fn fill_holds(
        &mut self,
        cx: &mut LoopCx<'_>,
        plan: SealPlan,
        frame_len: u32,
        rotation_due: bool,
    ) -> bool {
        if !self.fill.enabled() {
            return false;
        }
        // Release assert (batch 43): an open episode clock is a held
        // frame — the clock is set by a hold and cleared by the issue.
        assert!(
            self.fill_episode.is_none() || self.frame_held,
            "open fill episode without a held frame"
        );
        let layout =
            if rotation_due { self.rotor.next_layout() } else { self.rotor.active_layout() };
        let since = self.fill_episode.map(|episode| episode.since);
        let awaited = self.frame_awaited();
        match self.fill.decide(plan, awaited, layout, frame_len, since, cx.now) {
            FillDecision::Seal => false,
            FillDecision::Hold if self.fill_episode.is_some() => true,
            FillDecision::Hold => {
                #[cfg(not(inf_canary_hold_arms_nothing))]
                let episode = Self::open_episode(cx, &self.timers.fill_hold, self.fill.window);
                // Canary: the hold arms nothing; its episode holds its
                // owner's dead arm, which its issue's cancel reads NotArmed.
                #[cfg(inf_canary_hold_arms_nothing)]
                let episode = self.timers.dead_fill.map(|arm| HoldEpisode { since: cx.now, arm });
                self.fill_episode = episode;
                self.fill_episode.is_some()
            }
        }
    }

    /// Whether a client waits for the staged frame where its plan does not
    /// say so (ADR-0277 D3): an owed sync, whose barrier may wait for the
    /// flush that is out; a writer the staging buffer had no room for, which
    /// waits until a frame has drained; a document that was refused for the
    /// frame's bytes, whose client is on no wait list and asks again; or a
    /// writer of an extent, whose turn comes once this frame seals.
    fn frame_awaited(&self) -> bool {
        // Canaries: the hold does not ask for the one named.
        (self.commit.sync_due() && !cfg!(inf_canary_fill_holds_a_due_frame))
            || (!self.drained.is_idle() && !cfg!(inf_canary_fill_holds_a_full_buffer))
            || (self.frame_refused && !cfg!(inf_canary_fill_holds_a_refused_document))
            || (self.extent_waiters.owes_a_turn() && !cfg!(inf_canary_fill_holds_an_extent_window))
    }

    /// M4.5-S43 (ADR-0092 D1): should the pending frame wait for the
    /// round it just acked? The pure decision is
    /// [`GroupHoldConfig::decide`]; this adds the episode and, at its first
    /// hold, arms the group owner so a parked loop wakes to seal. Asked
    /// last — after the fill policy, which holds no frame with a barrier. A
    /// frame it held whose plan then takes one can be held here as well, for
    /// at most this window more, so an episode is counted where it opens and
    /// not by what held the frame first.
    fn group_holds(&mut self, cx: &mut LoopCx<'_>, plan: SealPlan, rotation_due: bool) -> bool {
        if !self.group.enabled() {
            return false;
        }
        // Release assert (batch 43, F-L01-04): an open episode clock is a
        // held frame or standalone — a stale clock reads as elapsed and
        // seals the next episode's first sight at once.
        assert!(
            self.group_episode.is_none() || self.frame_held,
            "open group-hold episode without a held frame"
        );
        let layout =
            if rotation_due { self.rotor.next_layout() } else { self.rotor.active_layout() };
        let uncovered = self.last_seq.saturating_sub(self.acked_seq);
        let decision = self.group.decide(
            plan,
            layout,
            uncovered,
            self.group_round_target,
            self.group_episode.map(|episode| episode.since),
            cx.now,
        );
        match decision {
            GroupDecision::Seal => false,
            GroupDecision::Hold if self.group_episode.is_some() => true,
            GroupDecision::Hold => {
                #[cfg(not(inf_canary_hold_arms_nothing))]
                let episode = Self::open_episode(cx, &self.timers.group_hold, self.group.window);
                // Canary: the hold arms nothing (as the fill hold's).
                #[cfg(inf_canary_hold_arms_nothing)]
                let episode = self.timers.dead_group.map(|arm| HoldEpisode { since: cx.now, arm });
                self.group_episode = episode;
                let held = self.group_episode.is_some();
                self.frame_waits_group += u64::from(held);
                held
            }
        }
    }

    /// Seal the pending records into `slot`, queue the frame with its
    /// planned barrier, and hand the frame to the driver. The frame's on-device extent
    /// (padding included on aligned segments) is what the cursor, the
    /// ledger, and the barrier all advance by (ADR-0086 D3).
    fn queue_frame(&mut self, cx: &mut LoopCx<'_>, slot: inf_log::FrameSlot, plan: SealPlan) {
        self.note_issued(cx);
        self.last_frame_records = self.staging.pending_records();
        let end = slot.base().advance(slot.len());
        let covered = self.commit.watermark().map_or(0, |lsn| lsn.to_u64());
        let lease = self.staging.seal(slot.first_record_lsn(), covered, slot.layout());
        self.frame_refused = false;
        // Canary: who waits for room is woken to the empty buffer too.
        if cfg!(inf_canary_room_wakes_after_seal) {
            self.drained.wake_all(());
        }
        debug_assert_eq!(lease.frame_len(), slot.len(), "sealed bytes match the reservation");
        // A pending ckpt-begin marker rides this frame: its LSN is now
        // real (ADR-0221 D9).
        self.ckpt.on_frame_sealed(&lease);
        let Reserved::Slot(point) = self.ack_map.reserve() else {
            panic!("an ack point into a full map: the LOG step holds the frame first");
        };
        let since = self.everysec_age.take_builder();
        debug_assert_eq!(
            since.is_some(),
            self.commit.everysec_unqueued(),
            "a frame is marked exactly when it holds an `everysec` record"
        );
        point.publish(AckPoint { end, seq: self.last_seq, since });
        // The ledger's queue holds the lease until the write's `LogWritten`.
        let data = log_bytes::sealed_frame(&self.staging, &lease);
        // Barrier class per frame (ADR-0086 D1, ADR-0087 D3): the plan
        // decided before the seal; the queueing registers its barrier with
        // the frame (ADR-0197 D2), and the frame's `LogWritten` settles it.
        let queued = self.commit.note_frame_queued(end, lease, plan, cx.now);
        let (barrier, linked) = match queued.barrier {
            FrameBarrier::None => (WriteBarrier::None, false),
            FrameBarrier::WriteThrough(_) => (WriteBarrier::WriteThrough, false),
            FrameBarrier::Linked(ticket) => {
                (WriteBarrier::LinkedFsync { fsync_token: fsync_token(ticket) }, true)
            }
        };
        // A `u32` segment cursor: always addressable (ADR-0167 D2).
        let offset = FileOffset::from_u32_bytes(slot.base().offset);
        let fd = self.rotor.active_raw_fd().expect("std segment tier has fds");
        // ADR-0178 D2: the foreground is metered (one write, plus the
        // linked barrier when the plan carries one), never deferred.
        let ops = 1 + u64::from(linked);
        self.budget.charge(IoClass::LogFrame, u64::from(slot.len()), ops);
        self.rotor.commit_frame_queued(slot);
        self.write_seq += 1;
        debug_assert_eq!(self.write_seq, queued.id.0, "write token sequence is the frame id");
        debug_assert!(
            self.commit.frames_unwritten() <= usize::from(self.staging.frames_in_flight()),
            "the ledger's unwritten frames are the ring's in flight"
        );
        cx.push(IoOp::LogWrite { fd, offset, data, token: write_token(self.write_seq), barrier });
    }

    /// REAP: a frame write's terminal completion — release its lease (the
    /// `StableBytes` custody point) and wake staging-parked pumps. Any
    /// order relative to other frames (ADR-0087 D2): the ledger advances
    /// its written prefix, the ring frees the lease's buffer. Records the
    /// write-stall sample (submit → `LogWritten`, the staging drain's
    /// binding variable) and settles the frame's barrier: a linked sync's
    /// latency clock rebases here so the fsync histogram measures the
    /// sync, not the chain (ADR-0083 D4); a write-through ticket completes
    /// here — this completion IS the durability fact, routed through the
    /// same done-prefix path a `Synced` takes so acks stay a prefix behind
    /// any earlier entry (ADR-0086 D5).
    pub fn on_log_written(&mut self, cx: &mut LoopCx<'_>, token: CompletionToken) {
        let now = cx.now;
        let frame = self.commit.note_frame_written(FrameId(write_seq_of(token)));
        self.write_stall_hist.record(now.saturating_sub(frame.submitted_at).as_micros());
        self.coalesce_ack_points();
        self.staging.release(frame.lease);
        // Before the turn's seal: woken after it, every waiter would take the
        // empty buffer ahead of one that reads its cold record again, each time.
        self.drained.wake_all(());
        match frame.barrier {
            FrameBarrier::None => {}
            FrameBarrier::Linked(ticket) => self.commit.rebase_clock(ticket, now),
            FrameBarrier::WriteThrough(ticket) => self.on_synced(cx, fsync_token(ticket)),
        }
    }

    /// Coalesce the ack map over the written prefix: the frames behind the
    /// prefix plus one point per unfolded ledger entry plus one remain, by
    /// construction of [`coalesce_ack_map`]. Per `LogWritten`, one pass of
    /// at most `ACK_MAP_ENTRIES` steps, each at most `FSYNC_LEDGER_ENTRIES`
    /// coverage compares.
    fn coalesce_ack_points(&mut self) {
        let Some(written) = self.commit.written_up_to() else { return };
        let commit = &self.commit;
        coalesce_ack_map(&mut self.ack_map, written, |lo, hi| commit.pending_covers_within(lo, hi));
        debug_assert!(
            self.ack_map.len()
                <= self.commit.frames_behind_prefix() + self.commit.pending_entries() + 1,
            "ack map outgrew the frame queue plus the ledger's coverage points"
        );
    }

    /// Asks the ack map's own admission. A slot reserved here is dropped
    /// unused (the frame's point publishes later in the same LOG step). A
    /// refusal is not a pure read: the reserve answers `Full` and counts
    /// the map's pacing crossing on its census row, each time it refuses.
    fn ack_map_admits(&mut self) -> bool {
        matches!(self.ack_map.reserve(), Reserved::Slot(_))
    }

    /// The cell's `everysec` mark when the node's board has another: asked at
    /// the end of each LOG step, so no cell parks on one unsaid.
    pub(crate) fn take_unpublished_everysec_mark(&mut self) -> Option<EverysecMark> {
        self.everysec_age.take_unpublished()
    }

    /// One admission park episode began (local pump or fabric pump) —
    /// the pacing observable's cumulative half (ADR-0083 D5).
    pub fn note_parked(&mut self) {
        self.parked_total += 1;
    }

    /// REAP: an fsync completed — advance the durability watermark, wake
    /// the acks its frames cover (FIFO by seq == by LSN) as far as the
    /// turn's wake count goes, the LOG step waking the rest, record the
    /// group-formation sample, and (M2.5-S07, pipeline bound ≥ 2) issue
    /// the deferred sync immediately at this CQE instead of waiting for
    /// the next LOG step.
    pub fn on_synced(&mut self, cx: &mut LoopCx<'_>, token: CompletionToken) {
        // M2-S17 fsyncgate: a firing point turns this completion into the
        // device-reported-EIO path — deterministic stand-in for an fsync
        // error CQE (the reactor tier's analog of `fsync_err`, ADR-0020).
        if inf_foundation::fault::fire(crate::fault::DURABLE_FSYNC_EIO) {
            self.on_log_error(token, EIO);
        }
        let ticket = token_ticket(token);
        if self.zero_fill_ticket == Some(ticket) {
            // The next segment's extent metadata is committed: it is
            // pre-zeroed and ready (ADR-0086 D4).
            self.zero_fill_ticket = None;
            self.rotor.note_zero_fill_synced();
        }
        if self.boot_run_goes_on(ticket) {
            return;
        }
        let watermark = self.commit.on_fsync_complete(ticket, cx.now);
        self.settle_boot_barriers(cx.now);
        // Canary: the fold hands its freed units out at once.
        #[cfg(inf_canary_extent_window_handout_at_fold)]
        self.extent_waiters.hand_out(self.commit.extent_window_len());
        if let Some(end) = watermark {
            let covered = retire_ack_points(&mut self.ack_map, end, cx.now, &mut self.everysec_age);
            if let Some(seq) = covered {
                // Group formation (M2.5-S07): records newly covered by
                // this completion — the distribution behind the
                // ≥ 0.8× available-in-flight-writes gate.
                debug_assert!(
                    seq >= self.acked_seq,
                    "ack seq regressed — the ack map's FIFO broken"
                );
                // Saturating like the round target below: a regressed seq
                // is a wrong sample, never a wrapped one (F-L16-02).
                self.group_hist_records.record(seq.saturating_sub(self.acked_seq));
                // ADR-0092 D1 (amended by campaigns A and B): the round the
                // group hold waits for is the population this barrier's
                // completion reveals — the records it acks plus every
                // record assigned during its flight (the plain frames the
                // busy FLUSH slot let through, and the staging buffer).
                self.group_round_target = self.last_seq.saturating_sub(self.acked_seq);
                self.acked_seq = seq;
                self.ack_gate.advance(seq);
                // Canary: the sync's batch takes a full budget whatever the
                // turn has left.
                #[cfg(inf_canary_ack_wakes_allowance_ignored)]
                {
                    self.ack_wakes_left = self.ack_wakes_per_turn.get() as usize;
                }
                self.wake_acks();
            }
        }
        if self.commit.completion_fsync_due() {
            let ticket = self.commit.register_completion_fsync(cx.now);
            let fd = self.rotor.active_raw_fd().expect("std segment tier has fds");
            self.budget.charge(IoClass::LogFrame, 0, 1); // ledger-class barrier (ADR-0088 D7)
            cx.push(IoOp::Fdatasync { fd, token: fsync_token(ticket) });
        }
    }

    /// The ack gate's wakes, at most what the turn's count has left
    /// (ADR-0177 A2.2): after a sync's `advance` and at the LOG step's head,
    /// the server's one caller of `wake_covered`.
    fn wake_acks(&mut self) {
        let left = self.ack_wakes_left;
        if left == 0 || !self.ack_gate.owes() {
            return;
        }
        let woken = self.ack_gate.wake_covered(left);
        debug_assert!(woken <= left, "a call wakes at most its budget");
        // Saturating: a call past its budget leaves the turn none, never a
        // wrapped count.
        self.ack_wakes_left = left.saturating_sub(woken);
    }

    /// Arms the everysec owner a second out, once, where the cell's boot
    /// recovery completes: the tick's first arm; each delivery's successor
    /// arms the next (ADR-0154 D4).
    pub fn arm_everysec(&mut self, cx: &mut LoopCx<'_>) {
        let first = cx.now.saturating_add(Nanos::from_secs(1));
        cx.timers()
            .arm(&self.timers.everysec, first)
            .expect("the everysec tick's first arm is inside the clock's range");
    }

    /// Timer: the everysec tick (idle ticks are free — counted, no I/O).
    /// The plane arms its successor.
    pub fn on_everysec_tick(&mut self) {
        // M2-S21: the tick doubles as the 1 s rate window (injected clock).
        let fsyncs = self.commit.stats().fsyncs_completed;
        self.fsyncs_last_sec = fsyncs - self.tick_fsyncs_prev;
        self.tick_fsyncs_prev = fsyncs;
        self.acks_last_sec = self.acks_gated - self.tick_acks_prev;
        self.tick_acks_prev = self.acks_gated;
        self.check_barrier_class_tripwire();
        // Canary: two ticks of three owe nothing, as if a tick were every
        // third second's.
        #[cfg(inf_canary_everysec_tick_owes_every_third)]
        {
            self.everysec_ticks += 1;
            if !self.everysec_ticks.is_multiple_of(3) {
                return;
            }
        }
        self.commit.owe_through_now(SyncAsker::Tick);
    }

    /// The stop drain's final sync (ADR-0199 D3): the everysec tick's
    /// ledger rule now, without waiting for the tick's timer. Queued bytes above
    /// the coverage tail, or a staged record, make a due the next LOG step
    /// issues (the held frame's barrier or a standalone fdatasync); a ledger
    /// whose every queued byte is under an entry in flight owes nothing new,
    /// and that entry is the final sync; a clean one is free (counted idle).
    pub fn request_final_sync(&mut self) {
        self.commit.owe_through_now(SyncAsker::Stop);
    }

    /// Pushes the directories' syncs that are owed (ADR-0261 D3), each charged
    /// as a blob write's op of no bytes.
    pub fn issue_dir_syncs(&mut self, mut push: impl FnMut(IoOp)) {
        let mut pushed = 0;
        self.extents.issue(|op| {
            pushed += 1;
            push(op);
        });
        // Canary: the device's budget sees none.
        #[cfg(not(inf_canary_dir_sync_unmetered))]
        if pushed > 0 {
            self.charge_foreground(IoClass::BlobWrite, 0, pushed);
        }
    }

    /// `Ok` when nothing durable is in motion: nothing staged, no frame in
    /// flight, no fsync pending, no barrier owed (the ledger's coverage
    /// target, ADR-0199 D1), no checkpoint or MANIFEST transition open; else
    /// the first of those terms that holds the cell, in that order. The stop
    /// drain's exit condition (ADR-0199 D3): on a quiet cell the terms hold
    /// together once its last entry completes, and a stop that cannot drain
    /// names the term.
    pub fn quiescent(&self) -> Result<(), DrainHold> {
        if !self.staging.is_empty() {
            return Err(DrainHold::Staged { records: self.staging.pending_records() });
        }
        if !self.staging.drained() {
            return Err(DrainHold::LeasesOut { count: self.staging.in_flight() });
        }
        let frames = self.commit.frames_unwritten();
        if frames > 0 {
            return Err(DrainHold::FramesUnwritten { count: frames });
        }
        let fsyncs = self.commit.pending_fsyncs();
        if fsyncs > 0 {
            return Err(DrainHold::FsyncsPending { count: fsyncs });
        }
        // Canary: the stop looks at no extent and no directory.
        #[cfg(not(inf_canary_stop_skips_extents))]
        if let (units, syncs) = self.extents.out()
            && (units, syncs) != (0, 0)
        {
            return Err(DrainHold::Extents { units, syncs });
        }
        if let Some(due) = self.commit.due() {
            return Err(DrainHold::BarrierOwed(due));
        }
        self.ckpt_transition()
    }

    /// `barrier_class_degraded` (ADR-0086 D7): the window's mean
    /// write-through latency against 3× the probed p50, three consecutive
    /// breaching windows set the flag, one healthy window clears it. The
    /// histogram is cumulative, so the window is a sum/count delta (the
    /// mean is the honest per-window statistic available without a
    /// per-window histogram; it is ≥ the window's p50, so it trips no
    /// later than a p50 rule would).
    fn check_barrier_class_tripwire(&mut self) {
        if self.fua_p50_us_probed == 0 {
            return;
        }
        let hist = self.commit.write_through_latency_hist();
        let count = hist.count();
        let sum_us = hist.sum();
        let window_count = count - self.fua_tick_count_prev;
        let window_sum = sum_us - self.fua_tick_window_sum_us;
        self.fua_tick_count_prev = count;
        self.fua_tick_window_sum_us = sum_us;
        if window_count == 0 {
            return;
        }
        let mean_us = window_sum / window_count;
        if mean_us > 3 * self.fua_p50_us_probed {
            self.fua_degraded_windows = self.fua_degraded_windows.saturating_add(1);
        } else {
            self.fua_degraded_windows = 0;
        }
    }

    /// §8.4 fail-stop: a terminal error on the durable path. The watermark
    /// freezes (no ack for the affected batch can ever fire), the typed
    /// error goes to stderr, and the process exits with
    /// [`EXIT_DURABLE_FAILSTOP`](crate::EXIT_DURABLE_FAILSTOP) — fsync
    /// failure is never caught-and-continued and never retried against
    /// possibly-clean pages (the fsyncgate rule; exit codes formalized at
    /// M2-S17, ADR-0020 D3).
    pub fn fail_stop(&mut self, what: &str, detail: &str) -> ! {
        self.failed = true;
        lines::end(
            crate::EXIT_DURABLE_FAILSTOP,
            format!("durable-path {what} failed (fail-stop): {detail}"),
            LINE_LATE,
        );
    }

    /// Terminal error routed from REAP (write or fsync token).
    pub fn on_log_error(&mut self, token: CompletionToken, errno: i32) -> ! {
        if token.class() == TokenClass::Fsync {
            // fsync-fail-stop-allow: records the freeze for the ledger; the very next statement is
            // fail_stop() -> !, so the SyncReason has no reader and no path continues
            let _ = self.commit.on_fsync_error(token_ticket(token));
        }
        self.fail_stop("I/O", &format!("errno {errno} on {:?}", token.class()))
    }

    /// A directory's sync failed (ADR-0261 D4). A kernel that dropped the entry
    /// answers the next sync with nothing to write, so no later one proves it:
    /// the cell stops, as at a round's failed barrier.
    pub fn on_dir_sync_error(&mut self, token: CompletionToken, errno: i32) -> ! {
        self.fail_stop("directory sync", &format!("errno {errno} on {:?}", token.class()))
    }

    /// Tier-flush groups and compaction reads are offered here (ADR-0088
    /// D5, ADR-0178 D1), each at its exact size; the plane owns the tier
    /// cell, the cell owns the budget.
    pub fn offer_background(&mut self, class: IoClass, bytes: u64, ops: u64) -> Issue {
        debug_assert!(!class.is_foreground(), "foreground classes charge, never ask");
        self.budget.offer(class, bytes, ops)
    }

    /// The cold-read drain's refund: either class (a foreground refund
    /// only corrects the counters).
    pub fn refund_background_or_foreground(&mut self, class: IoClass, bytes: u64, ops: u64) {
        self.budget.refund(class, bytes, ops);
    }

    /// Foreground charges from the plane (cold reads, blob writes): metered,
    /// never deferred.
    pub fn charge_foreground(&mut self, class: IoClass, bytes: u64, ops: u64) {
        debug_assert!(class.is_foreground(), "background classes ask, never charge");
        self.budget.charge(class, bytes, ops);
    }

    /// Counters for the MAINTAIN stats flush (S21 vocabulary).
    pub fn stats(&self) -> DurableStats {
        let durable = self.commit.watermark().map_or(0, |l| l.to_u64());
        let queued = self.commit.queued_up_to().map_or(0, |l| l.to_u64());
        let manifest = self.manifest.stats();
        let ckpt = self.ckpt.stats(self.records_appended);
        let log_frame_bytes = self.commit.stats().frame_bytes_queued;
        // ADR-0088 D7: undefined until a checkpoint published (a log-only
        // ratio would read as the figure); ceiling milli-units (ADR-0060
        // D1: a reported figure may overstate, never understate).
        let append_bytes = self.staging.stats().append_bytes;
        let rotor = self.rotor.stats();
        let accounted_host_write_bytes = log_frame_bytes
            .saturating_add(rotor.zero_fill_bytes)
            .saturating_add(ckpt.bytes_total)
            .saturating_add(manifest.bytes_written);
        let milli_of = |written: u64| {
            let milli = (u128::from(written) * 1000).div_ceil(u128::from(append_bytes));
            u64::try_from(milli).unwrap_or(u64::MAX)
        };
        let (write_amp, write_amp_host, undefined) = if ckpt.completed == 0 || append_bytes == 0 {
            (0, 0, 1)
        } else {
            let log_ckpt = log_frame_bytes
                .saturating_add(ckpt.bytes_total)
                .saturating_add(manifest.bytes_written);
            (milli_of(log_ckpt), milli_of(accounted_host_write_bytes), 0)
        };
        let mut io_budget = [ClassCounters::default(); IoClass::COUNT];
        for class in IoClass::ALL {
            io_budget[class.index()] = self.budget.counters(class);
        }
        let (write_share, read_share) = self.budget.share_bytes_per_s();
        DurableStats {
            records_appended: self.records_appended,
            acks_gated: self.acks_gated,
            ack_wakes_deferred: self.ack_wakes_deferred,
            fsync_groups: self.group_hist_records.count(),
            pending_log_bytes: self.commit.pending_log_bytes(),
            last_durable_lsn: durable,
            watermark_lag_lsn: queued.saturating_sub(durable),
            fsyncs_completed: self.commit.stats().fsyncs_completed,
            frames_queued: self.commit.stats().frames_queued,
            staging_resident_bytes: self.staging.resident_bytes() as u64,
            manifests_published: manifest.published,
            manifests_aborted: manifest.aborted,
            manifest_abandoned: manifest.abandoned,
            ckpt_gate_waits: manifest.gate_waits,
            ckpt_gate_wait_ns_max: manifest.gate_wait_ns_max,
            ckpt_gate_wait_ns_sum: manifest.gate_wait_ns_sum,
            ckpt_end_sync_ns_sum: self.ckpt.end_sync.ns_sum(),
            fsyncs_per_sec: self.fsyncs_last_sec,
            acks_per_sec: self.acks_last_sec,
            fsync_p50_us: self.commit.fsync_latency_hist().percentile(50.0),
            fsync_p99_us: self.commit.fsync_latency_hist().percentile(99.0),
            fsync_p999_us: self.commit.fsync_latency_hist().percentile(99.9),
            fsync_group_p50: self.group_hist_records.percentile(50.0),
            fsync_group_p99: self.group_hist_records.percentile(99.0),
            write_stall_p50_us: self.write_stall_hist.percentile(50.0),
            write_stall_p99_us: self.write_stall_hist.percentile(99.0),
            write_stall_p999_us: self.write_stall_hist.percentile(99.9),
            staging_capacity_bytes: u64::from(self.staging.capacity_bytes()),
            admission_parked: self.drained.waiting() as u64,
            admission_parked_total: self.parked_total,
            fsyncs_linked: self.commit.stats().fsyncs_linked,
            fsyncs_seal: self.commit.stats().fsyncs_seal,
            fsyncs_standalone: self.commit.stats().fsyncs_standalone,
            fsyncs_completion: self.commit.stats().fsyncs_completion,
            segments_truncated: manifest.truncated_segments,
            ckpt_in_progress: u64::from(!matches!(self.ckpt.phase, CkptPhase::Idle)),
            log_segments_live: self.rotor.sealed().len() as u64
                + 1
                + u64::from(self.rotor.next_ready().is_some()),
            barrier_class_fua: u64::from(self.rotor.active_write_through()),
            io_class_configured_fua: u64::from(self.rotor.configured_write_through()),
            fsyncs_fua: self.commit.stats().fsyncs_write_through,
            fua_p50_us: self.commit.write_through_latency_hist().percentile(50.0),
            fua_p99_us: self.commit.write_through_latency_hist().percentile(99.0),
            log_padding_bytes: self.staging.stats().padding_bytes,
            zero_fill_bytes: self.rotor.stats().zero_fill_bytes,
            rotations_unzeroed: self.rotor.stats().rotations_unzeroed,
            rotations_upgrade: self.rotor.stats().rotations_upgrade,
            reopened_packed_tails: self.rotor.stats().reopened_packed_tails,
            barrier_class_degraded: u64::from(self.fua_degraded_windows >= 3),
            frames_in_flight: u64::from(self.staging.frames_in_flight()),
            frames_in_flight_max: u64::from(self.staging.stats().in_flight_max),
            frame_waits_barrier: self.frame_waits_barrier,
            frame_waits_rotation: self.frame_waits_rotation,
            frame_waits_reorder: self.frame_waits_reorder,
            frame_waits_space: self.frame_waits_space,
            frame_waits_ledger: self.frame_waits_ledger,
            frame_waits_ack_map: self.frame_waits_ack_map,
            ledger_prealloc_deferrals: self.ledger_prealloc_deferrals,
            frame_waits_extent: self.frame_waits_extent,
            extent_parks: self.extent_waiters.parks(),
            turn_refused: self.extent_waiters.turn_refused(),
            extent_parked: self.extent_waiters.parked() as u64,
            extent_turns_out: self.extent_waiters.turns_out() as u64,
            frame_waits_fill: self.frame_waits_fill,
            fill_window_us: self.fill.window.as_micros(),
            fill_target_bytes: u64::from(self.fill.target_bytes(self.rotor.active_layout())),
            frame_waits_group: self.frame_waits_group,
            flush_group_window_us: self.group.window.as_micros(),
            frame_records_last: u64::from(self.last_frame_records),
            group_round_target: self.group_round_target,
            io_provenance: self.io_provenance,
            frames_in_flight_now: u64::from(self.staging.in_flight()),
            records_staged: u64::from(self.staging.pending_records()),
            everysec_idle_ticks: self.commit.stats().idle_ticks,
            everysec_covered_ticks: self.commit.stats().covered_ticks,
            frames_awaiting_watermark: self.ack_map.len() as u64,
            fsync_entries: self.commit.pending_entries() as u64,
            write_through_entries: self.commit.write_through_entries() as u64,
            hold_open: u64::from(self.frame_held),
            fill_hold_open: u64::from(self.fill_episode.is_some()),
            group_hold_open: u64::from(self.group_episode.is_some()),
            io_budget_model_absent: u64::from(self.budget.model_absent()),
            io_budget_write_bytes_per_s: write_share,
            io_budget_read_bytes_per_s: read_share,
            io_budget,
            frame_waits_pace: self.seal_pace.waits(),
            log_frame_bytes,
            ckpt_bytes_total: ckpt.bytes_total,
            ckpt_bytes_last: ckpt.bytes_last,
            ckpt_padding_bytes: ckpt.padding_bytes,
            manifest_bytes_total: manifest.bytes_written,
            ckpt_interval_bytes: ckpt.interval_bytes,
            ckpt_records_since_begin: ckpt.records_since_begin,
            ckpt_replay_bytes_per_s: self.ckpt.cfg.replay_bytes_per_s,
            ckpt_cap_bytes: self.ckpt.cfg.cap_bytes(),
            ckpt_io_mode_buffered: ckpt.io_mode_buffered,
            ckpt_io_mode_downgrades: ckpt.io_mode_downgrades,
            ckpt_bound_splits: ckpt.bound_splits,
            ckpt_begins_unplaced: ckpt.begins_unplaced,
            ckpt_pressure: ckpt.pressure,
            ckpt_end_syncs: self.commit.stats().footer_syncs_asked,
            #[cfg(inf_canary_ckpt_footer_owes_no_sync)]
            ckpt_footers: self.ckpt.footers,
            #[cfg(inf_canary_stage_past_footer)]
            effects_past_footer: self.past_footer.staged,
            ckpt_marker_reuses: ckpt.marker_reuses,
            ckpt_block_wait_ns_max: ckpt.block_wait_ns_max,
            write_amp_milli_log_checkpoint: write_amp,
            write_amp_log_checkpoint_undefined: undefined,
            accounted_host_write_bytes,
            write_amp_milli_accounted_host: write_amp_host,
            segments_recycled: rotor.segments_recycled,
            recycle_misses: rotor.recycle_misses,
            recycle_fallbacks: rotor.recycle_fallbacks,
            recycle_pool_bytes: self.rotor.recycle_pool_bytes(),
            recycle_pool_full: rotor.recycle_pool_full,
            recycle_sentinels: rotor.recycle_sentinels,
            segment_rotations: rotor.rotations,
            segment_preallocs: rotor.preallocs + rotor.inline_preallocs,
            segment_inline_preallocs: rotor.inline_preallocs,
            segment_prealloc_failures: rotor.prealloc_failures,
            recycle_waits_started: rotor.recycle_waits_started,
            recycle_waits_satisfied: rotor.recycle_waits_satisfied,
            recycle_waits_expired: rotor.recycle_waits_expired,
            recycle_wait_active_bytes_max: rotor.recycle_wait_active_bytes_max,
            write_stall_max_us: self.write_stall_hist.max(),
        }
    }

    /// Manifest/truncation gauges (tests, INFO).
    pub fn manifest_stats(&self) -> ManifestStats {
        self.manifest.stats()
    }
}

// ---- ticket ↔ token packing (plane-side detail; inf-log never sees tokens) --

/// The sync of the segment name made in the directory open on `dir`: a full
/// one, ending in the ledger's class as its other barriers do (ADR-0261 D1).
#[cfg(not(inf_canary_segment_name_data_sync))]
fn name_sync(dir: DirFd, token: CompletionToken) -> IoOp {
    IoOp::DirSync { fd: dir, token }
}

/// Canary: a file's data sync of it, which promises no name.
#[cfg(inf_canary_segment_name_data_sync)]
fn name_sync(dir: DirFd, token: CompletionToken) -> IoOp {
    #[allow(clippy::disallowed_methods, reason = "driver: the canary's sync of it as a file")]
    let fd = dir.raw();
    IoOp::Fdatasync { fd, token }
}

pub(crate) fn fsync_token(ticket: FsyncTicket) -> CompletionToken {
    let raw = ticket.as_u64();
    assert!(raw < 1 << 56, "ticket fits slot+gen");
    CompletionToken::new(TokenClass::Fsync, (raw & 0xFF_FFFF) as u32, (raw >> 24) as u32)
}

fn token_ticket(token: CompletionToken) -> FsyncTicket {
    FsyncTicket::from_u64(u64::from(token.slot()) | (u64::from(token.generation()) << 24))
}

fn write_token(seq: u64) -> CompletionToken {
    CompletionToken::new(TokenClass::LogWrite, (seq & 0xFF_FFFF) as u32, (seq >> 24) as u32)
}

/// Inverse of [`write_token`]: the frame's write sequence (== `FrameId`).
fn write_seq_of(token: CompletionToken) -> u64 {
    u64::from(token.slot()) | (u64::from(token.generation()) << 24)
}

/// The ack map's coalescing rule. The gate consumes only the *last*
/// point a watermark covers, so a point `a` is redundant once its successor
/// `b` is covered by every future watermark that covers `a`. That holds for
/// two written frames with no ledger coverage point in `a.end..b.end`:
/// every barrier registered after `b` landed covers `b` — a linked or
/// write-through sync covers `queued_up_to ≥ b`, a standalone or completion
/// sync covers `written_up_to ≥ b`, a rotation's seal covers the old
/// segment's end (`≥ b` for a written `b` queued before it), and the
/// ledger-only barriers reuse the coverage tail — and the ledger's coverage
/// is monotone in submission order. A coverage point between them (the
/// linked sync on `a` with plain `b` behind it) keeps `a`: `a`'s acks must
/// not wait for `b`'s barrier. An unwritten `b` is never merged into — a
/// standalone may still cover exactly `a`. One pass of the deque's
/// `merge_adjacent`, each pair asked once. `b` takes the older of the two
/// `everysec` marks: it stands for both frames' records from here on.
fn coalesce_ack_map<X>(
    map: &mut CappedDeque<AckPoint, X>,
    written: Lsn,
    covers_within: impl Fn(Lsn, Lsn) -> bool,
) {
    map.merge_adjacent(|a, b| {
        let redundant = b.end <= written && !covers_within(a.end, b.end);
        if redundant {
            b.since = everysec_age::older(a.since, b.since);
        }
        redundant
    });
}

/// Takes every point the watermark `end` covers off the map, its mark into
/// the greatest age, and answers the last seq covered. The cell's oldest mark
/// is read again only where a marked point left, one pass of at most
/// `ACK_MAP_ENTRIES` points.
fn retire_ack_points<X>(
    map: &mut CappedDeque<AckPoint, X>,
    end: Lsn,
    now: Nanos,
    age: &mut EverysecAge,
) -> Option<u64> {
    let mut last_covered = None;
    let mut marked = false;
    while map.front().is_some_and(|point| point.end <= end) {
        let Some(point) = map.pop_front() else { break };
        last_covered = Some(point.seq);
        if let Some(since) = point.since {
            age.note_covered(since, now);
            marked = true;
        }
    }
    if marked {
        age.settle(map.iter().find_map(|point| point.since));
    }
    last_covered
}

/// What the LOG step does with a frame the rotor has no slot for.
#[derive(Copy, Clone, PartialEq, Eq, Debug)]
enum Unplaced {
    /// A zero-fill op is in flight on the segment rotation needs (ADR-0086
    /// D4): the frame waits one completion.
    NextFilling,
    /// The rotation's own creation is refused for space: the frame waits, and
    /// the refusal gates new admissions. No legal geometry reaches it: row 5
    /// leaves the active segment room for what is staged (ADR-0221 D3).
    NoSpace,
    /// Anything else stops the node, whether or not space is also refused. No
    /// legal geometry reaches it here either: the rows are the classifier's.
    Stop,
}

impl Unplaced {
    fn of(err: &inf_log::LogError) -> Unplaced {
        match err {
            inf_log::LogError::NextNotReady { .. } => Unplaced::NextFilling,
            inf_log::LogError::NoSpace { .. } => Unplaced::NoSpace,
            // fsync-fail-stop-allow: classified to the stop, with every I/O error
            inf_log::LogError::Fsync(_) | inf_log::LogError::Io { .. } => Unplaced::Stop,
        }
    }
}

#[cfg(test)]
mod unplaced_tests {
    use std::path::PathBuf;

    use inf_foundation::fault::{self, FaultSpec};
    use inf_log::fs::SegmentFs as _;
    use inf_log::fs::mem::MemFs;
    use inf_log::{
        FrameBuilder, FrameLayout, FrameStamp, LogError, LogGeometry, NsId, RecordView,
        SegmentConfig, SegmentId, SegmentRotor, StagingConfig,
    };

    use super::Unplaced;

    /// What the rotation of a rotor closed for space answers, `point` fired in
    /// it.
    fn rotation(point: &'static str) -> Unplaced {
        fault::disarm_all();
        let (fs, log) = (MemFs::new(), PathBuf::from("log"));
        fs.create_dir_all(&log).expect("the log directory");
        let segment = SegmentConfig { segment_bytes: 16 << 10, ..Default::default() };
        let geometry = LogGeometry::new(StagingConfig::with_capacity(4 << 10), segment);
        let mut rotor =
            SegmentRotor::create_fresh_deferred(fs, log, geometry.expect("legal")).expect("rotor");
        fault::arm(inf_log::fault::PREALLOC_NO_SPACE, FaultSpec::Nth(1));
        let (report, _) = rotor.maintain_deferred(0).expect("a refusal for space");
        assert!(report.prealloc_failed && rotor.space_exhausted(), "VACUOUS closed");
        fault::arm(point, FaultSpec::Nth(1));
        loop {
            let mut frame = FrameBuilder::new();
            let value = [0x5A; 1000];
            frame.append(&RecordView::StringPostImage { ns: NsId(1), key: b"key", value: &value });
            let slot = match rotor.begin_frame_deferred(frame.frame_len(), 0) {
                Ok((slot, None)) => slot,
                Ok((_, Some(_))) => panic!("VACUOUS refused: the rotation made its segment"),
                Err(err) => {
                    fault::disarm_all();
                    return Unplaced::of(&err);
                }
            };
            let stamp = FrameStamp { epoch: 1, seq: 1, covered_lsn: 0 };
            let bytes = frame.finalize(slot.first_record_lsn(), stamp, FrameLayout::Packed);
            rotor.commit_frame(slot, bytes).expect("the frame");
        }
    }

    /// A frame with no slot waits for space where the rotation is refused for
    /// it, and stops the node over a failed barrier of the log directory, a
    /// cell closed for space or not.
    #[test]
    fn a_closed_cells_frame_waits_for_space_alone() {
        use inf_log::fault::{DIR_FSYNC_FAIL, PREALLOC_NO_SPACE};
        assert_eq!(rotation(PREALLOC_NO_SPACE), Unplaced::NoSpace);
        assert_eq!(rotation(DIR_FSYNC_FAIL), Unplaced::Stop);
    }

    /// Of every error a placing answers, a segment still filling and a lack of
    /// space wait, and no I/O error does.
    #[test]
    fn no_io_error_of_a_placing_waits() {
        let segment = SegmentId(1);
        assert_eq!(Unplaced::of(&LogError::NextNotReady { segment }), Unplaced::NextFilling);
        assert_eq!(Unplaced::of(&LogError::NoSpace { segment }), Unplaced::NoSpace);
        for code in [libc::EMFILE, libc::EIO, libc::EEXIST, libc::ENOSPC] {
            let source = std::io::Error::from_raw_os_error(code);
            assert_eq!(Unplaced::of(&LogError::Io { segment, source }), Unplaced::Stop, "{code}");
        }
    }
}

#[cfg(test)]
mod ack_map_tests {
    use std::rc::Rc;

    use inf_foundation::CellId;
    use inf_foundation::bounded::{CapCensus, CappedDeque, Reserve, Reserved};
    use inf_log::{Lsn, SegmentId};

    use super::{AckPoint, coalesce_ack_map};
    use crate::limits::{ACK_MAP, ACK_MAP_ENTRIES};

    fn lsn(off: u32) -> Lsn {
        Lsn::new(SegmentId(1), off)
    }

    fn census() -> Rc<CapCensus> {
        let (census, serve_mark) = CapCensus::new(CellId(0));
        serve_mark.take();
        census
    }

    fn map(census: &Rc<CapCensus>, ends: &[u32]) -> CappedDeque<AckPoint, Reserve> {
        let mut map = CappedDeque::new(ACK_MAP, census).expect("built");
        for &end in ends {
            let Reserved::Slot(slot) = map.reserve() else { panic!("room") };
            slot.publish(AckPoint { end: lsn(end), seq: u64::from(end), since: None });
        }
        map
    }

    fn ends(map: &CappedDeque<AckPoint, Reserve>) -> Vec<u32> {
        map.iter().map(|point| point.end.offset).collect()
    }

    /// Plain frames landing between two barriers collapse to the last
    /// written one: the gate reads the same seq at the next watermark.
    #[test]
    fn written_plain_frames_without_a_coverage_point_collapse_to_one() {
        let census = census();
        let mut m = map(&census, &[64, 128, 192, 256]);
        coalesce_ack_map(&mut m, lsn(256), |_, _| false);
        assert_eq!(ends(&m), [256]);
        assert_eq!(m.iter().map(|point| point.seq).collect::<Vec<_>>(), [256]);
    }

    /// A coverage point inside `a..b` (the linked sync on `a`, plain
    /// `b` behind it) keeps `a`: its acks release at `a`'s barrier.
    #[test]
    fn a_coverage_point_between_two_written_frames_keeps_the_earlier() {
        let census = census();
        let mut m = map(&census, &[64, 128, 192]);
        coalesce_ack_map(&mut m, lsn(192), |lo, hi| lo <= lsn(64) && lsn(64) < hi);
        assert_eq!(ends(&m), [64, 192]);
    }

    /// Entries behind the written prefix never merge — a standalone may
    /// still cover exactly the last written end.
    #[test]
    fn unwritten_frames_are_never_merged_into() {
        let census = census();
        let mut m = map(&census, &[64, 128, 192]);
        coalesce_ack_map(&mut m, lsn(64), |_, _| false);
        assert_eq!(ends(&m), [64, 128, 192]);
        coalesce_ack_map(&mut m, lsn(128), |_, _| false);
        assert_eq!(ends(&m), [128, 192]);
    }

    /// The map's cap admits what coalescing leaves at most: the frames
    /// behind the written prefix, one point per unfolded ledger entry and
    /// one more. A holder of its `Cap` takes the 60th and the 61st point
    /// and refuses the 62nd. Under the cap-minus-one plant it refuses the
    /// 61st, by this test's own token.
    #[test]
    fn the_ack_map_cap_admits_the_queue_the_ledger_and_one() {
        let bound =
            inf_log::limits::REORDER_WINDOW_FRAMES + inf_log::limits::FSYNC_LEDGER_ENTRIES + 1;
        assert_eq!(bound, ACK_MAP_ENTRIES);
        let census = census();
        let mut m = map(&census, &[]);
        for point in 1..=bound {
            let Reserved::Slot(slot) = m.reserve() else {
                panic!("ack-map-edge-short: the ack map refused point {point} of its {bound}");
            };
            slot.publish(AckPoint { end: lsn(point), seq: u64::from(point), since: None });
        }
        assert!(matches!(m.reserve(), Reserved::Full), "the 62nd point is refused");
    }
}

#[cfg(test)]
mod fill_tests {
    use super::*;
    use inf_log::FrameLayout;

    /// ADR-0277 D1, D2: a frame that nothing waits for holds below its
    /// layout's target inside the window, and seals at the target, at the
    /// window and off the policy. A packed frame has no padding.
    #[test]
    fn barrier_less_frame_holds_until_target_or_window() {
        let fill = FillConfig { aligned_target_bytes: 16 << 10, ..FillConfig::DESIGN_POINT };
        let t0 = Nanos::from_micros(10);
        let d = |frame_len: u32, since: Option<Nanos>, now: Nanos| {
            fill.decide(SealPlan::Plain, false, FrameLayout::Aligned, frame_len, since, now)
        };
        assert_eq!(d(2_400, None, t0), FillDecision::Hold, "first sight: the hold starts");
        assert_eq!(d(2_400, Some(t0), t0 + Nanos::from_micros(999)), FillDecision::Hold);
        assert_eq!(d(2_400, Some(t0), t0 + Nanos::from_micros(1_000)), FillDecision::Seal);
        assert_eq!(d(16 << 10, None, t0), FillDecision::Seal, "at the target");
        assert_eq!(d((16 << 10) - 100, None, t0), FillDecision::Seal, "padded to the target");
        assert_eq!(d((8 << 10) + 1, None, t0), FillDecision::Hold, "padded to 12 KiB: below");
        assert_eq!(d((12 << 10) + 1, None, t0), FillDecision::Seal, "padded to 16 KiB: at");
        assert_eq!(
            FillConfig::default().decide(
                SealPlan::Plain,
                false,
                FrameLayout::Aligned,
                100,
                None,
                t0
            ),
            FillDecision::Seal,
            "policy off"
        );
        let packed = |frame_len: u32, since: Option<Nanos>, now: Nanos| {
            fill.decide(SealPlan::Plain, false, FrameLayout::Packed, frame_len, since, now)
        };
        assert_eq!(packed((256 << 10) - 1, None, t0), FillDecision::Hold, "a byte below");
        assert_eq!(packed(256 << 10, None, t0), FillDecision::Seal, "at the packed target");
        let end = t0 + Nanos::from_micros(1_000);
        assert_eq!(packed(100, Some(t0), end), FillDecision::Seal, "at the window");
    }

    /// A frame whose plan carries a barrier is never held on either layout
    /// (ADR-0277 D1), nor one that a client waits for and whose plan is
    /// `Plain`. A waiting frame never reaches the policy: it takes a
    /// sealable plan.
    #[test]
    fn barrier_carrying_and_awaited_frames_are_never_held() {
        let t0 = Nanos::from_micros(10);
        for (plan, awaited) in [
            (SealPlan::WriteThrough, true),
            (SealPlan::LinkedFsync, true),
            (SealPlan::LinkedFsync, false),
            (SealPlan::Plain, true),
        ] {
            for layout in [FrameLayout::Aligned, FrameLayout::Packed] {
                assert_eq!(
                    FillConfig::DESIGN_POINT.decide(plan, awaited, layout, 100, None, t0),
                    FillDecision::Seal,
                    "{plan:?}, awaited {awaited}, {layout:?}"
                );
            }
        }
    }
}

/// M4.5-S43 (ADR-0092 D3): the group hold's pure decision, pinned.
#[cfg(test)]
mod group_hold_tests {
    use super::*;
    use inf_log::FrameLayout;

    const ARM: GroupHoldConfig = GroupHoldConfig::ARM;
    const T0: Nanos = Nanos(1_000_000);

    /// Off, a non-barrier plan, a write-through plan, and an aligned
    /// layout all seal: the FUA class and the fill policy's territory
    /// are never touched.
    #[test]
    fn only_a_flush_class_barrier_on_a_packed_segment_can_hold() {
        let off = GroupHoldConfig::default();
        assert!(!off.enabled());
        assert_eq!(
            off.decide(SealPlan::LinkedFsync, FrameLayout::Packed, 1, 8, None, T0),
            GroupDecision::Seal
        );
        for plan in [SealPlan::Plain, SealPlan::WriteThrough] {
            assert_eq!(
                ARM.decide(plan, FrameLayout::Packed, 1, 8, None, T0),
                GroupDecision::Seal,
                "{plan:?}"
            );
        }
        assert_eq!(
            ARM.decide(SealPlan::LinkedFsync, FrameLayout::Aligned, 1, 8, None, T0),
            GroupDecision::Seal
        );
    }

    /// A trickle (a round of one) never holds; a round that has
    /// re-arrived seals at once; a round still arriving holds from its
    /// first sight until the window elapses. The steady K = 1 FLUSH
    /// cadence is the case that matters: a barrier acked 4 of a
    /// population of 8 and the other 4 are uncovered (written as plain
    /// frames while the slot was busy) — the target is the population
    /// the completion measured, never the last frame's size (campaign
    /// A) and never what `LogWritten` sees (campaign B).
    #[test]
    fn holds_only_while_a_group_is_still_arriving_and_inside_the_window() {
        // Uncovered 4 against a population of 8 ⇒ hold; a target equal to
        // the uncovered count (the flaws) ⇒ seal — pinned so neither can
        // return.
        assert_eq!(
            ARM.decide(SealPlan::LinkedFsync, FrameLayout::Packed, 4, 8, None, T0),
            GroupDecision::Hold
        );
        assert_eq!(
            ARM.decide(SealPlan::LinkedFsync, FrameLayout::Packed, 4, 4, None, T0),
            GroupDecision::Seal
        );
        let plan = SealPlan::LinkedFsync;
        let packed = FrameLayout::Packed;
        assert_eq!(ARM.decide(plan, packed, 0, 1, None, T0), GroupDecision::Seal);
        assert_eq!(ARM.decide(plan, packed, 0, 0, None, T0), GroupDecision::Seal);
        assert_eq!(ARM.decide(plan, packed, 8, 8, None, T0), GroupDecision::Seal);
        assert_eq!(ARM.decide(plan, packed, 9, 8, None, T0), GroupDecision::Seal);
        // The episode's first sight holds; inside the window holds; at
        // the deadline seals whatever arrived.
        assert_eq!(ARM.decide(plan, packed, 3, 8, None, T0), GroupDecision::Hold);
        let since = Some(T0);
        assert_eq!(
            ARM.decide(plan, packed, 3, 8, since, T0 + Nanos::from_micros(249)),
            GroupDecision::Hold
        );
        assert_eq!(
            ARM.decide(plan, packed, 3, 8, since, T0 + Nanos::from_micros(250)),
            GroupDecision::Seal
        );
        // The round arriving mid-window seals before the deadline.
        assert_eq!(
            ARM.decide(plan, packed, 8, 8, since, T0 + Nanos::from_micros(100)),
            GroupDecision::Seal
        );
    }
}
