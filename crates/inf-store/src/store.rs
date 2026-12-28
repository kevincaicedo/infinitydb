//! `CellStore` (M0-S15 substrate, extended by M1-E1/E2): the
//! single-threaded, cell-local string engine — records in the
//! [`Arena`](inf_alloc::Arena), addresses in the
//! [`Index`](crate::index::Index), expiry lazy on read **plus** the
//! expiry schedule (the hierarchical wheel and the sweep, ADR-0008 A1)
//! driven by budgeted [`expire_tick`](StoreMut::expire_tick) MAINTAIN
//! slices.
//!
//! Every operation takes `now: Nanos` from the caller — time is injected
//! (L7), so the store is deterministic and DST-able. Memory accounting is
//! byte-exact by construction (L5): the arena tracks live/slack/resident,
//! the index reports its table bytes, the wheel reports pool + slot bytes,
//! and [`MemoryReport`] exposes the frozen attribution domains.
//!
//! Deviation from the freeze sketch (recorded in the ledger): mutating ops
//! return `Result<_, OpError>` where the sketch had bare values — arena
//! budget exhaustion (`OpError::OutOfMemory`) is a real outcome the command
//! layer must surface as an error reply, and panicking on allocation
//! pressure is forbidden by the engineering rules.

use inf_alloc::{Arena, ArenaAddr, ArenaConfig};
use inf_foundation::time::Nanos;
use inf_foundation::{HashedKey, KeyHasher};

use crate::doc::{self, DocStore};
use crate::evict::{self, EvictState, EvictStats, EvictionPolicy, Tracking};
use crate::index::{ChainPos, Index, WalkCursor};
use crate::instance::InstanceIssuer;
use crate::limits::PathEntriesMax;
use crate::record::{
    HEADER_LEN, InternalDeadline, MAX_EXPIRE_MS, MAX_KEY_LEN, MAX_VAL_LEN, RecordKind, RecordSpec,
    RecordView, TypeTag, flags_ref_decrement, flags_ref_saturate, flags_ref_write,
};
use lifecycle::RecordIndex;
pub(crate) use lifecycle::{RecordWrite, WriteKind};

pub use crate::wheel::{ExpiryBudget, WheelNodesMax, WheelNodesMaxError};

mod holds;
mod lifecycle;
mod scan;

pub use holds::{
    Answer, ArenaKind, CellHolds, CellLend, CountClause, CountedAs, EndCause, Ended, FabricIn,
    HeldMark, Lent, LiveBody, OpenAsk, OpenBody, OtherArenas, Pulled, Refusals, Refused,
    ReplyCounts, StaleOrder, StallClock, StepWork, StoreMut, StreamKind, StreamLimits, StreamOwner,
    TurnWork, Unheld, VersionKey, reply_hold_table_slots,
};
pub(crate) use holds::{
    CellStores, HeldArena, NamedStore, Own, OwnStep, StoreKey, hold_reference_bytes,
};
#[cfg(feature = "test-support")]
pub use holds::{EffectKey, EffectOwner, FreedBody, RetainedEffect, RetainedRead, RetiredCause};
pub(crate) use holds::{retained_cause, retained_key};

// ---- shared data definitions (behaviour lives in the child modules) ----------

/// Configuration for [`CellStore::new`].
#[derive(Copy, Clone, Debug)]
pub struct StoreConfig {
    /// The key hash's secret (ADR-0232): injected — a data directory's
    /// `key-hash.toml`, a simulator's seed, a test's fixed default — and
    /// the same value on every store of one node. Never a constant.
    pub hasher: KeyHasher,
    /// Record arena settings (chunk size, resident budget).
    pub arena: ArenaConfig,
    /// Index pre-sizing (entries before the first rehash).
    pub initial_keys: usize,
    /// Seed for the eviction RNG stream (Morris rolls, random-policy slots).
    /// `Keyspace` derives a per-db and a per-namespace stream from it. It
    /// defaults to 0, and neither the binary nor the simulator sets it.
    pub evict_seed: u64,
    /// Document arena settings (ADR-0037; unused without the `doc` feature).
    pub doc_arena: ArenaConfig,
    /// Documents at or below this many idoc bytes live inline in the record
    /// value (ADR-0037 D2 — **Proposed** default, measured at S20).
    pub doc_inline_bytes_max: usize,
    /// Eligibility floor (idoc bytes) for tree-form residency. Since
    /// ADR-0046 ingest never auto-morphs (default `usize::MAX`): documents
    /// reside as tape at every size, because the mutation engine is
    /// tape-native and the tree form costs 1.85–4.3× tape RSS. Lowering
    /// this restores the pre-ADR-0046 ingest morph (forced-form A/B arms,
    /// forced-tree tests); `json_morph` remains the explicit seam.
    pub doc_morph_bytes_min: usize,
    /// Repeated-key interning experiment (ADR-0038) — default off, and off
    /// for the M3 release regardless of the A/B (plan §2 cut line).
    pub doc_intern_keys: bool,
    /// Maximum JSON nesting depth of a stored document, at ingest and after
    /// every path mutation (M3-S07; ADR-0169 D3). Default and ceiling: the
    /// format's `inf_doc::limits::DEPTH_MAX`, which clamps it — configurable
    /// downward only. Per-namespace override rides the S11 command surface
    /// (the parser is constructed with the namespace's resolved limits).
    pub doc_max_depth: usize,
    /// Maximum document size (M3-S07), applied to both axes of the dual
    /// bound: input text bytes (reject before the structural index
    /// allocates) and encoded body bytes (incremental during stage 2 —
    /// small-token documents can encode larger than their text). The text
    /// axis defaults to the 16 MiB − 1 format ceiling; the body axis is
    /// clamped to `limits::DOC_BODY_BYTES_MAX`, what one `DocFull` carries
    /// (ADR-0169 D2). Configurable downward only.
    pub doc_max_bytes: usize,
    /// Maximum JSONPath text bytes per command (M3-S11; ADR-0217 D12's
    /// `doc_max_path_bytes`). The S10 program cache enforces it before
    /// the lookup so lower-capped namespaces never hit an over-cap cached
    /// program; the 64 KiB format ceiling clamps upward drift.
    pub doc_max_path_bytes: usize,
    /// Maximum path-evaluation match set per command (M3-S11 wires the
    /// key ADR-0217 D6 names): a declared product limit — the
    /// pathological `$..*` mutation otherwise plans unboundedly.
    pub doc_max_path_matches: u32,
    /// The entries one `JSON.*` command or `INF.QL` leg may pass on this
    /// store (ADR-0244 D1): its namespace's `PATH-ENTRIES-MAX`, copied from
    /// the spec at the store's one build, else the ceiling.
    pub doc_max_path_entries: PathEntriesMax,
    /// Maximum RESP bytes of one `JSON.*` command's whole reply, framing
    /// included (ADR-0099 A1): a reply is not bounded by `doc_max_bytes` —
    /// path repetition, duplicate union members, `$..*` amplification and
    /// client-supplied `INDENT`/`NEWLINE`/`SPACE` multiply it. The
    /// default provably admits every single-document reply (worst
    /// escape amplification is 6 × (16 MiB − 1) + 2 ≈ 100.7 MB) and cuts
    /// off only amplified shapes; a crossing answers `ERR reply too large`
    /// before the command's effect.
    pub doc_max_reply_bytes: usize,
    /// Wheel nodes this store may hold (ADR-0008 A1 rule 7). Past it a
    /// record with a deadline is swept instead of scheduled.
    pub wheel_nodes_max: WheelNodesMax,
}

impl Default for StoreConfig {
    fn default() -> StoreConfig {
        StoreConfig {
            hasher: KeyHasher::default(),
            arena: ArenaConfig::default(),
            initial_keys: 0,
            evict_seed: 0,
            doc_arena: ArenaConfig::default(),
            doc_inline_bytes_max: 512,
            doc_morph_bytes_min: usize::MAX,
            doc_intern_keys: false,
            doc_max_depth: DOC_MAX_DEPTH_DEFAULT,
            doc_max_bytes: DOC_MAX_BYTES_DEFAULT,
            doc_max_path_bytes: DOC_MAX_PATH_BYTES_DEFAULT,
            doc_max_path_matches: DOC_MAX_PATH_MATCHES_DEFAULT,
            doc_max_path_entries: PathEntriesMax::CEILING,
            doc_max_reply_bytes: DOC_MAX_REPLY_BYTES_DEFAULT,
            wheel_nodes_max: WheelNodesMax::MAX,
        }
    }
}

/// M3-S07/S11 limit defaults as literals — slim builds have no `inf_doc`
/// to name the ceilings; the doc-feature assert below makes drift a
/// compile error.
const DOC_MAX_DEPTH_DEFAULT: usize = 128;
const DOC_MAX_BYTES_DEFAULT: usize = 0xFF_FFFF;
const DOC_MAX_PATH_BYTES_DEFAULT: usize = 4096;
const DOC_MAX_PATH_MATCHES_DEFAULT: u32 = 65_536;
const DOC_MAX_REPLY_BYTES_DEFAULT: usize = 128 << 20;

// ADR-0099's admissibility proof pinned as arithmetic: the worst
// single-document reply (every byte a control character, 6-byte
// `\u00xx` escapes, plus quotes) fits the default reply budget, so
// only amplified shapes can ever be refused at the default.
const _: () = assert!(6 * DOC_MAX_BYTES_DEFAULT + 2 < DOC_MAX_REPLY_BYTES_DEFAULT);

#[cfg(feature = "doc")]
const _: () = {
    assert!(DOC_MAX_DEPTH_DEFAULT == inf_doc::limits::DEPTH_MAX);
    assert!(DOC_MAX_BYTES_DEFAULT == inf_doc::limits::DOC_BYTES_MAX);
    assert!(DOC_MAX_PATH_BYTES_DEFAULT == inf_doc::path::PATH_BYTES_DEFAULT);
};

