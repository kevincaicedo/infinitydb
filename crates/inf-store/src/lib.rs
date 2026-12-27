//! `inf-store` — per-cell records, index, string ops, TTL wheel, and slot
//! routing (master plan §7, milestones M0-E5, M1-E1/E2). Never sees a socket
//! or a RESP byte (§3.3): commands arrive as parsed arguments through
//! `inf-server`, time arrives injected as `Nanos` (L7), and memory is
//! attributed byte-exactly (L5). Since M2-S08 it consumes `inf-log`'s
//! effect/record vocabulary (ADR-0012 D1 / ADR-0015 D7) — it still never
//! opens a file.
#![forbid(unsafe_code)]
// ADR-0144 D1: a production `match` names every variant of its enum.
#![cfg_attr(
    not(test),
    deny(clippy::wildcard_enum_match_arm, clippy::match_wildcard_for_single_variants)
)]
// One thread writes the node's lines: `inf_runtime::lines`.
#![cfg_attr(not(test), deny(clippy::print_stderr, clippy::print_stdout))]

mod address_space;
mod catalog;
mod death;
mod demote;
mod doc;
mod evict;
mod extents;
/// Named fault points (M4.5-S04): inventory consumed by
/// `scripts/check-fault-points.sh` and armed by tests.
pub mod fault;
mod index;
mod index_alias;
mod index_backfill;
mod index_key;
mod index_maint;
#[cfg(feature = "doc")]
mod index_read;
#[cfg(feature = "doc")]
mod index_reconcile;
mod index_registry;
mod index_sidecar;
#[cfg(feature = "doc")]
mod index_trim;
mod instance;
mod keyspace;
pub mod limits;
mod live_set;
mod ns;
mod ordered;
mod record;
mod replay_note;
mod router;
#[cfg(feature = "doc")]
mod scan_read;
mod schedule;
mod store;
mod str_read;
mod tiered;
mod tiered_recover;
mod wall;
mod wheel;
mod write_accounting;

