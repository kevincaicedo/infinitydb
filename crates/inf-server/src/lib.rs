//! `inf-server` — dispatch and transports (master plan §20). M0 contents:
//! the command execution layer (M0-S15) mapping parsed argv through the
//! `inf-wire` registry onto `inf-store` ops with RESP2/RESP3 replies, and
//! the node assembly: [`ServerPlane`], one cell's complete data plane over
//! any backend driver (`infinityd` = uring/kqueue, `inf-sim` = sim).
//!
//! `unsafe` posture (M2-S08, ADR-0015 D4): `deny` at the crate root with
//! exactly one audited opt-out module (`log_bytes` — see `SAFETY.md`).
#![deny(unsafe_code)]
// ADR-0144 D1: a production `match` names every variant of its enum.
#![cfg_attr(
    not(test),
    deny(clippy::wildcard_enum_match_arm, clippy::match_wildcard_for_single_variants)
)]
// One thread writes the node's lines: `inf_runtime::lines`.
#![cfg_attr(not(test), deny(clippy::print_stderr, clippy::print_stdout))]

mod admin;
mod cache_boot;
mod ckpt;
mod clients;
mod config;
mod control;
mod data_dir_lock;
mod descriptors;
mod durable;
mod exec;
pub mod fault;
mod glob;
mod io_properties;
#[cfg(feature = "doc")]
mod json;
mod key_hash;
pub mod limits;
mod log_bytes;
mod loop_snapshot;
mod plane;
mod process_info;
mod pubsub;
mod readahead;
mod recover;
// What commands the lane and lands its frames. Nothing constructs it while the swap's site is
// the unit's authority: the attribute goes with the first plane that owns a root.
#[cfg_attr(not(test), expect(dead_code, reason = "no plane commands a root yet"))]
mod root_cell;
// No plane starts a lane until the swap's site is deleted: the attribute goes with the
// first caller, and what the compiler then names unused is decided item by item.
#[cfg_attr(not(test), expect(dead_code, reason = "no plane starts a root lane yet"))]
mod root_lane;
mod tier_cell;
mod tier_retire;
mod topology;

/// Process exit code for a durable fail-stop: an fsync or log-write error
/// freezes the watermark — no ack for the affected batch ever fires — and
/// the process exits with this code (the fsyncgate rule, ADR-0020 D3); so
/// does durable state this node cannot serve, a namespace change `META`
/// holds that a cell cannot apply (ADR-0189 D4). The stderr line names the
/// arm. Boot-recovery failure keeps exit code 1 (`infinityd`'s
/// `take_boot_error` path).
pub const EXIT_DURABLE_FAILSTOP: i32 = 3;