/// Typed operation failure surfaced to the command layer.
#[derive(Copy, Clone, PartialEq, Eq, Debug)]
pub enum OpError {
    /// Value is not a 64-bit integer string (INCR family).
    NotInt,
    /// Integer overflow/underflow (INCR family).
    Overflow,
    /// Value is not a parseable float (INCRBYFLOAT).
    NotFloat,
    /// Float op produced NaN/Infinity (INCRBYFLOAT).
    NanOrInf,
    /// Arena budget exhausted — backpressure, not a panic.
    OutOfMemory,
    /// Key or value exceeds the v0 record bounds.
    TooLarge,
    /// The record's type does not admit this operation (ADR-0037 D6): a
    /// string mutation on a document, a `json_*` call on a string, or a
    /// document edit in a non-editable physical form. Maps to Redis
    /// `WRONGTYPE` at the command layer.
    WrongType,
    /// Disk admission refused a tiered placement (M4-S21, ADR-0063 D1):
    /// the namespace's disk budget is exhausted or the device is.
    /// Refusal mutates nothing; reads, deletes, expiry and, at a full budget,
    /// in-place updates proceed. Maps to the `DISKFULL` extension error at the
    /// command layer.
    DiskFull(DiskFullCause),
    /// The index-maintenance bracket refused the mutation before any
    /// state changed (M4.5-S04, ADR-0072 D7.1) — plan-then-commit
    /// reservation or the entry-set cap.
    IndexMaintenance(crate::index_maint::IdxMaintRefusal),
}

/// Why disk admission refused (ADR-0063 D1) — the error payload carries
/// the numbers the operator needs, the `TierVaLimitExceeded` structured
/// precedent.
#[derive(Copy, Clone, PartialEq, Eq, Debug)]
pub enum DiskFullCause {
    /// `DISK-BUDGET` exhausted: the admission projection reached
    /// `budget − reserve`. Snapshot values from the last admission
    /// refresh (ADR-0063 D2 — the cached-verdict cadence).
    Budget {
        /// `disk_used` at the last refresh (tier files + extents).
        used: u64,
        /// The configured `DISK-BUDGET`.
        budget: u64,
    },
    /// The device itself refused a tier write with ENOSPC (the latched
    /// leg — cleared automatically by the next successful flush
    /// barrier).
    Device,
}

/// `SET` condition (NX/XX shapes).
#[derive(Copy, Clone, PartialEq, Eq, Debug, Default)]
pub enum SetCond {
    #[default]
    Always,
    /// Apply only if absent (`SETNX`, `SET .. NX`).
    IfAbsent,
    /// Apply only if present (`SET .. XX`).
    IfPresent,
}

/// `SET` expiry behavior.
#[derive(Copy, Clone, PartialEq, Eq, Debug, Default)]
pub enum SetExpire {
    /// Drop any existing TTL (plain `SET` semantics).
    #[default]
    Clear,
    /// Keep the existing TTL (`SET .. KEEPTTL`).
    Keep,
    /// Absolute deadline (`SET .. EX/PX/EXAT/PXAT`).
    At(Nanos),
    /// A deadline before the clock's origin ([`InternalDeadline`]): the
    /// write removes the key and stores nothing.
    BeforeOrigin,
}

impl From<InternalDeadline> for SetExpire {
    fn from(deadline: InternalDeadline) -> SetExpire {
        match deadline {
            InternalDeadline::At(at) => SetExpire::At(at),
            InternalDeadline::BeforeOrigin => SetExpire::BeforeOrigin,
        }
    }
}

/// Options for [`StoreMut::set`].
#[derive(Copy, Clone, Debug, Default)]
pub struct SetOptions {
    pub cond: SetCond,
    pub expire: SetExpire,
    /// Return the previous value (`SET .. GET`, `GETSET`).
    pub get_old: bool,
}

/// Result of [`StoreMut::set`]. `old` is populated only when
/// `SetOptions::get_old` requested it (it costs a copy).
#[derive(Clone, PartialEq, Eq, Debug)]
pub enum SetOutcome {
    Applied { old: Option<Vec<u8>> },
    Skipped { old: Option<Vec<u8>> },
}

/// Post-mutation view of one key for durable effect emission (M2-S08):
/// borrowed value bytes plus the store's absolute internal deadline in
/// milliseconds (`None` = no TTL). See [`CellStore::post_image`].
#[derive(Copy, Clone, Debug)]
pub struct PostImage<'a> {
    pub value: &'a [u8],
    pub expire_at_ms: Option<u64>,
}

/// Canonical value emitted by the fuzzy-checkpoint/digest walker. Store
/// handles and cadence bytes never escape this boundary (ADR-0043 D7).
#[derive(Copy, Clone, Debug)]
pub enum CheckpointImage<'a> {
    String(&'a [u8]),
    #[cfg(feature = "doc")]
    JsonDoc {
        lineage: inf_log::DocLineage,
        version: u32,
        idoc: &'a [u8],
    },
}

/// One post-command durable full image, resolved exactly once. The string
/// arm borrows store bytes; the document arm owns canonical idoc because
/// tree freeze/key uninterning crosses the store-local representation seam.
pub enum LogFullImage<'a> {
    String(PostImage<'a>),
    #[cfg(feature = "doc")]
    JsonDoc(crate::doc::JsonLogDecision),
}

/// `EXPIRE` condition flags (NX/XX/GT/LT).
#[derive(Copy, Clone, PartialEq, Eq, Debug, Default)]
pub enum ExpireCond {
    #[default]
    Always,
    /// `NX`: only when no expiry exists.
    IfNoExpiry,
    /// `XX`: only when an expiry exists.
    IfHasExpiry,
    /// `GT`: only when new > current (no expiry counts as infinite).
    IfGreater,
    /// `LT`: only when new < current.
    IfLess,
}

/// `TTL`/`PTTL` answer.
#[derive(Copy, Clone, PartialEq, Eq, Debug)]
pub enum Ttl {
    Missing,
    NoExpiry,
    Ms(u64),
}

/// TTL side effect of `GETEX` (M1-S01).
#[derive(Copy, Clone, PartialEq, Eq, Debug, Default)]
pub enum TtlUpdate {
    /// Plain `GETEX` — read only.
    #[default]
    Keep,
    /// `GETEX .. PERSIST`.
    Persist,
    /// `GETEX .. EX/PX/EXAT/PXAT` absolute deadline.
    At(Nanos),
    /// A deadline before the clock's origin ([`InternalDeadline`]): the
    /// read answers, then the key is deleted.
    BeforeOrigin,
}

impl From<InternalDeadline> for TtlUpdate {
    fn from(deadline: InternalDeadline) -> TtlUpdate {
        match deadline {
            InternalDeadline::At(at) => TtlUpdate::At(at),
            InternalDeadline::BeforeOrigin => TtlUpdate::BeforeOrigin,
        }
    }
}

/// `OBJECT ENCODING` answer for string records (M1-S02). Derived from the
/// value plus the record's raw flag — matching Redis's `int`/`embstr`/`raw`
/// classification (embstr threshold 44, byte-surgery forces raw).
#[derive(Copy, Clone, PartialEq, Eq, Debug)]
pub enum Encoding {
    Int,
    Embstr,
    Raw,
}

impl Encoding {
    pub fn name(self) -> &'static str {
        match self {
            Encoding::Int => "int",
            Encoding::Embstr => "embstr",
            Encoding::Raw => "raw",
        }
    }
}

/// A record exported for cross-db COPY (M1-S08). Document exports carry
/// canonical frozen tape bytes as `value` (ADR-0037 D3).
#[derive(Clone, Debug)]
pub(crate) struct ExportedRecord {
    pub value: Vec<u8>,
    pub expire_at_ms: Option<u64>,
    pub kind: RecordKind,
}

/// `COPY` outcome (M1-S02).
#[derive(Copy, Clone, PartialEq, Eq, Debug)]
pub enum CopyResult {
    Copied,
    SourceMissing,
    DestinationExists,
}

/// One [`StoreMut::expire_tick`] slice result (M1-S05). `lag_ms` is the
/// `expiry_debt` backlog metric: how far the wheel cursor still trails `now`
/// after the slice (0 = caught up); the MAINTAIN caller escalates budgets on
/// it while foreground latency stays protected.
#[derive(Copy, Clone, Default, Debug)]
pub struct ExpiryStats {
    /// Nodes the wheel fired this slice — the unit of `max_fires`. A fire
    /// is one group walk (ADR-0227 D9's bounds) and at most
    /// `IDX_ALIAS_GROUP_MAX` reaps, whatever its answer (ADR-0008 A1 rule
    /// 5). [`fires_charged`](Self::fires_charged) is what a slice spends.
    pub fired: u64,
    /// Records the wheel's fires reaped this slice.
    pub reaped: u64,
    /// Fires that found no member of their key hash (ADR-0008 A1 O1: 0).
    pub stale: u64,
    /// Cursor work performed (ms steps + fast-forward jumps).
    pub steps: u32,
    /// Backlog: milliseconds the wheel still trails `now` (0 = caught up).
    pub lag_ms: u64,
    /// Live wheel nodes after the slice — one per scheduled key hash,
    /// tombstones excluded (per store; summed by the keyspace fold).
    pub armed: u64,
    /// Fires that re-filed their node at a later deadline (rule 5).
    pub refiled: u64,
    /// Records the expiry sweep reaped this slice (rule 6).
    pub swept: u64,
    /// Index slots the expiry sweep walked this slice.
    pub sweep_slots: u32,
    /// Where the sweep stands after the slice.
    pub sweep: SweepState,
    /// Why the sweep stopped this slice (the keyspace rotation parks its
    /// hand at the first store whose sweep an earlier store's slots
    /// withheld).
    pub sweep_stop: SweepStop,
    /// Tombstone nodes still linked after the slice (rule 4).
    pub tombstones: u64,
}

impl ExpiryStats {
    /// What the slice spent of its fire budget, in the unit the store's
    /// own wheel and sweep budget: its fires, whatever each reaped, and
    /// its sweep reaps (ADR-0008 A1 rule 5). The one charge the keyspace
    /// rotation and the cell's Maintenance class both read.
    #[must_use]
    pub fn fires_charged(&self) -> u64 {
        self.fired + self.swept
    }
}

/// The expiry sweep's standing (ADR-0008 A1 rule 6). `Idle` means no
/// event owes a pass, so every record with a deadline has a wheel node.
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq)]
pub enum SweepState {
    #[default]
    Idle,
    /// A pass is owed: under way since `pass_began_ms`, or (`None`) begins
    /// at the next slice. `completed_pass_began_ms` is when the last pass
    /// that vouches for every record began, since the sweep left `Idle`:
    /// one no index rebuild voided and no owed event but its own refusals
    /// dirtied. A write refused while a pass walks may sit behind its
    /// cursor, so that pass completes nothing here.
    Walking { pass_began_ms: Option<u64>, completed_pass_began_ms: Option<u64> },
}

impl SweepState {
    /// The sweep owes nothing a drain frozen at `t_ms` must wait for:
    /// idle, or its last vouching pass began at or after `t_ms` (it
    /// visited every record present when it ended).
    #[must_use]
    pub fn settled_since(self, t_ms: u64) -> bool {
        match self {
            SweepState::Idle => true,
            SweepState::Walking { completed_pass_began_ms, .. } => {
                completed_pass_began_ms.is_some_and(|began| began >= t_ms)
            }
        }
    }