pub use address_space::{
    AddrClass, AddressSpace, AddressSpaceConfig, AddressSpaceReport, PadTarget, PlaceableLen,
    RecordLenMax, Room, TieringCounters, WindowFull,
};
pub use catalog::{
    CatalogError, DurableCatalog, IndexBook, IndexCatalog, IndexDeclaration, IndexDelta, IndexPair,
    IndexRebuild, NsCatalog, NsExport, Readiness, ReadinessDelta,
};
pub use death::DeathRun;
pub use demote::{DemoteStats, DemotionConfig, EvictionPressure, MUTABLE_PERMILLE_DEFAULT};
pub use doc::DocDomain;
#[cfg(feature = "doc")]
pub use doc::{
    JsonLogDecision, JsonRead, JsonScalarPatch, JsonSetOptions, JsonSetOutcome, ReplyLimit,
};
pub use evict::{EvictStats, EvictionPolicy};
pub use extents::{
    BLOB_MAX_BYTES_DEFAULT, BLOB_RECLAIM_PER_SLICE_DEFAULT, BLOB_THRESHOLD_DEFAULT, BlobConfig,
    BlobThreshold, ExtentRefs, ExtentStats, ReclaimCandidate, ReclaimOrigin,
};
pub use index::{
    ChainPos, HomeGroupCursor, Index, LegWork, MemoryMode, ProbeEnd, SlotMode, TieredMode,
    WalkCursor,
};
pub use index_alias::{AliasLimit, AliasTally, AliasView, AliasWalk};
pub use index_backfill::{
    BackfillBudget, BackfillInfo, BackfillPhase, BackfillProgress, BackfillTickStats, IdxSlotRanks,
};
#[cfg(feature = "doc")]
pub use index_key::IndexKeySink;
pub use index_key::{
    DecodedIndexKey, INDEX_KEY_ENCODING_VERSION, IndexKeyBuf, IndexKeyDecodeError, IndexKeyType,
    IndexScalar, KeySkip, compare_i64_f64, index_key_decode, index_key_encode,
    index_key_escape_prefix, index_scalar_coerce,
};
#[cfg(feature = "doc")]
pub use index_maint::IndexBracket;
#[cfg(feature = "doc")]
pub use index_maint::{AttachState, ParkedBy, StopCause, WalkToken};
pub use index_maint::{
    BRACKET_ENTRY_CAP, IDX_MAINT_RULES, IDX_MAINT_RULES_VERSION, IdxCounters, IdxMaintRefusal,
    IndexReplay, RebuildRecheck, RebuildRequest, RebuildStart, RebuildUnapplied,
    SCRATCH_RETAIN_BYTES, SCRATCH_RETAIN_ENTRIES,
};
#[cfg(feature = "doc")]
pub use index_maint::{MaintLimits, PathMutation, WriteClass};
#[cfg(feature = "doc")]
pub use index_read::{
    IndexBinding, IndexMember, IndexReadRefusal, IndexView, Members, PointRead, PointView, Resolved,
};
#[cfg(feature = "doc")]
pub use index_reconcile::{ReconcileBounds, ReconcileReport, ReconcileStep, Reconciled};
#[cfg(feature = "doc")]
pub use index_registry::validate_index_program;
pub use index_registry::{
    FIRST_INDEX_GENERATION, FIRST_INDEX_ID, INDEX_PROGRAM_MAX, INDEXES_PER_NODE_MAX,
    IndexBindError, IndexError, IndexId, IndexMemory, IndexRegistry, IndexSpec, IndexState,
    IndexTree, ReplicaState, SidecarBootDecision, SidecarRebuildReason, valid_index_name,
};
#[cfg(feature = "doc")]
pub use index_sidecar::SidecarLoader;
pub use index_sidecar::{SidecarBootInfo, SidecarBootRow};
#[cfg(all(feature = "doc", any(test, feature = "test-support")))]
pub use index_trim::AttachedTree;
#[cfg(feature = "doc")]
pub use index_trim::RECLAIM_QUEUE_RESIDENT_BYTES;
pub use inf_alloc::ArenaConfig;
#[cfg(feature = "doc")]
pub use scan_read::{
    LegStart, ScanBudget, ScanPos, ScanRecord, ScanRestart, ScanStep, ScanStop, ScanView,
    ScanVisitor, ScanWithin, ScanWork, SoftMark,
};
// One import point for the shared store↔log vocabulary (ADR-0015 D2/D5).
pub use inf_foundation::LogicalAddr;
pub use inf_foundation::{HashedKey, KeyHash, KeyHashId, KeyHasher};
pub use inf_log::{FsyncClass, NsId};
pub use instance::{InstanceIssuer, InstanceStamp};
pub use keyspace::{
    ConsumedRecord, DEFAULT_DBS, DISPLACE_REGISTER_CAP, EvictBudget, IdxBacking, IdxCreateReserved,
    IdxDropReserved, IdxLog, IdxRebuildReserved, Keyspace, KeyspaceSeed, PressureConfig,
    ReplayError, ReplayOutcome, Replayed, StateDigest, TIERED_VA_LIMIT_DEFAULT, TieredCreateError,
    TieredUsage, TrimAllowance, drive_record,
};
pub use limits::{NS_PATH_ENTRIES_MAX, PathEntriesMax, REPLY_STREAM_OWNERS_MAX};
pub use live_set::{FileLiveSet, LiveSet, MeasureStats};
pub use ns::{
    FIRST_NAMED_NS_ID, NsError, NsMode, NsSpec, TierSpec, ddl, is_default_name, valid_ns_name,
};
pub use ordered::{
    AppendError, FitState, Fixed8, Keep, KeyScheme, Need, ORDERED_KEY_MAX, OrderedCursor,
    OrderedMap, OrderedMapBacking, OrderedMapError, OrderedMapInvalid, OrderedMapMemory, PkRef,
    Taken, TreeStage, VarKey,
};
pub use record::{
    ColdKey, ColdKeyError, EXTENT_REF_LEN, ExtentRef, InternalDeadline, MAX_EXPIRE_MS, MAX_KEY_LEN,
    MAX_VAL_LEN, TypeTag, saturating_deadline,
};
pub use replay_note::ReplayFindings;
pub use router::SlotRouter;
#[cfg(feature = "test-support")]
pub use store::ExpiryAudit;
pub use store::{
    Answer, ArenaKind, CellHolds, CellLend, CellStore, CheckpointImage, CopyResult, CountClause,
    CountedAs, DiskFullCause, Encoding, EndCause, Ended, ExpireCond, ExpiryBudget, ExpiryStats,
    FabricIn, HeldMark, Lent, LiveBody, LogFullImage, MemoryReport, OpError, OpenAsk, OpenBody,
    OtherArenas, PostImage, Pulled, Refusals, Refused, ReplyCounts, SetCond, SetExpire, SetOptions,
    SetOutcome, StaleOrder, StallClock, StepWork, StoreConfig, StoreMut, StoreStats, StreamKind,
    StreamLimits, StreamOwner, SweepState, SweepStop, Ttl, TtlUpdate, TurnWork, Unheld, VersionKey,
    WheelNodesMax, WheelNodesMaxError, reply_hold_table_slots,
};
#[cfg(feature = "test-support")]
pub use store::{EffectKey, EffectOwner, FreedBody, RetainedEffect, RetainedRead, RetiredCause};
pub use str_read::StrRead;
pub use tiered::compact::{CompactionApplied, CompactionConfig, CompactionWork};
pub use tiered::need::NeedCounters;
pub use tiered::promote::PromotionCounters;
pub use tiered::replay::{
    BootHandedOver, DemoteProgress, Displaced, NoSpill, ReplayCounters, ReplayPhase, ReplayRefusal,
    ReplaySpill, ReplayWork, SettleProgress, TierReplay,
};
pub use tiered::select::select_whole_records;
pub use tiered::shadow::{
    COLLISION_KEY_PREFIX, KeyWindow, RebuildStep, SHADOW_PIN_CAP_DIVISOR, SHADOW_READS_IN_FLIGHT,
    SHADOW_TICKETS_CAP, SettleError, SettleOutcome, SettleReason, SettleSlot, ShadowCounters,
    ShadowProbe, ShadowRead, ShadowRebuild, ShadowRebuildError, ShadowRefusal, ShadowTicket,
    ShadowVerdict,
};
#[cfg(feature = "collision-oracle")]
pub use tiered::shadow::{filter_collision_pairs, forced_collision_pair, forced_collision_triple};
pub use tiered::{
    ColdCandidate, KeySearch, LandingOwed, LengthBound, LengthRefusal, Probed, RELOC_ORIGIN_CAP,
    RecordParts, SealedFiles, Standing, TierFileBytes, TieredLookup, TieredTable,
};
pub use tiered_recover::{
    IdChunks, MapEnded, MapStep, MapWork, NsTierMap, RecoveredTier, TierRecoverStats,
    apply_blob_ref_entries, apply_blob_ref_section, apply_live_set_entries, apply_live_set_section,
    apply_ref_entries, apply_ref_section, recover_tiered_ns,
};
pub use wall::WallAnchor;
pub use write_accounting::{
    WriteAccounting, WriteAccountingTotals, WriteAmpSummary, WriteAmplification,
};

#[cfg(test)]
#[path = "../../../tests/build_profile.rs"]
mod build_profile;
#[cfg(all(test, feature = "doc"))]
mod key_hash_tests;