pub use cache_boot::{CacheBootGroup, CacheBootPermit};
pub use ckpt::{CkptStats, ManifestStats};
pub use clients::{ClientAdmission, ClientInfo, ClientRegistry};
pub use config::{
    BootCapacity, BootCapacityRefused, ConfigSetError, ConfigStore, MAXMEMORY_POLICIES, ReloadClass,
};
pub use control::{
    BoardObservation, BoardSweep, CellIssuer, CellRecoverySlot, CheckpointEpoch, CkptBoard,
    CkptCredit, CkptFinalCredit, CkptIssuers, CkptQuota, CkptSpace, CkptTarget, ControlBootRefused,
    ControlHandle, ControlInbox, DROPPED_NS_MAX, DdlGauges, DdlTicket, DetachedControl,
    INDEX_SLOTS, IndexBoard, IndexGenerationReservation, IndexIdReservation, IssuerMismatch,
    IssuerRefused, LastSave, MemoryBoard, NsIdReservation, RecoveryBoard, SpawnedControl,
    SweepStep, TombstoneGauges, load_catalog, load_catalog_from, spawn as spawn_control,
    spawn_in as spawn_control_in,
};
#[cfg(feature = "test-support")]
pub use data_dir_lock::hold_for_test;
pub use data_dir_lock::{
    DataDirLock, DataDirLockError, HolderProcess, LOCK_FILE, LockHolder, TryHold, holder_text,
};
pub use durable::{
    DeviceConfig, DrainHold, DurableConfig, DurableStats, FillConfig, GroupDecision,
    GroupHoldConfig, RecoverConfig,
};
#[cfg(feature = "doc")]
pub use exec::PathCacheKeyMismatch;
#[doc(hidden)]
pub use exec::parse_cursor;
pub use exec::{
    COLD_GAUGES, ColdGauge, ConnCx, ConnNamespace, NodeInfo, NodeState, TIER_FLUSH_GAUGES,
    TierFlushGauge, execute, execute_slices, stall_request,
};
pub use glob::glob_match;
#[cfg(feature = "doc")]
pub use inf_doc::limits::{
    PROGRAM_CACHE_ENTRIES_MAX, ProgramCacheCapacity, ProgramCacheCapacityError,
};
pub use inf_log::ckpt::{DEFAULT_CKPT_INTERVAL_BYTES, DEFAULT_REPLAY_BYTES_PER_S};
pub use inf_log::fs::{StdSegmentFile, StdSegmentFs};
#[cfg(feature = "doc")]
pub use json::{JSON_REPLY_SHAPES, ReplyShape};
#[doc(hidden)]
#[cfg(feature = "doc")]
pub use plane::parse_json_mget_leg;
#[doc(hidden)]
pub use plane::{
    LivePageSpans, parse_array_header, parse_counts, parse_live_page, parse_scan_head,
    parse_take_reply,
};
#[doc(hidden)]
pub use process_info::stat::cpu_microseconds as process_stat_cpu_microseconds;
pub use process_info::{ProcessBoard, ProcessSample, ProcessSampler};
// M2-S18 (ADR-0020 D6/D7): the sim tier's disk, re-exported for the
// assembly/simulator tier exactly like `StdSegmentFs` above — bins name
// `inf-server` only (dep-DAG).
pub use inf_log::fs::sim::{DeviceFault, SimDisk, SimDiskConfig, StallConfig};
// Durable-config vocabulary re-exported for the assembly tier: bins name
// `inf-server` only (dep-DAG), and `DurableConfig`'s fields are these
// types — an assembly cannot fill one without naming them.
pub use descriptors::boot_descriptors;
pub use inf_log::{
    CkptConfig, DEFAULT_FUA_MAX_FRAME_BYTES, DEFAULT_MAX_FRAME_LEN, DEFAULT_RECYCLE_SLOTS,
    DEFAULT_SEGMENT_BYTES, FRAME_ALIGN, FramesInFlight, LogGeometry, LogGeometryError,
    MAX_FRAMES_IN_FLIGHT, PoolWaitBound, PreallocPolicy, SegmentConfig, SegmentIoMode,
    StagingConfig, least_segment_bytes, max_sealed_frame_bytes, max_staging_capacity_bytes,
};
pub use io_properties::{
    IO_PROPERTIES_FILE, IoProperties, IoPropertiesError, IoPropertiesSource, IoProvenance,
};
pub use key_hash::{
    KEY_HASH_FILE, KeyHashBinding, KeyHashError, KeyHashSource, create_key_hash,
    directory_has_data, load_key_hash, parse_key_hash, render_key_hash, resolve_key_hash,
    verify_key_hash_binding,
};
pub use loop_snapshot::LoopSnapshot;
#[cfg(all(feature = "doc", feature = "test-support"))]
#[doc(hidden)]
pub use plane::BenchRig;
#[cfg(all(feature = "doc", feature = "test-support"))]
pub use plane::BracketPlant;
#[doc(hidden)]
pub use plane::{
    Charged, ConnReplies, HeldPushes, LegReceivers, RepliesHeld, ReplyBuffers, ReplyGrant, Spent,
};
pub use plane::{
    ConnOwners, ExecOrigin, ExecScope, NoopObserver, Observed, OwnedOutcome, PlaneBuildError,
    PlaneObserver, RetainedStep, ServerPlane, ShortDispatches, StopHold, StopPhase, StopReport,
    StreamEvent, TimerAssemblyError, TimerRole, fold_live_entries,
};
pub use plane::{MeshConfigRefused, checked_mesh_config};
pub use readahead::boot_prefetch_threads_spawned;
// Harness-facing (batch 61): the compat harness reserves ports with the
// node's own bind-only probe; `inf-server` already owns the socket-facing
// assembly, so no new dep-DAG edge.
pub use inf_runtime::net::probe_addr_unowned;
#[doc(hidden)]
pub use recover::AttestedEnd;
#[cfg(feature = "test-support")]
pub use recover::open_cell_log;
pub use recover::{
    RECOVERY_UNITS, RecoverPhase, RecoverPhases, RecoverStats, RecoverUnits, RecoveredLog,
    Recovery, RecoveryProgress, RecoveryUnit, STEP_FACT_FIELDS, StepFacts, Unattested, UnitEntry,
    UnitPhase,
};
pub use tier_cell::TierQuiescence;
pub use tier_retire::{
    BootReservation, BootTerm, CellPart, CellWake, DetachedTier, FinalClose, JobKind, JobPos,
    RetireJob, RetireLane, RetireOutcome, RetireResult, RetireStep, RetireWorker, RetryCause,
    TierBoot, TierLifetimeBoot, TierShared, TransportPhase,
};
#[cfg(any(test, feature = "test-support"))]
pub use tier_retire::{CutCustody, cut_for_sim, retire_with};

/// The tier lifetimes' measured terms beside the boot reservation's bill
/// (ADR-0148 D4): bytes a cell's position table and the node's writer book
/// take, inside the plane's and the writer's own allocations.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct TierMeasuredTerms {
    pub position_table_bytes: usize,
    pub writer_book_bytes: usize,
}

/// [`TierMeasuredTerms`] as built.
#[must_use]
pub const fn tier_measured_terms() -> TierMeasuredTerms {
    TierMeasuredTerms {
        position_table_bytes: tier_cell::position_table_bytes(),
        writer_book_bytes: control::writer_book_bytes(),
    }
}
pub use topology::{
    TOPOLOGY_FILE, TopologyError, TopologySource, create_topology, load_topology, parse_topology,
    render_topology, resolve_topology,
};