    /// The keyspace fold: the least-settled store decides.
    #[must_use]
    pub fn fold(self, other: SweepState) -> SweepState {
        match (self, other) {
            (SweepState::Idle, other) | (other, SweepState::Idle) => other,
            (
                SweepState::Walking { pass_began_ms: a, completed_pass_began_ms: x },
                SweepState::Walking { pass_began_ms: b, completed_pass_began_ms: y },
            ) => SweepState::Walking { pass_began_ms: a.min(b), completed_pass_began_ms: x.min(y) },
        }
    }
}

/// What the O(N) schedule audit found (test-support; ADR-0008 A1).
#[cfg(any(test, feature = "test-support"))]
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq)]
pub struct ExpiryAudit {
    /// Live wheel nodes (membership entries).
    pub armed: u64,
    /// Tombstone nodes still linked.
    pub tombstones: u64,
    /// The most tombstones linked in one wheel list: at most 1 until a
    /// tick drains or cascades a list (rule 4's per-list-epoch premise).
    pub list_tombstones_max: u64,
    /// Records with a deadline (the census).
    pub ttl_live: u64,
    /// Membership entries whose node no slot list reaches (O1).
    pub orphans: u64,
    /// The sweep owed nothing when the audit ran: the two record checks
    /// below ran (a walking sweep owes its records a visit, so they are
    /// idle-scoped and read 0 otherwise).
    pub sweep_idle: bool,
    /// Records with a deadline whose hash has no node (I7).
    pub unscheduled: u64,
    /// Records with a deadline whose hash's node files after it + 1 (I4).
    pub late: u64,
}

/// Why one slice's sweep stopped.
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq)]
pub enum SweepStop {
    /// Nothing was owed.
    #[default]
    NotOwed,
    /// A pass ended: a slice stops at a pass boundary.
    PassEnd,
    /// The sweep-slot or fire budget ran out mid-pass (or before it
    /// began); the pass resumes at its next slot on a later slice.
    Budget,
}

/// Always-on store counters (feeds `INFO stats`/`keyspace` and the M1
/// expiry oracles). Plain fields — the store is single-threaded (L1).
#[derive(Copy, Clone, Default, Debug)]
pub struct StoreStats {
    pub keyspace_hits: u64,
    pub keyspace_misses: u64,
    /// Reaped by expire-on-read.
    pub expired_lazy: u64,
    /// Reaped by wheel slices.
    pub expired_active: u64,
    /// Live records currently carrying a TTL (`INFO keyspace` `expires=`) —
    /// a gauge the expiry schedule owns, filled in by `CellStore::stats`.
    pub ttl_live: u64,
    /// Fires whose key hash had no member left (ADR-0008 A1 O1: a node is
    /// removed with its group's last deadline, so this stays 0).
    pub wheel_stale: u64,
    /// Placements refused at the node budget or a refused growth — the
    /// record is swept (ADR-0008 A1 rule 3).
    pub wheel_fallback: u64,
    /// Reaped by the expiry sweep (also counted in `expired_active`).
    pub expired_swept: u64,
    /// Fires that re-filed their node at a later deadline.
    pub wheel_refiled: u64,
    /// Sweep passes an index rebuild voided (ADR-0008 A1 rule 6).
    pub sweep_passes_voided: u64,
    /// Alias enumerations the schedule could not finish (ADR-0227 D9
    /// `Over`): the node was released and the sweep owed.
    pub expiry_alias_over: u64,
    /// Tombstone wheel nodes currently linked (a gauge, like `ttl_live`).
    pub wheel_tombstones: u64,
    /// Records evicted under memory pressure (M1-S06; `INFO evicted_keys`).
    pub evicted_keys: u64,
    /// Stop-and-copy index grows (M4.5-S40 stall attribution): each one
    /// re-places every live key on the foreground path — a deterministic
    /// latency step at every capacity doubling (`INFO index_grows`).
    pub index_grows: u64,
    /// Scalar patches the ADR-0043 in-place lane applied (a changed number
    /// or boolean; replay included). The JSON reply oracle's fast-versus-
    /// general witness (ADR-0099 A1): it moves by one on a fast command and
    /// not at all on a general-path one.
    pub json_scalar_patches_in_place: u64,
}

/// Frozen memory attribution domains (tripwire names, M0 §3.2; document
/// fields join additively at M3-S19). Logical document partitions and
/// overlays are exposed for diagnosis; [`MemoryReport::attributed_bytes`]
/// sums resident partitions only, so intern/tree slack are never counted
/// twice against RSS.
#[derive(Copy, Clone, PartialEq, Eq, Debug)]
pub struct MemoryReport {
    pub records_live_bytes: u64,
    pub records_slack_bytes: u64,
    pub records_resident_bytes: u64,
    pub index_bytes: u64,
    /// Wheel resident bytes: pool capacity at 16 B per node, membership
    /// capacity and the fixed tables (the RSS-side attribution).
    pub wheel_bytes: u64,
    /// Wheel bytes in use: nodes in use (live + tombstones) at 16 B,
    /// membership capacity and the fixed tables — the pressure
    /// comparable's wheel term (ADR-0008 A1 rule 7). ≤ `wheel_bytes`.
    pub wheel_live_bytes: u64,
    /// Eviction-engine footprint: the 8 KiB CMS while an LFU policy is
    /// selected, 0 otherwise (M1-S06 L5 domain).
    pub evict_bytes: u64,
    /// Live doc-arena tape blobs (partition with `doc_arena_bytes`).
    pub doc_tape_bytes: u64,
    /// Live doc-arena tree storage, including tree growth slack.
    pub doc_arena_bytes: u64,
    /// Mapped bytes of the document arena (RSS-side partition).
    pub doc_resident_bytes: u64,
    /// Intern dictionaries within tape bytes (diagnostic overlay).
    pub doc_intern_bytes: u64,
    /// Unused tree capacity within `doc_arena_bytes` (diagnostic overlay).
    pub doc_slack_bytes: u64,
    /// Retained parser/ingest/freeze/effect scratch owned by this report's
    /// store or cell, plus the index-maintenance bracket scratch (bounded
    /// in retention — ADR-0227 D10). `CellStore::report` contributes
    /// store-local scratch; the command plane adds its one-per-cell
    /// buffers.
    pub doc_scratch_bytes: u64,
    /// One bounded path-program cache per cell; zero in a store-only report.
    pub doc_path_cache_bytes: u64,
    /// Index-tree reserved bytes (M4.5-S03 L5 domain, ADR-0216 D12). The
    /// registry is keyspace-owned, so a store-only report holds zero;
    /// [`Keyspace::report`](crate::Keyspace::report) folds it in.
    pub idx_tree_bytes: u64,
    /// Slack inside `idx_tree_bytes` (diagnostic overlay, like
    /// `doc_slack_bytes` — never double-counted against RSS).
    pub idx_slack_bytes: u64,
    pub live_records: u64,
    pub docs_live: u64,
}

impl MemoryReport {
    /// RSS-side sum of disjoint resident domains. Logical partitions and
    /// overlays remain visible fields but deliberately do not join this sum.
    #[must_use]
    pub fn attributed_bytes(&self) -> u64 {
        self.records_resident_bytes
            + self.index_bytes
            + self.wheel_bytes
            + self.evict_bytes
            + self.doc_resident_bytes
            + self.doc_scratch_bytes
            + self.doc_path_cache_bytes
            + self.idx_tree_bytes
    }
}

/// One cell's keyspace slice. Single-threaded by construction (owns a
/// `!Send` arena); all time is injected.
pub struct CellStore {
    /// The record arena, behind the typed free (ADR-0224 D2).
    pub(crate) arena: HeldArena,
    /// The record table and its expiry schedule, mutated only through the
    /// `lifecycle` choke points (ADR-0008 A1 I2, I9).
    pub(crate) index: RecordIndex,
    pub(crate) stats: StoreStats,
    pub(crate) evict: EvictState,
    /// Document arena + domain counters (ADR-0037; no-op without `doc`).
    pub(crate) docs: DocStore,
    /// Index attach block (M4.5-S04, ADR-0227 D1): this namespace's live
    /// indexes and their trees, synced from the registry at DDL
    /// transitions. A zero-index store pays one cached branch; slim
    /// builds get the folded-away stub.
    pub(crate) idx: crate::index_maint::CellIndexes,
    pub(crate) cfg: StoreConfig,
}

impl CellStore {
    /// The key hash under this store's secret (ADR-0232) — also what the
    /// batch pipeline computes up front, from the same [`KeyHasher`] the
    /// plane carries. An instance method: a hash is meaningful only to
    /// the store whose hasher computed it.
    #[inline]
    #[must_use]
    pub fn hash_key(&self, key: &[u8]) -> u64 {
        #[cfg(all(test, feature = "doc"))]
        crate::key_hash_tests::note_hash();
        self.cfg.hasher.hash(key)
    }

    /// `key` with its hash under this store's secret.
    #[inline]
    #[must_use]
    pub fn hashed<'k>(&self, key: &'k [u8]) -> HashedKey<'k> {
        #[cfg(all(test, feature = "doc"))]
        crate::key_hash_tests::note_hash();
        self.cfg.hasher.hashed(key)
    }

    /// The hash of a key that came with it. A store probes with hashes of its
    /// own secret alone (ADR-0232): a debug build hashes the key again here,
    /// whoever made the pair, by the hasher itself, so the tests' count of a
    /// write's hashes is a release build's.
    #[inline]
    pub(crate) fn pair_hash(&self, key: HashedKey<'_>) -> u64 {
        let hash = key.hash().get();
        debug_assert_eq!(hash, self.cfg.hasher.hash(key.key()), "a pair of another key or secret");
        hash
    }

    /// This store's key hasher (the plane copies it at construction).
    #[inline]
    #[must_use]
    pub fn hasher(&self) -> KeyHasher {
        self.cfg.hasher
    }

    /// Prefetch the index probe path for a pre-hashed key (PARSE→hash→
    /// prefetch→EXECUTE pipeline, L3/L4).
    #[inline]
    pub fn prefetch(&self, key_hash: u64) {
        self.index.prefetch(key_hash);
    }

    /// [`prefetch`](Self::prefetch) for a key's place in the expiry schedule,
    /// which only a write or a death of its record reads.
    #[inline]
    pub fn prefetch_expiry(&self, key_hash: u64) {
        self.index.schedule().prefetch(key_hash);
    }

    /// [`probe_prefetch`](Self::probe_prefetch) for that place: its node.
    #[inline]
    pub fn probe_prefetch_expiry(&self, key_hash: u64) {
        self.index.schedule().prefetch_node(key_hash);
    }

    /// Unverified-probe record prefetch — §7.3 phase 2 as a standalone step
    /// (the fabric-apply staged batch, M2.5 Phase H / ADR-0005 shape): find
    /// the first fingerprint candidate and prefetch its record head lines.
    /// The caller executes the exact path afterwards, so a fingerprint
    /// collision (≈2⁻²²) or a reap between prefetch and execute costs
    /// nothing but the wasted lines.
    #[inline]
    pub fn probe_prefetch(&self, key_hash: u64) {
        if let Some(addr) = self.index.find(key_hash, |_| true) {
            let head = self.arena.bytes(addr, HEADER_LEN).as_ptr();
            inf_simd::prefetch_read(head);
            inf_simd::prefetch_read(head.wrapping_add(64));
        }
    }

    /// Document-root prefetch — ADR-0044 phase 3. Revisit the same
    /// fingerprint candidate after its record lines had a full batch pass
    /// to arrive, then hint the first tape lines. This is non-semantic: the
    /// exact execution path still verifies the key and handles expiry.
    #[inline]
    pub fn prefetch_doc_root(&self, key_hash: u64) {
        if let Some(addr) = self.index.find(key_hash, |_| true) {
            self.docs.prefetch_root(record_at(&self.arena, addr));
        }
    }

    /// Live key count (post-expiry keys may still be counted until read or
    /// wheel-reaped) — `DBSIZE`.
    #[inline]
    pub fn len(&self) -> usize {
        self.index.len()
    }

    #[inline]
    pub fn is_empty(&self) -> bool {
        self.index.len() == 0
    }

    /// Always-on counters snapshot. The gauges (`ttl_live`,
    /// `wheel_tombstones`) are read from the expiry schedule, which owns
    /// them; the counters are this store's lifetime tallies.
    #[inline]
    pub fn stats(&self) -> StoreStats {
        StoreStats {
            ttl_live: self.index.schedule().ttl_live(),
            wheel_tombstones: self.index.schedule().tombstones(),
            ..self.stats
        }
    }

    /// Byte-exact attribution snapshot (L5).
    ///
    /// A version retired while a reader held it stays in its arena until
    /// the retained free and is counted by the cell's retained account, not
    /// here: `records_live_bytes`, `live_records` and the document fields
    /// subtract what the arenas keep (ADR-0229 OD-13).
    pub fn report(&self) -> MemoryReport {
        let arena = self.arena.report();
        let kept = self.arena.retained();
        let docs = self.docs.report();
        let idx = self.idx.memory();
        MemoryReport {
            records_live_bytes: arena.live_bytes - kept.live_bytes,
            records_slack_bytes: arena.slack_bytes,
            records_resident_bytes: arena.resident_bytes,
            index_bytes: self.index.memory_bytes() as u64,
            wheel_bytes: self.index.schedule().resident_bytes(),
            wheel_live_bytes: self.index.schedule().live_bytes(),
            evict_bytes: self.evict.bytes() as u64,
            doc_tape_bytes: docs.domain.tape_bytes,
            doc_arena_bytes: docs.domain.arena_bytes,
            doc_resident_bytes: docs.resident_bytes,
            doc_intern_bytes: docs.domain.intern_bytes,
            doc_slack_bytes: docs.domain.slack_bytes,
            // The index-maintenance bracket scratch rides the same
            // retained-scratch domain (ADR-0227 D10: bounded, attributed).
            doc_scratch_bytes: docs.scratch_bytes + self.idx.scratch_bytes(),
            doc_path_cache_bytes: 0,
            idx_tree_bytes: idx.idx_tree_bytes,
            idx_slack_bytes: idx.idx_slack_bytes,
            live_records: arena.live_allocs - kept.allocs,
            docs_live: docs.domain.docs_live,
        }
    }

    /// L5 fold of this store's attached index trees (M4.5-S04, ADR-0227
    /// D1 — the S03 `idx_*` domains, source moved with tree custody).
    pub fn idx_memory(&self) -> crate::index_registry::IndexMemory {
        self.idx.memory()
    }

    /// Diagnostics: index groups visited to terminate a probe for `key`
    /// (probe-length histogram artifact, M0-S14 AC).
    pub fn probe_groups(&self, key: &[u8]) -> usize {
        let arena = &self.arena;
        self.index.probe_groups(self.hash_key(key), |addr| record_at(arena, addr).key() == key)
    }

    // ---- durable-namespace hooks (M2-S08, ADR-0015 D5/D7) ----

    /// Post-mutation snapshot of one key for durable effect emission: the
    /// live value bytes plus the store's absolute internal deadline, read
    /// **without** access-tracking or expire-on-read side effects (staging
    /// a log record must not perturb LRU/LFU the way a client read does).
    /// An expired-but-unreaped key reads as absent — correct for emission:
    /// its deadline already passed, so the post-image is "gone".
    pub fn post_image(&self, key: &[u8], now: Nanos) -> Option<PostImage<'_>> {
        let hash = self.hash_key(key);
        let arena = &self.arena;
        let addr = self.index.find(hash, |addr| record_at(arena, addr).key() == key)?;
        let view = record_at(arena, addr);
        if view.is_expired(now) {
            return None;
        }
        // Documents emit DocFull through the typed checkpoint/log-image
        // path (ADR-0043 D7) — a handle is a per-boot artifact, never a
        // durable post-image. The tripwire keeps that wiring impossible to
        // bypass through the string effect seam.
        debug_assert_eq!(
            view.type_tag(),
            TypeTag::String,
            "document post-images freeze at the walker (M3-S17)"
        );
        Some(PostImage { value: view.value(), expire_at_ms: view.expire_at_ms() })
    }

    /// Exact canonical value bytes a full durable image would carry,
    /// resolved once and without access tracking. Used only for admission.
    pub fn log_image_bytes(&self, key: &[u8], now: Nanos) -> Option<usize> {
        let hash = self.hash_key(key);
        let arena = &self.arena;
        let addr = self.index.find(hash, |addr| record_at(arena, addr).key() == key)?;
        let view = record_at(arena, addr);
        if view.is_expired(now) {
            return None;
        }
        match view.type_tag() {
            TypeTag::String => Some(view.value().len()),
            TypeTag::JsonDoc => {
                #[cfg(feature = "doc")]
                {
                    Some(self.json_canonical_len(view) as usize)
                }
                #[cfg(not(feature = "doc"))]
                unreachable!("JsonDoc records cannot exist without the doc feature")
            }
            // Written only by TieredTable (M4-S17, ADR-0061 D2) — one in
            // a memory-mode arena is a record-lifecycle bug.
            TypeTag::StringExtent => {
                unreachable!("StringExtent records exist only in tiered namespaces")
            }
        }
    }
}

impl StoreMut<'_> {
    /// `CONFIG RESETSTAT`: zero the lifetime counters; the gauges are
    /// structural and survive (the schedule owns them).
    pub fn reset_stats(&mut self) {
        self.store.stats = StoreStats::default();
    }

    // ---- reads (expire-on-read makes them `&mut`) ----

    /// `GET`.
    pub fn get(&mut self, key: &[u8], now: Nanos) -> Option<&[u8]> {
        self.get_with_hash(key, self.hash_key(key), now)
    }

    /// `GET` with a precomputed hash. Its only caller is [`get`](Self::get),
    /// which hashes first.
    pub fn get_with_hash(&mut self, key: &[u8], hash: u64, now: Nanos) -> Option<&[u8]> {
        debug_assert_eq!(hash, self.hash_key(key));
        let Some((addr, len)) = self.resolve_hashed(key, hash, now) else {
            self.store.stats.keyspace_misses += 1;
            return None;
        };
        self.store.stats.keyspace_hits += 1;
        Some(RecordView::new(self.store.arena.bytes(addr, len)).value())
    }

    /// `GET` at the command layer (M3-S11 generic-command matrix): the
    /// string read that refuses documents. [`get`](StoreMut::get) stays the
    /// raw store-layer read (gather internals, tests); Redis `GET` on a
    /// document key is `WRONGTYPE`, and the branch costs one compare on
    /// the already-loaded header.
    pub fn get_str(&mut self, key: &[u8], now: Nanos) -> Result<Option<&[u8]>, OpError> {
        self.get_str_hashed(self.hashed(key), now)
    }

    /// [`get_str`](StoreMut::get_str) of a key whose hash its caller has.
    pub fn get_str_hashed(
        &mut self,
        key: HashedKey<'_>,
        now: Nanos,
    ) -> Result<Option<&[u8]>, OpError> {
        let Some((addr, len)) = self.resolve_pair(key, now) else {
            self.store.stats.keyspace_misses += 1;
            return Ok(None);
        };
        self.store.stats.keyspace_hits += 1;
        let view = RecordView::new(self.store.arena.bytes(addr, len));
        if view.type_tag() != TypeTag::String {
            return Err(OpError::WrongType);
        }
        Ok(Some(view.value()))
    }

    /// Internal string read without client hit/miss accounting (ADR-0110).
    /// Type checks, access tracking and expire-on-read match `get_str`.
    pub fn peek_str(&mut self, key: &[u8], now: Nanos) -> Result<Option<&[u8]>, OpError> {
        let Some((addr, len)) = self.resolve(key, now) else { return Ok(None) };
        let view = RecordView::new(self.store.arena.bytes(addr, len));
        if view.type_tag() != TypeTag::String {
            return Err(OpError::WrongType);
        }
        Ok(Some(view.value()))
    }

    /// Batched `GET` — the full §7.3 pipeline. Per 32-key chunk:
    /// 1. hash every key and prefetch its probe lines (ctrl + slots);
    /// 2. probe to the first 22-bit-fingerprint candidate (no record touch)
    ///    and prefetch the candidate's record lines;
    /// 3. verify keys and read values — by now both the probe and record
    ///    lines are (likely) in cache, so misses overlapped across the
    ///    whole chunk instead of serializing per key.
    ///
    /// Fingerprint collisions (≈2⁻²² per probe) and expired records fall
    /// back to the exact per-key path; results arrive via `out(i, value)`.
    pub fn get_many(
        &mut self,
        keys: &[&[u8]],
        now: Nanos,
        mut out: impl FnMut(usize, Option<&[u8]>),
    ) {
        const CHUNK: usize = 32;
        let mut hashes = [0u64; CHUNK];
        let mut candidates: [Option<ArenaAddr>; CHUNK] = [None; CHUNK];
        for (chunk_at, chunk) in keys.chunks(CHUNK).enumerate() {
            let base = chunk_at * CHUNK;
            for (i, key) in chunk.iter().enumerate() {
                hashes[i] = self.hash_key(key);
                self.store.index.prefetch(hashes[i]);
            }
            for (i, _) in chunk.iter().enumerate() {
                // Unverified probe: first fingerprint match, zero record reads.
                candidates[i] = self.store.index.find(hashes[i], |_| true);
                if let Some(addr) = candidates[i] {
                    let head = self.store.arena.bytes(addr, HEADER_LEN).as_ptr();
                    inf_simd::prefetch_read(head);
                    inf_simd::prefetch_read(head.wrapping_add(64));
                }
            }
            // A reap (expired record freed mid-chunk) invalidates any later
            // candidate holding the same address (duplicate keys in one
            // batch) — those redo the exact path instead of reading a freed
            // slot.
            let mut redo = [false; CHUNK];
            for i in 0..chunk.len() {
                let key = chunk[i];
                let exact_path = match candidates[i] {
                    None => {
                        self.store.stats.keyspace_misses += 1;
                        out(base + i, None);
                        continue;
                    }
                    Some(_) if redo[i] => true,
                    Some(addr) => {
                        let view = record_at(&self.store.arena, addr);
                        if view.key() != key {
                            true // fingerprint collision (≈2⁻²²)
                        } else if view.type_tag() != TypeTag::String {
                            // MGET answers nil for non-string keys (Redis
                            // semantics; the S11 matrix pins documents).
                            self.store.stats.keyspace_hits += 1;
                            out(base + i, None);
                            continue;
                        } else if view.is_expired(now) {
                            let len = view.encoded_len();
                            let _ = retained_cause!(
                                self.lend,
                                Expiry,
                                self.free_record(hashes[i], addr, len)
                            );
                            self.note_reap_lazy();
                            mark_stale(&mut redo, &candidates, i, addr);
                            self.store.stats.keyspace_misses += 1;
                            out(base + i, None);
                            continue;
                        } else {
                            self.store.stats.keyspace_hits += 1;
                            out(base + i, Some(view.value()));
                            self.touch_access(hashes[i], addr);
                            continue;
                        }
                    }
                };
                debug_assert!(exact_path);
                match self.lookup_hashed(key, hashes[i], now) {
                    Lookup::Live(addr, len) => {
                        let view = RecordView::new(self.store.arena.bytes(addr, len));
                        self.store.stats.keyspace_hits += 1;
                        let value = (view.type_tag() == TypeTag::String).then(|| view.value());
                        out(base + i, value);
                    }
                    Lookup::Reaped(addr) => {
                        // The exact path reaped this key's own record — not
                        // `candidates[i]`, which was a fingerprint false
                        // positive on another key (F-L05-04). A later slot
                        // whose candidate is the freed address must redo.
                        mark_stale(&mut redo, &candidates, i, addr);
                        self.store.stats.keyspace_misses += 1;
                        out(base + i, None);
                    }
                    Lookup::Absent => {
                        self.store.stats.keyspace_misses += 1;
                        out(base + i, None);
                    }
                }
            }
        }

        fn mark_stale(
            redo: &mut [bool],
            candidates: &[Option<ArenaAddr>],
            after: usize,
            addr: ArenaAddr,
        ) {
            for j in after + 1..candidates.len() {
                if candidates[j] == Some(addr) {
                    redo[j] = true;
                }
            }
        }
    }

    /// `EXISTS` (single key).
    pub fn exists(&mut self, key: &[u8], now: Nanos) -> bool {
        let found = self.resolve(key, now);
        // The plant: a document's key is answered absent.
        if cfg!(inf_canary_exists_misses_documents) {
            return found.is_some_and(|(addr, len)| {
                let view = RecordView::new(self.store.arena.bytes(addr, len));
                view.type_tag() == TypeTag::String
            });
        }
        found.is_some()
    }

    /// `STRLEN`. Missing keys are length 0; non-string records are
    /// `WrongType` (M3-S11 generic-command matrix).
    pub fn strlen(&mut self, key: &[u8], now: Nanos) -> Result<u64, OpError> {
        match self.resolve(key, now) {
            Some((addr, len)) => {
                let view = RecordView::new(self.store.arena.bytes(addr, len));
                if view.type_tag() != TypeTag::String {
                    return Err(OpError::WrongType);
                }
                Ok(view.vlen() as u64)
            }
            None => Ok(0),
        }
    }

    /// `TYPE`.
    pub fn type_of(&mut self, key: &[u8], now: Nanos) -> Option<TypeTag> {
        let (addr, len) = self.resolve(key, now)?;
        Some(RecordView::new(self.store.arena.bytes(addr, len)).type_tag())
    }

    /// `TTL`/`PTTL` in milliseconds.
    pub fn ttl(&mut self, key: &[u8], now: Nanos) -> Ttl {
        match self.resolve(key, now) {
            None => Ttl::Missing,
            Some((addr, len)) => {
                match RecordView::new(self.store.arena.bytes(addr, len)).expire_at_ms() {
                    None => Ttl::NoExpiry,
                    Some(at) => Ttl::Ms(at.saturating_sub(now.0 / 1_000_000)),
                }
            }
        }
    }

    /// Absolute expiry deadline in clock milliseconds (`EXPIRETIME`).
    pub fn expire_at(&mut self, key: &[u8], now: Nanos) -> Ttl {
        match self.resolve(key, now) {
            None => Ttl::Missing,
            Some((addr, len)) => {
                match RecordView::new(self.store.arena.bytes(addr, len)).expire_at_ms() {
                    None => Ttl::NoExpiry,
                    Some(at) => Ttl::Ms(at),
                }
            }
        }
    }

    /// `GETRANGE`/`SUBSTR` — Redis index semantics (negatives count from the
    /// end, ranges clamp, inverted ranges are empty).
    pub fn get_range(
        &mut self,
        key: &[u8],
        start: i64,
        end: i64,
        now: Nanos,
    ) -> Result<&[u8], OpError> {
        let Some((addr, len)) = self.resolve(key, now) else {
            self.store.stats.keyspace_misses += 1;
            return Ok(b"");
        };
        self.store.stats.keyspace_hits += 1;
        let view = RecordView::new(self.store.arena.bytes(addr, len));
        if view.type_tag() != TypeTag::String {
            return Err(OpError::WrongType);
        }
        let value = view.value();
        let n = value.len() as i64;
        // Redis `getrangeCommand`: a wholly-negative inverted range is
        // empty *before* any clamping (review of 2026-08-30, F-L00-06 —
        // the clamp-then-compare form returned data for it).
        if start < 0 && end < 0 && start > end {
            return Ok(b"");
        }
        let from = if start < 0 { (n + start).max(0) } else { start };
        let to = if end < 0 { (n + end).max(0) } else { end }.min(n - 1);
        if n == 0 || from > to || from >= n {
            return Ok(b"");
        }
        Ok(&value[from as usize..=to as usize])
    }

    /// `OBJECT ENCODING` view: the encoding plus the parsed integer when
    /// int-encoded (drives Redis's shared-integer REFCOUNT answer).
    pub fn object_encoding(&mut self, key: &[u8], now: Nanos) -> Option<(Encoding, Option<i64>)> {
        let (addr, len) = self.resolve(key, now)?;
        let view = RecordView::new(self.store.arena.bytes(addr, len));
        if !view.is_raw()
            && let Ok(v) = parse_int(view.value())
        {
            return Some((Encoding::Int, Some(v)));
        }
        if view.is_raw() || view.vlen() > 44 {
            Some((Encoding::Raw, None))
        } else {
            Some((Encoding::Embstr, None))
        }
    }

    // ---- writes ----

    /// `SET` family. See [`SetOptions`]/[`SetOutcome`].
    pub fn set(
        &mut self,
        key: &[u8],
        value: &[u8],
        opts: SetOptions,
        now: Nanos,
    ) -> Result<SetOutcome, OpError> {
        self.set_hashed(self.hashed(key), value, opts, now)
    }

    /// [`set`](StoreMut::set) of a key whose hash its caller has: no other is
    /// computed on the way to the record.
    pub fn set_hashed(
        &mut self,
        key: HashedKey<'_>,
        value: &[u8],
        opts: SetOptions,
        now: Nanos,
    ) -> Result<SetOutcome, OpError> {
        check_bounds(key.key(), value)?;
        let hash = key.hash().get();
        let existing = self.resolve_pair(key, now);
        let old_view =
            existing.map(|(addr, len)| RecordView::new(self.store.arena.bytes(addr, len)));
        // Plain SET is a universal overwrite (ADR-0037 D6), but the GET
        // arm (GETSET / SET…GET) reads the old value *as a string* —
        // Redis errors WRONGTYPE before writing, and so do we.
        if opts.get_old && old_view.is_some_and(|v| v.type_tag() != TypeTag::String) {
            return Err(OpError::WrongType);
        }
        let old_deadline = old_view.and_then(|v| v.expire_at_ms());
        let old_value = if opts.get_old { old_view.map(|v| v.value().to_vec()) } else { None };
        let applies = match opts.cond {
            SetCond::Always => true,
            SetCond::IfAbsent => existing.is_none(),
            SetCond::IfPresent => existing.is_some(),
        };
        if !applies {
            return Ok(SetOutcome::Skipped { old: old_value });
        }
        let version = old_view.map_or(1, |v| v.version().wrapping_add(1));
        let expire_at_ms = match opts.expire {
            SetExpire::Clear => None,
            SetExpire::Keep => old_deadline,
            SetExpire::At(at) => Some((at.0 / 1_000_000).min(MAX_EXPIRE_MS)),
            // Expired at every reading of the clock (ADR-0111 A1): no
            // record could ever serve it, so the overwrite is a delete.
            SetExpire::BeforeOrigin => {
                if let Some((addr, len)) = existing {
                    let _ = self.free_record(hash, addr, len);
                }
                return Ok(SetOutcome::Applied { old: old_value });
            }
        };
        let write =
            RecordWrite { value, version, expire_at_ms, kind: WriteKind::String { raw: false } };
        self.write_record_releasing(key, existing, write)?;
        Ok(SetOutcome::Applied { old: old_value })
    }

    /// `DEL` (single key). True if the key existed.
    pub fn del(&mut self, key: &[u8], now: Nanos) -> bool {
        match self.resolve(key, now) {
            Some((addr, len)) => {
                let _ = self.free_record(self.hash_key(key), addr, len);
                true
            }
            None => false,
        }
    }

    /// `DEL` and `UNLINK` of `keys` in one step, each retired in turn: a
    /// held one's cap rule runs after its key, so the step passes the
    /// retained cap by at most the one version it is retiring (ADR-0229 D9).
    /// The keys removed.
    pub fn del_keys<'k>(&mut self, keys: impl IntoIterator<Item = &'k [u8]>, now: Nanos) -> i64 {
        // The plant: the cap rule deferred over the keys, run once after
        // the last.
        #[cfg(inf_canary_reply_del_cap_once)]
        self.defer_cap_rule(true);
        let mut removed = 0;
        for key in keys {
            removed += i64::from(self.del(key, now));
        }
        #[cfg(inf_canary_reply_del_cap_once)]
        self.defer_cap_rule(false);
        removed
    }

    /// `GETDEL`: the value, removing the key. String records only — a
    /// document's value bytes are a physical handle, never a reply
    /// (ADR-0037 D6); the command layer maps the `None`-vs-error split.
    pub fn getdel(&mut self, key: &[u8], now: Nanos) -> Option<Vec<u8>> {
        let (addr, len) = self.resolve(key, now)?;
        let view = RecordView::new(self.store.arena.bytes(addr, len));
        if view.type_tag() != TypeTag::String {
            return None;
        }
        let value = view.value().to_vec();
        let _ = self.free_record(self.hash_key(key), addr, len);
        Some(value)
    }

    /// Resolve and materialize the post-command full image once. Document
    /// cadence resets as part of consuming this image for the log.
    pub fn log_full_image(&mut self, key: &[u8], now: Nanos) -> Option<LogFullImage<'_>> {
        let key = self.store.hashed(key);
        self.log_full_image_hashed(key, now)
    }

    /// [`log_full_image`](StoreMut::log_full_image) of a key whose hash its
    /// caller has.
    pub fn log_full_image_hashed(
        &mut self,
        key: HashedKey<'_>,
        now: Nanos,
    ) -> Option<LogFullImage<'_>> {
        let (key, hash) = (key.key(), self.store.pair_hash(key));
        let arena = &self.store.arena;
        let addr = self.store.index.find(hash, |addr| record_at(arena, addr).key() == key)?;
        let (_encoded_len, kind, expired) = {
            let view = record_at(&self.store.arena, addr);
            (view.encoded_len(), view.type_tag(), view.is_expired(now))
        };
        if expired {
            return None;
        }
        match kind {
            TypeTag::String => {
                let view = record_at(&self.store.arena, addr);
                Some(LogFullImage::String(PostImage {
                    value: view.value(),
                    expire_at_ms: view.expire_at_ms(),
                }))
            }
            TypeTag::StringExtent => {
                unreachable!("StringExtent records exist only in tiered namespaces")
            }
            TypeTag::JsonDoc => {
                #[cfg(feature = "doc")]
                {
                    self.json_log_full_resolved(addr, _encoded_len).map(LogFullImage::JsonDoc)
                }
                #[cfg(not(feature = "doc"))]
                unreachable!("JsonDoc records cannot exist without the doc feature")
            }
        }
    }

    /// Replay upsert (blind idempotent post-image apply — ADR-0011 D4).
    /// Clears any TTL; a following `ExpireAt` record re-arms it, exactly
    /// mirroring emission order. Never consults eviction pressure: the OOM
    /// gate is a Keyspace-level DENYOOM concern and replay must not be
    /// refused by `maxmemory`. A real allocation failure of the upsert, or of
    /// the `ExpireAt` after it ([`replay_expire_at`](Self::replay_expire_at)),
    /// fails the boot by name.
    ///
    /// # Errors
    /// Arena/bounds failures only (`OpError::TooLarge`/`OutOfMemory`).
    pub fn replay_set(&mut self, key: &[u8], value: &[u8], now: Nanos) -> Result<(), OpError> {
        self.set(key, value, SetOptions::default(), now).map(|_| ())
    }

    /// Replay delete. Absent keys are a no-op (idempotent re-apply).
    pub fn replay_del(&mut self, key: &[u8], now: Nanos) {
        let _ = self.del(key, now);
    }

    /// Replay TTL arm at an absolute internal deadline: the second half of
    /// the image logged before it, which carries the version the live record
    /// had with its deadline set. So it moves no version: the next delta
    /// names the image's (ADR-0043 D6), and one counted here would skip that
    /// delta as stale. Absent keys are a no-op (idempotent re-apply of a
    /// delete-then-expire suffix), and a record past its deadline is dropped.
    ///
    /// # Errors
    /// Arena/bounds failures only, as [`replay_set`](Self::replay_set): the
    /// deadline's bytes may ask for a slot of the next size class, and a
    /// record left without its deadline would never expire.
    pub fn replay_expire_at(
        &mut self,
        key: &[u8],
        at: InternalDeadline,
        now: Nanos,
    ) -> Result<(), OpError> {
        let Some((addr, len)) = self.resolve(key, now) else { return Ok(()) };
        let ms = match at {
            InternalDeadline::At(at) if at.0 / 1_000_000 >= now.0 / 1_000_000 => {
                (at.0 / 1_000_000).min(MAX_EXPIRE_MS)
            }
            InternalDeadline::At(_) | InternalDeadline::BeforeOrigin => {
                let _ = self.free_record(self.hash_key(key), addr, len);
                return Ok(());
            }
        };
        let version = RecordView::new(self.store.arena.bytes(addr, len)).version();
        #[cfg(inf_canary_replay_deadline_counts)]
        let version = version.wrapping_add(1);
        self.write_deadline(key, (addr, len), Some(ms), version)
    }

    /// `GETEX`: the value, with an optional TTL side effect (M1-S01). A
    /// past deadline deletes the key after the read (Redis semantics).
    pub fn get_ex(&mut self, key: &[u8], update: TtlUpdate, now: Nanos) -> Option<Vec<u8>> {
        let value = {
            let Some((addr, len)) = self.resolve(key, now) else {
                self.store.stats.keyspace_misses += 1;
                return None;
            };
            let view = RecordView::new(self.store.arena.bytes(addr, len));
            if view.type_tag() != TypeTag::String {
                // Documents never answer through the string read API
                // (ADR-0037 D6); the command layer owns WRONGTYPE replies.
                return None;
            }
            self.store.stats.keyspace_hits += 1;
            view.value().to_vec()
        };
        match update {
            TtlUpdate::Keep => {}
            TtlUpdate::Persist => {
                self.expire(key, None, ExpireCond::Always, now);
            }
            TtlUpdate::At(at) => {
                self.expire(key, Some(InternalDeadline::At(at)), ExpireCond::Always, now);
            }
            TtlUpdate::BeforeOrigin => {
                self.expire(key, Some(InternalDeadline::BeforeOrigin), ExpireCond::Always, now);
            }
        }
        Some(value)
    }

    /// `INCR`/`DECR`/`INCRBY`/`DECRBY` (delta may be negative).
    pub fn incr_by(&mut self, key: &[u8], delta: i64, now: Nanos) -> Result<i64, OpError> {
        // Typed refusal before the record writer's panic bound: a 256-byte
        // key here is a client error, never a node-wide fail-stop.
        check_bounds(key, &[])?;
        let existing = self.resolve(key, now);
        let (current, version, expire_at_ms) = match existing {
            Some((addr, len)) => {
                let view = RecordView::new(self.store.arena.bytes(addr, len));
                if view.type_tag() != TypeTag::String {
                    return Err(OpError::WrongType);
                }
                (parse_int(view.value())?, view.version().wrapping_add(1), view.expire_at_ms())
            }
            None => (0, 1, None),
        };
        let next = current.checked_add(delta).ok_or(OpError::Overflow)?;
        let mut buf = [0u8; 20];
        let value = fmt_i64(&mut buf, next);
        let write =
            RecordWrite { value, version, expire_at_ms, kind: WriteKind::String { raw: false } };
        self.write_record(key, existing, write)?;
        Ok(next)
    }

    /// `INCRBYFLOAT`: the formatted new value (what the record now holds).
    pub fn incr_by_float(
        &mut self,
        key: &[u8],
        delta: f64,
        now: Nanos,
    ) -> Result<Vec<u8>, OpError> {
        // Same C3 bound as `incr_by`: refuse, never panic the cell.
        check_bounds(key, &[])?;
        let existing = self.resolve(key, now);
        let (current, version, expire_at_ms) = match existing {
            Some((addr, len)) => {
                let view = RecordView::new(self.store.arena.bytes(addr, len));
                if view.type_tag() != TypeTag::String {
                    return Err(OpError::WrongType);
                }
                (parse_float(view.value())?, view.version().wrapping_add(1), view.expire_at_ms())
            }
            None => (0.0, 1, None),
        };
        let next = current + delta;
        if !next.is_finite() {
            return Err(OpError::NanOrInf);
        }
        // Shortest round-trip formatting; integers print without a decimal
        // point — the Redis `%.17Lg` + zero-strip shape for f64 range.
        // (Recorded deviation: Redis computes in 80-bit long double, so
        // extreme-precision tails can differ — compat-matrix entry.)
        let text = format!("{next}").into_bytes();
        let write = RecordWrite {
            value: &text,
            version,
            expire_at_ms,
            kind: WriteKind::String { raw: false },
        };
        self.write_record(key, existing, write)?;
        Ok(text)
    }

    /// `APPEND`: new value length. Appending to an EXISTING record marks it
    /// raw; a fresh key stays encodable (Redis `tryObjectEncoding` shape,
    /// oracle-pinned).
    pub fn append(&mut self, key: &[u8], tail: &[u8], now: Nanos) -> Result<u64, OpError> {
        let existing = self.resolve(key, now);
        let (mut value, version, expire_at_ms) = match existing {
            Some((addr, len)) => {
                let view = RecordView::new(self.store.arena.bytes(addr, len));
                if view.type_tag() != TypeTag::String {
                    return Err(OpError::WrongType);
                }
                (view.value().to_vec(), view.version().wrapping_add(1), view.expire_at_ms())
            }
            None => (Vec::new(), 1, None),
        };
        value.extend_from_slice(tail);
        check_bounds(key, &value)?;
        let new_len = value.len() as u64;
        let raw = existing.is_some();
        let write =
            RecordWrite { value: &value, version, expire_at_ms, kind: WriteKind::String { raw } };
        self.write_record(key, existing, write)?;
        Ok(new_len)
    }

    /// `SETRANGE`: patch `patch` at `offset`, zero-padding any gap; returns
    /// the new length. Empty patches never create or mutate (Redis).
    pub fn set_range(
        &mut self,
        key: &[u8],
        offset: usize,
        patch: &[u8],
        now: Nanos,
    ) -> Result<u64, OpError> {
        let existing = self.resolve(key, now);
        if patch.is_empty() {
            return Ok(match existing {
                Some((addr, len)) => {
                    RecordView::new(self.store.arena.bytes(addr, len)).vlen() as u64
                }
                None => 0,
            });
        }
        let end = offset.checked_add(patch.len()).ok_or(OpError::TooLarge)?;
        if key.len() > MAX_KEY_LEN || end > MAX_VAL_LEN {
            return Err(OpError::TooLarge);
        }
        let (mut value, version, expire_at_ms) = match existing {
            Some((addr, len)) => {
                let view = RecordView::new(self.store.arena.bytes(addr, len));
                if view.type_tag() != TypeTag::String {
                    return Err(OpError::WrongType);
                }
                (view.value().to_vec(), view.version().wrapping_add(1), view.expire_at_ms())
            }
            None => (Vec::new(), 1, None),
        };
        if value.len() < end {
            value.resize(end, 0);
        }
        value[offset..end].copy_from_slice(patch);
        let new_len = value.len() as u64;
        let write = RecordWrite {
            value: &value,
            version,
            expire_at_ms,
            kind: WriteKind::String { raw: true },
        };
        self.write_record(key, existing, write)?;
        Ok(new_len)
    }

    /// `RENAME` (single cell): value, TTL, and encoding move; the source is
    /// removed. `Ok(false)` = source missing. The destination write happens
    /// first so OOM leaves the source intact. Document handles **transfer**:
    /// the value bytes move verbatim and the source record frees without a
    /// payload release (ADR-0037 D3) — the one deliberate `free_record`
    /// bypass in the store.
    pub fn rename(&mut self, source: &[u8], target: &[u8], now: Nanos) -> Result<bool, OpError> {
        // The plant: the admit placed before the resolves, so a rename that
        // returns before its write has made one (ADR-0227 D5's placement).
        #[cfg(all(feature = "doc", inf_canary_admit_before_resolve))]
        let early = {
            let peeked = self.idx_peek_record(source);
            self.idx_admit_move(source, target, peeked)
        };
        if source == target {
            return Ok(self.exists(source, now));
        }
        let Some((source_addr, source_len)) = self.resolve(source, now) else {
            return Ok(false);
        };
        let view = RecordView::new(self.store.arena.bytes(source_addr, source_len));
        let value = view.value().to_vec();
        #[cfg(feature = "doc")]
        let mut value = value;
        let deadline = view.expire_at_ms();
        let kind = view.kind();
        check_bounds(target, &value)?;
        let target_existing = self.resolve(target, now);
        let dst_old =
            target_existing.map(|(addr, len)| RecordView::new(self.store.arena.bytes(addr, len)));
        let version = dst_old.map_or(1, |v| v.version().wrapping_add(1));
        #[cfg(feature = "doc")]
        if matches!(kind, RecordKind::JsonDoc) {
            let lineage = dst_old
                .filter(|view| view.type_tag() == TypeTag::JsonDoc)
                .map_or_else(|| self.store.docs.allocate_lineage(), doc::lineage_of_record);
            doc::write_lineage(&mut value, lineage);
        }
        let kind = match kind {
            RecordKind::String { raw } => WriteKind::String { raw },
            RecordKind::StringExtent => WriteKind::StringExtent,
            // After every resolve and early return, before the write (ADR-0227
            // D5): the target's image is the source's, under the target's ref,
            // and the source's record, resolved here, is what a first build's
            // count reads (ADR-0227 D15's move). The zero-index store's admit is
            // a constant: no `Result` on its path.
            #[cfg(all(feature = "doc", not(inf_canary_admit_before_resolve)))]
            RecordKind::JsonDoc if !self.idx.is_active() => {
                WriteKind::JsonDoc(self.idx.unindexed())
            }
            #[cfg(all(feature = "doc", not(inf_canary_admit_before_resolve)))]
            RecordKind::JsonDoc => WriteKind::JsonDoc(
                self.idx_admit_move(source, target, Some((source_addr, source_len)))
                    .map_err(OpError::IndexMaintenance)?,
            ),
            #[cfg(all(feature = "doc", inf_canary_admit_before_resolve))]
            RecordKind::JsonDoc => WriteKind::JsonDoc(early.map_err(OpError::IndexMaintenance)?),
            #[cfg(not(feature = "doc"))]
            RecordKind::JsonDoc => {
                debug_assert!(false, "a slim build holds no document: replay refuses them");
                return Err(OpError::WrongType);
            }
        };
        let write = RecordWrite { value: &value, version, expire_at_ms: deadline, kind };
        // Releasing: the DESTINATION's old payload dies; the carried source
        // handle inside `value` is untouched by the release.
        self.write_record_releasing(self.hashed(target), target_existing, write)?;
        // Source removal: the target write never moves the source record, and the
        // payload now belongs to target — no release.
        self.remove_renamed_source(self.hash_key(source), source_addr, source_len);
        Ok(true)
    }

    /// `COPY` (single cell): duplicates value, TTL, and encoding. Documents
    /// deep-copy through their canonical frozen bytes and re-tier at the
    /// destination (ADR-0037 D3) — handles are never duplicated.
    pub fn copy(
        &mut self,
        source: &[u8],
        target: &[u8],
        replace: bool,
        now: Nanos,
    ) -> Result<CopyResult, OpError> {
        let Some((source_addr, source_len)) = self.resolve(source, now) else {
            return Ok(CopyResult::SourceMissing);
        };
        // COPY is excluded from the plane brackets (ADR-0227 D3): the
        // destination may live in another database, so the mini-bracket
        // runs here, where the owning store is unambiguous. The peek
        // mutates nothing — `source_addr` stays valid across it.
        #[cfg(feature = "doc")]
        {
            self.idx_copy_bracket(target, |store| {
                store.copy_from_resolved(source_addr, source_len, target, replace, now)
            })
        }
        #[cfg(not(feature = "doc"))]
        self.copy_from_resolved(source_addr, source_len, target, replace, now)
    }

    /// The COPY body past source resolution (split out for the S04
    /// mini-bracket above).
    fn copy_from_resolved(
        &mut self,
        source_addr: ArenaAddr,
        source_len: usize,
        target: &[u8],
        replace: bool,
        now: Nanos,
    ) -> Result<CopyResult, OpError> {
        let view = RecordView::new(self.store.arena.bytes(source_addr, source_len));
        #[cfg(feature = "doc")]
        if view.type_tag() == TypeTag::JsonDoc {
            let deadline = view.expire_at_ms();
            let plain = self.frozen_bytes_of(view)?;
            return self.copy_doc_to(target, &plain, deadline, replace, now);
        }
        let value = view.value().to_vec();
        let deadline = view.expire_at_ms();
        let raw = view.is_raw();
        check_bounds(target, &value)?;
        let target_existing = self.resolve(target, now);
        if target_existing.is_some() && !replace {
            return Ok(CopyResult::DestinationExists);
        }
        let dst_old =
            target_existing.map(|(addr, len)| RecordView::new(self.store.arena.bytes(addr, len)));
        let version = dst_old.map_or(1, |v| v.version().wrapping_add(1));
        let write = RecordWrite {
            value: &value,
            version,
            expire_at_ms: deadline,
            kind: WriteKind::String { raw },
        };
        self.write_record(target, target_existing, write)?;
        Ok(CopyResult::Copied)
    }

    /// Destination half of a document COPY: `plain` is the source's frozen
    /// canonical tape; placement re-tiers in THIS store's document arena.
    #[cfg(feature = "doc")]
    fn copy_doc_to(
        &mut self,
        target: &[u8],
        plain: &[u8],
        deadline: Option<u64>,
        replace: bool,
        now: Nanos,
    ) -> Result<CopyResult, OpError> {
        if target.len() > MAX_KEY_LEN {
            return Err(OpError::TooLarge);
        }
        // The frozen source is store-owned, yet the sink takes only a
        // receipt: one more O(document) walk per document COPY (ADR-0169 D5).
        let plain = inf_doc::CanonicalDoc::validate(plain).map_err(doc::op_from_doc)?;
        let target = self.hashed(target);
        let target_existing = self.resolve_pair(target, now);
        if target_existing.is_some() && !replace {
            return Ok(CopyResult::DestinationExists);
        }
        let dst_old =
            target_existing.map(|(addr, len)| RecordView::new(self.store.arena.bytes(addr, len)));
        let version = dst_old.map_or(1, |v| v.version().wrapping_add(1));
        let lineage = dst_old
            .filter(|view| view.type_tag() == TypeTag::JsonDoc)
            .map_or_else(|| self.store.docs.allocate_lineage(), doc::lineage_of_record);
        self.json_write_value(
            target,
            target_existing,
            &plain,
            doc::DocWriteMeta {
                lineage,
                version,
                expire_at_ms: deadline,
                cadence: doc::DocCadence::default(),
            },
            crate::index_maint::AdmitLane::Live,
        )?;
        Ok(CopyResult::Copied)
    }

    /// Cross-db `COPY` export (M1-S08): value, TTL, and encoding state.
    /// Documents export their canonical frozen bytes (never a handle —
    /// handles are meaningless in another store's arena, ADR-0037 D3).
    pub(crate) fn copy_out(&mut self, key: &[u8], now: Nanos) -> Option<ExportedRecord> {
        let (addr, len) = self.resolve(key, now)?;
        let view = RecordView::new(self.store.arena.bytes(addr, len));
        #[cfg(feature = "doc")]
        if view.type_tag() == TypeTag::JsonDoc {
            return Some(ExportedRecord {
                value: self.frozen_bytes_of(view).ok()?,
                expire_at_ms: view.expire_at_ms(),
                kind: RecordKind::JsonDoc,
            });
        }
        Some(ExportedRecord {
            value: view.value().to_vec(),
            expire_at_ms: view.expire_at_ms(),
            kind: RecordKind::String { raw: view.is_raw() },
        })
    }

    /// Cross-db `COPY` import — the destination half of [`copy`](StoreMut::copy)
    /// with the source already materialized from another db.
    pub(crate) fn copy_in(
        &mut self,
        target: &[u8],
        rec: &ExportedRecord,
        replace: bool,
        now: Nanos,
    ) -> Result<CopyResult, OpError> {
        check_bounds(target, &rec.value)?;
        let kind = match rec.kind {
            RecordKind::String { raw } => WriteKind::String { raw },
            RecordKind::StringExtent => WriteKind::StringExtent,
            // Exported documents carry canonical tape bytes; re-tier here.
            #[cfg(feature = "doc")]
            RecordKind::JsonDoc => {
                return self.copy_doc_to(target, &rec.value, rec.expire_at_ms, replace, now);
            }
            #[cfg(not(feature = "doc"))]
            RecordKind::JsonDoc => {
                debug_assert!(false, "a slim build exports no document");
                return Err(OpError::WrongType);
            }
        };
        let target_existing = self.resolve(target, now);
        if target_existing.is_some() && !replace {
            return Ok(CopyResult::DestinationExists);
        }
        let dst_old =
            target_existing.map(|(addr, len)| RecordView::new(self.store.arena.bytes(addr, len)));
        let version = dst_old.map_or(1, |v| v.version().wrapping_add(1));
        let write =
            RecordWrite { value: &rec.value, version, expire_at_ms: rec.expire_at_ms, kind };
        self.write_record(target, target_existing, write)?;
        Ok(CopyResult::Copied)
    }

    /// `EXPIRE`/`PEXPIRE`/`PERSIST` (`at: None` removes the TTL). True if
    /// the deadline was applied/removed.
    pub fn expire(
        &mut self,
        key: &[u8],
        at: Option<InternalDeadline>,
        cond: ExpireCond,
        now: Nanos,
    ) -> bool {
        let Some((addr, len)) = self.resolve(key, now) else { return false };
        let view = RecordView::new(self.store.arena.bytes(addr, len));
        let current = view.expire_at_ms();
        let ms_of = |at: Nanos| (at.0 / 1_000_000).min(MAX_EXPIRE_MS);
        let applies = match cond {
            ExpireCond::Always => true,
            ExpireCond::IfNoExpiry => current.is_none(),
            ExpireCond::IfHasExpiry => current.is_some(),
            // GT/LT: a missing current TTL counts as infinite (Redis rules):
            // GT never beats infinity; LT always does. A deadline before
            // the clock's origin is below every current one.
            ExpireCond::IfGreater => match (at, current) {
                (Some(InternalDeadline::At(new)), Some(cur)) => ms_of(new) > cur,
                (Some(InternalDeadline::BeforeOrigin), Some(_)) => false,
                (Some(_), None) => false,
                (None, _) => false, // PERSIST with GT/LT is a command error upstream
            },
            ExpireCond::IfLess => match (at, current) {
                (Some(InternalDeadline::At(new)), Some(cur)) => ms_of(new) < cur,
                (Some(InternalDeadline::BeforeOrigin), Some(_)) => true,
                (Some(_), None) => true,
                (None, _) => false,
            },
        };
        if !applies || (at.is_none() && current.is_none()) {
            return false;
        }
        // EXPIRE with a deadline at/before `now` deletes the key (Redis
        // `checkAlreadyExpired`) and still reports success; a deadline
        // before the clock's origin is before every `now`.
        let new_ms = match at {
            None => None,
            Some(InternalDeadline::At(at)) if ms_of(at) > now.0 / 1_000_000 => Some(ms_of(at)),
            Some(InternalDeadline::At(_) | InternalDeadline::BeforeOrigin) => {
                let _ = self.free_record(self.hash_key(key), addr, len);
                return true;
            }
        };
        let version = view.version().wrapping_add(1);
        self.write_deadline(key, (addr, len), new_ms, version).is_ok()
    }

    /// The live record under `key`, its value carried, at `expire_at_ms` and
    /// `version`.
    ///
    /// # Errors
    /// Arena/bounds failures: the record stands as it was.
    pub(crate) fn write_deadline(
        &mut self,
        key: &[u8],
        (addr, len): (ArenaAddr, usize),
        expire_at_ms: Option<u64>,
        version: u32,
    ) -> Result<(), OpError> {
        // Rewrite with the new TTL-extension state. The ±5-byte extension
        // may cross a size class, so the record borrow must end before the
        // write: copy out. A TTL change that rewrites the record copies the
        // value through the heap, so a sliding TTL pays O(value) per refresh
        // (a same-class in-place specialization stays reserved).
        let view = RecordView::new(self.store.arena.bytes(addr, len));
        let value_owned = view.value().to_vec();
        let kind = match view.kind() {
            RecordKind::String { raw } => WriteKind::String { raw },
            RecordKind::StringExtent => WriteKind::StringExtent,
            // The document's bytes are carried: no entry changes (ADR-0227 D5).
            #[cfg(feature = "doc")]
            RecordKind::JsonDoc => {
                // The plant: the carried document measured at the namespace's B.
                #[cfg(inf_canary_expire_measured)]
                if !self.idx_canary_measure_carried(key) {
                    return Err(OpError::OutOfMemory);
                }
                WriteKind::JsonDoc(self.store.idx.unchanged())
            }
            #[cfg(not(feature = "doc"))]
            RecordKind::JsonDoc => {
                debug_assert!(false, "a slim build holds no document: replay refuses them");
                return Err(OpError::WrongType);
            }
        };
        let write = RecordWrite { value: &value_owned, version, expire_at_ms, kind };
        // Carrying, not releasing: the value bytes (a document handle
        // included) move verbatim into the rewritten record (ADR-0037 D3).
        self.write_record_carrying(self.hashed(key), Some((addr, len)), write)
    }

    /// `RANDOMKEY` probe: first live key at/after a caller-rolled slot
    /// (randomness is injected — L7). Two-level random (cell, then slot) is
    /// the documented compat deviation.
    pub fn random_key(&mut self, roll: u64, now: Nanos) -> Option<Vec<u8>> {
        loop {
            let addr = self.store.index.live_from(roll as usize)?;
            let view = record_at(&self.store.arena, addr);
            if !view.is_expired(now) {
                return Some(view.key().to_vec());
            }
            let (hash, len) = (self.hash_key(view.key()), view.encoded_len());
            let _ = retained_cause!(self.lend, Expiry, self.free_record(hash, addr, len));
            self.note_reap_lazy();
        }
    }

    /// `FLUSHDB`/`FLUSHALL` (this cell's slice): drop every record, reset
    /// the schedule with the table, keep lifetime counters (Redis flush
    /// does not reset stats). `issuer` is the cell's: every table and tree
    /// that takes an old one's place is a new instance (ADR-0213 D2).
    pub fn flush(&mut self, now: Nanos, issuer: &mut InstanceIssuer) {
        // The store's retained versions are unlinked and uncharged before
        // its arenas are replaced (ADR-0224 D2), under the instance they carry.
        self.lend.reset_store(self.store);
        let keys = self.store.cfg.initial_keys.max(64);
        self.reset_records(keys, now.0 / 1_000_000, issuer.mint());
        // FLUSH* is a removal class (ADR-0072 D6): a bulk replace runs
        // the whole-namespace index truncate, never N removals.
        // Declarations survive; an empty namespace projects empty trees.
        self.store.idx.truncate_all(issuer);
        self.store.evict.hand = 0;
    }
}

/// Reverse-binary cursor increment (the Redis `dictScan` order) over a
/// power-of-two group space: high bits advance first, so groups split by a
/// doubling are visited adjacently and never missed.
#[inline]
pub(crate) fn next_rev_cursor(cursor: u64, mask: u64) -> u64 {
    let mut v = cursor | !mask;
    v = v.reverse_bits();
    v = v.wrapping_add(1);
    v.reverse_bits()
}

/// What an expire-on-read lookup found: the live record, the address of
/// the expired record it just freed, or nothing under the key.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
enum Lookup {
    Live(ArenaAddr, usize),
    Reaped(ArenaAddr),
    Absent,
}

/// Reads the record at `addr`: header first (fixed 8 bytes) to learn the
/// full encoded length, then the complete slice.
#[inline]
pub(crate) fn record_at(arena: &Arena, addr: ArenaAddr) -> RecordView<'_> {
    let head = arena.bytes(addr, HEADER_LEN);
    let full_len = crate::record::encoded_len_from_header(head);
    RecordView::new(arena.bytes(addr, full_len))
}

#[inline]
fn check_bounds(key: &[u8], value: &[u8]) -> Result<(), OpError> {
    if key.len() > MAX_KEY_LEN || value.len() > MAX_VAL_LEN {
        return Err(OpError::TooLarge);
    }
    Ok(())
}

/// Strict Redis `string2ll` semantics: optional sign, no leading zeros, no
/// `-0` (oracle-pinned vs Redis 8.0.5 by the compat harness), i64 range
/// (overflow-on-parse is `NotInt`, matching "not an integer or out of
/// range").
fn parse_int(bytes: &[u8]) -> Result<i64, OpError> {
    if bytes.is_empty() || bytes.len() > 21 {
        return Err(OpError::NotInt);
    }
    let (neg, digits) = match bytes[0] {
        b'-' => (true, &bytes[1..]),
        _ => (false, bytes),
    };
    if digits.is_empty() || !digits.iter().all(u8::is_ascii_digit) {
        return Err(OpError::NotInt);
    }
    if digits[0] == b'0' && (digits.len() > 1 || neg) {
        return Err(OpError::NotInt);
    }
    let mut acc: i64 = 0;
    for &d in digits {
        acc = acc
            .checked_mul(10)
            .and_then(|a| {
                let v = i64::from(d - b'0');
                if neg { a.checked_sub(v) } else { a.checked_add(v) }
            })
            .ok_or(OpError::NotInt)?;
    }
    Ok(acc)
}

/// Redis `strtold`-shape float parse: full-string consume, no surrounding
/// whitespace, NaN rejected (Infinity parses; the *result* check rejects
/// non-finite outcomes, matching Redis error split).
fn parse_float(bytes: &[u8]) -> Result<f64, OpError> {
    let s = core::str::from_utf8(bytes).map_err(|_| OpError::NotFloat)?;
    if s.is_empty() || s.starts_with(char::is_whitespace) || s.ends_with(char::is_whitespace) {
        return Err(OpError::NotFloat);
    }
    let v: f64 = s.parse().map_err(|_| OpError::NotFloat)?;
    if v.is_nan() {
        return Err(OpError::NotFloat);
    }
    Ok(v)
}

/// Formats an i64 into a stack buffer (no allocation on the INCR path).
fn fmt_i64(buf: &mut [u8; 20], v: i64) -> &[u8] {
    let mut at = buf.len();
    let neg = v < 0;
    // Work in negative space: i64::MIN has no positive counterpart.
    let mut n = if neg { v } else { -v };
    loop {
        at -= 1;
        buf[at] = b'0' + (-(n % 10)) as u8;
        n /= 10;
        if n == 0 {
            break;
        }
    }
    if neg {
        at -= 1;
        buf[at] = b'-';
    }
    &buf[at..]
}
